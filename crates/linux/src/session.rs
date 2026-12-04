//! One connection to the Windows agent, from `Hello` until it closes.

use std::future::pending;
use std::time::Duration;

use passerelle_proto::{ClipboardContent, Hello, HelloError, Message, MicDemand, Role};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{info, warn};

use crate::agent::State;
use crate::clipboard;
use crate::mic::Capture;
use crate::shell::Shell;
use crate::wire::{FrameReader, write_message};

/// Longest wait for the peer's `Hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A `Ping` goes out when nothing else was sent for this long.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Without any byte from the peer for this long, the connection is dead.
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
        pull_stale: false,
        mic_demand: None,
        mic_wanted: false,
        mic: None,
    };
    let result = drive(&mut session, &mut reader, on_hello).await;
    // Whatever ended the connection, the microphone closes with it.
    if let Some(capture) = session.mic.take() {
        stop_capture(capture).await;
        info!("microphone: sending stopped (connection closed)");
    }
    result
}

async fn drive<S, IO>(
    session: &mut Session<'_, S, IO>,
    reader: &mut FrameReader<ReadHalf<IO>>,
    on_hello: impl FnOnce(),
) -> Result<(), SessionError>
where
    S: Shell,
    IO: AsyncRead + AsyncWrite,
{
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

    // Moonlight stopped while a ClipboardPull waits for its answer: close once it is in.
    let mut stopping = false;
    loop {
        let silent_at = reader.last_received() + PEER_TIMEOUT;
        // Frames come first: a frame that arrived together with a deadline wins over it.
        let event = tokio::select! {
            biased;
            frame = reader.read() => Event::Frame(frame),
            focused = next_value(&mut session.state.focus) => Event::Focus(focused),
            running = next_value(&mut session.state.moonlight) => Event::Moonlight(running),
            () = sleep_until(session.pull_deadline.unwrap_or_else(Instant::now)),
                if session.pull_deadline.is_some() => Event::PullTimeout,
            () = sleep_until(silent_at) => Event::PeerSilent,
            () = sleep_until(session.last_sent + PING_INTERVAL) => Event::PingDue,
            // Last: a capture backlog, on a link slower than the microphone, is always ready
            // and would otherwise keep the deadlines above from ever running.
            pcm = next_mic_frame(&mut session.mic) => Event::MicFrame(pcm),
        };
        match event {
            Event::Frame(frame) => {
                session.receive(frame?).await?;
                if stopping && session.pull_deadline.is_none() {
                    return Ok(());
                }
                // A peer that keeps frames coming never lets the deadline branch run.
                if session
                    .pull_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return Err(SessionError::PullTimeout);
                }
            }
            Event::Focus(focused) if focused != session.focused => {
                session.focused = focused;
                if focused {
                    session.push().await?;
                    // After the push: nothing reads the capture while a large content goes out,
                    // and the backlog would then reach Windows late, all at once.
                    session.update_mic(false).await?;
                } else {
                    session.update_mic(false).await?;
                    session.pull().await?;
                }
            }
            Event::Focus(_) => {}
            Event::Moonlight(false) => {
                // Quitting Moonlight leaves it like losing the focus, which the debounce or
                // the extension may not have reported yet: fetch the Windows clipboard first.
                if session.focused {
                    session.focused = false;
                    session.update_mic(false).await?;
                    session.pull().await?;
                }
                if session.pull_deadline.is_none() {
                    return Ok(());
                }
                stopping = true;
            }
            Event::Moonlight(true) => stopping = false,
            Event::PullTimeout => return Err(SessionError::PullTimeout),
            Event::PeerSilent => {
                // Bytes of a frame still incomplete may have come in since `silent_at` was set.
                if reader.last_received().elapsed() >= PEER_TIMEOUT {
                    return Err(SessionError::PeerSilent);
                }
            }
            Event::PingDue => session.send(Message::Ping).await?,
            Event::MicFrame(Some(pcm)) => session.send(Message::MicAudio(pcm)).await?,
            Event::MicFrame(None) => session.capture_ended().await?,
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
    /// The next 20 ms of microphone, or `None` once the capture command closed its output.
    MicFrame(Option<Vec<u8>>),
}

/// The next frame of a running capture; never resolves without one. Cancel safe.
async fn next_mic_frame(mic: &mut Option<Capture>) -> Option<Vec<u8>> {
    match mic {
        Some(capture) => capture.next_frame().await,
        None => pending().await,
    }
}

async fn stop_capture(capture: Capture) {
    if let Err(err) = capture.stop().await {
        warn!("microphone: cannot wait for the capture command: {err}");
    }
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
    /// Content went to Windows after the pending `ClipboardPull`: its answer is older.
    pull_stale: bool,
    /// The last `MicDemand` from Windows on this connection.
    mic_demand: Option<MicDemand>,
    /// Windows asks for the microphone and Moonlight has the focus.
    mic_wanted: bool,
    /// The capture command, while it runs. `None` with `mic_wanted` set means it failed: it is
    /// not started again until the demand or the focus changes.
    mic: Option<Capture>,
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
                self.update_mic(true).await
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
                self.pull_stale = false;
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
                self.pull_stale = self.pull_deadline.is_some();
                info!("clipboard sent ({kind}, {len} bytes)");
                Ok(())
            }
        }
    }

    /// Moonlight lost the focus: ask Windows for its clipboard.
    async fn pull(&mut self) -> Result<(), SessionError> {
        if self.pull_deadline.is_some() {
            // The answer to the previous request is still on its way: it will do, unless content
            // went to Windows since (see `pull_stale`).
            return Ok(());
        }
        self.send(Message::ClipboardPull).await?;
        self.pull_deadline = Some(Instant::now() + PULL_TIMEOUT);
        Ok(())
    }

    /// Sets the content Windows sent in answer to a `ClipboardPull`.
    async fn set_pulled(&mut self, content: ClipboardContent) {
        let (kind, len) = (content.kind_name(), content.len());
        if std::mem::take(&mut self.pull_stale) {
            // Read by Windows before the content Linux sent since: setting it would replace a
            // newer content on Linux.
            info!(
                "clipboard from Windows ignored ({kind}, {len} bytes): older than the content sent since"
            );
            return;
        }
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

    /// The microphone runs only while Windows asks for it and Moonlight has the focus.
    ///
    /// A capture that failed or ended on its own starts again when the demand or the focus
    /// changes, or when Windows sends an active demand again (`demand_received`): each retry
    /// answers a message or a gesture, never a loop.
    async fn update_mic(&mut self, demand_received: bool) -> Result<(), SessionError> {
        let demand = self.mic_demand.as_ref().filter(|demand| demand.active);
        let wanted = self.focused && demand.is_some();
        let was_wanted = std::mem::replace(&mut self.mic_wanted, wanted);
        if wanted {
            if self.mic.is_some() || (was_wanted && !demand_received) {
                return Ok(());
            }
            let process = demand
                .and_then(|demand| demand.process.clone())
                .unwrap_or_else(|| "-".into());
            match Capture::start(&self.state.mic_command) {
                Ok(capture) => {
                    self.mic = Some(capture);
                    info!("microphone: sending started (requested by {process})");
                }
                Err(err) => {
                    warn!(
                        "microphone: cannot start {}: {err}; retried on the next demand or \
                         focus change",
                        self.mic_program()
                    );
                    self.send(Message::MicStop).await?;
                }
            }
        } else if let Some(capture) = self.mic.take() {
            stop_capture(capture).await;
            self.send(Message::MicStop).await?;
            let reason = if self.focused {
                "demand ended"
            } else {
                "Moonlight lost the focus"
            };
            info!("microphone: sending stopped ({reason})");
        }
        Ok(())
    }

    /// The capture command closed its output on its own.
    async fn capture_ended(&mut self) -> Result<(), SessionError> {
        let Some(capture) = self.mic.take() else {
            return Ok(());
        };
        let status = capture.stop().await;
        warn!(
            "microphone: {} ended on its own ({}); restarted on the next demand or focus change",
            self.mic_program(),
            match status {
                Ok(status) => status.to_string(),
                Err(err) => err.to_string(),
            }
        );
        self.send(Message::MicStop).await
    }

    fn mic_program(&self) -> &str {
        self.state.mic_command.first().map_or("-", String::as_str)
    }
}
