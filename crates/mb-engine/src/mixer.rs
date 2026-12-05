//! Main playback engine.

use alloc::vec::Vec;
use mb_ir::{AudioStream, Edit, Event, EventPayload, EventTarget, MusicalTime, NodeType, Song, SUB_BEAT_UNIT};

use crate::clip_source::ClipSourceState;
use crate::event_source::EventSource;
use crate::graph_state::{self, GraphState};
use crate::machine::{Machine, MachineInstance};
use crate::machines;

/// The main playback engine.
pub struct Engine {
    /// The song being played
    song: Song,
    /// Runtime graph state (node outputs + topological order)
    graph_state: GraphState,
    /// Lazy event sources (one per tracker track)
    sources: Vec<ClipSourceState>,
    /// Scratch buffer for drained events (reused each frame)
    event_buf: Vec<Event>,
    /// Manually scheduled events (via `schedule()`)
    pending_events: Vec<Event>,
    /// Current playback position in musical time
    current_time: MusicalTime,
    /// Audio sample rate (e.g., 44100)
    sample_rate: u32,
    /// Samples per tick at current tempo
    samples_per_tick: u32,
    /// Sample counter within current tick
    sample_counter: u32,
    /// Current tempo (BPM)
    tempo: u8,
    /// Current speed (ticks per row)
    speed: u8,
    /// Rows per beat (from song)
    rows_per_beat: u32,
    /// Tick counter within current beat (0..ticks_per_beat)
    tick_in_beat: u32,
    /// Is playback active?
    playing: bool,
    /// Time at which the song ends (set by schedule_song)
    song_end_time: Option<MusicalTime>,
    /// Machine instances (indexed by NodeId; `Some` only for BuzzMachine nodes).
    machines: Vec<Option<MachineInstance>>,
    /// Per-node bypass flags (indexed by NodeId).
    node_bypass: Vec<bool>,
    /// Persistent workers for level-parallel rendering; `None` renders every
    /// level serially on the audio thread (design 026 M1).
    #[cfg(feature = "std")]
    pool: Option<crate::pool::RenderPool>,
    /// Reusable job list for the current level (parallel path only), reserved
    /// to the widest level so publishing never allocates.
    #[cfg(feature = "std")]
    job_buf: Vec<crate::pool::RenderJob>,
}

/// Minimum sub-block frames for level-parallel rendering: below this, worker
/// wake + barrier latency exceeds the serial render cost, and 1-frame offline
/// `render_frame()` blocks stay serial (design 026 M1).
#[cfg(feature = "std")]
const MIN_PARALLEL_FRAMES: usize = 64;

/// Minimum estimated level work (`expensive jobs × frames`) to dispatch a
/// level to the pool. Condvar wake latency on the audio thread measured
/// ~60 µs per dispatched level (faust_engine_parallel_4/8 sweeps): 4 full-size
/// Faust jobs (~185 µs serial) roughly break even, 8 (~370 µs) win ~20-30%.
/// The threshold sits at five full-size jobs so narrow levels stay serial.
#[cfg(feature = "std")]
const MIN_PARALLEL_WORK: usize = 5 * 256;

/// Minimum expensive (Tracker/Faust) machines in one level for the auto pool
/// to spawn at all: `MIN_PARALLEL_WORK` expressed at full-size blocks. Graphs
/// that could never clear the dispatch gate get no pool, no parked threads,
/// and no per-level job-list construction.
#[cfg(feature = "std")]
const MIN_PARALLEL_EXPENSIVE: usize =
    (MIN_PARALLEL_WORK + mb_ir::BLOCK_SIZE - 1) / mb_ir::BLOCK_SIZE;

/// Cap for automatically spawned render workers. The audio thread runs jobs
/// too, so total executors is workers + 1.
#[cfg(feature = "std")]
const AUTO_MAX_WORKERS: usize = 3;

/// Machines worth waking workers for: their per-block DSP cost dominates the
/// graph walk. Passthrough/AmigaFilter-only levels stay serial.
#[cfg(feature = "std")]
fn is_expensive(machine: &MachineInstance) -> bool {
    match machine {
        MachineInstance::Tracker(_) => true,
        #[cfg(feature = "faust")]
        MachineInstance::Faust(_) => true,
        _ => false,
    }
}

/// Decide the level-parallel worker pool at engine construction (design 026 M1).
///
/// Returns `None` — everything renders serially — for cyclic graphs, graphs
/// whose levels are all narrow, graphs with no level holding at least
/// `MIN_PARALLEL_EXPENSIVE` expensive (Tracker/Faust) machines, single-core
/// machines, and on thread spawn failure. Graphs that could never clear the
/// per-level dispatch gate get no parked threads at all. All threads and job
/// slots are allocated here, before the audio loop enters its allocation
/// guard.
#[cfg(feature = "std")]
fn auto_pool(
    graph_state: &GraphState,
    machines: &[Option<MachineInstance>],
) -> Option<crate::pool::RenderPool> {
    if graph_state.cyclic || graph_state.max_level_width < 2 {
        return None;
    }
    let wide_expensive_level = graph_state.topo_levels.iter().any(|level| {
        level
            .iter()
            .filter(|&&node| {
                machines
                    .get(node as usize)
                    .and_then(Option::as_ref)
                    .is_some_and(is_expensive)
            })
            .count()
            >= MIN_PARALLEL_EXPENSIVE
    });
    if !wide_expensive_level {
        return None;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let workers = AUTO_MAX_WORKERS
        .min(graph_state.max_level_width - 1)
        .min(cores.saturating_sub(1));
    if workers == 0 {
        return None;
    }
    crate::pool::RenderPool::new(workers, graph_state.max_level_width)
}

/// Find the channel settings slice for a tracker node from the song's tracks.
fn channels_for_node(song: &Song, node_id: u16) -> &[mb_ir::ChannelSettings] {
    song.tracks.iter()
        .find(|t| t.machine_node == Some(node_id) && t.num_channels > 0)
        .map(|t| {
            let base = t.base_channel as usize;
            let end = base + t.num_channels as usize;
            &song.channels[base..end.min(song.channels.len())]
        })
        .unwrap_or(&[])
}

/// Instantiate machines for all BuzzMachine nodes in the graph.
///
/// Creates TrackerMachine for tracker nodes and built-in machines for others.
/// Callers can override individual slots before passing to `Engine::with_machines`.
pub fn init_machines(song: &Song, sample_rate: u32) -> Vec<Option<MachineInstance>> {
    song.graph.nodes.iter().map(|node| {
        if let NodeType::Machine { is_tracker, machine_name } = &node.node_type {
            if *is_tracker {
                let ch_settings = channels_for_node(song, node.id);
                let mix_gain = tracker_mix_gain(ch_settings.len() as u32);
                let mut machine = machines::tracker::TrackerMachine::new(
                    ch_settings,
                    song.samples.clone(),
                    song.instruments.clone(),
                    song.initial_speed,
                    song.rows_per_beat,
                    sample_rate,
                    mix_gain,
                );
                machine.init(sample_rate);
                return Some(MachineInstance::Tracker(machine));
            }
            let mut machine = machines::create_machine(machine_name)?;
            machine.init(sample_rate);
            // Apply initial parameter values from graph node
            for param in &node.parameters {
                machine.set_param(param.id, param.value);
            }
            Some(machine)
        } else {
            None
        }
    }).collect()
}

/// Compute the right-shift needed to attenuate N inputs to prevent clipping.
///
/// For N inputs with L-R panning, at most N/2 contribute to one side.
/// Returns the number of bits to shift right.
fn compute_mix_shift(input_count: u32) -> u32 {
    let sides = (input_count / 2).max(1);
    sides.next_power_of_two().trailing_zeros()
}

/// Compute the mix gain for the TrackerMachine.
///
/// Previously N TrackerChannel nodes fed into AmigaFilter, which applied
/// `1.0 / 2^compute_mix_shift(N)`. Now the TrackerMachine applies this
/// attenuation internally when summing channels.
fn tracker_mix_gain(num_channels: u32) -> f32 {
    let shift = compute_mix_shift(num_channels);
    1.0 / (1u32 << shift) as f32
}

/// Copy N frames from scratch buffer to node output buffer.
/// Frames from `sample_counter` to the next sub-block boundary: the next
/// `BLOCK_SIZE` multiple counted from the tick start, or the tick end if sooner.
/// Buzz machines see blocks on this grid, and the ports model it.
///
/// Post: result >= 1, and result <= BLOCK_SIZE.
fn frames_to_block_boundary(sample_counter: u32, samples_per_tick: u32) -> usize {
    let to_block = mb_ir::BLOCK_SIZE - sample_counter as usize % mb_ir::BLOCK_SIZE;
    let to_tick = samples_per_tick.saturating_sub(sample_counter) as usize;
    to_block.min(to_tick).max(1)
}

fn copy_scratch_to_output(scratch: &mb_ir::AudioBuffer, output: &mut mb_ir::AudioBuffer, frames: usize) {
    let src_l = scratch.channel(0);
    let src_r = scratch.channel(1);
    let (dst_l, dst_r) = output.channels_mut_2(0, 1);
    dst_l[..frames].copy_from_slice(&src_l[..frames]);
    dst_r[..frames].copy_from_slice(&src_r[..frames]);
}

impl Engine {
    /// Create a new engine for the given song, using built-in machines only.
    pub fn new(song: Song, sample_rate: u32) -> Self {
        let machines = init_machines(&song, sample_rate);
        Self::with_machines(song, sample_rate, machines)
    }

    /// Create an engine with pre-built machines (allows external machine injection).
    pub fn with_machines(song: Song, sample_rate: u32, machines: Vec<Option<MachineInstance>>) -> Self {
        let tempo = song.initial_tempo;
        let speed = song.initial_speed;
        let rows_per_beat = song.rows_per_beat as u32;
        let graph_state = GraphState::from_graph(&song.graph);
        let node_bypass = vec![false; song.graph.nodes.len()];

        #[cfg(feature = "std")]
        let pool = auto_pool(&graph_state, &machines);
        #[cfg(feature = "std")]
        let job_buf = Vec::with_capacity(graph_state.max_level_width);

        let mut engine = Self {
            song,
            graph_state,
            sources: Vec::new(),
            event_buf: Vec::new(),
            pending_events: Vec::new(),
            current_time: MusicalTime::zero(),
            sample_rate,
            samples_per_tick: 0,
            sample_counter: 0,
            tempo,
            speed,
            rows_per_beat,
            tick_in_beat: 0,
            playing: false,
            song_end_time: None,
            machines,
            node_bypass,
            #[cfg(feature = "std")]
            pool,
            #[cfg(feature = "std")]
            job_buf,
        };

        engine.update_samples_per_tick();
        engine
    }

    /// Update samples_per_tick based on current tempo.
    fn update_samples_per_tick(&mut self) {
        self.samples_per_tick = (self.sample_rate * 5) / (self.tempo as u32 * 2);
    }

    /// Start playback.
    pub fn play(&mut self) {
        self.playing = true;
    }

    /// Stop playback.
    pub fn stop(&mut self) {
        self.playing = false;
    }

    /// Generate one frame of audio as [f32; 2].
    pub fn render_frame(&mut self) -> [f32; 2] {
        let mut buf = [[0.0f32; 2]];
        self.render_block(&mut buf);
        buf[0]
    }

    /// Render multiple frames, returning a new Vec (offline rendering).
    pub fn render_frames(&mut self, count: usize) -> Vec<[f32; 2]> {
        let mut buf = vec![[0.0f32; 2]; count];
        self.render_block(&mut buf);
        buf
    }

    /// Drain events from all sources + pending into `event_buf`.
    fn drain_all_sources(&mut self, time: MusicalTime) {
        self.event_buf.clear();
        // Include manually scheduled events at or before current time
        let mut i = 0;
        while i < self.pending_events.len() {
            if self.pending_events[i].time <= time {
                self.event_buf.push(self.pending_events.swap_remove(i));
            } else {
                i += 1;
            }
        }
        for source in &mut self.sources {
            source.drain_until(time, &self.song, &mut self.event_buf);
        }
        // Stable sort preserves insertion order for same-time events.
        // This ensures InstrumentChange is processed before Effect events
        // on the same row (matching ProTracker's note→effect order).
        self.event_buf.sort_by(|a, b| a.time.cmp(&b.time));

        // Once all sources are exhausted, lock in the end time so is_finished()
        // triggers on the same frame (no 1-frame lag).
        if self.song_end_time.is_none()
            && !self.sources.is_empty()
            && self.sources.iter().all(|s| s.end_time().is_some())
        {
            self.song_end_time = self.sources.iter()
                .filter_map(|s| s.end_time())
                .max();
        }
    }

    /// Advance by one tick in beat-space.
    fn advance_tick(&mut self) {
        self.tick_in_beat += 1;
        let tpb = self.ticks_per_beat();
        if self.tick_in_beat >= tpb {
            self.tick_in_beat = 0;
            self.current_time.beat += 1;
            self.current_time.sub_beat = 0;
        } else {
            self.current_time.sub_beat =
                self.tick_in_beat * SUB_BEAT_UNIT / tpb;
        }
    }

    /// Ticks per beat = speed * rows_per_beat.
    fn ticks_per_beat(&self) -> u32 {
        self.speed as u32 * self.rows_per_beat
    }

    /// Process a tick (called once per tick).
    fn process_tick(&mut self) {
        for machine in self.machines.iter_mut().flatten() {
            machine.tick();
        }
    }

    /// Dispatch an event to its target.
    fn dispatch_event(&mut self, event: &Event) {
        match event.target {
            EventTarget::Channel(_) => {}
            EventTarget::NodeChannel(node_id, ch) => {
                if let Some(Some(machine)) = self.machines.get_mut(node_id as usize) {
                    machine.apply_event(ch, &event.payload);
                }
            }
            EventTarget::Global => {
                self.apply_global_event(&event.payload);
            }
            EventTarget::Node(id) => {
                if let Some(Some(machine)) = self.machines.get_mut(id as usize) {
                    if let EventPayload::ParamChange { param, value } = &event.payload {
                        machine.set_param(*param, *value);
                    }
                }
            }
        }
    }

    /// Apply a global event.
    fn apply_global_event(&mut self, payload: &EventPayload) {
        match payload {
            EventPayload::SetTempo(tempo) => {
                self.tempo = (*tempo / 100) as u8;
                self.update_samples_per_tick();
            }
            EventPayload::SetSpeed(speed) => {
                self.speed = *speed;
                for machine in self.machines.iter_mut().flatten() {
                    machine.set_speed(*speed);
                }
                for source in &mut self.sources {
                    source.set_speed(*speed);
                }
            }
            _ => {}
        }
    }

    /// Render the audio graph for `frames` frames.
    ///
    /// Acyclic graphs render level by level (design 026 M1): every node gathers
    /// into its own work buffer, machines render those disjoint buffers (in
    /// parallel when a worker pool is active), and the buffers swap into
    /// `node_outputs` at the level barrier. Cyclic graphs keep the legacy
    /// serial scratch path.
    fn render_graph_block(&mut self, frames: usize) {
        if self.graph_state.cyclic {
            self.render_graph_block_legacy(frames);
            return;
        }

        // Set active frame count on all buffers (both sides of the swap).
        let f = frames as u16;
        for buf in self.graph_state.node_outputs.iter_mut() {
            buf.set_frames(f);
        }
        for buf in self.graph_state.work.iter_mut() {
            buf.set_frames(f);
        }

        let level_count = self.graph_state.topo_levels.len();
        for level_idx in 0..level_count {
            self.render_level(level_idx, frames);
        }
    }

    /// Legacy per-node path for cyclic graphs (defensive; no current fixture
    /// has a cycle). `topo_order` is partial: residual cycle nodes are never
    /// rendered and `clear_outputs` keeps their outputs silent.
    fn render_graph_block_legacy(&mut self, frames: usize) {
        let f = frames as u16;
        for buf in &mut self.graph_state.node_outputs {
            buf.set_frames(f);
        }
        self.graph_state.scratch.set_frames(f);

        self.graph_state.clear_outputs();

        for i in 0..self.graph_state.topo_order.len() {
            let node_id = self.graph_state.topo_order[i];
            let node = match self.song.graph.node(node_id) {
                Some(n) => n,
                None => continue,
            };

            match &node.node_type {
                NodeType::Machine { .. } => {
                    self.render_machine_block(node_id, frames);
                }
                NodeType::Master => {
                    graph_state::gather_inputs(
                        &self.graph_state.conn_by_dest,
                        &self.graph_state.node_outputs,
                        node_id,
                        &mut self.graph_state.scratch,
                    );
                    copy_scratch_to_output(&self.graph_state.scratch, &mut self.graph_state.node_outputs[node_id as usize], frames);
                }
            }
        }
    }

    /// Render one topological level: gather inputs into per-node work buffers,
    /// run the level's machines, then swap work buffers into `node_outputs`.
    ///
    /// Nodes in a level only consume outputs of strictly earlier levels, so
    /// gathering the whole level up front reads the same values the old
    /// interleaved order did, in the same stable connection order — serial and
    /// parallel execution produce bit-identical output.
    fn render_level(&mut self, level_idx: usize, frames: usize) {
        let level_len = self.graph_state.topo_levels[level_idx].len();

        // Phase 1: gather every node's inputs into its own work buffer.
        // Bypassed machine nodes output silence; all others (including Master
        // and machines without an instance) keep the gathered sum.
        for li in 0..level_len {
            let ni = self.graph_state.topo_levels[level_idx][li] as usize;
            if self.is_machine_node(ni) && self.is_bypassed(ni) {
                self.graph_state.work[ni].silence();
                continue;
            }
            graph_state::gather_inputs(
                &self.graph_state.conn_by_dest,
                &self.graph_state.node_outputs,
                ni as u16,
                &mut self.graph_state.work[ni],
            );
        }

        // Phase 2: run machines on the disjoint work buffers.
        self.render_level_machines(level_idx, frames);

        // Phase 3: publish outputs (swap is O(1); both sides have `frames` set).
        for li in 0..level_len {
            let ni = self.graph_state.topo_levels[level_idx][li] as usize;
            core::mem::swap(
                &mut self.graph_state.work[ni],
                &mut self.graph_state.node_outputs[ni],
            );
        }
    }

    /// Run every renderable machine in a level, in level order.
    ///
    /// A level with at least two expensive (Tracker/Faust) jobs and enough
    /// frames to amortize worker wake + barrier latency runs on the worker
    /// pool when one exists; every other level renders serially on the audio
    /// thread (design 026 M1 fallbacks).
    fn render_level_machines(&mut self, level_idx: usize, frames: usize) {
        #[cfg(feature = "std")]
        if frames >= MIN_PARALLEL_FRAMES && self.run_level_parallel(level_idx, frames) {
            return;
        }
        #[cfg(not(feature = "std"))]
        let _ = frames;
        self.run_level_serial(level_idx);
    }

    /// Build the level's job list and dispatch it to the worker pool.
    ///
    /// Returns `false` — nothing dispatched — when the level should render
    /// serially: no pool, or too little estimated work (`expensive × frames`)
    /// to amortize the wake + barrier latency. Passthrough-only width is not
    /// a reason to wake workers; sub-blocks at tick boundaries fall under the
    /// threshold and stay serial too.
    #[cfg(feature = "std")]
    fn run_level_parallel(&mut self, level_idx: usize, frames: usize) -> bool {
        let Some(pool) = self.pool.as_ref() else {
            return false;
        };
        self.job_buf.clear();
        let mut expensive = 0usize;
        let level_len = self.graph_state.topo_levels[level_idx].len();
        for li in 0..level_len {
            let ni = self.graph_state.topo_levels[level_idx][li] as usize;
            if !self.is_machine_node(ni) || self.is_bypassed(ni) {
                continue;
            }
            let Some(machine) = self.machines.get_mut(ni).and_then(Option::as_mut) else {
                continue;
            };
            if is_expensive(machine) {
                expensive += 1;
            }
            let buffer = &mut self.graph_state.work[ni];
            self.job_buf.push(crate::pool::RenderJob::new(machine, buffer));
        }
        // `frames` never exceeds BLOCK_SIZE, so clearing the work threshold
        // implies at least MIN_PARALLEL_EXPENSIVE (≥ 2) jobs.
        if expensive * frames < MIN_PARALLEL_WORK {
            return false;
        }
        // Workers touch the machines and work buffers behind the raw job
        // pointers; the completion barrier inside `run_level` hands exclusive
        // ownership back before this function returns (see pool module docs).
        pool.run_level(&self.job_buf);
        true
    }

    /// Render every machine of a level serially, in level order.
    fn run_level_serial(&mut self, level_idx: usize) {
        let level_len = self.graph_state.topo_levels[level_idx].len();
        for li in 0..level_len {
            let ni = self.graph_state.topo_levels[level_idx][li] as usize;
            if !self.is_machine_node(ni) || self.is_bypassed(ni) {
                continue;
            }
            if let Some(machine) = self.machines.get_mut(ni).and_then(Option::as_mut) {
                machine.render(&mut self.graph_state.work[ni]);
            }
        }
    }

    /// True when the node is a `NodeType::Machine` (Master never renders a machine).
    fn is_machine_node(&self, ni: usize) -> bool {
        matches!(
            self.song.graph.nodes.get(ni).map(|n| &n.node_type),
            Some(NodeType::Machine { .. })
        )
    }

    /// Per-node bypass flag (false when the vec is shorter than the graph).
    fn is_bypassed(&self, ni: usize) -> bool {
        self.node_bypass.get(ni).copied().unwrap_or(false)
    }

    /// Render a BuzzMachine node for N frames.
    fn render_machine_block(&mut self, node_id: u16, frames: usize) {
        if self.node_bypass.get(node_id as usize).copied().unwrap_or(false) {
            return;
        }

        graph_state::gather_inputs(
            &self.graph_state.conn_by_dest,
            &self.graph_state.node_outputs,
            node_id,
            &mut self.graph_state.scratch,
        );

        if let Some(Some(machine)) = self.machines.get_mut(node_id as usize) {
            machine.render(&mut self.graph_state.scratch);
        }

        copy_scratch_to_output(&self.graph_state.scratch, &mut self.graph_state.node_outputs[node_id as usize], frames);
    }

    /// Render a block of audio into the output buffer.
    ///
    /// Sub-block splitting: drains events, finds tick boundaries, renders
    /// sub-blocks between boundaries, dispatches events and advances time.
    pub fn render_block(&mut self, output: &mut [[f32; 2]]) {
        #[cfg(feature = "alloc_check")]
        {
            assert_no_alloc::assert_no_alloc(|| self.render_block_inner(output));
        }
        #[cfg(not(feature = "alloc_check"))]
        {
            self.render_block_inner(output);
        }
    }

    fn render_block_inner(&mut self, output: &mut [[f32; 2]]) {
        if !self.playing {
            for frame in output.iter_mut() { *frame = [0.0, 0.0]; }
            return;
        }

        let total_frames = output.len();
        let mut offset = 0;

        while offset < total_frames {
            // Drain events at current time
            self.drain_all_sources(self.current_time);
            // Move the buffer out so dispatch can mutably borrow the engine
            // without cloning events. Restore the original allocation afterward.
            let events = core::mem::take(&mut self.event_buf);
            for event in &events {
                self.dispatch_event(event);
            }
            self.event_buf = events;

            // Find sub-block size: frames until next tick boundary, capped by buffer capacity
            let remaining = total_frames - offset;
            let frames_to_tick = (self.samples_per_tick - self.sample_counter) as usize;
            let sub_block = remaining.min(frames_to_tick).min(mb_ir::BLOCK_SIZE);

            // Render graph for sub-block
            self.render_graph_block(sub_block);

            // Copy master output to caller's buffer
            let master = &self.graph_state.node_outputs[0];
            let left = master.channel(0);
            let right = master.channel(1);
            for i in 0..sub_block {
                output[offset + i] = [left[i], right[i]];
            }

            // Advance time by sub_block samples
            self.sample_counter += sub_block as u32;
            offset += sub_block;

            if self.sample_counter >= self.samples_per_tick {
                self.sample_counter = 0;
                self.advance_tick();
                self.process_tick();
            }
        }
    }

    /// Frames the caller should render next to stay on the tick-aligned
    /// `BLOCK_SIZE` grid (see `frames_to_block_boundary`).
    pub fn frames_until_block_boundary(&self) -> usize {
        frames_to_block_boundary(self.sample_counter, self.samples_per_tick)
    }

    /// Render the next block on the tick-aligned grid into the front of `block`.
    /// Live playback and offline export both render through this.
    ///
    /// Pre: `block.len() >= BLOCK_SIZE`.
    /// Post: returns n = `frames_until_block_boundary()` as it was on entry, and
    /// `block[..n]` holds the rendered frames.
    pub fn render_grid_block(&mut self, block: &mut [[f32; 2]]) -> usize {
        let frames = self.frames_until_block_boundary();
        self.render_block(&mut block[..frames]);
        frames
    }

    /// Get the current playback position.
    pub fn position(&self) -> MusicalTime {
        self.current_time
    }

    /// Returns true when playback has reached the song's end time.
    ///
    /// End time is determined from source exhaustion (accounts for PatternBreak/
    /// PositionJump shortening a pattern) or from an explicit `song_end_time`.
    pub fn is_finished(&self) -> bool {
        if let Some(end) = self.song_end_time {
            return self.current_time >= end;
        }
        // All sources must be exhausted and we must be past all their end times
        if self.sources.is_empty() {
            return false;
        }
        self.sources.iter().all(|s| {
            s.end_time()
                .is_some_and(|end| self.current_time >= end)
        })
    }

    /// Schedule an event for dispatch on the next render call.
    pub fn schedule(&mut self, event: Event) {
        self.pending_events.push(event);
    }

    /// Build lazy event sources from the song's tracks.
    pub fn schedule_song(&mut self) {
        self.song_end_time = None; // Determined lazily from source exhaustion
        self.sources = (0..self.song.tracks.len())
            .map(|i| ClipSourceState::new(&self.song, i))
            .collect();
        // Pre-allocate event buffer to avoid allocations in the hot path.
        // Worst case: every column on every track produces ~3 events per row.
        let total_columns: usize = self.song.tracks.iter()
            .map(|t| t.num_channels as usize)
            .sum();
        self.event_buf.reserve(total_columns * 3 + 16);
    }

    /// Replace a machine at the given node ID, initializing with current sample rate.
    pub fn replace_machine(&mut self, node_id: u16, mut machine: MachineInstance) {
        machine.init(self.sample_rate);
        if let Some(slot) = self.machines.get_mut(node_id as usize) {
            *slot = Some(machine);
        }
    }

    /// Set the number of worker threads used for level-parallel rendering
    /// (design 026 M1).
    ///
    /// `0` forces fully serial rendering; `n > 0` replaces the auto-sized
    /// pool with exactly `min(n, pool::MAX_RENDER_WORKERS)` persistent
    /// workers. Even with workers configured, levels with fewer than two
    /// expensive (Tracker/Faust) jobs and sub-blocks narrower than
    /// `MIN_PARALLEL_FRAMES` render serially, and cyclic graphs always take
    /// the serial legacy path.
    ///
    /// Setup-time API: spawning threads allocates, so call this before
    /// playback starts or outside the audio allocation guard.
    #[cfg(feature = "std")]
    pub fn set_render_workers(&mut self, workers: usize) {
        self.pool = None; // drop joins the old workers
        if workers > 0 && !self.graph_state.cyclic {
            let n = workers.min(crate::pool::MAX_RENDER_WORKERS);
            self.pool = crate::pool::RenderPool::new(n, self.graph_state.max_level_width);
        }
    }

    /// Number of active render workers; 0 means every level renders serially.
    #[cfg(feature = "std")]
    pub fn render_workers(&self) -> usize {
        self.pool.as_ref().map_or(0, |p| p.workers())
    }

    /// No-op on `no_std` builds: the level-parallel pool requires OS threads.
    #[cfg(not(feature = "std"))]
    pub fn set_render_workers(&mut self, _workers: usize) {}

    /// Always 0 on `no_std` builds (no worker pool).
    #[cfg(not(feature = "std"))]
    pub fn render_workers(&self) -> usize {
        0
    }

    /// Get a reference to a machine by node ID (for testing).
    pub fn machine(&self, node_id: u16) -> Option<&dyn Machine> {
        self.machines.get(node_id as usize)?.as_ref().map(|m| m as &dyn Machine)
    }

    /// Get a reference to the song.
    pub fn song(&self) -> &Song {
        &self.song
    }

    /// Apply a batch of edits to the song data and update the event queue.
    pub fn apply_edits(&mut self, edits: &[Edit]) {
        for edit in edits {
            self.apply_edit(edit);
        }
    }

    fn apply_edit(&mut self, edit: &Edit) {
        match edit {
            Edit::SetCell { track, clip, row, column, cell } => {
                self.apply_set_cell(*track, *clip, *row, *column, *cell);
            }
            Edit::SetNodeBypass { node, bypassed } => {
                if let Some(slot) = self.node_bypass.get_mut(*node as usize) {
                    *slot = *bypassed;
                }
            }
            Edit::SetSeqEntry { .. } => {} // Sequence edits handled by Controller only
        }
    }

    fn apply_set_cell(
        &mut self,
        track_idx: u16,
        clip_idx: u16,
        row: u16,
        column: u8,
        cell: mb_ir::Cell,
    ) {
        // Mutate track clip data. ClipSources read lazily, so edits
        // ahead of the cursor are picked up automatically.
        let Some(track) = self.song.tracks.get_mut(track_idx as usize) else { return };
        let Some(c) = track.clips.get_mut(clip_idx as usize) else { return };
        let Some(pat) = c.pattern_mut() else { return };
        if row >= pat.rows || column >= pat.channels { return; }
        *pat.cell_mut(row, column) = cell;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_ir::{find_tracker_node, Instrument, Sample, SampleData};

    const SAMPLE_RATE: u32 = 44100;

    /// Build a 1-channel song with one sample containing `data`.
    fn song_with_sample(data: Vec<i8>, volume: u8) -> Song {
        let mut song = Song::with_channels("test", 1);

        let mut sample = Sample::new("test sample");
        sample.data = SampleData::Mono8(data);
        sample.default_volume = volume;
        sample.c4_speed = 8363;
        song.samples.push(sample);

        let mut inst = Instrument::new("test inst");
        inst.set_single_sample(0);
        song.instruments.push(inst);

        // Add a Track linking the Tracker node to channels (required by init_machines)
        let tracker_id = find_tracker_node(&song.graph);
        song.tracks.push(mb_ir::Track::new(tracker_id, 0, 1));

        song
    }

    /// Find the Tracker node ID in a song's graph.
    fn tracker_node(song: &Song) -> u16 {
        find_tracker_node(&song.graph).expect("no Tracker node")
    }

    /// Schedule a NoteOn at the engine's current time via NodeChannel to Tracker.
    fn schedule_note(engine: &mut Engine, song: &Song, note: u8, instrument: u8) {
        let node_id = tracker_node(song);
        engine.schedule(Event::new(
            engine.position(),
            EventTarget::NodeChannel(node_id, 0),
            EventPayload::NoteOn { note, velocity: 64, instrument },
        ));
    }

    /// Check if f32 stereo frame is non-silent.
    fn is_nonsilent(frame: &[f32; 2]) -> bool {
        frame[0] != 0.0 || frame[1] != 0.0
    }

    // --- Block grid: sub-blocks restart at each tick and run BLOCK_SIZE frames ---

    const BLOCK: usize = mb_ir::BLOCK_SIZE;

    #[test]
    fn grid_boundary_is_a_full_block_at_tick_start() {
        assert_eq!(frames_to_block_boundary(0, 5250), BLOCK);
    }

    #[test]
    fn grid_boundary_completes_a_partial_block() {
        assert_eq!(frames_to_block_boundary(BLOCK as u32 + 100, 5250), BLOCK - 100);
    }

    #[test]
    fn grid_boundary_stops_at_the_tick() {
        assert_eq!(frames_to_block_boundary(5120, 5250), 130);
    }

    #[test]
    fn grid_boundary_is_never_zero_without_a_tick_length() {
        assert_eq!(frames_to_block_boundary(0, 0), 1);
    }

    /// Render `ticks` ticks of grid blocks, recording each block's size.
    fn live_block_sizes(engine: &mut Engine, ticks: u32) -> Vec<usize> {
        let total = (engine.samples_per_tick * ticks) as usize;
        let mut buffer = vec![[0.0f32; 2]; BLOCK];
        let mut sizes = Vec::new();
        while sizes.iter().sum::<usize>() < total {
            sizes.push(engine.render_grid_block(&mut buffer));
        }
        sizes
    }

    #[test]
    fn live_blocks_restart_their_grid_at_every_tick() {
        let mut engine = Engine::new(song_with_sample(vec![0; 10], 64), SAMPLE_RATE);
        engine.play();
        let tick = engine.samples_per_tick as usize;
        let one_tick: Vec<usize> = (0..tick).step_by(BLOCK).map(|start| BLOCK.min(tick - start)).collect();
        assert_eq!(live_block_sizes(&mut engine, 2), [one_tick.clone(), one_tick].concat());
    }

    #[test]
    fn silent_when_not_playing() {
        let song = song_with_sample(vec![127; 100], 64);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        let frame = engine.render_frame();
        assert_eq!(frame, [0.0, 0.0]);
    }

    #[test]
    fn silent_with_no_events() {
        let song = song_with_sample(vec![127; 100], 64);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        engine.play();
        let frame = engine.render_frame();
        assert_eq!(frame, [0.0, 0.0]);
    }

    #[test]
    fn note_on_produces_nonsilent_output() {
        let song = song_with_sample(vec![127; 1000], 64);
        let mut engine = Engine::new(song.clone(), SAMPLE_RATE);
        engine.play();
        schedule_note(&mut engine, &song, 48, 1);
        let frame = engine.render_frame();
        assert!(is_nonsilent(&frame), "Expected non-silent output");
    }

    #[test]
    fn set_tempo_changes_samples_per_tick() {
        let song = song_with_sample(vec![127; 100], 64);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        engine.play();

        let spt_before = engine.samples_per_tick;
        assert_eq!(spt_before, 882);

        engine.schedule(Event::new(
            engine.position(),
            EventTarget::Global,
            EventPayload::SetTempo(15000),
        ));
        engine.render_frame();

        assert_eq!(engine.samples_per_tick, 735);
    }

    #[test]
    fn zero_volume_sample_produces_silence() {
        let song = song_with_sample(vec![127; 1000], 0);
        let mut engine = Engine::new(song.clone(), SAMPLE_RATE);
        engine.play();
        schedule_note(&mut engine, &song, 48, 1);
        let frame = engine.render_frame();
        assert_eq!(frame, [0.0, 0.0]);
    }

    // === Edit dispatch tests ===

    use mb_ir::{build_tracks, Cell, Edit, Note, OrderEntry, Pattern};

    /// Build a 1-channel song with one sample and a scheduled pattern.
    fn song_with_pattern(data: Vec<i8>) -> Song {
        let mut song = song_with_sample(data, 64);
        let patterns = vec![Pattern::new(4, 1)];
        let order = vec![OrderEntry::Pattern(0)];
        build_tracks(&mut song, &patterns, &order);
        song
    }

    #[test]
    fn set_cell_updates_song_data() {
        let song = song_with_pattern(vec![127; 1000]);
        let mut engine = Engine::new(song, SAMPLE_RATE);

        let cell = Cell { note: Note::On(60), instrument: 1, ..Cell::empty() };
        engine.apply_edits(&[Edit::SetCell { track: 0, clip: 0, row: 2, column: 0, cell }]);

        let clip = engine.song().tracks[0].clips[0].pattern().unwrap();
        assert_eq!(clip.cell(2, 0).note, Note::On(60));
    }

    #[test]
    fn set_cell_inserts_events_in_queue() {
        let song = song_with_pattern(vec![127; 1000]);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        engine.schedule_song();

        let cell = Cell { note: Note::On(60), instrument: 1, ..Cell::empty() };
        engine.apply_edits(&[Edit::SetCell { track: 0, clip: 0, row: 0, column: 0, cell }]);

        engine.play();
        let frame = engine.render_frame();
        assert!(is_nonsilent(&frame), "SetCell should produce audio output");
    }

    #[test]
    fn set_cell_replaces_old_events() {
        let song = song_with_pattern(vec![127; 1000]);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        engine.schedule_song();

        let cell = Cell { note: Note::On(60), instrument: 1, ..Cell::empty() };
        engine.apply_edits(&[Edit::SetCell { track: 0, clip: 0, row: 0, column: 0, cell }]);

        let empty = Cell::empty();
        engine.apply_edits(&[Edit::SetCell { track: 0, clip: 0, row: 0, column: 0, cell: empty }]);

        engine.play();
        let frame = engine.render_frame();
        assert_eq!(frame, [0.0, 0.0], "cleared cell should be silent");
    }

    #[test]
    fn set_cell_on_invalid_track_is_noop() {
        let song = song_with_pattern(vec![127; 1000]);
        let mut engine = Engine::new(song, SAMPLE_RATE);

        let cell = Cell { note: Note::On(60), instrument: 1, ..Cell::empty() };
        engine.apply_edits(&[Edit::SetCell { track: 99, clip: 0, row: 0, column: 0, cell }]);
    }

    #[test]
    fn set_cell_on_invalid_row_is_noop() {
        let song = song_with_pattern(vec![127; 1000]);
        let mut engine = Engine::new(song, SAMPLE_RATE);

        let cell = Cell { note: Note::On(60), instrument: 1, ..Cell::empty() };
        engine.apply_edits(&[Edit::SetCell { track: 0, clip: 0, row: 999, column: 0, cell }]);
    }

    // === Node bypass tests ===

    fn engine_with_note(song: &Song) -> Engine {
        let mut engine = Engine::new(song.clone(), SAMPLE_RATE);
        engine.play();
        schedule_note(&mut engine, song, 48, 1);
        engine
    }

    #[test]
    fn bypass_silences_machine() {
        let song = song_with_sample(vec![127; 1000], 64);
        let node_id = tracker_node(&song);
        let mut engine = engine_with_note(&song);

        engine.apply_edits(&[Edit::SetNodeBypass { node: node_id, bypassed: true }]);
        let frame = engine.render_frame();
        assert_eq!(frame, [0.0, 0.0], "bypassed node should produce silence");
    }

    #[test]
    fn unbypass_restores_audio() {
        let song = song_with_sample(vec![127; 1000], 64);
        let node_id = tracker_node(&song);
        let mut engine = engine_with_note(&song);

        engine.apply_edits(&[Edit::SetNodeBypass { node: node_id, bypassed: true }]);
        engine.render_frame();

        engine.apply_edits(&[Edit::SetNodeBypass { node: node_id, bypassed: false }]);
        let frame = engine.render_frame();
        assert!(is_nonsilent(&frame), "unbypassed node should produce audio");
    }

    #[test]
    fn bypass_invalid_node_is_noop() {
        let song = song_with_sample(vec![127; 1000], 64);
        let mut engine = Engine::new(song, SAMPLE_RATE);
        engine.apply_edits(&[Edit::SetNodeBypass { node: 999, bypassed: true }]);
    }

    // === Level-parallel rendering tests (design 026 M1) ===

    use mb_ir::find_machine_node;

    /// Block-size sequence crossing tick boundaries (tick = 882 frames at the
    /// default 125 BPM) and both sides of `MIN_PARALLEL_FRAMES`. The 114/142
    /// frame sub-blocks at tick boundaries fall below `MIN_PARALLEL_WORK` and
    /// exercise the serial fallback within the same renders.
    const MIXED_BLOCK_LENS: [usize; 8] = [256, 8, 64, 63, 256, 1, 255, 128];

    /// Side-by-side trackers so the source level clears both parallel gates:
    /// `WIDE_TRACKERS` expensive jobs × 256 frames ≥ `MIN_PARALLEL_WORK`.
    const WIDE_TRACKERS: u8 = 6;

    /// Song with `WIDE_TRACKERS` Tracker machines side by side feeding the
    /// shared AmigaFilter: levels [trackers…] → [Filter] → [Master]. The
    /// tracker level is the "wide expensive" case that both the auto pool and
    /// the parallel dispatch path target.
    fn wide_tracker_song() -> Song {
        let mut song = Song::with_channels("parallel-test", WIDE_TRACKERS); // Master 0, Filter 1, Tracker 2
        let filter = find_machine_node(&song.graph).expect("filter node");
        let mut extra_trackers = Vec::new();
        for t in 1..WIDE_TRACKERS {
            let id = song.graph.add_node(NodeType::Machine {
                machine_name: alloc::format!("Tracker {t}"),
                is_tracker: true,
            });
            song.graph.connect(id, filter);
            extra_trackers.push(id);
        }

        let mut sample = Sample::new("ramp");
        sample.data = SampleData::Mono8((0..4000).map(|i| (((i * 7) % 200) - 100) as i8).collect());
        sample.default_volume = 64;
        sample.c4_speed = 8363;
        song.samples.push(sample);

        let mut inst = Instrument::new("ramp inst");
        inst.set_single_sample(0);
        song.instruments.push(inst);

        let first_tracker = find_tracker_node(&song.graph).expect("tracker node");
        song.tracks.push(mb_ir::Track::new(Some(first_tracker), 0, 1));
        for (i, id) in extra_trackers.iter().enumerate() {
            song.tracks.push(mb_ir::Track::new(Some(*id), (i + 1) as u8, 1));
        }
        song
    }

    /// Every tracker node id of `wide_tracker_song`, in track order.
    fn tracker_nodes(song: &Song) -> Vec<u16> {
        song.tracks.iter().map(|t| t.machine_node.expect("tracker node")).collect()
    }

    /// Play all trackers: NoteOn now with a distinct note per tracker, plus a
    /// second note three ticks in (tick 3 = sub_beat SUB_BEAT_UNIT/8) to cross
    /// event dispatch mid-render.
    fn start_wide_playback(engine: &mut Engine, song: &Song) {
        let nodes = tracker_nodes(song);
        engine.play();
        for (i, &node) in nodes.iter().enumerate() {
            engine.schedule(Event::new(
                engine.position(),
                EventTarget::NodeChannel(node, 0),
                EventPayload::NoteOn { note: 48 + i as u8 * 2, velocity: 64, instrument: 1 },
            ));
        }
        engine.schedule(Event::new(
            MusicalTime { beat: 0, sub_beat: SUB_BEAT_UNIT / 8 },
            EventTarget::NodeChannel(nodes[0], 0),
            EventPayload::NoteOn { note: 62, velocity: 64, instrument: 1 },
        ));
    }

    /// Render one pass of `MIXED_BLOCK_LENS`, appending to `out`.
    fn render_mixed_pass(engine: &mut Engine, out: &mut Vec<[f32; 2]>) {
        for len in MIXED_BLOCK_LENS {
            let mut buf = vec![[0.0f32; 2]; len];
            engine.render_block(&mut buf);
            out.extend_from_slice(&buf);
        }
    }

    /// Bit-exact f32 comparison with a frame-index diagnostic.
    fn assert_frames_identical(actual: &[[f32; 2]], expected: &[[f32; 2]]) {
        assert_eq!(actual.len(), expected.len(), "frame count differs");
        for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
            assert_eq!(a[0].to_bits(), e[0].to_bits(), "frame {i} left differs ({a:?} vs {e:?})");
            assert_eq!(a[1].to_bits(), e[1].to_bits(), "frame {i} right differs ({a:?} vs {e:?})");
        }
    }

    /// Build a playing serial/parallel engine pair over `wide_tracker_song`.
    fn wide_tracker_pair() -> (Song, Engine, Engine, Vec<[f32; 2]>, Vec<[f32; 2]>) {
        let song = wide_tracker_song();
        let mut serial = Engine::new(song.clone(), SAMPLE_RATE);
        serial.set_render_workers(0);
        assert_eq!(serial.render_workers(), 0);
        let mut parallel = Engine::new(song.clone(), SAMPLE_RATE);
        parallel.set_render_workers(2);
        assert_eq!(parallel.render_workers(), 2);
        start_wide_playback(&mut serial, &song);
        start_wide_playback(&mut parallel, &song);
        (song, serial, parallel, Vec::new(), Vec::new())
    }

    #[test]
    fn parallel_matches_serial_exactly() {
        let (_song, mut serial, mut parallel, mut out_s, mut out_p) = wide_tracker_pair();
        for _ in 0..5 {
            render_mixed_pass(&mut serial, &mut out_s);
            render_mixed_pass(&mut parallel, &mut out_p);
        }
        assert!(out_s.iter().any(is_nonsilent), "expected audio output");
        assert_frames_identical(&out_p, &out_s);
    }

    #[test]
    fn parallel_bypass_mid_render_stays_exact() {
        let (song, mut serial, mut parallel, mut out_s, mut out_p) = wide_tracker_pair();
        let bypassed = tracker_nodes(&song)[2];

        for pass in 0..4 {
            if pass == 2 {
                let edit = [Edit::SetNodeBypass { node: bypassed, bypassed: true }];
                serial.apply_edits(&edit);
                parallel.apply_edits(&edit);
            }
            render_mixed_pass(&mut serial, &mut out_s);
            render_mixed_pass(&mut parallel, &mut out_p);
        }
        assert_frames_identical(&out_p, &out_s);
    }

    #[test]
    fn pool_restart_between_blocks_stays_exact() {
        let (_song, mut serial, mut parallel, mut out_s, mut out_p) = wide_tracker_pair();
        for workers in [0usize, 2, 1, 0, 3, 2] {
            parallel.set_render_workers(workers);
            assert_eq!(parallel.render_workers(), workers);
            render_mixed_pass(&mut serial, &mut out_s);
            render_mixed_pass(&mut parallel, &mut out_p);
        }
        assert_frames_identical(&out_p, &out_s);
    }

    #[test]
    fn auto_pool_only_for_wide_expensive_levels() {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let expected_workers = core::cmp::min(
            core::cmp::min(AUTO_MAX_WORKERS, WIDE_TRACKERS as usize - 1),
            cores.saturating_sub(1),
        );

        // Wide expensive level (six trackers): auto pool spawns.
        let wide = Engine::new(wide_tracker_song(), SAMPLE_RATE);
        assert_eq!(wide.render_workers(), expected_workers);

        // Wide but cheap level (passthroughs): no workers spawned.
        let mut cheap = song_with_sample(vec![127; 1000], 64);
        let tracker = find_tracker_node(&cheap.graph).unwrap();
        for _ in 0..3 {
            let fx = cheap.graph.add_node(NodeType::Machine {
                machine_name: alloc::string::String::from("Mystery FX"),
                is_tracker: false,
            });
            cheap.graph.connect(tracker, fx);
            cheap.graph.connect(fx, 0);
        }
        assert_eq!(Engine::new(cheap, SAMPLE_RATE).render_workers(), 0);

        // Linear MOD-style chain: no wide level, no workers.
        let linear = Engine::new(song_with_sample(vec![127; 1000], 64), SAMPLE_RATE);
        assert_eq!(linear.render_workers(), 0);
    }

    #[test]
    fn forced_workers_on_cheap_graph_stay_exact() {
        // Passthrough width with a forced pool: every level falls back to
        // serial (no expensive pair) but output must still match exactly.
        let mut song = song_with_sample(vec![127; 2000], 64);
        let tracker = find_tracker_node(&song.graph).unwrap();
        for _ in 0..3 {
            let fx = song.graph.add_node(NodeType::Machine {
                machine_name: alloc::string::String::from("Mystery FX"),
                is_tracker: false,
            });
            song.graph.connect(tracker, fx);
            song.graph.connect(fx, 0);
        }

        let mut serial = Engine::new(song.clone(), SAMPLE_RATE);
        serial.set_render_workers(0);
        let mut parallel = Engine::new(song.clone(), SAMPLE_RATE);
        parallel.set_render_workers(2);
        assert_eq!(parallel.render_workers(), 2);

        let mut out_s = Vec::new();
        let mut out_p = Vec::new();
        for engine in [&mut serial, &mut parallel] {
            engine.play();
            schedule_note(engine, &song, 48, 1);
        }
        for _ in 0..3 {
            render_mixed_pass(&mut serial, &mut out_s);
            render_mixed_pass(&mut parallel, &mut out_p);
        }
        assert!(out_s.iter().any(is_nonsilent), "expected audio output");
        assert_frames_identical(&out_p, &out_s);
    }

    #[test]
    fn cyclic_graph_forces_serial_legacy_path() {
        // Detached A ↔ B cycle marks the graph cyclic: rendering must stay on
        // the legacy serial path (partial topo order) and never spawn a pool,
        // even when workers are explicitly requested.
        let mut song = song_with_sample(vec![127; 2000], 64);
        let a = song.graph.add_node(NodeType::Machine {
            machine_name: alloc::string::String::from("A"),
            is_tracker: false,
        });
        let b = song.graph.add_node(NodeType::Machine {
            machine_name: alloc::string::String::from("B"),
            is_tracker: false,
        });
        song.graph.connect(a, b);
        song.graph.connect(b, a);

        let mut engine = Engine::new(song.clone(), SAMPLE_RATE);
        assert!(engine.graph_state.cyclic);
        assert_eq!(engine.render_workers(), 0);
        engine.set_render_workers(2);
        assert_eq!(engine.render_workers(), 0, "cyclic graphs must not spawn workers");

        engine.play();
        schedule_note(&mut engine, &song, 48, 1);
        let mut out = Vec::new();
        render_mixed_pass(&mut engine, &mut out);
        assert!(out.iter().any(is_nonsilent), "tracker chain still renders");
    }
}
