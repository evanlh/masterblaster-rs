//! Serial-vs-parallel exactness and worker allocation checks for the
//! level-parallel render pool (design 026 M1).
//!
//! A tracker fans out into two stateful Faust branches (WahPro2, Reverb 2),
//! forming a wide expensive level that the pool renders on worker threads.
//! Output must be bit-identical to the forced-serial render, and steady-state
//! parallel rendering must be allocation-free — including on the workers,
//! whose `assert_no_alloc` guards are per-thread (the guard state does not
//! propagate from the audio thread).
//!
//! Run under `make test-faust` (libfaust required; the harness runs tests
//! single-threaded — the pool threads spawned inside a test only render
//! already-compiled DSP instances, never JIT, so this is safe).

use assert_no_alloc::{assert_no_alloc, AllocDisabler};

#[cfg(debug_assertions)]
#[global_allocator]
static A: AllocDisabler = AllocDisabler;

use mb_engine::machine::MachineInstance;
use mb_engine::Engine;
use mb_faust::faust_machine::FaustMachine;
use mb_ir::machine::Machine;
use mb_ir::{
    build_tracks, Cell, ChannelSettings, Instrument, NodeType, Note, OrderEntry, Pattern, Sample,
    SampleData, Song, BLOCK_SIZE,
};

const SAMPLE_RATE: u32 = 44100;
const PATTERN_ROWS: u16 = 64;
const NUM_CHANNELS: u8 = 4;
/// Parallel effect branches (wide enough that `expensive × frames` clears the
/// engine's `MIN_PARALLEL_WORK` gate at full 256-frame blocks).
const EFFECT_BRANCHES: usize = 6;
/// Blocks rendered per comparison (256 frames each ≈ 5.8 ms; crosses many
/// tick boundaries at the default tempo).
const BLOCKS: usize = 64;

const WAHPRO2: &str = include_str!("../../../faust/wahpro2.dsp");
const REVERB2: &str = include_str!("../../../faust/reverb2.dsp");

fn sine_wave(len: usize) -> Vec<i8> {
    (0..len)
        .map(|i| {
            let phase = (i as f64) * 2.0 * std::f64::consts::PI / 64.0;
            (phase.sin() * 127.0) as i8
        })
        .collect()
}

fn pseudo_note(row: u16, channel: u8) -> Option<u8> {
    let hash = (row as u32)
        .wrapping_mul(31)
        .wrapping_add(channel as u32)
        .wrapping_mul(17);
    if hash % 4 == 0 {
        Some(36 + (hash % 48) as u8)
    } else {
        None
    }
}

fn build_pattern(rows: u16, channels: u8) -> Pattern {
    let mut pat = Pattern::new(rows, channels);
    for row in 0..rows {
        for ch in 0..channels {
            if let Some(note) = pseudo_note(row, ch) {
                *pat.cell_mut(row, ch) = Cell {
                    note: Note::On(note),
                    instrument: 1,
                    ..Cell::empty()
                };
            }
        }
    }
    pat
}

fn effect_node(name: &str) -> NodeType {
    NodeType::Machine { machine_name: name.to_string(), is_tracker: false }
}

/// Tracker → {WahPro2, Reverb 2} × BRANCH_PAIRS → Master: the effect level
/// holds `EFFECT_BRANCHES` expensive machines, clearing both the
/// expensive-count and estimated-work gates for parallel dispatch.
fn build_song() -> Song {
    let mut song = Song::new("parallel-render-test");

    for i in 0..NUM_CHANNELS {
        song.channels.push(ChannelSettings {
            initial_pan: if i % 2 == 0 { -64 } else { 64 },
            initial_vol: 64,
            muted: false,
        });
    }

    let mut sample = Sample::new("sine");
    sample.data = SampleData::Mono8(sine_wave(8000));
    sample.default_volume = 64;
    sample.c4_speed = 8363;
    song.samples.push(sample);

    let mut inst = Instrument::new("sine inst");
    inst.set_single_sample(0);
    song.instruments.push(inst);

    let tracker = song.graph.add_node(NodeType::Machine {
        machine_name: "Tracker".to_string(),
        is_tracker: true,
    });
    for i in 0..EFFECT_BRANCHES {
        let name = if i % 2 == 0 { "FSM WahPro2" } else { "Jeskola Reverb 2" };
        let fx = song.graph.add_node(effect_node(name));
        song.graph.connect(tracker, fx);
        song.graph.connect(fx, 0);
    }

    let pattern = build_pattern(PATTERN_ROWS, NUM_CHANNELS);
    let order = vec![OrderEntry::Pattern(0)];
    build_tracks(&mut song, &[pattern], &order);
    song
}

/// Build a playing engine with the effect nodes replaced by Faust DSPs
/// (alternating WahPro2 / Reverb 2). `workers == 0` forces serial rendering;
/// `workers > 0` forces that many pool workers. All JIT compilation happens
/// here, on the calling thread, before any render.
fn build_engine(workers: usize) -> Engine {
    let song = build_song();
    let mut machines = mb_engine::init_machines(&song, SAMPLE_RATE);
    let dsp = [("parallel-wahpro2", WAHPRO2), ("parallel-reverb2", REVERB2)];
    let mut next_dsp = 0usize;
    for (i, node) in song.graph.nodes.iter().enumerate() {
        if !matches!(&node.node_type, NodeType::Machine { is_tracker: false, .. }) {
            continue;
        }
        let (name, source) = dsp[next_dsp % dsp.len()];
        next_dsp += 1;
        let mut m = FaustMachine::from_source_cached(name, source).expect("compile Faust DSP");
        m.init(SAMPLE_RATE);
        machines[i] = Some(MachineInstance::Faust(m));
    }
    let mut engine = Engine::with_machines(song, SAMPLE_RATE, machines);
    engine.schedule_song();
    engine.play();
    engine.set_render_workers(workers);
    engine
}

#[test]
fn parallel_render_matches_serial_bit_exactly() {
    let mut serial = build_engine(0);
    assert_eq!(serial.render_workers(), 0);
    let mut parallel = build_engine(2);
    assert_eq!(parallel.render_workers(), 2);

    let mut buf_s = [[0.0f32; 2]; BLOCK_SIZE];
    let mut buf_p = [[0.0f32; 2]; BLOCK_SIZE];
    let mut nonsilent = false;
    for block in 0..BLOCKS {
        serial.render_block(&mut buf_s);
        parallel.render_block(&mut buf_p);
        for (i, (a, b)) in buf_s.iter().zip(&buf_p).enumerate() {
            assert_eq!(a[0].to_bits(), b[0].to_bits(), "block {block} frame {i} left differs");
            assert_eq!(a[1].to_bits(), b[1].to_bits(), "block {block} frame {i} right differs");
        }
        nonsilent |= buf_s.iter().any(|f| f[0] != 0.0 || f[1] != 0.0);
    }
    assert!(nonsilent, "expected audio output from the Faust branches");
}

#[test]
fn parallel_render_is_alloc_free_including_workers() {
    let mut engine = build_engine(2);
    let mut buf = [[0.0f32; 2]; BLOCK_SIZE];
    // Prime outside the guard: first renders size Faust output buffers and
    // warm the pool's claim/barrier paths.
    for _ in 0..2 {
        engine.render_block(&mut buf);
    }
    // Steady state must not allocate on the audio thread — and, thanks to
    // the pool's per-job guards, not on the worker threads either.
    assert_no_alloc(|| {
        for _ in 0..32 {
            engine.render_block(&mut buf);
        }
    });
}

#[test]
fn parallel_tracker_render_is_alloc_free() {
    // Same guarded steady state without any Faust involvement: six side-by-side
    // Tracker machines form a wide expensive level that clears both parallel
    // gates. Isolates the pool machinery from the DSP adapter.
    use mb_ir::{Event, EventPayload, EventTarget, MusicalTime};

    let mut song = Song::new("tracker-parallel-alloc");
    for i in 0..EFFECT_BRANCHES as u8 {
        song.channels.push(ChannelSettings {
            initial_pan: if i % 2 == 0 { -64 } else { 64 },
            initial_vol: 64,
            muted: false,
        });
    }
    let mut sample = Sample::new("sine");
    sample.data = SampleData::Mono8(sine_wave(8000));
    sample.default_volume = 64;
    sample.c4_speed = 8363;
    song.samples.push(sample);
    let mut inst = Instrument::new("sine inst");
    inst.set_single_sample(0);
    song.instruments.push(inst);

    let mut tracker_nodes = Vec::new();
    for t in 0..EFFECT_BRANCHES {
        let id = song.graph.add_node(NodeType::Machine {
            machine_name: format!("Tracker {t}"),
            is_tracker: true,
        });
        song.graph.connect(id, 0);
        tracker_nodes.push(id);
    }
    for (i, &node) in tracker_nodes.iter().enumerate() {
        song.tracks.push(mb_ir::Track::new(Some(node), i as u8, 1));
    }

    let mut engine = Engine::new(song, SAMPLE_RATE);
    engine.schedule_song(); // reserves the event buffer for guarded renders
    engine.play();
    for (i, &node) in tracker_nodes.iter().enumerate() {
        engine.schedule(Event::new(
            MusicalTime::zero(),
            EventTarget::NodeChannel(node, 0),
            EventPayload::NoteOn { note: 48 + i as u8 * 2, velocity: 64, instrument: 1 },
        ));
    }
    engine.set_render_workers(2);
    assert_eq!(engine.render_workers(), 2);

    let mut buf = [[0.0f32; 2]; BLOCK_SIZE];
    for _ in 0..2 {
        engine.render_block(&mut buf);
    }
    assert_no_alloc(|| {
        for _ in 0..32 {
            engine.render_block(&mut buf);
        }
    });
}
