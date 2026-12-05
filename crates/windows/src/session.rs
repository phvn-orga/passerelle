//! One connection from the Linux agent, from `Hello` until it closes.
//!
//! Mirrors `crates/linux/src/session.rs`, Windows side of `docs/protocol.md`:
//! - send `Hello { role: windows, name }`, then wait the peer's for [`HELLO_TIMEOUT`];
//!   `Hello::check(Role::Linux, None)` refuses another version or role.
//! - `Ping` when nothing was sent for [`PING_INTERVAL`]; `Pong` to each `Ping`; the
//!   connection is dead after [`PEER_TIMEOUT`] without any received byte
//!   (`FrameReader::last_received`, bytes and not frames).
//! - `ClipboardData`: [`Clipboard::set`]. Logged `clipboard set (<kind>, <n> bytes)`, or
//!   the [`crate::clipboard::SetError`] as a warning; the connection stays open either way.
//! - `ClipboardPull`: [`Clipboard::pull`], answered `ClipboardData` and logged
//!   `clipboard sent (<kind>, <n> bytes)`, or `ClipboardUnchanged` and logged
//!   `clipboard not sent: <reason>` (`clipboard unchanged` for an unchanged sequence). A
//!   [`crate::clipboard::ReadError`] answers `ClipboardUnchanged` too, logged as a warning.
//! - `MicDemand`: the current demand ([`crate::mic::spawn_watch`]) right after the `Hello`
//!   exchange, then at each change; inactive once the watcher is gone.
//! - `MicAudio`: while the demand is active, pushed to a [`Playback`] started on the first
//!   one, and again on the next one once it has ended; otherwise ignored (`docs/protocol.md`).
//!   The playback stops on `MicStop`, when the demand ends, and when the connection closes.
//! - `Hello` again, `MicDemand`, `ClipboardUnchanged`: Linux never sends them, the
//!   connection closes ([`SessionError::Unexpected`]).
//! - Windows never sends `ClipboardData` on its own.

use std::time::Duration;

use passerelle_proto::{ClipboardContent, Hello, HelloError, Message, MicDemand, Role};
use tokio::io::{AsyncRead, AsyncWrite, WriteHalf};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{info, warn};

use crate::clipboard::{Clipboard, NotSent, Pull};
use crate::playback::{Playback, Speaker};
use crate::wire::{FrameReader, write_message};

/// Longest wait for the peer's `Hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A `Ping` goes out when nothing else was sent for this long.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Without any byte from the peer for this long, the connection is dead.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest time to hand one frame to the socket: 20 MiB at about 1 MB/s.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a connection ended, other than the peer closing it cleanly.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    Protocol(#[from] passerelle_proto::Error),
    #[error("no Hello from the Linux agent within {HELLO_TIMEOUT:?}")]
    HelloTimeout,
    #[error("Hello refused: {0}")]
    Hello(#[from] HelloError),
    #[error("unexpected {0} from the Linux agent")]
    Unexpected(&'static str),
    #[error("nothing received from the Linux agent for {PEER_TIMEOUT:?}")]
    PeerSilent,
    #[error("sending {0} took longer than {WRITE_TIMEOUT:?}")]
    WriteTimeout(&'static str),
}

/// Runs one connection until it ends. `Ok(())` when the peer closes it cleanly between two
/// frames (`passerelle_proto::Error::Closed`). `name` is this PC's name, sent in `Hello`.
/// `demand` is the microphone demand, `speaker` plays the audio received while it is active.
/// `connected` runs once the peer's `Hello` is accepted.
///
/// Cancel safe in the sense the server needs: dropping the future (task aborted when a newer
/// connection replaces this one) closes the stream and stops the playback.
pub async fn run<C, S, IO>(
    stream: IO,
    clipboard: &C,
    speaker: &S,
    mut demand: watch::Receiver<MicDemand>,
    name: &str,
    connected: impl FnOnce(),
) -> Result<(), SessionError>
where
    C: Clipboard,
    S: Speaker,
    IO: AsyncRead + AsyncWrite,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = FrameReader::new(reader);
    let mut session = Session {
        clipboard,
        speaker,
        writer,
        last_sent: Instant::now(),
        demand: None,
        playback: None,
    };

    session
        .send(Message::Hello(Hello::new(Role::Windows, name)))
        .await?;
    let peer = match timeout(HELLO_TIMEOUT, reader.read()).await {
        Err(_) => return Err(SessionError::HelloTimeout),
        Ok(Ok(Message::Hello(hello))) => hello,
        Ok(Ok(other)) => return Err(SessionError::Unexpected(other.name())),
        Ok(Err(err)) => return Err(err.into()),
    };
    peer.check(Role::Linux, None)?;
    info!("connected to the Linux agent {}", peer.name);
    connected();
    let current = current_demand(&mut demand);
    session.demand_changed(current).await?;

    // False once the watcher is gone: the demand is then inactive for good.
    let mut watching = true;
    loop {
        let silent_at = reader.last_received() + PEER_TIMEOUT;
        // A demand change comes first, so that `MicAudio` is judged against the latest demand.
        // Frames come next: a frame that arrived together with a deadline wins over it.
        tokio::select! {
            biased;
            changed = demand.changed(), if watching => {
                watching = changed.is_ok();
                let current = current_demand(&mut demand);
                session.demand_changed(current).await?;
            },
            frame = reader.read() => match frame {
                Ok(message) => session.receive(message).await?,
                Err(passerelle_proto::Error::Closed) => return Ok(()),
                Err(err) => return Err(err.into()),
            },
            () = sleep_until(silent_at) => {
                // Bytes of a frame still incomplete may have come in since `silent_at` was set.
                if reader.last_received().elapsed() >= PEER_TIMEOUT {
                    return Err(SessionError::PeerSilent);
                }
            }
            () = sleep_until(session.last_sent + PING_INTERVAL) => {
                session.send(Message::Ping).await?;
            }
        }
    }
}

/// The demand to act on: the watcher's latest, or inactive once the watcher is gone. Nothing
/// sees a demand end without it, and sound leaves Linux only on Windows' demand
/// (`docs/design.md`, "Security").
fn current_demand(demand: &mut watch::Receiver<MicDemand>) -> MicDemand {
    if demand.is_closed() {
        return MicDemand {
            active: false,
            process: None,
        };
    }
    demand.borrow_and_update().clone()
}

struct Session<'a, C, S, IO> {
    clipboard: &'a C,
    speaker: &'a S,
    writer: WriteHalf<IO>,
    last_sent: Instant,
    /// The last `MicDemand` sent.
    demand: Option<MicDemand>,
    /// Plays `MicAudio` while the demand is active; dropping it stops the playback.
    playback: Option<Box<dyn Playback>>,
}

impl<C: Clipboard, S: Speaker, IO: AsyncRead + AsyncWrite> Session<'_, C, S, IO> {
    async fn send(&mut self, message: Message) -> Result<(), SessionError> {
        timeout(WRITE_TIMEOUT, write_message(&mut self.writer, &message))
            .await
            .map_err(|_| SessionError::WriteTimeout(message.name()))??;
        self.last_sent = Instant::now();
        Ok(())
    }

    async fn receive(&mut self, message: Message) -> Result<(), SessionError> {
        match message {
            Message::Ping => self.send(Message::Pong).await,
            Message::Pong => Ok(()),
            Message::MicAudio(pcm) => {
                // Without an active demand, audio is dropped (`docs/protocol.md`).
                if self.demand.as_ref().is_some_and(|demand| demand.active) {
                    let speaker = self.speaker;
                    let playback = self.playback.get_or_insert_with(|| speaker.start());
                    // An ended playback (device missing, stream failed) is replaced at the
                    // next frame.
                    if !playback.push(&pcm) {
                        self.playback = None;
                    }
                }
                Ok(())
            }
            Message::MicStop => {
                self.playback = None;
                Ok(())
            }
            Message::ClipboardData(content) => {
                self.set(content).await;
                Ok(())
            }
            Message::ClipboardPull => self.answer_pull().await,
            Message::Hello(_) | Message::MicDemand(_) | Message::ClipboardUnchanged => {
                Err(SessionError::Unexpected(message.name()))
            }
        }
    }

    /// Sends a demand that differs from the last one sent. A demand that ends stops the
    /// playback.
    async fn demand_changed(&mut self, demand: MicDemand) -> Result<(), SessionError> {
        if self.demand.as_ref() == Some(&demand) {
            return Ok(());
        }
        if !demand.active {
            self.playback = None;
        }
        self.demand = Some(demand.clone());
        self.send(Message::MicDemand(demand)).await
    }

    /// Sets content sent by Linux. A failure is logged and the connection kept.
    async fn set(&mut self, content: ClipboardContent) {
        let (kind, len) = (content.kind_name(), content.len());
        match self.clipboard.set(content).await {
            Ok(()) => info!("clipboard set ({kind}, {len} bytes)"),
            Err(err) => warn!("clipboard from Linux not set ({kind}, {len} bytes): {err}"),
        }
    }

    /// Answers a `ClipboardPull`: the clipboard when it changed and may leave, else
    /// `ClipboardUnchanged`.
    async fn answer_pull(&mut self) -> Result<(), SessionError> {
        match self.clipboard.pull().await {
            Ok(Pull::Send(content)) => {
                let (kind, len) = (content.kind_name(), content.len());
                self.send(Message::ClipboardData(content)).await?;
                info!("clipboard sent ({kind}, {len} bytes)");
                return Ok(());
            }
            Ok(Pull::Unchanged(NotSent::Unchanged)) => info!("clipboard unchanged"),
            Ok(Pull::Unchanged(reason)) => info!("clipboard not sent: {reason}"),
            Err(err) => warn!("clipboard not sent: {err}"),
        }
        self.send(Message::ClipboardUnchanged).await
    }
}
