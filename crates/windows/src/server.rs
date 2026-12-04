//! Accepts the Linux agent's connections on the PC's Nebula address.
//!
//! Each accepted connection is checked against Nebula first ([`check_caller`]): the
//! certificate behind the caller's address must carry the configured group, and any failure
//! refuses (fail closed). The decision is logged, without content:
//! `connection from <ip> accepted (<cert name>)`, or
//! `connection from <ip> refused: group <group> missing` / `...: <nebula error>`.
//!
//! One connection at a time: an accepted connection replaces the current one, whose task is
//! aborted (its stream closes).

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tracing::{info, warn};

use crate::clipboard::Clipboard;
use crate::nebula::{Identity, InfoApi, NebulaError};
use crate::session;

/// Who is behind a Nebula address. [`InfoApi`] in the agent, a double in session tests.
pub trait Identities: Send + Sync + 'static {
    fn identity_of(
        &self,
        addr: IpAddr,
    ) -> impl Future<Output = Result<Identity, NebulaError>> + Send;
}

impl Identities for InfoApi {
    fn identity_of(
        &self,
        addr: IpAddr,
    ) -> impl Future<Output = Result<Identity, NebulaError>> + Send {
        InfoApi::identity_of(self, addr)
    }
}

/// Why a caller is refused.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("group {0} missing")]
    GroupMissing(String),
    #[error("{0}")]
    Identity(#[from] NebulaError),
}

/// The caller's certificate, when it carries `allowed_group`.
pub async fn check_caller<I: Identities>(
    identities: &I,
    caller: IpAddr,
    allowed_group: &str,
) -> Result<Identity, Refusal> {
    let identity = identities.identity_of(caller).await?;
    if identity.has_group(allowed_group) {
        Ok(identity)
    } else {
        Err(Refusal::GroupMissing(allowed_group.to_owned()))
    }
}

/// Accepts connections forever, each checked then run by [`crate::session::run`], the newest
/// replacing the current one. Returns only if `accept` fails for good.
pub async fn serve<I, C>(
    listener: TcpListener,
    identities: I,
    allowed_group: String,
    clipboard: Arc<C>,
    name: String,
) -> io::Error
where
    I: Identities,
    C: Clipboard,
{
    let shared = Arc::new(Shared {
        identities,
        allowed_group,
        clipboard,
        name,
        current: Mutex::new(None),
    });
    loop {
        match listener.accept().await {
            // Checked in its own task: a slow `info` API does not hold up other callers.
            Ok((stream, peer)) => {
                tokio::spawn(Arc::clone(&shared).handle(stream, peer.ip()));
            }
            // Failures of one pending connection, not of the listener.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted
                ) =>
            {
                warn!("connection lost while accepting it: {err}");
            }
            Err(err) => return err,
        }
    }
}

struct Shared<I, C> {
    identities: I,
    allowed_group: String,
    clipboard: Arc<C>,
    name: String,
    /// The session of the connection accepted last.
    current: Mutex<Option<AbortHandle>>,
}

impl<I: Identities, C: Clipboard> Shared<I, C> {
    /// Checks the caller, then runs its session in place of the current one. A refused caller
    /// leaves the current session alone.
    async fn handle(self: Arc<Self>, stream: TcpStream, caller: IpAddr) {
        match check_caller(&self.identities, caller, &self.allowed_group).await {
            Ok(identity) => info!("connection from {caller} accepted ({})", identity.name),
            Err(refusal) => {
                info!("connection from {caller} refused: {refusal}");
                return;
            }
        }
        let shared = Arc::clone(&self);
        let task = tokio::spawn(async move {
            match session::run(stream, &*shared.clipboard, &shared.name).await {
                Ok(()) => info!("connection from {caller} closed by the Linux agent"),
                Err(err) => warn!("connection from {caller} closed: {err}"),
            }
        });
        let previous = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(task.abort_handle());
        if let Some(previous) = previous.filter(|previous| !previous.is_finished()) {
            previous.abort();
            info!("previous connection closed: replaced by the connection from {caller}");
        }
    }
}
