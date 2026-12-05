//! The server on a loopback listener, with a double of Nebula's `info` API: the caller's
//! group decides, and the newest accepted connection replaces the current one.
#![cfg(windows)]

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use passerelle_proto::{ClipboardContent, Hello, Message, MicDemand, Role};
use passerelle_windows::clipboard::{Clipboard, NotSent, Pull, ReadError, SetError};
use passerelle_windows::default_mic::Presence;
use passerelle_windows::nebula::{Identity, NebulaError};
use passerelle_windows::playback::{Playback, Speaker};
use passerelle_windows::server::{Identities, Refusal, check_caller, serve};
use passerelle_windows::wire::{FrameReader, write_message};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const PATIENCE: Duration = Duration::from_secs(10);
const WINDOWS_NAME: &str = "PAYANGAR-PC";

/// What the `info` API answers for any address.
struct FakeIdentities(Mutex<Result<Vec<&'static str>, ()>>);

impl FakeIdentities {
    fn with_groups(groups: &[&'static str]) -> Self {
        FakeIdentities(Mutex::new(Ok(groups.to_vec())))
    }

    fn no_tunnel() -> Self {
        FakeIdentities(Mutex::new(Err(())))
    }
}

impl Identities for FakeIdentities {
    async fn identity_of(&self, addr: IpAddr) -> Result<Identity, NebulaError> {
        let groups = self.0.lock().unwrap().clone();
        let groups = groups.map_err(|()| NebulaError::NotFound)?;
        Ok(Identity {
            name: "payangar-laptop".into(),
            vpn_addrs: vec![format!("{addr}/24")],
            groups: groups.into_iter().map(String::from).collect(),
        })
    }
}

/// The session tests cover the clipboard: here it only has to exist.
struct NoClipboard;

impl Clipboard for NoClipboard {
    async fn set(&self, _content: ClipboardContent) -> Result<(), SetError> {
        Ok(())
    }

    async fn pull(&self) -> Result<Pull, ReadError> {
        Ok(Pull::Unchanged(NotSent::Empty))
    }
}

/// The session tests cover the microphone: here it only has to exist.
struct NoSpeaker;

impl Speaker for NoSpeaker {
    fn start(&self) -> Box<dyn Playback> {
        Box::new(NoSpeaker)
    }
}

impl Playback for NoSpeaker {
    fn push(&mut self, _frame: &[u8]) -> bool {
        true
    }
}

/// A demand that stays inactive: its watcher is gone.
fn no_demand() -> watch::Receiver<MicDemand> {
    watch::channel(MicDemand {
        active: false,
        process: None,
    })
    .1
}

/// Presence events nobody listens to.
fn no_presence() -> mpsc::UnboundedSender<Presence> {
    mpsc::unbounded_channel().0
}

// ---------------------------------------------------------------------------------------------
// check_caller

#[tokio::test]
async fn caller_with_the_group_is_accepted() {
    let identities = FakeIdentities::with_groups(&["laptop", "linux"]);
    let identity = check_caller(&identities, [10, 42, 0, 2].into(), "linux")
        .await
        .unwrap();
    assert_eq!(identity.name, "payangar-laptop");
}

#[tokio::test]
async fn caller_outside_the_group_is_refused() {
    let identities = FakeIdentities::with_groups(&["laptop"]);
    let refusal = check_caller(&identities, [10, 42, 0, 2].into(), "linux")
        .await
        .unwrap_err();
    assert!(matches!(&refusal, Refusal::GroupMissing(group) if group == "linux"));
    assert_eq!(refusal.to_string(), "group linux missing");
}

#[tokio::test]
async fn caller_without_tunnel_is_refused() {
    let identities = FakeIdentities::no_tunnel();
    let refusal = check_caller(&identities, [10, 42, 0, 9].into(), "linux")
        .await
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Identity(NebulaError::NotFound)));
}

// ---------------------------------------------------------------------------------------------
// serve

struct Client {
    reader: FrameReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Client {
    async fn connect(addr: std::net::SocketAddr) -> Self {
        let (reader, writer) = TcpStream::connect(addr).await.unwrap().into_split();
        Client {
            reader: FrameReader::new(reader),
            writer,
        }
    }

    async fn read(&mut self) -> Result<Message, passerelle_proto::Error> {
        timeout(PATIENCE, self.reader.read())
            .await
            .expect("no frame from the server")
    }

    async fn send(&mut self, message: Message) {
        write_message(&mut self.writer, &message).await.unwrap();
    }

    /// Reads the agent's `Hello`, answers it, and reads the `MicDemand` that follows.
    async fn hello(&mut self) {
        assert!(matches!(
            self.read().await.unwrap(),
            Message::Hello(hello) if hello.role == Role::Windows && hello.name == WINDOWS_NAME
        ));
        self.send(Message::Hello(Hello::new(Role::Linux, "test-linux")))
            .await;
        assert!(matches!(self.read().await.unwrap(), Message::MicDemand(_)));
        self.send(Message::Ping).await;
        assert_eq!(self.read().await.unwrap(), Message::Pong);
    }

    async fn expect_closed(&mut self) {
        match self.read().await {
            Err(passerelle_proto::Error::Closed | passerelle_proto::Error::Io(_)) => {}
            other => panic!("expected the connection to close, got {other:?}"),
        }
    }
}

async fn start(identities: FakeIdentities) -> (std::net::SocketAddr, JoinHandle<std::io::Error>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(
        listener,
        identities,
        "linux".into(),
        Arc::new(NoClipboard),
        Arc::new(NoSpeaker),
        no_demand(),
        WINDOWS_NAME.into(),
        no_presence(),
    ));
    (addr, server)
}

#[tokio::test]
async fn caller_outside_the_group_is_closed_before_hello() {
    let (addr, _server) = start(FakeIdentities::with_groups(&["laptop"])).await;
    let mut client = Client::connect(addr).await;
    client.expect_closed().await;
}

#[tokio::test]
async fn caller_without_tunnel_is_closed_before_hello() {
    let (addr, _server) = start(FakeIdentities::no_tunnel()).await;
    let mut client = Client::connect(addr).await;
    client.expect_closed().await;
}

#[tokio::test]
async fn new_connection_replaces_the_current_one() {
    let (addr, server) = start(FakeIdentities::with_groups(&["linux"])).await;
    let mut first = Client::connect(addr).await;
    first.hello().await;
    let mut second = Client::connect(addr).await;
    second.hello().await;
    first.expect_closed().await;
    // The server keeps serving the newest connection.
    second.send(Message::Ping).await;
    assert_eq!(second.read().await.unwrap(), Message::Pong);
    assert!(!server.is_finished());
}

#[tokio::test]
async fn refused_caller_leaves_the_current_connection_alone() {
    let identities = FakeIdentities::with_groups(&["linux"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let identities = Arc::new(identities);
    let server = tokio::spawn(serve(
        listener,
        SharedIdentities(Arc::clone(&identities)),
        "linux".into(),
        Arc::new(NoClipboard),
        Arc::new(NoSpeaker),
        no_demand(),
        WINDOWS_NAME.into(),
        no_presence(),
    ));
    let mut current = Client::connect(addr).await;
    current.hello().await;
    *identities.0.lock().unwrap() = Ok(vec!["laptop"]);
    let mut intruder = Client::connect(addr).await;
    intruder.expect_closed().await;
    current.send(Message::Ping).await;
    assert_eq!(current.read().await.unwrap(), Message::Pong);
    assert!(!server.is_finished());
}

#[tokio::test]
async fn older_connection_checked_last_does_not_replace_the_newer_one() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(
        listener,
        SlowCheck::of_caller(1),
        "linux".into(),
        Arc::new(NoClipboard),
        Arc::new(NoSpeaker),
        no_demand(),
        WINDOWS_NAME.into(),
        no_presence(),
    ));
    let mut older = Client::connect(addr).await;
    // Let the server accept `older` first, so that its check is the slow one.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut newer = Client::connect(addr).await;
    newer.hello().await;
    older.expect_closed().await;
    newer.send(Message::Ping).await;
    assert_eq!(newer.read().await.unwrap(), Message::Pong);
    assert!(!server.is_finished());
}

/// Answers `linux` for everyone, the caller numbered `slow` (from 1) after a delay.
struct SlowCheck {
    slow: u32,
    calls: Mutex<u32>,
}

impl SlowCheck {
    fn of_caller(slow: u32) -> Self {
        SlowCheck {
            slow,
            calls: Mutex::new(0),
        }
    }
}

impl Identities for SlowCheck {
    async fn identity_of(&self, addr: IpAddr) -> Result<Identity, NebulaError> {
        let call = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if call == self.slow {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        FakeIdentities::with_groups(&["linux"])
            .identity_of(addr)
            .await
    }
}

/// Lets a test change the answers while the server owns the double.
struct SharedIdentities(Arc<FakeIdentities>);

impl Identities for SharedIdentities {
    async fn identity_of(&self, addr: IpAddr) -> Result<Identity, NebulaError> {
        self.0.identity_of(addr).await
    }
}

#[tokio::test]
async fn each_connection_gets_the_current_demand() {
    let recording = MicDemand {
        active: true,
        process: Some("claude.exe".into()),
    };
    let (demand, receiver) = watch::channel(recording.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _server = tokio::spawn(serve(
        listener,
        FakeIdentities::with_groups(&["linux"]),
        "linux".into(),
        Arc::new(NoClipboard),
        Arc::new(NoSpeaker),
        receiver,
        WINDOWS_NAME.into(),
        no_presence(),
    ));
    for _ in 0..2 {
        let mut client = Client::connect(addr).await;
        assert!(matches!(client.read().await.unwrap(), Message::Hello(_)));
        client
            .send(Message::Hello(Hello::new(Role::Linux, "test-linux")))
            .await;
        assert_eq!(
            client.read().await.unwrap(),
            Message::MicDemand(recording.clone())
        );
    }
    drop(demand);
}

// ---------------------------------------------------------------------------------------------
// presence

/// A server whose presence events the test reads.
async fn start_with_presence(
    identities: impl Identities,
) -> (std::net::SocketAddr, mpsc::UnboundedReceiver<Presence>) {
    let (presence, events) = mpsc::unbounded_channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(
        listener,
        identities,
        "linux".into(),
        Arc::new(NoClipboard),
        Arc::new(NoSpeaker),
        no_demand(),
        WINDOWS_NAME.into(),
        presence,
    ));
    (addr, events)
}

async fn next(events: &mut mpsc::UnboundedReceiver<Presence>) -> Presence {
    timeout(PATIENCE, events.recv())
        .await
        .expect("no presence event")
        .expect("presence channel closed")
}

#[tokio::test]
async fn a_client_connects_after_hello_and_disconnects_when_it_leaves() {
    let (addr, mut events) = start_with_presence(FakeIdentities::with_groups(&["linux"])).await;
    let mut client = Client::connect(addr).await;
    // Accepted by Nebula, but no Hello yet: not connected.
    assert!(matches!(client.read().await.unwrap(), Message::Hello(_)));
    assert!(events.try_recv().is_err());
    client
        .send(Message::Hello(Hello::new(Role::Linux, "test-linux")))
        .await;
    assert_eq!(next(&mut events).await, Presence::Connected);
    drop(client);
    assert_eq!(next(&mut events).await, Presence::Disconnected);
}

#[tokio::test]
async fn a_replacing_client_is_no_disconnection() {
    let (addr, mut events) = start_with_presence(FakeIdentities::with_groups(&["linux"])).await;
    let mut first = Client::connect(addr).await;
    first.hello().await;
    assert_eq!(next(&mut events).await, Presence::Connected);
    let mut second = Client::connect(addr).await;
    second.hello().await;
    first.expect_closed().await;
    assert_eq!(next(&mut events).await, Presence::Connected);
    assert!(events.try_recv().is_err());
    drop(second);
    assert_eq!(next(&mut events).await, Presence::Disconnected);
}

#[tokio::test]
async fn a_refused_caller_is_neither_connected_nor_disconnected() {
    let (addr, mut events) = start_with_presence(FakeIdentities::with_groups(&["laptop"])).await;
    let mut intruder = Client::connect(addr).await;
    intruder.expect_closed().await;
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn a_replacing_client_that_leaves_before_hello_disconnects() {
    let (addr, mut events) = start_with_presence(FakeIdentities::with_groups(&["linux"])).await;
    let mut first = Client::connect(addr).await;
    first.hello().await;
    assert_eq!(next(&mut events).await, Presence::Connected);
    let mut second = Client::connect(addr).await;
    // The server's Hello: the second connection is the current one.
    assert!(matches!(second.read().await.unwrap(), Message::Hello(_)));
    first.expect_closed().await;
    drop(second);
    assert_eq!(next(&mut events).await, Presence::Disconnected);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn a_client_leaving_while_the_next_is_checked_disconnects_then_connects() {
    let (addr, mut events) = start_with_presence(SlowCheck::of_caller(2)).await;
    let mut first = Client::connect(addr).await;
    first.hello().await;
    assert_eq!(next(&mut events).await, Presence::Connected);
    let mut second = Client::connect(addr).await;
    // Let the server accept `second`, so that its slow check is under way.
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(first);
    assert_eq!(next(&mut events).await, Presence::Disconnected);
    second.hello().await;
    assert_eq!(next(&mut events).await, Presence::Connected);
}
