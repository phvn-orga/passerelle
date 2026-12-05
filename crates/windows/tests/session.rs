//! The session against a fake Linux agent on a tokio duplex stream, a double of the
//! clipboard that keeps the real decision ([`answer_pull`]), and a speaker that records what
//! it plays. Delays run on tokio's virtual clock.
#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use passerelle_proto::{
    ClipboardContent, Hello, MIC_FRAME_BYTES, Message, MicDemand, PROTOCOL_VERSION, Role,
};
use passerelle_windows::clipboard::{
    Clipboard, Markers, Pull, ReadError, SetError, Snapshot, answer_pull, png_to_dib,
};
use passerelle_windows::playback::{Playback, Speaker};
use passerelle_windows::session::{self, PEER_TIMEOUT, PING_INTERVAL, SessionError};
use passerelle_windows::wire::{FrameReader, write_message};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::watch;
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
// Doubles of the microphone

/// What happened to the speaker, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Played {
    Started,
    Pushed(Vec<u8>),
    Stopped,
}

/// A speaker that records starts, pushes and stops. While `failing` is set, the playbacks it
/// starts have already ended, like the real ones without a device.
#[derive(Default)]
struct FakeSpeaker {
    played: Arc<Mutex<Vec<Played>>>,
    failing: AtomicBool,
}

impl FakeSpeaker {
    fn played(&self) -> Vec<Played> {
        self.played.lock().unwrap().clone()
    }

    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }
}

impl Speaker for FakeSpeaker {
    fn start(&self) -> Box<dyn Playback> {
        self.played.lock().unwrap().push(Played::Started);
        Box::new(FakePlayback {
            played: Arc::clone(&self.played),
            ended: self.failing.load(Ordering::Relaxed),
        })
    }
}

struct FakePlayback {
    played: Arc<Mutex<Vec<Played>>>,
    ended: bool,
}

impl Playback for FakePlayback {
    fn push(&mut self, frame: &[u8]) -> bool {
        self.played
            .lock()
            .unwrap()
            .push(Played::Pushed(frame.to_vec()));
        !self.ended
    }
}

impl Drop for FakePlayback {
    fn drop(&mut self) {
        self.played.lock().unwrap().push(Played::Stopped);
    }
}

/// The microphone side of a session: the demand watcher's channel and the speaker.
struct Mic {
    demand: watch::Sender<MicDemand>,
    speaker: Arc<FakeSpeaker>,
}

impl Mic {
    fn new(demand: MicDemand) -> Self {
        Mic {
            demand: watch::channel(demand).0,
            speaker: Arc::default(),
        }
    }

    /// The watcher publishes a new demand.
    fn set(&self, demand: MicDemand) {
        self.demand.send_replace(demand);
    }
}

fn recording(process: &str) -> MicDemand {
    MicDemand {
        active: true,
        process: Some(process.into()),
    }
}

fn no_demand() -> MicDemand {
    MicDemand {
        active: false,
        process: None,
    }
}

/// One 20 ms frame whose bytes are all `value`.
fn frame(value: u8) -> Vec<u8> {
    vec![value; MIC_FRAME_BYTES]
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

/// Starts a session without any microphone demand, and reads its `Hello` without answering
/// it. The demand watcher is gone: the demand is inactive.
fn start(clipboard: &Arc<FakeClipboard>) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    start_with_mic(clipboard, &Mic::new(no_demand()))
}

fn start_with_mic(
    clipboard: &Arc<FakeClipboard>,
    mic: &Mic,
) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let clipboard = Arc::clone(clipboard);
    let speaker = Arc::clone(&mic.speaker);
    let demand = mic.demand.subscribe();
    let task = tokio::spawn(async move {
        session::run(theirs, &*clipboard, &*speaker, demand, WINDOWS_NAME, || {}).await
    });
    let (reader, writer) = tokio::io::split(ours);
    let peer = Peer {
        reader: FrameReader::new(reader),
        writer,
    };
    (peer, task)
}

/// Starts a session without any microphone demand, completes the `Hello` exchange, and reads
/// the `MicDemand` that follows it.
async fn connect(clipboard: &Arc<FakeClipboard>) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    let (mut peer, task) = connect_with_mic(clipboard, &Mic::new(no_demand())).await;
    assert_eq!(peer.read().await.unwrap(), Message::MicDemand(no_demand()));
    (peer, task)
}

/// Starts a session and completes the `Hello` exchange. The `MicDemand` that follows is left
/// to read.
async fn connect_with_mic(
    clipboard: &Arc<FakeClipboard>,
    mic: &Mic,
) -> (Peer, JoinHandle<Result<(), SessionError>>) {
    let (mut peer, task) = start_with_mic(clipboard, mic);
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

// ---------------------------------------------------------------------------------------------
// Microphone

#[tokio::test(start_paused = true)]
async fn the_current_demand_follows_hello() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    assert_eq!(
        peer.read().await.unwrap(),
        Message::MicDemand(recording("claude.exe"))
    );
}

#[tokio::test(start_paused = true)]
async fn each_change_of_the_demand_is_sent() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(no_demand());
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    assert_eq!(peer.expect().await, Message::MicDemand(no_demand()));

    mic.set(recording("claude.exe"));
    assert_eq!(
        peer.expect().await,
        Message::MicDemand(recording("claude.exe"))
    );
    mic.set(no_demand());
    assert_eq!(peer.expect().await, Message::MicDemand(no_demand()));
    // The same demand again is not a change: the next frame answers the Ping.
    mic.set(no_demand());
    peer.ping_pong().await;
}

#[tokio::test(start_paused = true)]
async fn microphone_audio_without_demand_is_ignored() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(no_demand());
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.send(Message::MicStop).await;
    peer.ping_pong().await;
    assert!(mic.speaker.played().is_empty());
}

#[tokio::test(start_paused = true)]
async fn microphone_audio_with_demand_is_played() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.send(Message::MicAudio(frame(2))).await;
    peer.ping_pong().await;
    assert_eq!(
        mic.speaker.played(),
        [
            Played::Started,
            Played::Pushed(frame(1)),
            Played::Pushed(frame(2))
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn mic_stop_stops_the_playback() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.send(Message::MicStop).await;
    // Linux may send again while the demand lasts: a new playback starts.
    peer.send(Message::MicAudio(frame(2))).await;
    peer.ping_pong().await;
    assert_eq!(
        mic.speaker.played(),
        [
            Played::Started,
            Played::Pushed(frame(1)),
            Played::Stopped,
            Played::Started,
            Played::Pushed(frame(2))
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_ended_playback_is_replaced_at_the_next_frame() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    // CABLE Input missing, or its stream failed: the playback has ended.
    mic.speaker.set_failing(true);
    peer.send(Message::MicAudio(frame(1))).await;
    peer.ping_pong().await;
    mic.speaker.set_failing(false);
    peer.send(Message::MicAudio(frame(2))).await;
    peer.send(Message::MicAudio(frame(3))).await;
    peer.ping_pong().await;
    assert_eq!(
        mic.speaker.played(),
        [
            Played::Started,
            Played::Pushed(frame(1)),
            Played::Stopped,
            Played::Started,
            Played::Pushed(frame(2)),
            Played::Pushed(frame(3))
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn closing_the_connection_stops_the_playback() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.ping_pong().await;
    drop(peer);
    assert!(ended(task).await.is_ok());
    assert_eq!(
        mic.speaker.played(),
        [Played::Started, Played::Pushed(frame(1)), Played::Stopped]
    );
}

/// Nothing sees a demand end once its watcher is gone: the demand ends with it.
#[tokio::test(start_paused = true)]
async fn the_demand_ends_with_its_watcher() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.ping_pong().await;

    drop(mic.demand);
    assert_eq!(peer.expect().await, Message::MicDemand(no_demand()));
    peer.send(Message::MicAudio(frame(2))).await;
    peer.ping_pong().await;
    assert_eq!(
        mic.speaker.played(),
        [Played::Started, Played::Pushed(frame(1)), Played::Stopped]
    );
}

/// A connection made after the watcher is gone gets no demand, whatever the last one was.
#[tokio::test(start_paused = true)]
async fn a_demand_without_watcher_is_inactive_after_hello() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = start_with_mic(&clipboard, &mic);
    drop(mic.demand);
    assert!(matches!(peer.read().await.unwrap(), Message::Hello(_)));
    peer.send(Message::Hello(Hello::new(Role::Linux, "test-linux")))
        .await;
    assert_eq!(peer.read().await.unwrap(), Message::MicDemand(no_demand()));
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_demand_stops_the_playback() {
    let clipboard = Arc::new(FakeClipboard::default());
    let mic = Mic::new(recording("claude.exe"));
    let (mut peer, _task) = connect_with_mic(&clipboard, &mic).await;
    peer.expect().await;
    peer.send(Message::MicAudio(frame(1))).await;
    peer.ping_pong().await;

    mic.set(no_demand());
    assert_eq!(peer.expect().await, Message::MicDemand(no_demand()));
    // Audio still in flight once the demand ended is ignored.
    peer.send(Message::MicAudio(frame(2))).await;
    peer.ping_pong().await;
    assert_eq!(
        mic.speaker.played(),
        [Played::Started, Played::Pushed(frame(1)), Played::Stopped]
    );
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
