//! The passerelle agent for the Windows PC, as described in `docs/design.md`: listens on
//! the PC's Nebula address, accepts only the Nebula group configured, serves the clipboard to
//! the Linux agent, and plays its microphone when an allowed program records.
//!
//! Everything here only exists on Windows: elsewhere the library is empty and the binary a
//! stub, so that `cargo test --workspace` on Linux compiles nothing Windows-specific.

#[cfg(windows)]
pub mod clipboard;
#[cfg(windows)]
pub mod config;
#[cfg(windows)]
pub mod default_mic;
#[cfg(windows)]
pub mod instance;
#[cfg(windows)]
pub mod logging;
#[cfg(windows)]
pub mod mic;
#[cfg(windows)]
pub mod nebula;
#[cfg(windows)]
pub mod playback;
#[cfg(windows)]
pub mod server;
#[cfg(windows)]
pub mod session;
#[cfg(windows)]
pub mod wire;
