pub mod ext_workspace;
pub mod foreign_toplevel;
pub mod gamma_control;
pub mod mutter_x11_interop;
pub mod output_management;
pub mod screencopy;
pub mod system_bell;
pub mod xx_hotkey;

pub mod raw;

/// Empty user-data for protocol impls.
///
/// Same as Smithay's `GlobalData` which we can't use due to coherence.
#[derive(Debug)]
pub struct EmptyData;
