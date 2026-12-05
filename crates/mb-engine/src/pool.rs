//! Persistent worker pool for level-parallel machine rendering (design 026 M1).
//!
//! The audio thread renders one graph level per pool round: it publishes the
//! level's render jobs into preallocated slots, wakes the workers, runs
//! unclaimed jobs itself, and then blocks until every job of the level has
//! completed. Publishing and running are allocation-free — all synchronization
//! structures are built when the pool is created — so the pool can operate
//! under the engine's `alloc_check` guard. Each job body is individually
//! guarded under `alloc_check` because `assert_no_alloc` state is thread-local
//! and does not propagate from the audio thread.
//!
//! # Safety contract (deliberately confined to this module)
//!
//! [`RenderJob`] erases lifetimes to raw pointers so a job can live in a slot
//! shared with worker threads. Correctness relies on the caller (the mixer's
//! level path) guaranteeing that:
//!
//! - every job points at a distinct `MachineInstance` and `AudioBuffer`
//!   (per-node elements of disjoint engine-owned `Vec`s);
//! - the engine touches no job's machine or buffer, and publishes no new
//!   level, until `run_level` returns — the completion barrier is the
//!   acquire/release synchronization point handing the buffers back;
//! - machines rendered by workers are transferable between threads (`Send`)
//!   and never concurrently accessed through shared references. Faust
//!   instances satisfy this as long as only rendering — never JIT
//!   compilation — happens here (see ARCHITECTURE.md, mb-faust).
//!
//! Workers park on a condvar between levels (no busy-spin against the audio
//! thread's cores), the audio thread always finishes a published level even
//! if no worker ever wakes, and a panicking machine is captured and re-raised
//! on the audio thread after the barrier so it cannot deadlock playback.

use core::any::Any;
use core::cell::UnsafeCell;
use core::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use mb_ir::{AudioBuffer, AudioStream};

use crate::machine::MachineInstance;

/// Cap for explicitly requested worker counts (`Engine::set_render_workers`).
pub(crate) const MAX_RENDER_WORKERS: usize = 8;

/// Generation value that tells parked workers to exit.
const SHUTDOWN: u64 = u64::MAX;

/// One machine render job for a single graph node; see the module docs for
/// the ownership contract.
pub(crate) struct RenderJob {
    machine: *mut MachineInstance,
    buffer: *mut AudioBuffer,
}

impl RenderJob {
    /// Build a job from data the caller guarantees is disjoint and exclusively
    /// owned until the level's `run_level` barrier completes.
    pub(crate) fn new(machine: &mut MachineInstance, buffer: &mut AudioBuffer) -> Self {
        Self {
            machine: machine as *mut MachineInstance,
            buffer: buffer as *mut AudioBuffer,
        }
    }
}

/// Preallocated slot holding one published job.
struct Slot {
    machine: UnsafeCell<*mut MachineInstance>,
    buffer: UnsafeCell<*mut AudioBuffer>,
    /// Generation in which this slot's job is claimable; 0 when empty or
    /// consumed. Claiming is a `generation → 0` CAS, so every job runs
    /// exactly once and a worker that slept through a level can never
    /// execute a stale slot.
    ready: AtomicU64,
}

// The raw pointers prevent auto-impls; the module-level safety contract is
// what makes cross-thread access sound (disjoint ownership + level barrier).
unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

struct Shared {
    slots: Vec<Slot>,
    /// Number of claimable slots in the current generation.
    published: AtomicUsize,
    /// Number of jobs finished in the current generation.
    completed: AtomicUsize,
    /// Monotonic level counter, written under the `wake` mutex; `SHUTDOWN`
    /// when the pool is being dropped.
    generation: AtomicU64,
    /// Workers wait here for a new generation.
    wake: (Mutex<()>, Condvar),
    /// The audio thread waits here for level completion.
    done: (Mutex<()>, Condvar),
    /// First captured worker panic payload, re-raised on the audio thread.
    panic: Mutex<Option<Box<dyn Any + Send>>>,
}

/// Recover the guard from a poisoned mutex: a panicked machine must not make
/// the pool (or its shutdown path) unusable — the payload is re-raised on the
/// audio thread instead.
fn recover<T>(e: PoisonError<MutexGuard<'_, T>>) -> MutexGuard<'_, T> {
    e.into_inner()
}

/// Run one job under the allocation guard, capturing a panic instead of
/// unwinding into (or aborting) the worker.
fn execute_job(
    machine: *mut MachineInstance,
    buffer: *mut AudioBuffer,
) -> Option<Box<dyn Any + Send>> {
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        #[cfg(feature = "alloc_check")]
        assert_no_alloc::assert_no_alloc(|| unsafe {
            (*machine).render(&mut *buffer);
        });
        #[cfg(not(feature = "alloc_check"))]
        unsafe {
            (*machine).render(&mut *buffer);
        }
    }));
    result.err()
}

impl Shared {
    /// Force the lazy first-use initialization of both mutexes and condvars.
    ///
    /// `std::sync::Mutex`/`Condvar` heap-allocate their platform object
    /// (a `Box::pin`'d `pthread_mutex_t`/`pthread_cond_t` on macOS, 64 bytes
    /// each) inside the first `lock`/`notify` call. Without this warm-up that
    /// allocation would land inside a render — i.e. inside the audio thread's
    /// `assert_no_alloc` guard — and abort. Pool construction happens before
    /// playback enters the guard, so initializing here keeps every steady-state
    /// lock, wait, and notify allocation-free. The mb-faust
    /// `parallel_render_is_alloc_free_including_workers` test guards this
    /// invariant against future std changes.
    fn warm(&self) {
        {
            let _guard = self.wake.0.lock().unwrap_or_else(recover);
            self.wake.1.notify_all();
        }
        {
            let _guard = self.done.0.lock().unwrap_or_else(recover);
            self.done.1.notify_one();
        }
        // Locked unconditionally after every barrier in `run_chunk`.
        let _guard = self.panic.lock().unwrap_or_else(recover);
    }

    /// Claim slot `i` if it holds a job of generation `gen` and run it.
    /// Returns whether this thread ran the job.
    fn claim_and_run(&self, i: usize, gen: u64) -> bool {
        let slot = &self.slots[i];
        if slot
            .ready
            .compare_exchange(gen, 0, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        let machine = unsafe { *slot.machine.get() };
        let buffer = unsafe { *slot.buffer.get() };
        if let Some(payload) = execute_job(machine, buffer) {
            if let Ok(mut sink) = self.panic.lock() {
                if sink.is_none() {
                    *sink = Some(payload);
                }
            }
        }
        true
    }

    /// Record one finished job; the last one wakes the audio thread.
    fn mark_completed(&self) {
        let finished = self.completed.fetch_add(1, Ordering::AcqRel) + 1;
        if finished == self.published.load(Ordering::Acquire) {
            // Lock before notifying so the audio thread (which re-checks the
            // predicate under the same mutex) cannot miss the wakeup.
            let _guard = self.done.0.lock().unwrap_or_else(recover);
            self.done.1.notify_one();
        }
    }
}

/// A small persistent pool of render workers, created before the audio loop
/// enters its allocation guard and reused for every level.
pub(crate) struct RenderPool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
    workers: usize,
}

impl RenderPool {
    /// Spawn `workers` persistent threads with `max_jobs` preallocated slots
    /// per level. Returns `None` if any thread fails to spawn (already-spawned
    /// workers are shut down), letting the engine fall back to serial renders.
    pub(crate) fn new(workers: usize, max_jobs: usize) -> Option<Self> {
        let slots = (0..max_jobs.max(1))
            .map(|_| Slot {
                machine: UnsafeCell::new(core::ptr::null_mut()),
                buffer: UnsafeCell::new(core::ptr::null_mut()),
                ready: AtomicU64::new(0),
            })
            .collect();
        let shared = Arc::new(Shared {
            slots,
            published: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            wake: (Mutex::new(()), Condvar::new()),
            done: (Mutex::new(()), Condvar::new()),
            panic: Mutex::new(None),
        });
        shared.warm();

        let mut handles = Vec::with_capacity(workers);
        for i in 0..workers {
            let worker_shared = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name(alloc::format!("mb-render-{i}"))
                .spawn(move || worker_loop(worker_shared))
            {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    shutdown(&shared, &mut handles);
                    return None;
                }
            }
        }
        Some(Self { shared, handles, workers })
    }

    /// Number of worker threads (excludes the audio thread, which also runs jobs).
    pub(crate) fn workers(&self) -> usize {
        self.workers
    }

    /// Jobs per published chunk; levels wider than this run in several chunks.
    pub(crate) fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    /// Publish one level of jobs, run unclaimed ones on the calling (audio)
    /// thread, and return once every job has completed.
    ///
    /// Allocation-free. Only the audio thread may call this, and only one
    /// level may be in flight; the mixer's level barrier guarantees both.
    pub(crate) fn run_level(&self, jobs: &[RenderJob]) {
        for chunk in jobs.chunks(self.capacity()) {
            self.run_chunk(chunk);
        }
    }

    fn run_chunk(&self, jobs: &[RenderJob]) {
        let n = jobs.len();
        if n == 0 {
            return;
        }
        debug_assert!(n <= self.capacity(), "chunk wider than pool slots");
        let gen = self.shared.generation.load(Ordering::Relaxed) + 1;

        // Arm the slots, then publish the generation under the wake mutex so
        // workers that acquire it observe slot payloads and counters.
        self.shared.completed.store(0, Ordering::Relaxed);
        self.shared.published.store(n, Ordering::Relaxed);
        for (i, job) in jobs.iter().enumerate() {
            let slot = &self.shared.slots[i];
            unsafe {
                *slot.machine.get() = job.machine;
                *slot.buffer.get() = job.buffer;
            }
            slot.ready.store(gen, Ordering::Relaxed);
        }
        {
            let _guard = self.shared.wake.0.lock().unwrap_or_else(recover);
            self.shared.generation.store(gen, Ordering::Relaxed);
            self.shared.wake.1.notify_all();
        }

        // The audio thread runs whatever workers have not claimed, so the
        // level always finishes even if every worker is descheduled.
        for i in 0..n {
            if self.shared.claim_and_run(i, gen) {
                self.shared.mark_completed();
            }
        }

        // Completion barrier: acquire the finished renders before the mixer
        // swaps buffers or touches any machine again.
        {
            let mut guard = self.shared.done.0.lock().unwrap_or_else(recover);
            while self.shared.completed.load(Ordering::Acquire) < n {
                guard = self.shared.done.1.wait(guard).unwrap_or_else(recover);
            }
        }

        // Surface a worker panic on the audio thread (payload preserved).
        if let Ok(mut sink) = self.shared.panic.lock() {
            if let Some(payload) = sink.take() {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

impl Drop for RenderPool {
    fn drop(&mut self) {
        shutdown(&self.shared, &mut self.handles);
    }
}

/// Tell parked workers to exit and join them.
fn shutdown(shared: &Shared, handles: &mut Vec<JoinHandle<()>>) {
    {
        let _guard = shared.wake.0.lock().unwrap_or_else(recover);
        shared.generation.store(SHUTDOWN, Ordering::Relaxed);
        shared.wake.1.notify_all();
    }
    for handle in handles.drain(..) {
        let _ = handle.join();
    }
}

fn worker_loop(shared: Arc<Shared>) {
    let mut last_gen = 0u64;
    loop {
        // Wait for a generation newer than the last one this worker saw.
        let gen = {
            let mut guard = shared.wake.0.lock().unwrap_or_else(recover);
            loop {
                let g = shared.generation.load(Ordering::Relaxed);
                if g == SHUTDOWN {
                    return;
                }
                if g > last_gen {
                    break g;
                }
                guard = shared.wake.1.wait(guard).unwrap_or_else(recover);
            }
        };
        last_gen = gen;

        // Claim every job of this generation not already taken. CAS makes
        // claims exclusive; slots of other generations can never match.
        for i in 0..shared.slots.len() {
            if shared.claim_and_run(i, gen) {
                shared.mark_completed();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Machine;
    use crate::machines::AmigaFilter;

    const FRAMES: u16 = 32;

    /// Deterministic ramp input. The Amiga filter is stateful, so a job that
    /// runs twice — or never — diverges from the serial reference bit-exactly.
    fn ramp(buf: &mut AudioBuffer) {
        for ch in 0..buf.channels() {
            for (i, sample) in buf.channel_mut(ch).iter_mut().enumerate() {
                *sample = ((i as f32) + 1.0) * 0.01 * if ch == 0 { 1.0 } else { -1.0 };
            }
        }
    }

    fn filter_machine() -> MachineInstance {
        let mut m = MachineInstance::AmigaFilter(AmigaFilter::new());
        m.init(44100);
        m
    }

    fn assert_buffers_identical(actual: &AudioBuffer, expected: &AudioBuffer) {
        for ch in 0..expected.channels() {
            for (i, (a, e)) in actual.channel(ch).iter().zip(expected.channel(ch)).enumerate() {
                assert_eq!(a.to_bits(), e.to_bits(), "channel {ch} frame {i} differs");
            }
        }
    }

    /// Render `n` ramp buffers once each through a pool of `workers` threads.
    fn run_pooled(n: usize, workers: usize, slots: usize) -> Vec<AudioBuffer> {
        let pool = RenderPool::new(workers, slots).expect("pool spawns");
        let mut machines: Vec<MachineInstance> = (0..n).map(|_| filter_machine()).collect();
        let mut buffers: Vec<AudioBuffer> = (0..n).map(|_| AudioBuffer::new(2, FRAMES)).collect();
        for buf in &mut buffers {
            ramp(buf);
        }
        let jobs: Vec<RenderJob> = machines
            .iter_mut()
            .zip(buffers.iter_mut())
            .map(|(m, b)| RenderJob::new(m, b))
            .collect();
        pool.run_level(&jobs);
        buffers
    }

    fn serial_reference(n: usize) -> Vec<AudioBuffer> {
        let mut buffers: Vec<AudioBuffer> = (0..n).map(|_| AudioBuffer::new(2, FRAMES)).collect();
        for buf in &mut buffers {
            ramp(buf);
            filter_machine().render(buf);
        }
        buffers
    }

    #[test]
    fn pool_runs_stateful_jobs_exactly_once() {
        let expected = serial_reference(4);
        let actual = run_pooled(4, 2, 4);
        for (a, e) in actual.iter().zip(&expected) {
            assert_buffers_identical(a, e);
        }
    }

    #[test]
    fn pool_chunks_levels_wider_than_slots() {
        // 5 jobs with only 2 slots exercises the multi-chunk publish path.
        let expected = serial_reference(5);
        let actual = run_pooled(5, 2, 2);
        for (a, e) in actual.iter().zip(&expected) {
            assert_buffers_identical(a, e);
        }
    }

    #[test]
    fn pool_zero_workers_runs_jobs_on_caller() {
        let expected = serial_reference(2);
        let actual = run_pooled(2, 0, 2);
        for (a, e) in actual.iter().zip(&expected) {
            assert_buffers_identical(a, e);
        }
    }

    #[test]
    fn repeated_levels_match_serial_sequence() {
        // Hammer the generation/claim/barrier machinery: the same stateful
        // machine + buffer rendered 200 rounds must bit-exactly track the
        // serial sequence regardless of which thread claims each round.
        let mut serial_machine = filter_machine();
        let mut serial_buf = AudioBuffer::new(2, FRAMES);
        ramp(&mut serial_buf);

        let pool = RenderPool::new(2, 1).expect("pool spawns");
        let mut pool_machine = filter_machine();
        let mut pool_buf = AudioBuffer::new(2, FRAMES);
        ramp(&mut pool_buf);

        for _ in 0..200 {
            let jobs = [RenderJob::new(&mut pool_machine, &mut pool_buf)];
            pool.run_level(&jobs);
            serial_machine.render(&mut serial_buf);
            assert_buffers_identical(&pool_buf, &serial_buf);
        }
        assert_eq!(pool.workers(), 2);
        assert_eq!(pool.capacity(), 1);
    }

    #[test]
    fn pool_empty_level_is_noop() {
        let pool = RenderPool::new(1, 2).expect("pool spawns");
        pool.run_level(&[]);
    }

    #[test]
    fn pool_drop_joins_workers() {
        // Repeated create/drop must not leak threads or deadlock.
        for _ in 0..5 {
            let actual = run_pooled(3, 3, 3);
            let expected = serial_reference(3);
            for (a, e) in actual.iter().zip(&expected) {
                assert_buffers_identical(a, e);
            }
        }
    }
}
