//! What the agent needs from the GNOME extension `passerelle@phvn`.
//!
//! [`crate::dbus::ZbusShell`] reaches the extension over D-Bus; the tests use a double.

use std::fmt;
use std::future::Future;

use passerelle_proto::ClipboardContent;

/// The Linux clipboard as the extension reports it.
#[derive(Clone, PartialEq, Eq)]
pub enum ShellClipboard {
    /// Neither text nor image on offer.
    Empty,
    /// Marked secret by a password manager: the extension withholds the content.
    Secret,
    /// Text, as raw bytes: the extension does not guarantee UTF-8.
    Text(Vec<u8>),
    Png(Vec<u8>),
}

// Content never goes to logs: Debug shows the kind and size only.
impl fmt::Debug for ShellClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShellClipboard::Empty => f.write_str("Empty"),
            ShellClipboard::Secret => f.write_str("Secret"),
            ShellClipboard::Text(bytes) => write!(f, "Text({} bytes)", bytes.len()),
            ShellClipboard::Png(bytes) => write!(f, "Png({} bytes)", bytes.len()),
        }
    }
}

/// A call to the extension failed (extension not loaded, access refused, timeout...).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ShellError(pub String);

/// The extension's methods. Focus changes come separately, as a channel of
/// `<app id>|<wm class>` strings (see [`crate::focus::spawn_watch`]).
pub trait Shell: Send + Sync + 'static {
    /// `<app id>|<wm class>` of the focused window, empty when no window has the focus.
    fn focused_app(&self) -> impl Future<Output = Result<String, ShellError>> + Send;

    fn clipboard_read(&self) -> impl Future<Output = Result<ShellClipboard, ShellError>> + Send;

    fn clipboard_write(
        &self,
        content: &ClipboardContent,
    ) -> impl Future<Output = Result<(), ShellError>> + Send;
}
