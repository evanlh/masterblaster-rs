//! Headless controller for masterblaster tracker.
//!
//! Provides a unified API for loading songs, playback, and rendering
//! that both the GUI and CLI can share.

use mb_audio::{AudioOutput, CpalOutput};
use mb_engine::Engine;
use mb_engine::machine::{Machine, MachineInstance};
use mb_ir::BLOCK_SIZE;
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Producer, Split};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

// Re-export common types so callers don't need mb-ir/mb-engine directly.
pub use mb_formats::{FormatError, frames_to_wav, load_wav, write_wav};
pub use mb_ir::{pack_time, unpack_time, Edit, PlaybackPosition, Song, TrackPlaybackPosition, time_to_track_position};

/// Ring buffer capacity for edit commands sent to the audio thread.
const EDIT_RING_CAPACITY: usize = 256;

/// Sample rate used to pre-build machines at load time. Machines are
/// re-initialized to the actual device/render rate when playback or rendering
/// begins (see `finalize_machines`).
const DEFAULT_SAMPLE_RATE: u32 = 44100;

// ---------------------------------------------------------------------------
// Allocation guards — no-ops without the `alloc_check` feature.
// ---------------------------------------------------------------------------

/// Wrap `f` in assert_no_alloc (aborts on heap allocation).
#[cfg(feature = "alloc_check")]
fn alloc_guard<R>(f: impl FnOnce() -> R) -> R {
    assert_no_alloc::assert_no_alloc(f)
}
#[cfg(not(feature = "alloc_check"))]
#[inline(always)]
fn alloc_guard<R>(f: impl FnOnce() -> R) -> R { f() }

/// Temporarily permit allocations inside an `alloc_guard` block.
#[cfg(feature = "alloc_check")]
fn alloc_permit<R>(f: impl FnOnce() -> R) -> R {
    assert_no_alloc::permit_alloc(f)
}
#[cfg(not(feature = "alloc_check"))]
#[inline(always)]
fn alloc_permit<R>(f: impl FnOnce() -> R) -> R { f() }

/// Headless tracker controller — owns a song and manages playback.
pub struct Controller {
    song: Song,
    /// The song actually being played (may differ from `song` during pattern playback).
    active_song: Option<Song>,
    playback: Option<PlaybackHandle>,
    /// Machines pre-built at load time (avoids JIT compilation on the audio thread).
    machines: Vec<Option<MachineInstance>>,
}

struct PlaybackHandle {
    stop_signal: Arc<AtomicBool>,
    /// Packed MusicalTime: (beat as u32) << 32 | sub_beat
    current_time: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    edit_producer: ringbuf::HeapProd<Edit>,
}

impl Controller {
    pub fn new() -> Self {
        Self {
            song: Song::with_channels("Untitled", 4),
            active_song: None,
            playback: None,
            machines: Vec::new(),
        }
    }

    // --- Song management ---

    pub fn song(&self) -> &Song {
        &self.song
    }

    /// Rebuild `machines` from the current song at the default sample rate.
    ///
    /// `machines` is derived state: whenever `song` changes, this cache must
    /// be rebuilt so `play_song` can `mem::take` it without JIT on the audio
    /// thread.
    fn rebuild_machines(&mut self) {
        self.machines = build_machines(&self.song, DEFAULT_SAMPLE_RATE);
    }

    /// Stop, replace the current song, and rebuild machines in one step.
    ///
    /// Every full-song replacement (load/new/set) funnels through here so the
    /// rebuild cannot be forgotten.
    fn load_song(&mut self, song: Song) {
        self.stop();
        self.song = song;
        self.rebuild_machines();
    }

    pub fn set_song(&mut self, song: Song) {
        self.load_song(song);
    }

    pub fn load_mod(&mut self, data: &[u8]) -> Result<(), FormatError> {
        self.load_song(mb_formats::load_mod(data)?);
        Ok(())
    }

    pub fn load_bmx(&mut self, data: &[u8]) -> Result<(), FormatError> {
        self.load_song(mb_formats::load_bmx(data)?);
        Ok(())
    }

    /// Create a new empty song with default settings.
    pub fn new_song(&mut self, channels: u8) {
        let mut song = Song::with_channels("Untitled", channels);
        let patterns = vec![mb_ir::Pattern::new(64, channels)];
        let order = vec![mb_ir::OrderEntry::Pattern(0)];
        mb_ir::build_tracks(&mut song, &patterns, &order);
        self.load_song(song);
    }

    /// Load a WAV file as a sample and add it to the song.
    /// Returns the 1-based instrument number on success.
    pub fn load_wav_sample(&mut self, data: &[u8], name: &str) -> Result<u8, FormatError> {
        let sample = mb_formats::load_wav(data, name)?;
        let sample_idx = self.song.samples.len() as u8;
        self.song.samples.push(sample);

        let mut inst = mb_ir::Instrument::new(name);
        inst.set_single_sample(sample_idx);
        self.song.instruments.push(inst);
        // TrackerMachine owns copies of the song's samples/instruments, so a
        // new sample invalidates the derived machines cache.
        self.rebuild_machines();

        Ok(self.song.instruments.len() as u8) // 1-based
    }

    /// Add a new empty clip to the given track.
    /// Returns the clip index.
    pub fn add_clip(&mut self, track_idx: usize, rows: u16) -> u16 {
        let Some(track) = self.song.tracks.get_mut(track_idx) else { return 0 };
        let clip_idx = track.clips.len() as u16;
        let channels = track.num_channels;
        track.clips.push(mb_ir::Clip::Pattern(mb_ir::Pattern::new(rows, channels)));
        clip_idx
    }

    /// Add a sequence entry to the given track.
    pub fn add_seq_entry(&mut self, track_idx: usize, clip_idx: u16) {
        let start = track_end_time(&self.song, track_idx);
        let rpb = self.song.rows_per_beat as u32;
        let rows = self.song.tracks.get(track_idx)
            .and_then(|t| t.get_pattern_at(clip_idx as usize))
            .map_or(0, |p| p.rows);
        let entry = mb_ir::SeqEntry {
            start,
            clip_idx,
            duration: mb_ir::MusicalTime::from_rows(rows as u32, rpb),
            clip_offset: mb_ir::MusicalTime::zero(),
            termination: mb_ir::SeqTermination::Natural,
        };
        if let Some(track) = self.song.tracks.get_mut(track_idx) {
            track.sequence.push(entry);
        }
    }

    /// Remove the last sequence entry from the given track.
    pub fn remove_last_seq_entry(&mut self, track_idx: usize) {
        if let Some(track) = self.song.tracks.get_mut(track_idx) {
            track.sequence.pop();
        }
    }

    /// Place a clip at a specific beat in a track's sequence.
    /// Returns the forward and reverse edits, or None if overlap detected.
    pub fn set_seq_entry(&mut self, track_idx: usize, beat: u32, clip_idx: u16) -> Option<(Edit, Edit)> {
        let track = self.song.tracks.get(track_idx)?;
        let rpb = self.song.rows_per_beat;
        let rows = track.get_pattern_at(clip_idx as usize).map_or(16, |p| p.rows);
        let duration = mb_ir::MusicalTime::from_rows(rows as u32, rpb as u32);
        if would_overlap(track, beat, &duration) {
            return None;
        }
        let data = mb_ir::SeqEntryData {
            clip_idx,
            duration,
            clip_offset: mb_ir::MusicalTime::zero(),
            termination: mb_ir::SeqTermination::Natural,
        };
        let old_entry = track.seq_entry_at_beat(beat).map(|e| mb_ir::SeqEntryData {
            clip_idx: e.clip_idx,
            duration: e.duration,
            clip_offset: e.clip_offset,
            termination: e.termination,
        });
        let forward = Edit::SetSeqEntry { track: track_idx as u16, beat, entry: Some(data) };
        let reverse = Edit::SetSeqEntry { track: track_idx as u16, beat, entry: old_entry };
        self.apply_edit(forward.clone());
        Some((forward, reverse))
    }

    /// Remove a sequence entry at a specific beat.
    /// Returns the forward and reverse edits, or None if nothing there.
    pub fn remove_seq_entry(&mut self, track_idx: usize, beat: u32) -> Option<(Edit, Edit)> {
        let track = self.song.tracks.get(track_idx)?;
        let old = track.seq_entry_at_beat(beat)?;
        let old_data = mb_ir::SeqEntryData {
            clip_idx: old.clip_idx,
            duration: old.duration,
            clip_offset: old.clip_offset,
            termination: old.termination,
        };
        let forward = Edit::SetSeqEntry { track: track_idx as u16, beat, entry: None };
        let reverse = Edit::SetSeqEntry { track: track_idx as u16, beat, entry: Some(old_data) };
        self.apply_edit(forward.clone());
        Some((forward, reverse))
    }

    /// Read helper: get the sequence entry at a specific beat.
    pub fn seq_entry_at(&self, track_idx: usize, beat: u32) -> Option<&mb_ir::SeqEntry> {
        self.song.tracks.get(track_idx)?.seq_entry_at_beat(beat)
    }

    /// Toggle mute state on a track. Sends bypass to audio thread for live mute.
    pub fn toggle_track_mute(&mut self, track_idx: usize) {
        let Some(track) = self.song.tracks.get_mut(track_idx) else { return };
        track.muted = !track.muted;
        let muted = track.muted;
        let node_id = track.machine_node;
        if let Some(node_id) = node_id {
            self.push_edit(Edit::SetNodeBypass { node: node_id, bypassed: muted });
        }
    }

    // --- Edit dispatch ---

    /// Apply an edit to the local song and push it to the audio thread if playing.
    pub fn apply_edit(&mut self, edit: Edit) {
        apply_edit_to_song(&mut self.song, &edit);
        self.push_edit(edit);
    }

    /// Push an edit to the audio thread (if playing).
    fn push_edit(&mut self, edit: Edit) {
        if let Some(pb) = &mut self.playback {
            let _ = pb.edit_producer.try_push(edit);
        }
    }

    // --- Real-time playback ---

    pub fn play(&mut self) {
        self.play_song(self.song.clone());
    }

    pub fn play_pattern(&mut self, track_idx: usize, clip_idx: usize) {
        self.play_song(self.single_clip_song(track_idx, clip_idx as u16));
    }

    fn play_song(&mut self, active_song: Song) {
        self.stop();
        let song = active_song.clone();
        self.active_song = Some(active_song);

        // Machines may have been consumed by a previous play; rebuild from the
        // disk cache (~5ms) rather than JIT-compiling on the audio thread.
        if self.machines.is_empty() {
            self.rebuild_machines();
        }
        let machines = std::mem::take(&mut self.machines);

        let stop_signal = Arc::new(AtomicBool::new(false));
        let current_time = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));

        let rb = HeapRb::<Edit>::new(EDIT_RING_CAPACITY);
        let (edit_producer, edit_consumer) = rb.split();

        let stop = stop_signal.clone();
        let time = current_time.clone();
        let done = finished.clone();

        let thread = std::thread::spawn(move || {
            audio_thread(song, machines, stop, time, done, edit_consumer);
        });

        let pb = PlaybackHandle {
            stop_signal,
            current_time,
            finished,
            thread: Some(thread),
            edit_producer,
        };

        self.playback = Some(pb);
    }

    pub fn stop(&mut self) {
        if let Some(mut pb) = self.playback.take() {
            pb.stop_signal.store(true, Ordering::Relaxed);
            if let Some(handle) = pb.thread.take() {
                let _ = handle.join();
            }
        }
        self.active_song = None;
    }

    pub fn is_playing(&self) -> bool {
        self.playback
            .as_ref()
            .is_some_and(|p| !p.finished.load(Ordering::Relaxed))
    }

    pub fn is_finished(&self) -> bool {
        self.playback
            .as_ref()
            .is_some_and(|p| p.finished.load(Ordering::Relaxed))
    }

    /// Get the current playback position in per-track coordinates.
    pub fn track_position(&self, track_idx: usize) -> Option<TrackPlaybackPosition> {
        let pb = self.playback.as_ref()?;
        if pb.finished.load(Ordering::Relaxed) {
            return None;
        }
        let packed = pb.current_time.load(Ordering::Relaxed);
        let time = unpack_time(packed);
        let song = self.active_song.as_ref().unwrap_or(&self.song);
        time_to_track_position(song, time, track_idx)
    }

    // --- Offline rendering ---

    pub fn render_frames(&self, sample_rate: u32, max_frames: usize) -> Vec<[f32; 2]> {
        render_song_frames(self.song.clone(), sample_rate, max_frames)
    }

    pub fn render_to_wav(&self, sample_rate: u32, max_seconds: u32) -> Vec<u8> {
        render_song_to_wav(self.song.clone(), sample_rate, max_seconds)
    }

    pub fn render_pattern_to_wav(&self, track_idx: usize, clip_idx: usize, sample_rate: u32, max_seconds: u32) -> Vec<u8> {
        render_song_to_wav(self.single_clip_song(track_idx, clip_idx as u16), sample_rate, max_seconds)
    }

    // --- Helpers ---

    /// Build a song that plays only the given clip on the given track.
    fn single_clip_song(&self, track_idx: usize, clip_idx: u16) -> Song {
        let mut song = self.song.clone();
        rebuild_track_sequences(&mut song, track_idx, clip_idx);
        song
    }
}

impl Default for Controller {
    fn default() -> Self {
        Self::new()
    }
}

/// Apply an edit directly to song data (no event queue update).
fn apply_edit_to_song(song: &mut Song, edit: &Edit) {
    match edit {
        Edit::SetCell { track, clip, row, column, cell } => {
            let Some(t) = song.tracks.get_mut(*track as usize) else { return };
            let Some(c) = t.clips.get_mut(*clip as usize) else { return };
            let Some(pat) = c.pattern_mut() else { return };
            if *row < pat.rows && *column < pat.channels {
                *pat.cell_mut(*row, *column) = *cell;
            }
        }
        Edit::SetNodeBypass { .. } => {} // Handled by engine directly
        Edit::SetSeqEntry { track, beat, entry } => {
            apply_set_seq_entry(song, *track, *beat, entry);
        }
    }
}

/// Apply a SetSeqEntry edit: remove any entry at beat, optionally insert new one.
fn apply_set_seq_entry(song: &mut Song, track_idx: u16, beat: u32, entry: &Option<mb_ir::SeqEntryData>) {
    let Some(track) = song.tracks.get_mut(track_idx as usize) else { return };
    // Remove existing entry at this beat
    track.sequence.retain(|e| e.start.beat as u32 != beat);
    // Insert new entry if provided
    if let Some(data) = entry {
        let new_entry = mb_ir::SeqEntry {
            start: mb_ir::MusicalTime::from_beats(beat as u64),
            clip_idx: data.clip_idx,
            duration: data.duration,
            clip_offset: data.clip_offset,
            termination: data.termination,
        };
        // Insert sorted by start time
        let pos = track.sequence.iter()
            .position(|e| e.start > new_entry.start)
            .unwrap_or(track.sequence.len());
        track.sequence.insert(pos, new_entry);
    }
}

/// Rebuild track sequences to play only a single clip on a single track.
fn rebuild_track_sequences(song: &mut Song, track_idx: usize, clip_idx: u16) {
    use mb_ir::SeqEntry;
    let rpb = song.rows_per_beat as u32;
    let rows = song.tracks.get(track_idx)
        .and_then(|t| t.get_pattern_at(clip_idx as usize))
        .map_or(0, |p| p.flow_control_info().effective_rows);
    let entry = SeqEntry {
        start: mb_ir::MusicalTime::zero(),
        clip_idx,
        duration: mb_ir::MusicalTime::from_rows(rows as u32, rpb),
        clip_offset: mb_ir::MusicalTime::zero(),
        termination: mb_ir::SeqTermination::Natural,
    };
    for (i, track) in song.tracks.iter_mut().enumerate() {
        track.sequence = if i == track_idx && (clip_idx as usize) < track.clips.len() {
            vec![entry]
        } else {
            Vec::new()
        };
    }
}

/// Re-initialize pre-built machines at `sample_rate` and re-apply graph params.
///
/// Machines are built at `DEFAULT_SAMPLE_RATE` on load. Before use they are
/// re-initialized at the actual rate (recomputing rate-dependent coefficients)
/// and node parameters are re-applied, since `Machine::init` may reset them.
fn finalize_machines(song: &Song, machines: &mut [Option<MachineInstance>], sample_rate: u32) {
    for (node, slot) in song.graph.nodes.iter().zip(machines.iter_mut()) {
        if !matches!(&node.node_type, mb_ir::NodeType::Machine { .. }) {
            continue;
        }
        let Some(machine) = slot.as_mut() else { continue };
        machine.init(sample_rate);
        for param in &node.parameters {
            machine.set_param(param.id, param.value);
        }
    }
}

/// Build machines for a song, replacing passthrough with Faust implementations when available.
/// Build machines for a song, replacing passthrough with Faust implementations when available.
#[cfg(not(feature = "faust"))]
fn build_machines(song: &Song, sample_rate: u32) -> Vec<Option<MachineInstance>> {
    mb_engine::init_machines(song, sample_rate)
}

#[cfg(feature = "faust")]
fn build_machines(song: &Song, sample_rate: u32) -> Vec<Option<MachineInstance>> {
    let mut machines = mb_engine::init_machines(song, sample_rate);
    for (i, node) in song.graph.nodes.iter().enumerate() {
        if let mb_ir::NodeType::Machine { machine_name, .. } = &node.node_type {
            match mb_faust::create_faust_machine(machine_name) {
                Some(mut m) => {
                    m.init(sample_rate);
                    for param in &node.parameters {
                        m.set_param(param.id, param.value);
                    }
                    eprintln!("[Faust] node {}: \"{}\" -> Faust DSP ({} params)",
                        i, machine_name, node.parameters.len());
                    machines[i] = Some(MachineInstance::Faust(m));
                }
                None => {
                    eprintln!("[Faust] node {}: \"{}\" -> passthrough (no Faust impl)",
                        i, machine_name);
                }
            }
        }
    }
    machines
}

/// Render a song offline exactly as live playback does: same machine setup,
/// same engine start, same grid-block loop. Only the sink differs.
fn render_song_frames(song: Song, sample_rate: u32, max_frames: usize) -> Vec<[f32; 2]> {
    let machines = build_machines(&song, DEFAULT_SAMPLE_RATE);
    let mut engine = start_engine(song, machines, sample_rate);
    engine.play();
    let mut frames = Vec::with_capacity(max_frames + BLOCK_SIZE);
    render_grid_blocks(&mut engine, |_| true, |_, block| {
        frames.extend_from_slice(block);
        frames.len() < max_frames
    });
    frames.truncate(max_frames);
    frames
}

/// Bypass edits for the machines of tracks muted before playback starts.
fn muted_track_bypasses(song: &Song) -> Vec<Edit> {
    song.tracks.iter()
        .filter(|track| track.muted)
        .filter_map(|track| track.machine_node)
        .map(|node| Edit::SetNodeBypass { node, bypassed: true })
        .collect()
}

/// Engine setup shared by live playback and offline export: machines are
/// re-initialised at `sample_rate`, the song scheduled, muted tracks bypassed.
fn start_engine(song: Song, mut machines: Vec<Option<MachineInstance>>, sample_rate: u32) -> Engine {
    finalize_machines(&song, &mut machines, sample_rate);
    let bypasses = muted_track_bypasses(&song);
    let mut engine = Engine::with_machines(song, sample_rate, machines);
    engine.schedule_song();
    engine.apply_edits(&bypasses);
    engine
}

/// The one render loop, shared by live playback and offline export.
///
/// Invariant: every rendered block comes from `Engine::render_grid_block`, so both
/// paths see the same tick-aligned block grid. `before_block` runs before each
/// block (apply edits); `consume` receives each rendered block. Either ends the
/// loop by returning false.
fn render_grid_blocks(
    engine: &mut Engine,
    mut before_block: impl FnMut(&mut Engine) -> bool,
    mut consume: impl FnMut(&Engine, &[[f32; 2]]) -> bool,
) {
    let mut block = [[0.0f32; 2]; BLOCK_SIZE];
    while !engine.is_finished() && before_block(engine) {
        let frames = engine.render_grid_block(&mut block);
        if !consume(engine, &block[..frames]) {
            break;
        }
    }
}

fn render_song_to_wav(song: Song, sample_rate: u32, max_seconds: u32) -> Vec<u8> {
    let max_frames = (sample_rate * max_seconds) as usize;
    let frames = render_song_frames(song, sample_rate, max_frames);
    frames_to_wav(&frames, sample_rate)
}

fn audio_thread(
    song: Song,
    machines: Vec<Option<MachineInstance>>,
    stop_signal: Arc<AtomicBool>,
    current_time: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
    mut edit_consumer: ringbuf::HeapCons<Edit>,
) {
    let Ok((mut output, consumer)) = CpalOutput::new() else {
        finished.store(true, Ordering::Relaxed);
        return;
    };

    let sample_rate = output.sample_rate();
    let mut engine = start_engine(song, machines, sample_rate);

    alloc_guard(|| {
        engine.play();

        alloc_permit(|| {
            if output.build_stream(consumer, std::thread::current()).is_err() {
                return;
            }
            let _ = output.start();
        });

        run_audio_loop(
            &mut engine, &mut output, &stop_signal, &current_time,
            &mut edit_consumer, sample_rate,
        );
    });

    finished.store(true, Ordering::Relaxed);
}

/// Main audio render loop. Must be called inside `alloc_guard`.
fn run_audio_loop(
    engine: &mut Engine,
    output: &mut CpalOutput,
    stop_signal: &AtomicBool,
    current_time: &AtomicU64,
    edit_consumer: &mut ringbuf::HeapCons<Edit>,
    sample_rate: u32,
) {
    let mut interleaved = [0.0f32; BLOCK_SIZE * 2];

    let before_block = |engine: &mut Engine| {
        apply_pending_edits(engine, edit_consumer);
        !stop_signal.load(Ordering::Relaxed)
    };
    let write_block = |engine: &Engine, block: &[[f32; 2]]| {
        output.write(interleave(block, &mut interleaved));
        current_time.store(pack_time(engine.position()), Ordering::Relaxed);
        true
    };
    render_grid_blocks(engine, before_block, write_block);

    let silence = [0.0f32; BLOCK_SIZE * 2];
    let tail_frames = sample_rate as usize;
    let mut written = 0;
    while written < tail_frames {
        let n = (tail_frames - written).min(BLOCK_SIZE);
        output.write(&silence[..n * 2]);
        written += n;
    }
}

/// Apply edits sent from the UI thread since the last block, one at a time
/// straight from the ring buffer so the audio thread never allocates.
fn apply_pending_edits(engine: &mut Engine, consumer: &mut ringbuf::HeapCons<Edit>) {
    consumer.pop_iter().for_each(|edit| engine.apply_edits(std::slice::from_ref(&edit)));
}

/// Interleave stereo frames into `destination`; returns the filled prefix.
fn interleave<'a>(frames: &[[f32; 2]], destination: &'a mut [f32]) -> &'a [f32] {
    frames.iter().zip(destination.chunks_exact_mut(2))
        .for_each(|(frame, pair)| pair.copy_from_slice(frame));
    &destination[..frames.len() * 2]
}

/// Check if placing a clip with the given duration at the given beat would overlap
/// any existing sequence entry (excluding an entry already at that beat).
fn would_overlap(track: &mb_ir::Track, beat: u32, duration: &mb_ir::MusicalTime) -> bool {
    let new_start = mb_ir::MusicalTime::from_beats(beat as u64);
    let new_end = new_start + *duration;
    track.sequence.iter()
        .filter(|e| e.start.beat as u32 != beat) // skip entry we'd replace
        .any(|e| {
            let e_end = e.start + e.duration;
            new_start < e_end && e.start < new_end
        })
}

/// End time of a track's sequence (after the last clip finishes).
fn track_end_time(song: &Song, track_idx: usize) -> mb_ir::MusicalTime {
    song.tracks.get(track_idx)
        .and_then(|t| {
            let last = t.sequence.last()?;
            Some(last.start + last.duration)
        })
        .unwrap_or(mb_ir::MusicalTime::zero())
}

/// Fails any heap allocation made inside `assert_no_alloc` in this crate's tests.
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Observer;

    /// Number of edits queued by the UI between two audio blocks in the alloc test.
    const QUEUED_EDIT_COUNT: usize = 8;

    fn bypass_edit(bypassed: bool) -> Edit {
        Edit::SetNodeBypass { node: 0, bypassed }
    }

    #[test]
    fn applying_pending_edits_does_not_allocate() {
        let mut engine = Engine::new(Song::with_channels("edits", 1), DEFAULT_SAMPLE_RATE);
        let (mut producer, mut consumer) = HeapRb::<Edit>::new(EDIT_RING_CAPACITY).split();
        (0..QUEUED_EDIT_COUNT).for_each(|index| { let _ = producer.try_push(bypass_edit(index % 2 == 0)); });
        assert_no_alloc::assert_no_alloc(|| apply_pending_edits(&mut engine, &mut consumer));
        assert!(consumer.is_empty());
    }

    /// Build a controller with a simple song: 1 track, 2 clips (16 rows each), rpb=4.
    fn test_controller() -> Controller {
        let mut ctrl = Controller::new();
        ctrl.new_song(4);
        ctrl.add_clip(0, 16); // clip 1 (clip 0 already created by new_song)
        ctrl
    }

    #[test]
    fn set_seq_entry_inserts_sorted() {
        let mut ctrl = test_controller();
        // Clip 0 is 64 rows at rpb=4 = 16 beats. Place clip 1 at beat 16 (after clip 0).
        let result = ctrl.set_seq_entry(0, 16, 1);
        assert!(result.is_some());
        let track = &ctrl.song().tracks[0];
        assert_eq!(track.sequence.len(), 2);
        assert_eq!(track.sequence[0].start.beat, 0);
        assert_eq!(track.sequence[1].start.beat, 16);
        assert_eq!(track.sequence[1].clip_idx, 1);
    }

    #[test]
    fn remove_seq_entry_at_beat() {
        let mut ctrl = test_controller();
        // Remove the default entry at beat 0
        let result = ctrl.remove_seq_entry(0, 0);
        assert!(result.is_some());
        assert!(ctrl.song().tracks[0].sequence.is_empty());
    }

    #[test]
    fn remove_seq_entry_nonexistent_returns_none() {
        let ctrl = test_controller();
        // Nothing at beat 99
        assert!(ctrl.seq_entry_at(0, 99).is_none());
    }

    #[test]
    fn overlap_rejection() {
        let mut ctrl = test_controller();
        // Clip 0 is 64 rows at beat 0 with rpb=4 = 16 beats.
        // Placing at beat 4 overlaps.
        let result = ctrl.set_seq_entry(0, 4, 0);
        assert!(result.is_none(), "Should reject overlapping placement");
    }

    #[test]
    fn overlap_allows_adjacent() {
        let mut ctrl = test_controller();
        // Clip 1 is 16 rows = 4 beats. Placing right after clip 0 (beat 16) should work.
        let result = ctrl.set_seq_entry(0, 16, 1);
        assert!(result.is_some(), "Adjacent placement should succeed");
    }

    #[test]
    fn set_seq_entry_undo_round_trip() {
        let mut ctrl = test_controller();
        // Remove entry at beat 0 first to have a clean slate
        ctrl.remove_seq_entry(0, 0);
        assert!(ctrl.song().tracks[0].sequence.is_empty());

        // Place clip 0 at beat 0
        let (fwd, rev) = ctrl.set_seq_entry(0, 0, 0).unwrap();
        assert_eq!(ctrl.song().tracks[0].sequence.len(), 1);

        // Undo (apply reverse)
        ctrl.apply_edit(rev);
        assert!(ctrl.song().tracks[0].sequence.is_empty());

        // Redo (apply forward)
        ctrl.apply_edit(fwd);
        assert_eq!(ctrl.song().tracks[0].sequence.len(), 1);
    }

    #[test]
    fn seq_entry_at_beat_lookup() {
        let ctrl = test_controller();
        let entry = ctrl.seq_entry_at(0, 0);
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().clip_idx, 0);
        assert!(ctrl.seq_entry_at(0, 99).is_none());
    }

    #[test]
    fn would_overlap_no_conflict() {
        let mut track = mb_ir::Track::new(None, 0, 4);
        track.clips.push(mb_ir::Clip::Pattern(mb_ir::Pattern::new(16, 4)));
        track.sequence.push(mb_ir::SeqEntry {
            start: mb_ir::MusicalTime::zero(),
            clip_idx: 0,
            duration: mb_ir::MusicalTime::from_rows(16, 4),
            clip_offset: mb_ir::MusicalTime::zero(),
            termination: mb_ir::SeqTermination::Natural,
        });
        // Place after the first clip ends (beat 4 with rpb=4)
        let dur = mb_ir::MusicalTime::from_rows(16, 4);
        assert!(!would_overlap(&track, 4, &dur));
    }

    #[test]
    fn would_overlap_detects_conflict() {
        let mut track = mb_ir::Track::new(None, 0, 4);
        track.clips.push(mb_ir::Clip::Pattern(mb_ir::Pattern::new(16, 4)));
        track.sequence.push(mb_ir::SeqEntry {
            start: mb_ir::MusicalTime::zero(),
            clip_idx: 0,
            duration: mb_ir::MusicalTime::from_rows(16, 4),
            clip_offset: mb_ir::MusicalTime::zero(),
            termination: mb_ir::SeqTermination::Natural,
        });
        // Place overlapping the first clip
        let dur = mb_ir::MusicalTime::from_rows(16, 4);
        assert!(would_overlap(&track, 2, &dur));
    }
}
