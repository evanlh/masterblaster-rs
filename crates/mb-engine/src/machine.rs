//! Closed machine storage with static dispatch for audio rendering.

pub use mb_ir::machine::{Machine, MachineInfo, MachineType, ParamInfo};
use mb_ir::{AudioBuffer, AudioStream, ChannelConfig, EventPayload};

use crate::machines::tracker::TrackerMachine;
use crate::machines::{AmigaFilter, PassthroughMachine};
#[cfg(feature = "faust")]
use mb_faust::faust_machine::FaustMachine;

/// Every machine implementation that can appear in an audio graph.
///
/// Keeping the closed set in an enum lets the compiler inline built-in render
/// implementations and avoids a heap allocation and vtable dispatch per node.
pub enum MachineInstance {
    Tracker(TrackerMachine),
    AmigaFilter(AmigaFilter),
    Passthrough(PassthroughMachine),
    #[cfg(feature = "faust")]
    Faust(FaustMachine),
}

impl AudioStream for MachineInstance {
    fn channel_config(&self) -> ChannelConfig {
        match self {
            Self::Tracker(m) => m.channel_config(),
            Self::AmigaFilter(m) => m.channel_config(),
            Self::Passthrough(m) => m.channel_config(),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.channel_config(),
        }
    }

    #[inline]
    fn render(&mut self, output: &mut AudioBuffer) {
        match self {
            Self::Tracker(m) => m.render(output),
            Self::AmigaFilter(m) => m.render(output),
            Self::Passthrough(m) => m.render(output),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.render(output),
        }
    }
}

impl Machine for MachineInstance {
    fn info(&self) -> &MachineInfo {
        match self {
            Self::Tracker(m) => m.info(),
            Self::AmigaFilter(m) => m.info(),
            Self::Passthrough(m) => m.info(),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.info(),
        }
    }

    fn init(&mut self, sample_rate: u32) {
        match self {
            Self::Tracker(m) => m.init(sample_rate),
            Self::AmigaFilter(m) => m.init(sample_rate),
            Self::Passthrough(m) => m.init(sample_rate),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.init(sample_rate),
        }
    }

    fn tick(&mut self) {
        match self {
            Self::Tracker(m) => m.tick(),
            Self::AmigaFilter(m) => m.tick(),
            Self::Passthrough(m) => m.tick(),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.tick(),
        }
    }

    fn stop(&mut self) {
        match self {
            Self::Tracker(m) => m.stop(),
            Self::AmigaFilter(m) => m.stop(),
            Self::Passthrough(m) => m.stop(),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.stop(),
        }
    }

    fn set_param(&mut self, param: u16, value: i32) {
        match self {
            Self::Tracker(m) => m.set_param(param, value),
            Self::AmigaFilter(m) => m.set_param(param, value),
            Self::Passthrough(m) => m.set_param(param, value),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.set_param(param, value),
        }
    }

    fn apply_event(&mut self, channel: u8, payload: &EventPayload) {
        match self {
            Self::Tracker(m) => m.apply_event(channel, payload),
            Self::AmigaFilter(m) => m.apply_event(channel, payload),
            Self::Passthrough(m) => m.apply_event(channel, payload),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.apply_event(channel, payload),
        }
    }

    fn set_speed(&mut self, speed: u8) {
        match self {
            Self::Tracker(m) => m.set_speed(speed),
            Self::AmigaFilter(m) => m.set_speed(speed),
            Self::Passthrough(m) => m.set_speed(speed),
            #[cfg(feature = "faust")]
            Self::Faust(m) => m.set_speed(speed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_instance_delegates_render_and_info() {
        let mut concrete = PassthroughMachine::new();
        let mut instance = MachineInstance::Passthrough(PassthroughMachine::new());
        let mut expected = AudioBuffer::new(2, 2);
        let mut actual = AudioBuffer::new(2, 2);
        for (i, frame) in [(0.5, -0.25), (-0.75, 1.0)].into_iter().enumerate() {
            expected.channel_mut(0)[i] = frame.0;
            expected.channel_mut(1)[i] = frame.1;
            actual.channel_mut(0)[i] = frame.0;
            actual.channel_mut(1)[i] = frame.1;
        }

        concrete.render(&mut expected);
        instance.render(&mut actual);

        assert_eq!(actual.channel(0), expected.channel(0));
        assert_eq!(actual.channel(1), expected.channel(1));
        assert_eq!(instance.info().name, "Passthrough");
    }
}
