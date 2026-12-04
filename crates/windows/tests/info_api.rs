//! The Nebula `info` API client against a real named pipe server, and the caller check
//! built on it. The fake answers like Nebula 1.12 (Go `net/http`): `Content-Length` on
//! every answer, JSON errors, 400 for an HTTP/1.1 request without `Host`.
#![cfg(windows)]

use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use passerelle_windows::nebula::{InfoApi, NebulaError};
use passerelle_windows::server::{Refusal, check_caller};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

const OWN: &str = r#"{"name":"pc","vpnAddrs":["10.42.0.3"],"networks":["10.42.0.3/24"],"unsafeNetworks":[],"groups":["windows"],"fingerprint":"aa","issuer":"bb","notBefore":"2026-01-01T00:00:00Z","notAfter":"2027-01-01T00:00:00Z","certVersion":2}"#;
const LAPTOP: &str = r#"{"name":"laptop","vpnAddrs":["10.42.0.2"],"networks":["10.42.0.2/24"],"unsafeNetworks":[],"groups":["laptops","linux"],"fingerprint":"cc","issuer":"bb","notBefore":"2026-01-01T00:00:00Z","notAfter":"2027-01-01T00:00:00Z","certVersion":2}"#;
const PHONE: &str = r#"{"name":"phone","vpnAddrs":["10.42.0.4"],"networks":["10.42.0.4/24"],"unsafeNetworks":[],"groups":["phones"],"fingerprint":"dd","issuer":"bb","notBefore":"2026-01-01T00:00:00Z","notAfter":"2027-01-01T00:00:00Z","certVersion":2}"#;

/// `(path, status, body)` the fake serves; any other path is a 404.
type Routes = Vec<(&'static str, u16, &'static str)>;

fn routes() -> Routes {
    vec![
        ("/v1/identity", 200, OWN),
        ("/v1/identity/10.42.0.2", 200, LAPTOP),
        ("/v1/identity/10.42.0.4", 200, PHONE),
        ("/v1/identity/10.42.0.5", 200, "{\"name\": \"broken\""),
        (
            "/v1/identity/10.42.0.6",
            500,
            "{\"error\":\"the identity could not be read\"}\n",
        ),
    ]
}

fn pipe_name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        r"\\.\pipe\passerelle-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Paths requested so far.
type Requests = Arc<Mutex<Vec<String>>>;

/// Serves `routes` on `pipe` until the test's runtime ends.
fn fake_nebula(pipe: &str, routes: Routes) -> Requests {
    let requests = Requests::default();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe)
        .unwrap();
    let pipe = pipe.to_owned();
    let seen = requests.clone();
    tokio::spawn(async move {
        loop {
            server.connect().await.unwrap();
            let connected = server;
            server = ServerOptions::new().create(&pipe).unwrap();
            tokio::spawn(answer(connected, routes.clone(), seen.clone()));
        }
    });
    requests
}

async fn answer(mut pipe: NamedPipeServer, routes: Routes, requests: Requests) {
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = pipe.read(&mut chunk).await.unwrap();
        assert_ne!(read, 0, "request cut short");
        request.extend_from_slice(&chunk[..read]);
    }
    let request = String::from_utf8(request).unwrap();
    let path = request.split(' ').nth(1).unwrap().to_owned();
    let has_host = request
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with("host:"));
    requests.lock().unwrap().push(path.clone());
    let (status, body) = if !has_host {
        (400, "{\"error\":\"missing Host\"}\n")
    } else {
        routes
            .iter()
            .find(|(route, ..)| *route == path)
            .map(|(_, status, body)| (*status, *body))
            .unwrap_or((404, "{\"error\":\"no tunnel\"}\n"))
    };
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    pipe.write_all(response.as_bytes()).await.unwrap();
    // Keep the pipe until the client has read and closed its end.
    let _ = pipe.read(&mut chunk).await;
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

#[tokio::test]
async fn own_identity_gives_the_nebula_address() {
    let pipe = pipe_name();
    let requests = fake_nebula(&pipe, routes());
    let api = InfoApi::new(&pipe);
    let own = api.own_identity().await.unwrap();
    assert_eq!(own.name, "pc");
    assert_eq!(own.vpn_addr().unwrap(), ip("10.42.0.3"));
    assert_eq!(api.wait_own_addr().await, ip("10.42.0.3"));
    assert_eq!(*requests.lock().unwrap(), ["/v1/identity", "/v1/identity"]);
}

#[tokio::test]
async fn wait_own_addr_retries_until_nebula_answers() {
    let pipe = pipe_name();
    let api = InfoApi::new(&pipe);
    let waiting = tokio::spawn(async move { api.wait_own_addr().await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    fake_nebula(&pipe, routes());
    let addr = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(addr, ip("10.42.0.3"));
}

#[tokio::test]
async fn caller_in_the_group_is_accepted() {
    let pipe = pipe_name();
    let requests = fake_nebula(&pipe, routes());
    let caller = check_caller(&InfoApi::new(&pipe), ip("10.42.0.2"), "linux")
        .await
        .unwrap();
    assert_eq!(caller.name, "laptop");
    assert_eq!(*requests.lock().unwrap(), ["/v1/identity/10.42.0.2"]);
}

#[tokio::test]
async fn caller_outside_the_group_is_refused() {
    let pipe = pipe_name();
    fake_nebula(&pipe, routes());
    let refusal = check_caller(&InfoApi::new(&pipe), ip("10.42.0.4"), "linux")
        .await
        .unwrap_err();
    assert!(matches!(&refusal, Refusal::GroupMissing(group) if group == "linux"));
    assert_eq!(refusal.to_string(), "group linux missing");
}

#[tokio::test]
async fn caller_without_a_tunnel_is_refused() {
    let pipe = pipe_name();
    fake_nebula(&pipe, routes());
    let refusal = check_caller(&InfoApi::new(&pipe), ip("10.42.0.9"), "linux")
        .await
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Identity(NebulaError::NotFound)));
}

#[tokio::test]
async fn unreadable_identity_is_refused() {
    let pipe = pipe_name();
    fake_nebula(&pipe, routes());
    let refusal = check_caller(&InfoApi::new(&pipe), ip("10.42.0.5"), "linux")
        .await
        .unwrap_err();
    assert!(matches!(
        refusal,
        Refusal::Identity(NebulaError::Invalid(_))
    ));
}

#[tokio::test]
async fn server_error_is_refused() {
    let pipe = pipe_name();
    fake_nebula(&pipe, routes());
    let refusal = check_caller(&InfoApi::new(&pipe), ip("10.42.0.6"), "linux")
        .await
        .unwrap_err();
    assert!(matches!(
        refusal,
        Refusal::Identity(NebulaError::Status(500))
    ));
}

#[tokio::test]
async fn missing_pipe_is_refused() {
    let refusal = check_caller(&InfoApi::new(pipe_name()), ip("10.42.0.2"), "linux")
        .await
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Identity(NebulaError::Pipe(_))));
}
