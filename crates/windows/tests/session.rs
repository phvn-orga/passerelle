//! The session against a fake Linux agent on a tokio duplex stream, and a double of the
//! clipboard that keeps the real decision ([`answer_pull`]). Delays run on tokio's virtual
//! clock.
#![cfg(windows)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use passerelle_proto::{ClipboardContent, Hello, Message, MicDemand, PROTOCOL_VERSION, Role};
use passerelle_windows::clipboard::{
    Clipboard, Markers, Pull, ReadError, SetError, Snapshot, answer_pull, png_to_dib,
};
use passerelle_windows::session::{self, PEER_TIMEOUT, PING_INTERVAL, SessionError};
use passerelle_windows::wire::{FrameReader, write_message};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

const WINDOWS_NAME: &str = "PAYANGAR-PC";
/// Long enough for any expected frame, short enough to fail fast on the virtual clock.
const PATIENCE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------------------------
// Double of the Windows clipboard

/// A clipboard with a sequence number, like the real one: every change increments it.
#[derive(Default)]
struct FakeClipboard(Mutex<FakeState>);

#[derive(Default)]
struct FakeState {
    sequence: u32,
    last_set: Option<u32>,
    markers: Markers,
    text: Option<String>,
    set: Vec<ClipboardContent>,
    unreadable: bool,
}

impl FakeClipboard {
    /// A Windows program copies text, with these secret markers.
    fn copy(&self, text: &str, markers: Markers) {
        let mut state = self.0.lock().unwrap();
        state.sequence += 1;
        state.text = Some(text.to_owned());
        state.markers = markers;
    }

    fn set_contents(&self) -> Vec<ClipboardContent> {
        self.0.lock().unwrap().set.clone()
    }
}

impl Clipboard for FakeClipboard {
    async fn set(&self, content: ClipboardContent) -> Result<(), SetError> {
        // Like the real one: a PNG that does not decode is not set.
        if let ClipboardContent::Png(png) = &content {
            png_to_dib(png)?;
        }
        let mut state = self.0.lock().unwrap();
        state.sequence += 1;
        state.last_set = Some(state.sequence);
        state.markers = Markers::default();
        if let ClipboardContent::Text(text) = &content {
            state.text = Some(passerelle_proto::to_crlf(text));
        }
        state.set.push(content);
        Ok(())
    }

    async fn pull(&self) -> Result<Pull, ReadError> {
        let state = self.0.lock().unwrap();
        if state.unreadable {
            return Err(ReadError("held by another program".into()));
        }
        let snapshot = Snapshot {
            sequence: state.sequence,
            markers: state.markers.clone(),
            text: state.text.clone(),
            image: None,
        };
        Ok(answer_pull(snapshot, state.last_set))
    }
}

// ---------------------------------------------------------------------------------------------
// Fake Linux agent

struct Peer {
    reader: FrameReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    async fn send(&mut self, message: Message) {
        write_message(&mut self.writer, &message).await.unwrap();
    }

    async fn read(&mut self) -> Result<Message, passerelle_proto::Error> {
        timeout(PATIENCE, self.reader.read())
            .await
            .expect("no frame from the Windows agent")
    }

    /// The next frame other than `Ping`.
    async fn expect(&mut self) -> Message {
        loop {
            match self.read().await.expect("connection closed") {
                Message::Ping => {}
                message => return message,
            }
        }
    }

    /// The agent closes the connection, after pings maybe.
    async fn expect_closed(&mut self) {
        loop {
            match self.read().await {
                Ok(Message::Ping) => {}
                Ok(other) => panic!("expected the connection to close, got {other:?}"),
                Err(passerelle_proto::Error::Closed) => return,
                Err(err) => panic!("expected a clean close, got {err}"),
            }
        }
    }

    /// Round trip proving the connection is still open and every frame before was handled.
    async fn ping_pong(&mut self) {
        self.send(Message::Ping).await;
        assert_eq!(self.expect().await, Message::Pong);
    }

    async fn pull(&mut self) -> Message {
        self.send(Message::ClipboardPull).await;
        self.expect().await
    }
}

/// Starts a session and reads its `Hello`, without answering it.
fn start(clipboard: &Arc<FakeClipboard>) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let clipboard = Arc::clone(clipboard);
    let task = tokio::spawn(async move { session::run(theirs, &*clipboard, WINDOWS_NAME).await });
    let (reader, writer) = tokio::io::split(ours);
    let peer = Peer {
        reader: FrameReader::new(reader),
        writer,
    };
    (peer, task)
}

/// Starts a session and completes the `Hello` exchange.
async fn connect(clipboard: &Arc<FakeClipboard>) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    let (mut peer, task) = start(clipboard);
    assert_eq!(
        peer.read().await.unwrap(),
        Message::Hello(Hello {
            version: PROTOCOL_VERSION,
            role: Role::Windows,
            name: WINDOWS_NAME.into(),
        })
    );
    peer.send(Message::Hello(Hello::new(Role::Linux, "test-linux")))
        .await;
    (peer, task)
}

async fn ended(task: JoinHandle<Result<(), SessionError>>) -> Result<(), SessionError> {
    timeout(PATIENCE, task)
        .await
        .expect("the session did not end")
        .unwrap()
}

fn text(text: &str) -> ClipboardContent {
    ClipboardContent::Text(text.into())
}

// ---------------------------------------------------------------------------------------------
// Opening

#[tokio::test(start_paused = true)]
async fn hello_then_clean_close() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = connect(&clipboard).await;
    peer.ping_pong().await;
    drop(peer);
    assert!(ended(task).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn hello_with_another_role_is_refused() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = start(&clipboard);
    peer.read().await.unwrap();
    peer.send(Message::Hello(Hello::new(Role::Windows, "other-pc")))
        .await;
    assert!(matches!(
        ended(task).await,
        Err(SessionError::Hello(
            passerelle_proto::HelloError::Role { .. }
        ))
    ));
    peer.expect_closed().await;
}

#[tokio::test(start_paused = true)]
async fn hello_with_another_version_is_refused() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = start(&clipboard);
    peer.read().await.unwrap();
    peer.send(Message::Hello(Hello {
        version: PROTOCOL_VERSION + 1,
        role: Role::Linux,
        name: "test-linux".into(),
    }))
    .await;
    assert!(matches!(
        ended(task).await,
        Err(SessionError::Hello(
            passerelle_proto::HelloError::Version { .. }
        ))
    ));
}

#[tokio::test(start_paused = true)]
async fn no_hello_within_five_seconds() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = start(&clipboard);
    peer.read().await.unwrap();
    let started = Instant::now();
    assert!(matches!(ended(task).await, Err(SessionError::HelloTimeout)));
    assert_eq!(started.elapsed(), session::HELLO_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn a_message_before_hello_closes() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = start(&clipboard);
    peer.read().await.unwrap();
    peer.send(Message::ClipboardPull).await;
    assert!(matches!(
        ended(task).await,
        Err(SessionError::Unexpected("ClipboardPull"))
    ));
}

// ---------------------------------------------------------------------------------------------
// Messages Linux never sends

#[tokio::test(start_paused = true)]
async fn messages_linux_never_sends_close_the_connection() {
    let unexpected = [
        Message::Hello(Hello::new(Role::Linux, "test-linux")),
        Message::MicDemand(MicDemand {
            active: true,
            process: None,
        }),
        Message::ClipboardUnchanged,
    ];
    for message in unexpected {
        let clipboard = Arc::new(FakeClipboard::default());
        let (mut peer, task) = connect(&clipboard).await;
        let name = message.name();
        peer.send(message).await;
        match ended(task).await {
            Err(SessionError::Unexpected(got)) => assert_eq!(got, name),
            other => panic!("{name}: expected Unexpected, got {other:?}"),
        }
        peer.expect_closed().await;
    }
}

#[tokio::test(start_paused = true)]
async fn microphone_audio_without_demand_is_ignored() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    peer.send(Message::MicAudio(vec![
        0;
        passerelle_proto::MIC_FRAME_BYTES
    ]))
    .await;
    peer.send(Message::MicStop).await;
    peer.ping_pong().await;
}

// ---------------------------------------------------------------------------------------------
// Clipboard

#[tokio::test(start_paused = true)]
async fn content_from_linux_is_set_and_not_answered() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    peer.send(Message::ClipboardData(text("one\ntwo"))).await;
    // The next frame answers the Ping: nothing was sent for the content.
    peer.ping_pong().await;
    assert_eq!(clipboard.set_contents(), vec![text("one\ntwo")]);
}

#[tokio::test(start_paused = true)]
async fn pull_with_unchanged_sequence_answers_unchanged() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    peer.send(Message::ClipboardData(text("from linux"))).await;
    assert_eq!(peer.pull().await, Message::ClipboardUnchanged);
}

#[tokio::test(start_paused = true)]
async fn pull_after_a_change_sends_the_text_with_lf() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    peer.send(Message::ClipboardData(text("from linux"))).await;
    peer.ping_pong().await;
    clipboard.copy("one\r\ntwo", Markers::default());
    assert_eq!(peer.pull().await, Message::ClipboardData(text("one\ntwo")));
}

#[tokio::test(start_paused = true)]
async fn pull_before_any_content_set_sends_the_clipboard() {
    let clipboard = Arc::new(FakeClipboard::default());
    clipboard.copy("copied on windows", Markers::default());
    let (mut peer, _task) = connect(&clipboard).await;
    assert_eq!(
        peer.pull().await,
        Message::ClipboardData(text("copied on windows"))
    );
}

#[tokio::test(start_paused = true)]
async fn secret_content_answers_unchanged() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    clipboard.copy(
        "password",
        Markers {
            exclude_from_monitor: true,
            ..Markers::default()
        },
    );
    assert_eq!(peer.pull().await, Message::ClipboardUnchanged);
}

#[tokio::test(start_paused = true)]
async fn unreadable_clipboard_answers_unchanged() {
    let clipboard = Arc::new(FakeClipboard::default());
    clipboard.copy("copied on windows", Markers::default());
    clipboard.0.lock().unwrap().unreadable = true;
    let (mut peer, _task) = connect(&clipboard).await;
    assert_eq!(peer.pull().await, Message::ClipboardUnchanged);
    peer.ping_pong().await;
}

#[tokio::test(start_paused = true)]
async fn invalid_png_is_ignored_and_the_connection_kept() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    peer.send(Message::ClipboardData(ClipboardContent::Png(
        b"not a png".to_vec(),
    )))
    .await;
    peer.ping_pong().await;
    assert!(clipboard.set_contents().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Liveness

#[tokio::test(start_paused = true)]
async fn ping_when_nothing_was_sent() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, _task) = connect(&clipboard).await;
    let started = Instant::now();
    assert_eq!(peer.read().await.unwrap(), Message::Ping);
    assert_eq!(started.elapsed(), PING_INTERVAL);
}

#[tokio::test(start_paused = true)]
async fn silent_peer_closes_after_fifteen_seconds() {
    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = connect(&clipboard).await;
    let started = Instant::now();
    assert!(matches!(ended(task).await, Err(SessionError::PeerSilent)));
    // Counted from the peer's Hello, the last bytes received.
    assert_eq!(started.elapsed(), PEER_TIMEOUT);
    peer.expect_closed().await;
}

#[tokio::test(start_paused = true)]
async fn bytes_of_an_incomplete_frame_keep_the_peer_alive() {
    use tokio::io::AsyncWriteExt;

    let clipboard = Arc::new(FakeClipboard::default());
    let (mut peer, task) = connect(&clipboard).await;
    let frame = Message::ClipboardData(text("trickled")).encode().unwrap();
    for byte in &frame {
        tokio::time::sleep(Duration::from_secs(10)).await;
        peer.writer.write_all(&[*byte]).await.unwrap();
    }
    peer.ping_pong().await;
    assert!(!task.is_finished());
    assert_eq!(clipboard.set_contents(), vec![text("trickled")]);
}
