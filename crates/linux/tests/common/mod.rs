//! Shared by the integration tests: a fake Windows agent speaking the real protocol on a local
//! socket, a double of the GNOME extension, and the agent between both.

// Each test binary uses part of it.
#![allow(dead_code)]

use std::cell::RefCell;
use std::io::Cursor;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use passerelle::agent;
use passerelle::config::Config;
use passerelle::focus;
use passerelle::shell::{Shell, ShellClipboard, ShellError};
use passerelle::wire::{FrameReader, write_message};
use passerelle_proto::{ClipboardContent, Hello, Message, PROTOCOL_VERSION, Role};
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout, timeout_at};

pub const MOONLIGHT: &str = "com.moonlight_stream.Moonlight.desktop|com.moonlight_stream.Moonlight";
pub const MOONLIGHT_HOME: &str = "window:7|Moonlight";
pub const TERMINAL: &str = "org.gnome.Ptyxis.desktop|org.gnome.Ptyxis";
pub const LINUX_NAME: &str = "test-linux";
/// Windows announces its computer name in uppercase; the configuration has it in lowercase.
pub const WINDOWS_NAME: &str = "PAYANGAR-PC";
/// Long enough for any expected frame, short enough to fail fast on the virtual clock.
pub const PATIENCE: Duration = Duration::from_secs(120);
pub const SECOND: Duration = Duration::from_secs(1);
/// Microphone command of the tests that do not use it: starting it fails.
pub const NO_MIC: &str = "/nonexistent/pw-record";

// ---------------------------------------------------------------------------------------------
// Double of the GNOME extension

#[derive(Clone)]
pub struct FakeShell(Arc<Mutex<ShellState>>);

pub struct ShellState {
    pub clipboard: ShellClipboard,
    pub written: Vec<ClipboardContent>,
    /// Runs on each clipboard read, after `read_delay`.
    pub on_read: Option<Arc<dyn Fn() + Send + Sync>>,
    /// How long a clipboard read takes, like a large image through D-Bus.
    pub read_delay: Duration,
}

impl FakeShell {
    pub fn new() -> Self {
        FakeShell(Arc::new(Mutex::new(ShellState {
            clipboard: ShellClipboard::Empty,
            written: Vec::new(),
            on_read: None,
            read_delay: Duration::ZERO,
        })))
    }

    /// The user copies something on Linux.
    pub fn copy(&self, clipboard: ShellClipboard) {
        self.0.lock().unwrap().clipboard = clipboard;
    }

    pub fn copy_text(&self, text: &str) {
        self.copy(ShellClipboard::Text(text.as_bytes().to_vec()));
    }

    pub fn written(&self) -> Vec<ClipboardContent> {
        self.0.lock().unwrap().written.clone()
    }

    /// Makes each clipboard read take `delay`, then run `hook`.
    pub fn slow_reads(&self, delay: Duration, hook: impl Fn() + Send + Sync + 'static) {
        let mut state = self.0.lock().unwrap();
        state.read_delay = delay;
        state.on_read = Some(Arc::new(hook));
    }
}

impl Shell for FakeShell {
    async fn focused_app(&self) -> Result<String, ShellError> {
        Ok(String::new())
    }

    async fn clipboard_read(&self) -> Result<ShellClipboard, ShellError> {
        let (delay, hook) = {
            let state = self.0.lock().unwrap();
            (state.read_delay, state.on_read.clone())
        };
        if !delay.is_zero() {
            sleep(delay).await;
        }
        if let Some(hook) = hook {
            hook();
        }
        Ok(self.0.lock().unwrap().clipboard.clone())
    }

    async fn clipboard_write(&self, content: &ClipboardContent) -> Result<(), ShellError> {
        let mut state = self.0.lock().unwrap();
        state.written.push(content.clone());
        // Like the real clipboard: what was set is what is read next.
        state.clipboard = match content {
            ClipboardContent::Text(text) => ShellClipboard::Text(text.as_bytes().to_vec()),
            ClipboardContent::Png(png) => ShellClipboard::Png(png.clone()),
        };
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Fake Windows agent

pub struct FakeWindows {
    pub listener: TcpListener,
}

impl FakeWindows {
    pub async fn bind() -> Self {
        FakeWindows {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        }
    }

    /// Accepts a connection and reads the agent's `Hello`, without answering it.
    pub async fn accept_raw(&self) -> Peer {
        let (stream, _) = timeout(PATIENCE, self.listener.accept())
            .await
            .expect("the agent did not connect")
            .unwrap();
        let (reader, writer) = stream.into_split();
        let mut peer = Peer {
            reader: FrameReader::new(reader),
            writer,
        };
        let hello = peer.read().await.expect("connection closed before Hello");
        assert_eq!(
            hello,
            Message::Hello(Hello {
                version: PROTOCOL_VERSION,
                role: Role::Linux,
                name: LINUX_NAME.into(),
            })
        );
        peer
    }

    /// Accepts a connection and completes the `Hello` exchange.
    pub async fn accept(&self) -> Peer {
        let mut peer = self.accept_raw().await;
        peer.send(Message::Hello(Hello::new(Role::Windows, WINDOWS_NAME)))
            .await;
        peer
    }

    pub async fn no_connection_for(&self, duration: Duration) {
        if let Ok(accepted) = timeout(duration, self.listener.accept()).await {
            panic!("unexpected connection: {accepted:?}");
        }
    }
}

pub struct Peer {
    pub reader: FrameReader<OwnedReadHalf>,
    pub writer: OwnedWriteHalf,
}

impl Peer {
    /// The next frame, Ping and Pong included; `None` once the agent closed the connection.
    pub async fn read(&mut self) -> Option<Message> {
        timeout(PATIENCE, self.reader.read())
            .await
            .expect("nothing from the agent")
            .ok()
    }

    /// The next frame other than Ping and Pong, answering Pings like the Windows agent.
    pub async fn recv(&mut self) -> Message {
        loop {
            match self.read().await.expect("connection closed") {
                Message::Ping => self.send(Message::Pong).await,
                Message::Pong => {}
                message => return message,
            }
        }
    }

    pub async fn send(&mut self, message: Message) {
        write_message(&mut self.writer, &message).await.unwrap();
    }

    /// Nothing but Ping and Pong from the agent for this long, and the connection stays open.
    pub async fn quiet_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        loop {
            match timeout_at(deadline, self.reader.read()).await {
                Err(_) => return,
                Ok(Ok(Message::Ping)) => self.send(Message::Pong).await,
                Ok(Ok(Message::Pong)) => {}
                Ok(other) => panic!("expected nothing, got {other:?}"),
            }
        }
    }

    /// The next frame other than Ping, Pong and MicAudio.
    pub async fn recv_skipping_audio(&mut self) -> Message {
        loop {
            match self.recv().await {
                Message::MicAudio(_) => {}
                message => return message,
            }
        }
    }

    /// Waits for the agent to close the connection, answering Pings meanwhile.
    pub async fn closed(&mut self) {
        while let Some(message) = self.read().await {
            match message {
                Message::Ping => {
                    let _ = write_message(&mut self.writer, &Message::Pong).await;
                }
                Message::Pong => {}
                other => panic!("expected the connection to close, got {other:?}"),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The agent between both

pub struct Harness {
    pub windows: FakeWindows,
    pub shell: FakeShell,
    pub focus: mpsc::Sender<String>,
    pub moonlight: watch::Sender<bool>,
    pub agent: JoinHandle<()>,
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(true).await
    }

    pub async fn start_with(moonlight_running: bool) -> Self {
        Self::launch(moonlight_running, vec![NO_MIC.into()]).await
    }

    /// With this command in place of `pw-record`.
    pub async fn start_with_mic(mic_command: Vec<String>) -> Self {
        Self::launch(true, mic_command).await
    }

    pub async fn launch(moonlight_running: bool, mic_command: Vec<String>) -> Self {
        let windows = FakeWindows::bind().await;
        let config = Config {
            peer: "127.0.0.1".into(),
            peer_name: "payangar-pc".into(),
            port: windows.listener.local_addr().unwrap().port(),
            moonlight_match: "moonlight".into(),
        };
        let shell = FakeShell::new();
        let (focus_tx, focus_rx) = mpsc::channel(16);
        let focus = focus::spawn_watch(focus_rx, config.moonlight_match.clone(), false);
        let (moonlight_tx, moonlight_rx) = watch::channel(moonlight_running);
        let agent = tokio::spawn(agent::run(
            config,
            LINUX_NAME.into(),
            shell.clone(),
            focus,
            moonlight_rx,
            mic_command,
        ));
        Harness {
            windows,
            shell,
            focus: focus_tx,
            moonlight: moonlight_tx,
            agent,
        }
    }

    /// The GNOME extension reports a focus change, without waiting for the debounce.
    pub async fn report_focus(&self, app: &str) {
        self.focus.send(app.into()).await.unwrap();
    }

    /// A focus change that lasts: past the debounce.
    pub async fn focus(&self, app: &str) {
        self.report_focus(app).await;
        sleep(focus::DEBOUNCE + Duration::from_millis(10)).await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.agent.abort();
    }
}

pub fn text(text: &str) -> ClipboardContent {
    ClipboardContent::Text(text.into())
}

pub fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 100, 50, 255]));
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// Starts recording the log lines of the current thread, which runs the test and its agent.
///
/// One global subscriber writes each line to its thread's buffer: subscribers set per thread
/// share tracing's global callsite cache and lose lines when tests run in parallel.
pub fn capture_logs() {
    static INIT: Once = Once::new();
    struct ThreadLogs;
    impl std::io::Write for ThreadLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOGS.with_borrow_mut(|logs| logs.extend_from_slice(buf));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(|| ThreadLogs)
            .init();
    });
    LOGS.with_borrow_mut(Vec::clear);
}

thread_local! {
    static LOGS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn logged() -> String {
    LOGS.with_borrow(|logs| String::from_utf8(logs.clone()).unwrap())
}
