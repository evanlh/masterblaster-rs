//! Playback engine for masterblaster tracker.
//!
//! Processes the audio graph and event queue to generate audio output.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod channel;
pub mod clip_source;
pub mod envelope_state;
pub mod event_source;
mod event_queue;
mod frequency;
mod graph_state;
pub mod machine;
pub mod machines;
mod mixer;
#[cfg(feature = "std")]
mod pool;
pub mod scheduler;

pub use channel::ChannelState;
pub use clip_source::ClipSourceState;
pub use envelope_state::EnvelopeState;
pub use event_source::EventSource;
pub use frequency::{note_to_increment, note_to_period, period_to_increment, clamp_period, PERIOD_MIN, PERIOD_MAX};
pub use mixer::{Engine, init_machines};
pub use scheduler::{schedule_cell, schedule_song, target_for_track_column, ScheduleResult};
