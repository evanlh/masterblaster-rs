//! Built-in machine implementations.

mod amiga_filter;
mod passthrough;
pub mod tracker;

pub use amiga_filter::AmigaFilter;
pub use passthrough::PassthroughMachine;

use crate::machine::MachineInstance;

/// Create a machine by name.
///
/// Returns the matching implementation if available, otherwise a
/// `PassthroughMachine` so the graph shape is preserved.
pub fn create_machine(name: &str) -> Option<MachineInstance> {
    Some(match name {
        "Amiga Filter" => MachineInstance::AmigaFilter(AmigaFilter::new()),
        _ => MachineInstance::Passthrough(PassthroughMachine::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_selects_static_machine_variants() {
        assert!(matches!(
            create_machine("Amiga Filter"),
            Some(MachineInstance::AmigaFilter(_))
        ));
        assert!(matches!(
            create_machine("Unknown"),
            Some(MachineInstance::Passthrough(_))
        ));
    }
}
