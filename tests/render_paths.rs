//! Offline export and live playback must render the same way (see CLAUDE.md
//! "Test what runs"). These tests cover behaviour the two paths share.

use mb_master::Controller;
use std::path::PathBuf;
use std::fs;

const SAMPLE_RATE: u32 = 44100;
const FRAMES_RENDERED: usize = SAMPLE_RATE as usize * 2;
const FIXTURE: &str = "kawaik1.mod";

fn controller_with_fixture() -> Controller {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mod").join(FIXTURE);
    let mut controller = Controller::new();
    controller.load_mod(&fs::read(path).unwrap()).unwrap();
    controller
}

fn is_silent(frames: &[[f32; 2]]) -> bool {
    frames.iter().all(|frame| *frame == [0.0, 0.0])
}

fn mute_every_track(controller: &mut Controller) {
    (0..controller.song().tracks.len()).for_each(|track| controller.toggle_track_mute(track));
}

#[test]
fn offline_render_of_the_fixture_is_audible() {
    let frames = controller_with_fixture().render_frames(SAMPLE_RATE, FRAMES_RENDERED);
    assert!(!is_silent(&frames));
}

#[test]
fn offline_render_bypasses_muted_tracks_like_live_playback() {
    let mut controller = controller_with_fixture();
    mute_every_track(&mut controller);
    let frames = controller.render_frames(SAMPLE_RATE, FRAMES_RENDERED);
    assert!(is_silent(&frames));
}
