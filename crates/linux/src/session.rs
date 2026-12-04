//! One connection to the Windows agent, from `Hello` until it closes.

use std::future::pending;
use std::time::Duration;

use passerelle_proto::{ClipboardContent, Hello, HelloError, Message, MicDemand, Role};
use tokio::io::{AsyncRead, AsyncWrite, WriteHalf};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{info, warn};

use crate::agent::State;
use crate::clipboard;
use crate::shell::Shell;
use crate::wire::{FrameReader, write_message};

/// Longest wait for the peer's `Hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A `Ping` goes out when nothing else was sent for this long.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Without any frame from the peer for this long, the connection is dead.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest wait for the answer to a `ClipboardPull`.
pub const PULL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest time to hand one frame to the socket: 20 MiB at about 1 MB/s.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a connection ended. Every one of them leads to a new connection after a delay.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("cannot connect: {0}")]
    Connect(std::io::Error),
    #[error("cannot connect: no answer within {0:?}")]
    ConnectTimeout(Duration),
    #[error("{0}")]
    Protocol(#[from] passerelle_proto::Error),
    #[error("no Hello from the Windows agent within {HELLO_TIMEOUT:?}")]
    HelloTimeout,
    #[error("Hello refused: {0}")]
    Hello(#[from] HelloError),
    #[error("unexpected {0} from the Windows agent")]
    Unexpected(&'static str),
    #[error("ClipboardData without a pending ClipboardPull: refused")]
    Unsolicited,
    #[error("nothing received from the Windows agent for {PEER_TIMEOUT:?}")]
    PeerSilent,
    #[error("no answer to ClipboardPull within {PULL_TIMEOUT:?}")]
    PullTimeout,
    #[error("sending {0} took longer than {WRITE_TIMEOUT:?}")]
    WriteTimeout(&'static str),
}

/// Runs one connection until Moonlight stops (`Ok`) or the connection fails.
///
/// `on_hello` runs once both `Hello` messages are accepted.
pub async fn run<S, IO>(
    stream: IO,
    state: &mut State<S>,
    on_hello: impl FnOnce(),
) -> Result<(), SessionError>
where
    S: Shell,
    IO: AsyncRead + AsyncWrite,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = FrameReader::new(reader);
    let mut session = Session {
        state,
        writer,
        last_sent: Instant::now(),
        focused: false,
        pull_deadline: None,
        mic_demand: None,
        mic_wanted: false,
    };

    let hello = Hello::new(Role::Linux, session.state.hostname.clone());
    session.send(Message::Hello(hello)).await?;
    let peer = match timeout(HELLO_TIMEOUT, reader.read()).await {
        Err(_) => return Err(SessionError::HelloTimeout),
        Ok(Ok(Message::Hello(hello))) => hello,
        Ok(Ok(other)) => return Err(SessionError::Unexpected(other.name())),
        Ok(Err(err)) => return Err(err.into()),
    };
    peer.check(Role::Windows, Some(&session.state.peer_name))?;
    info!(peer = %peer.name, "connected to the Windows agent");
    on_hello();

    if !*session.state.moonlight.borrow_and_update() {
        return Ok(());
    }
    // Moonlight may have taken the focus while there was no connection (Moonlight just
    // started, or the network came back): push the clipboard as on entering.
    session.focused = *session.state.focus.borrow_and_update();
    if session.focused {
        info!("Moonlight already has the focus");
        session.push().await?;
    }

    let mut last_received = Instant::now();
    loop {
        // Frames come first: a frame that arrived together with a deadline wins over it.
        let event = tokio::select! {
            biased;
            frame = reader.read() => Event::Frame(frame),
            focused = next_value(&mut session.state.focus) => Event::Focus(focused),
            running = next_value(&mut session.state.moonlight) => Event::Moonlight(running),
            () = sleep_until(session.pull_deadline.unwrap_or_else(Instant::now)),
                if session.pull_deadline.is_some() => Event::PullTimeout,
            () = sleep_until(last_received + PEER_TIMEOUT) => Event::PeerSilent,
            () = sleep_until(session.last_sent + PING_INTERVAL) => Event::PingDue,
        };
        match event {
            Event::Frame(frame) => {
                last_received = Instant::now();
                session.receive(frame?).await?;
            }
            Event::Focus(focused) if focused != session.focused => {
                session.focused = focused;
                session.update_mic();
                if focused {
                    session.push().await?;
                } else {
                    session.pull().await?;
                }
            }
            Event::Focus(_) => {}
            Event::Moonlight(false) => return Ok(()),
            Event::Moonlight(true) => {}
            Event::PullTimeout => return Err(SessionError::PullTimeout),
            Event::PeerSilent => return Err(SessionError::PeerSilent),
            Event::PingDue => session.send(Message::Ping).await?,
        }
    }
}

enum Event {
    Frame(Result<Message, passerelle_proto::Error>),
    Focus(bool),
    Moonlight(bool),
    PullTimeout,
    PeerSilent,
    PingDue,
}

/// The next value of a state, once it changes. Cancel safe.
async fn next_value(rx: &mut watch::Receiver<bool>) -> bool {
    if rx.changed().await.is_err() {
        // The watcher is gone: the state can no longer change.
        pending::<()>().await;
    }
    *rx.borrow_and_update()
}

struct Session<'a, S, IO> {
    state: &'a mut State<S>,
    writer: WriteHalf<IO>,
    last_sent: Instant,
    /// Moonlight has the focus, as this connection last saw it.
    focused: bool,
    /// Set while a `ClipboardPull` waits for its answer.
    pull_deadline: Option<Instant>,
    /// The last `MicDemand` from Windows on this connection.
    mic_demand: Option<MicDemand>,
    /// Windows asks for the microphone and Moonlight has the focus.
    mic_wanted: bool,
}

impl<S: Shell, IO: AsyncRead + AsyncWrite> Session<'_, S, IO> {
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
            Message::MicDemand(demand) => {
                info!(
                    active = demand.active,
                    process = demand.process.as_deref().unwrap_or("-"),
                    "microphone demand from Windows"
                );
                self.mic_demand = Some(demand);
                self.update_mic();
                Ok(())
            }
            Message::ClipboardData(content) => {
                if self.pull_deadline.take().is_none() {
                    return Err(SessionError::Unsolicited);
                }
                self.set_pulled(content).await;
                Ok(())
            }
            Message::ClipboardUnchanged => {
                if self.pull_deadline.take().is_none() {
                    return Err(SessionError::Unexpected(message.name()));
                }
                info!("Windows clipboard unchanged: Linux keeps its own");
                Ok(())
            }
            Message::Hello(_)
            | Message::MicAudio(_)
            | Message::MicStop
            | Message::ClipboardPull => Err(SessionError::Unexpected(message.name())),
        }
    }

    /// Moonlight took the focus: send the Linux clipboard unless Windows already has it.
    async fn push(&mut self) -> Result<(), SessionError> {
        let read = match self.state.shell.clipboard_read().await {
            Ok(read) => read,
            Err(err) => {
                warn!("clipboard not sent: cannot read it from the GNOME extension: {err}");
                return Ok(());
            }
        };
        match clipboard::outgoing(read, self.state.last_synced.as_ref()) {
            Err(skip) => {
                info!("clipboard not sent: {skip}");
                Ok(())
            }
            Ok(content) => {
                let (kind, len, fingerprint) =
                    (content.kind_name(), content.len(), content.fingerprint());
                self.send(Message::ClipboardData(content)).await?;
                self.state.last_synced = Some(fingerprint);
                info!("clipboard sent ({kind}, {len} bytes)");
                Ok(())
            }
        }
    }

    /// Moonlight lost the focus: ask Windows for its clipboard.
    async fn pull(&mut self) -> Result<(), SessionError> {
        if self.pull_deadline.is_some() {
            // The answer to the previous request is still on its way and will do.
            return Ok(());
        }
        self.send(Message::ClipboardPull).await?;
        self.pull_deadline = Some(Instant::now() + PULL_TIMEOUT);
        Ok(())
    }

    /// Sets the content Windows sent in answer to a `ClipboardPull`.
    async fn set_pulled(&mut self, content: ClipboardContent) {
        let (kind, len) = (content.kind_name(), content.len());
        if self.focused {
            // Back on Windows before the answer arrived: the Linux clipboard stays as it was,
            // so that the content just pushed on entering is not undone.
            info!(
                "clipboard from Windows ignored ({kind}, {len} bytes): Moonlight has the focus again"
            );
            return;
        }
        let checked = tokio::task::spawn_blocking(move || clipboard::incoming(content)).await;
        let content = match checked {
            Ok(Ok(content)) => content,
            Ok(Err(refused)) => {
                warn!("clipboard from Windows ignored ({kind}, {len} bytes): {refused}");
                return;
            }
            Err(err) => {
                warn!("clipboard from Windows ignored ({kind}, {len} bytes): {err}");
                return;
            }
        };
        match self.state.shell.clipboard_write(&content).await {
            Ok(()) => {
                self.state.last_synced = Some(content.fingerprint());
                info!("clipboard received ({kind}, {} bytes)", content.len());
            }
            Err(err) => warn!("clipboard from Windows not set: GNOME extension: {err}"),
        }
    }

    /// The microphone may run only while Windows asks for it and Moonlight has the focus.
    /// It is not implemented yet: nothing is captured or sent.
    fn update_mic(&mut self) {
        let wanted = self.focused && self.mic_demand.as_ref().is_some_and(|demand| demand.active);
        if wanted != self.mic_wanted {
            self.mic_wanted = wanted;
            if wanted {
                info!(
                    "microphone requested while Moonlight has the focus: not implemented yet, nothing sent"
                );
            }
        }
    }
}
