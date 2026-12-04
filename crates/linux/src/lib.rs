//! The passerelle agent for the Linux workstation, as described in `docs/conception.md`:
//! connection to the Windows agent while Moonlight runs, focus from the GNOME extension,
//! clipboard in both directions.

pub mod agent;
pub mod clipboard;
pub mod config;
pub mod dbus;
pub mod focus;
pub mod moonlight;
pub mod session;
pub mod shell;
pub mod wire;
