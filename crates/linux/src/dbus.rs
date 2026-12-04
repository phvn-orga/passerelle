//! The GNOME extension `passerelle@phvn`, reached on the session bus.
//!
//! The extension exports `/dev/phvn/Passerelle` on GNOME Shell's own connection, so it answers
//! under GNOME Shell's bus name.

use std::future::poll_fn;
use std::pin::Pin;
use std::time::Duration;

use passerelle_proto::ClipboardContent;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use zbus::export::futures_core::Stream;

use crate::shell::{Shell, ShellClipboard, ShellError};

/// Longest wait for one call to the extension.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

#[zbus::proxy(
    interface = "dev.phvn.Passerelle",
    default_service = "org.gnome.Shell",
    default_path = "/dev/phvn/Passerelle"
)]
trait Passerelle {
    fn focused_app(&self) -> zbus::Result<String>;

    fn clipboard_read(&self) -> zbus::Result<(String, Vec<u8>, bool)>;

    fn clipboard_write(&self, kind: &str, data: &[u8]) -> zbus::Result<()>;

    #[zbus(signal)]
    fn focus_changed(&self, app: String) -> zbus::Result<()>;
}

pub struct ZbusShell {
    proxy: PasserelleProxy<'static>,
}

impl ZbusShell {
    /// Connects to the session bus and subscribes to `FocusChanged`.
    ///
    /// Returns the shell and the channel of focus reports. The subscription follows GNOME
    /// Shell's bus name, so it survives the extension being disabled and enabled again.
    pub async fn connect() -> zbus::Result<(ZbusShell, mpsc::Receiver<String>)> {
        let connection = zbus::connection::Builder::session()
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await?;
        let proxy = PasserelleProxy::new(&connection).await?;
        let mut signals = proxy.receive_focus_changed().await?;

        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(signal) = poll_fn(|cx| Pin::new(&mut signals).poll_next(cx)).await {
                match signal.args() {
                    Ok(args) => {
                        if tx.send(args.app().clone()).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => debug!("unreadable FocusChanged signal: {err}"),
                }
            }
            warn!("session bus closed: focus changes are no longer followed");
        });
        Ok((ZbusShell { proxy }, rx))
    }
}

fn shell_error(err: zbus::Error) -> ShellError {
    ShellError(err.to_string())
}

impl Shell for ZbusShell {
    async fn focused_app(&self) -> Result<String, ShellError> {
        self.proxy.focused_app().await.map_err(shell_error)
    }

    async fn clipboard_read(&self) -> Result<ShellClipboard, ShellError> {
        let (kind, data, secret) = self.proxy.clipboard_read().await.map_err(shell_error)?;
        if secret {
            return Ok(ShellClipboard::Secret);
        }
        match kind.as_str() {
            "none" => Ok(ShellClipboard::Empty),
            "text" => Ok(ShellClipboard::Text(data)),
            "png" => Ok(ShellClipboard::Png(data)),
            other => Err(ShellError(format!(
                "ClipboardRead returned an unknown kind {other:?}"
            ))),
        }
    }

    async fn clipboard_write(&self, content: &ClipboardContent) -> Result<(), ShellError> {
        self.proxy
            .clipboard_write(content.kind_name(), content.bytes())
            .await
            .map_err(shell_error)
    }
}
