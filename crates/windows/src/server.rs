//! Accepts the Linux agent's connections on the PC's Nebula address.
//!
//! Each accepted connection is checked against Nebula first ([`check_caller`]): the
//! certificate behind the caller's address must carry the configured group, and any failure
//! refuses (fail closed). The decision is logged, without content:
//! `connection from <ip> accepted (<cert name>)`, or
//! `connection from <ip> refused: group <group> missing` / `...: <nebula error>`.
//!
//! One connection at a time: an accepted connection replaces the current one, whose task is
//! aborted (its stream closes). Checks may finish out of order: the connection accepted last
//! wins.
//!
//! [`Presence`] events drive the default microphone ([`crate::default_mic`]): `Connected` when the
//! current session's `Hello` is accepted, `Disconnected` when the current session ends, aborted
//! or not. A replaced session reports neither.

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use passerelle_proto::MicDemand;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tracing::{info, warn};

use crate::clipboard::Clipboard;
use crate::default_mic::Presence;
use crate::nebula::{Identity, InfoApi, NebulaError};
use crate::playback::Speaker;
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
/// replacing the current one. Returns only if `accept` fails for good. Each session gets its
/// own receiver of `demand`. Clients come and go on `presence`.
#[allow(clippy::too_many_arguments)]
pub async fn serve<I, C, S>(
    listener: TcpListener,
    identities: I,
    allowed_group: String,
    clipboard: Arc<C>,
    speaker: Arc<S>,
    demand: watch::Receiver<MicDemand>,
    name: String,
    presence: mpsc::UnboundedSender<Presence>,
) -> io::Error
where
    I: Identities,
    C: Clipboard,
    S: Speaker,
{
    let shared = Arc::new(Shared {
        identities,
        allowed_group,
        clipboard,
        speaker,
        demand,
        name,
        presence,
        current: Mutex::new(Current::default()),
    });
    let mut accepted: u64 = 0;
    loop {
        match listener.accept().await {
            // Checked in its own task: a slow `info` API does not hold up other callers.
            Ok((stream, peer)) => {
                accepted += 1;
                tokio::spawn(Arc::clone(&shared).handle(stream, peer.ip(), accepted));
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
            Err(err) => {
                // The next listener starts afresh: no session of this one may outlive it.
                let session = {
                    let mut current = shared.lock_current();
                    current.stopped = true;
                    current.session.take()
                };
                // Outside the lock, which the aborted session's end takes.
                if let Some(session) = session {
                    session.abort();
                }
                return err;
            }
        }
    }
}

struct Shared<I, C, S> {
    identities: I,
    allowed_group: String,
    clipboard: Arc<C>,
    speaker: Arc<S>,
    demand: watch::Receiver<MicDemand>,
    name: String,
    presence: mpsc::UnboundedSender<Presence>,
    current: Mutex<Current>,
}

/// The session running, if any.
#[derive(Default)]
struct Current {
    /// Accept order of the connection behind `session`: checks can finish out of order, and
    /// an older connection must not replace a newer one.
    order: u64,
    session: Option<AbortHandle>,
    /// [`serve`] has returned: no session starts any more.
    stopped: bool,
}

impl<I: Identities, C: Clipboard, S: Speaker> Shared<I, C, S> {
    fn lock_current(&self) -> std::sync::MutexGuard<'_, Current> {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Checks the caller, then runs its session in place of the current one. A refused caller
    /// leaves the current session alone, and so does a caller accepted before it.
    async fn handle(self: Arc<Self>, stream: TcpStream, caller: IpAddr, order: u64) {
        match check_caller(&self.identities, caller, &self.allowed_group).await {
            Ok(identity) => info!("connection from {caller} accepted ({})", identity.name),
            Err(refusal) => {
                info!("connection from {caller} refused: {refusal}");
                return;
            }
        }
        let mut current = self.lock_current();
        if current.stopped || current.order > order {
            info!("connection from {caller} closed: a newer connection is served");
            return;
        }
        let shared = Arc::clone(&self);
        let demand = self.demand.clone();
        let connected = Arc::clone(&self);
        // Built outside the task, so that it also runs for a task aborted before its first poll.
        let ended = Arc::clone(&self);
        let ended = OnDrop(Some(move || ended.report(order, Presence::Disconnected)));
        let task = tokio::spawn(async move {
            let _ended = ended;
            let session = session::run(
                stream,
                &*shared.clipboard,
                &*shared.speaker,
                demand,
                &shared.name,
                move || connected.report(order, Presence::Connected),
            );
            match session.await {
                Ok(()) => info!("connection from {caller} closed by the Linux agent"),
                Err(err) => warn!("connection from {caller} closed: {err}"),
            }
        });
        current.order = order;
        let previous = current.session.replace(task.abort_handle());
        drop(current);
        if let Some(previous) = previous.filter(|previous| !previous.is_finished()) {
            previous.abort();
            info!("previous connection closed: replaced by the connection from {caller}");
        }
    }

    /// Reports `presence` for the session accepted as `order`, unless a newer one is current:
    /// a replaced session neither connects nor disconnects. Sent under the lock, so that no
    /// event of a replaced session follows the replacing one's.
    fn report(&self, order: u64, presence: Presence) {
        let current = self.lock_current();
        if current.order == order {
            // The receiver gone (no default microphone thread), nobody listens.
            _ = self.presence.send(presence);
        }
    }
}

/// Runs its closure when dropped.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}
