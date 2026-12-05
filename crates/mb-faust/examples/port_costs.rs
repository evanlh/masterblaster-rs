//! Measure and compare Faust port render cost (design 026 D2).
//!
//! Usage:
//!   cargo run --release -p mb-faust --example port_costs -- costs faust/
//!   cargo run --release -p mb-faust --example port_costs -- diff old.dsp new.dsp
//!
//! `costs` renders every `.dsp` in a directory on the same test signal, in
//! live-sized blocks, and prints milliseconds of CPU per second of audio,
//! costliest first. `diff` renders two versions of one DSP on that signal and
//! prints the largest absolute sample difference, to check an optimisation
//! leaves the output unchanged.

use std::path::{Path, PathBuf};
use std::time::Instant;

use mb_faust::faust_machine::FaustMachine;
use mb_ir::machine::Machine;
use mb_ir::{AudioBuffer, AudioStream, BLOCK_SIZE};

const SAMPLE_RATE: u32 = 44100;
const SECONDS_RENDERED: usize = 10;
const MILLISECONDS_PER_SECOND: f64 = 1000.0;
const TEST_TONE_HZ: f32 = 220.0;
const TEST_SIGNAL_LEVEL: f32 = 0.5;
const NOISE_LEVEL: f32 = 0.1;
const DSP_EXTENSION: &str = "dsp";

/// Deterministic test signal: a tone plus noise, never silent, so silent-block
/// gates in the ports stay open.
fn test_signal(frames: usize) -> Vec<f32> {
    (0..frames).map(|frame| tone_sample(frame) + noise_sample(frame)).collect()
}

fn tone_sample(frame: usize) -> f32 {
    let phase = std::f32::consts::TAU * TEST_TONE_HZ * frame as f32 / SAMPLE_RATE as f32;
    TEST_SIGNAL_LEVEL * phase.sin()
}

/// Integer-hash noise in [-NOISE_LEVEL, NOISE_LEVEL].
fn noise_sample(frame: usize) -> f32 {
    let hashed = (frame as u32).wrapping_mul(2_654_435_761).rotate_left(13).wrapping_mul(2_246_822_519);
    NOISE_LEVEL * (hashed as f32 / u32::MAX as f32 * 2.0 - 1.0)
}

fn load_machine(path: &Path) -> FaustMachine {
    let name = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("dsp");
    let source = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
    let mut machine = FaustMachine::from_source_cached(name, &source)
        .unwrap_or_else(|error| panic!("compile {path:?}: {error}"));
    machine.init(SAMPLE_RATE);
    machine
}

/// Render `input` through `machine` in `BLOCK_SIZE` blocks; returns the left output channel.
fn render_signal(machine: &mut FaustMachine, input: &[f32]) -> Vec<f32> {
    input.chunks(BLOCK_SIZE).flat_map(|block| render_block(machine, block)).collect()
}

fn render_block(machine: &mut FaustMachine, block: &[f32]) -> Vec<f32> {
    let mut buffer = AudioBuffer::new(2, block.len() as u16);
    buffer.channel_mut(0).copy_from_slice(block);
    buffer.channel_mut(1).copy_from_slice(block);
    machine.render(&mut buffer);
    buffer.channel(0).to_vec()
}

/// CPU milliseconds per second of audio for one DSP file.
fn milliseconds_per_audio_second(path: &Path, input: &[f32]) -> f64 {
    let mut machine = load_machine(path);
    let started = Instant::now();
    render_signal(&mut machine, input);
    started.elapsed().as_secs_f64() * MILLISECONDS_PER_SECOND / SECONDS_RENDERED as f64
}

fn dsp_files(directory: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(directory).unwrap_or_else(|error| panic!("read {directory:?}: {error}"));
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == DSP_EXTENSION))
        .collect();
    paths.sort();
    paths
}

fn print_costs(directory: &Path) {
    let input = test_signal(SAMPLE_RATE as usize * SECONDS_RENDERED);
    let mut costs: Vec<(f64, PathBuf)> = dsp_files(directory)
        .into_iter()
        .map(|path| (milliseconds_per_audio_second(&path, &input), path))
        .collect();
    costs.sort_by(|left, right| right.0.total_cmp(&left.0));
    costs.iter().for_each(|(cost, path)| println!("{cost:8.2} ms/s  {}", path.display()));
}

fn largest_difference(left: &[f32], right: &[f32]) -> f32 {
    left.iter().zip(right).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
}

fn print_difference(old_path: &Path, new_path: &Path) {
    let input = test_signal(SAMPLE_RATE as usize * SECONDS_RENDERED);
    let old_output = render_signal(&mut load_machine(old_path), &input);
    let new_output = render_signal(&mut load_machine(new_path), &input);
    let peak = old_output.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    println!("largest difference {:e} (old output peak {peak:.3})", largest_difference(&old_output, &new_output));
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["costs", directory] => print_costs(Path::new(directory)),
        ["diff", old_path, new_path] => print_difference(Path::new(old_path), Path::new(new_path)),
        _ => eprintln!("usage: port_costs costs <dir> | port_costs diff <old.dsp> <new.dsp>"),
    }
}
