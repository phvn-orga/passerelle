//! Client of Nebula's local `info` API: HTTP/1.1 over a named pipe.
//!
//! `GET /v1/identity` gives this PC's certificate, `GET /v1/identity/<ip>` the certificate
//! behind a Nebula address (404 when no tunnel has it). Bodies are JSON:
//! `{"name","vpnAddrs":[...],"networks","unsafeNetworks","groups":[...],"fingerprint",
//! "issuer","notBefore","notAfter","certVersion"}`; errors are JSON with a 4xx or 5xx status.
//! Nebula (Go `net/http`) sets `Content-Length` on every answer it writes.
//!
//! One request per pipe connection (`Connection: close`), on a blocking thread: the pipe
//! is opened with [`PIPE_CLIENT_ACCESS`], which tokio's pipe client cannot ask for. Any
//! failure is an error: the caller refuses the connection (fail closed).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::windows::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Semaphore;
use tracing::{info, warn};

/// The access Nebula grants to the group its info pipe is opened to, and nothing more:
/// `FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE`
/// (`pipeClientAccess` in Nebula's `localapi/platform_windows.go`). A client that asks for
/// `GENERIC_READ | GENERIC_WRITE` is refused, since `GENERIC_WRITE` carries the right to
/// create a pipe instance.
pub const PIPE_CLIENT_ACCESS: u32 = 0x0001 | 0x0002 | 0x0080 | 0x0002_0000 | 0x0010_0000;

/// First delay before asking for this PC's identity again, when Nebula is not up yet.
pub const RETRY_MIN: Duration = Duration::from_secs(1);
/// The delay doubles after each failure up to this.
pub const RETRY_MAX: Duration = Duration::from_secs(30);

/// Bound on one request, pipe opening included: a stuck Nebula must not hold a caller.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait between two attempts to open a pipe whose instances are all busy.
const BUSY_RETRY: Duration = Duration::from_millis(50);
/// `ERROR_PIPE_BUSY`: the pipe exists but no instance is free right now.
const ERROR_PIPE_BUSY: i32 = 231;
/// `SECURITY_IDENTIFICATION`: the pipe server may identify the agent's user, not
/// impersonate it. tokio's pipe client set it by default; std's `OpenOptions` does not.
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
/// Bound on an answer, headers and body: an identity is a few hundred bytes.
const MAX_RESPONSE: usize = 64 * 1024;

/// The part of a Nebula certificate the agent uses. Other fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Identity {
    pub name: String,
    /// Nebula addresses of the certificate, as the API writes them.
    #[serde(rename = "vpnAddrs")]
    pub vpn_addrs: Vec<String>,
    pub groups: Vec<String>,
}

impl Identity {
    /// The certificate carries this group.
    pub fn has_group(&self, group: &str) -> bool {
        self.groups.iter().any(|g| g == group)
    }

    /// The first address of `vpn_addrs`, with any `/prefix` suffix removed.
    pub fn vpn_addr(&self) -> Result<IpAddr, NebulaError> {
        let first = self.vpn_addrs.first().ok_or(NebulaError::NoAddress)?;
        let addr = first
            .split_once('/')
            .map_or(first.as_str(), |(addr, _)| addr);
        addr.parse()
            .map_err(|_| NebulaError::Invalid(format!("not an address: {first:?}")))
    }
}

/// Why the `info` API gave no identity.
#[derive(Debug, thiserror::Error)]
pub enum NebulaError {
    #[error("Nebula info API unreachable: {0}")]
    Pipe(#[from] io::Error),
    #[error("no Nebula tunnel for this address")]
    NotFound,
    #[error("Nebula info API answered HTTP {0}")]
    Status(u16),
    #[error("unreadable answer from the Nebula info API: {0}")]
    Invalid(String),
    #[error("Nebula certificate has no usable address")]
    NoAddress,
}

/// The `info` API on its named pipe.
#[derive(Debug, Clone)]
pub struct InfoApi {
    pipe: String,
    /// One exchange at a time, shared by the clones: a blocking thread stuck on a silent
    /// Nebula outlives the timeout, and must not be joined by one more per caller.
    in_flight: Arc<Semaphore>,
}

impl InfoApi {
    /// `pipe` is the full pipe path, such as [`crate::config::DEFAULT_NEBULA_INFO_PIPE`].
    pub fn new(pipe: impl Into<String>) -> Self {
        InfoApi {
            pipe: pipe.into(),
            in_flight: Arc::new(Semaphore::new(1)),
        }
    }

    /// This PC's certificate: `GET /v1/identity`.
    pub async fn own_identity(&self) -> Result<Identity, NebulaError> {
        self.get("/v1/identity").await
    }

    /// The certificate behind a Nebula address: `GET /v1/identity/<ip>`. 404 gives
    /// [`NebulaError::NotFound`].
    pub async fn identity_of(&self, addr: IpAddr) -> Result<Identity, NebulaError> {
        self.get(&format!("/v1/identity/{addr}")).await
    }

    /// This PC's Nebula address. Retries [`InfoApi::own_identity`] with a growing delay
    /// ([`RETRY_MIN`] doubling up to [`RETRY_MAX`]) until it answers with an address: the
    /// agent starts at logon, possibly before Nebula. Logs each failure.
    pub async fn wait_own_addr(&self) -> IpAddr {
        let mut delay = RETRY_MIN;
        loop {
            match self.own_identity().await.and_then(|own| own.vpn_addr()) {
                Ok(addr) => {
                    info!("Nebula address {addr}");
                    return addr;
                }
                Err(err) => warn!("{err}: retrying in {}s", delay.as_secs()),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(RETRY_MAX);
        }
    }

    async fn get(&self, path: &str) -> Result<Identity, NebulaError> {
        let pipe = self.pipe.clone();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let in_flight = Arc::clone(&self.in_flight);
        // A stuck Nebula keeps the blocking thread, and its permit, until it answers or
        // closes the pipe; the caller is released after REQUEST_TIMEOUT all the same.
        let exchange = async move {
            let permit = in_flight.acquire_owned().await.map_err(io::Error::other)?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                exchange(&pipe, &request)
            })
            .await
            .map_err(io::Error::other)?
        };
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))??;
        match answer.status {
            200 => serde_json::from_slice(&answer.body)
                .map_err(|err| NebulaError::Invalid(err.to_string())),
            404 => Err(NebulaError::NotFound),
            status => Err(NebulaError::Status(status)),
        }
    }
}

struct Answer {
    status: u16,
    body: Vec<u8>,
}

/// Sends the request and reads the answer, blocking. The body is read only for a 200.
fn exchange(pipe: &str, request: &str) -> Result<Answer, NebulaError> {
    let mut pipe = open(pipe)?;
    pipe.write_all(request.as_bytes())?;

    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > MAX_RESPONSE || read_some(&mut pipe, &mut buffer)? == 0 {
            return Err(NebulaError::Invalid("incomplete headers".into()));
        }
    };
    let head = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| NebulaError::Invalid("headers are not UTF-8".into()))?;
    let (status, length) = parse_head(head)?;
    if status != 200 {
        return Ok(Answer {
            status,
            body: Vec::new(),
        });
    }
    let length = length.ok_or_else(|| NebulaError::Invalid("no Content-Length".into()))?;
    if length > MAX_RESPONSE {
        return Err(NebulaError::Invalid(format!("body of {length} bytes")));
    }
    let mut body = buffer.split_off(header_end + 4);
    while body.len() < length {
        if read_some(&mut pipe, &mut body)? == 0 {
            return Err(NebulaError::Invalid("truncated body".into()));
        }
    }
    body.truncate(length);
    Ok(Answer { status, body })
}

/// Opens the pipe with [`PIPE_CLIENT_ACCESS`], waiting while all its instances are busy,
/// for [`REQUEST_TIMEOUT`] at most.
fn open(pipe: &str) -> io::Result<File> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    loop {
        match OpenOptions::new()
            .access_mode(PIPE_CLIENT_ACCESS)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(pipe)
        {
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline =>
            {
                std::thread::sleep(BUSY_RETRY);
            }
            result => return result,
        }
    }
}

/// Reads what is there. `File::read` gives 0, not an error, once the server closes its end.
fn read_some(pipe: &mut File, buffer: &mut Vec<u8>) -> io::Result<usize> {
    let mut chunk = [0; 4096];
    let read = pipe.read(&mut chunk)?;
    buffer.extend_from_slice(&chunk[..read]);
    Ok(read)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The status code and the `Content-Length`, if any, of an answer's head.
fn parse_head(head: &str) -> Result<(u16, Option<usize>), NebulaError> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = match status_line.split(' ').collect::<Vec<_>>()[..] {
        [version, code, ..] if version.starts_with("HTTP/1.") => code.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| NebulaError::Invalid(format!("status line {status_line:?}")))?;
    let mut length = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let value = value.trim();
            length = Some(
                value
                    .parse()
                    .map_err(|_| NebulaError::Invalid(format!("Content-Length {value:?}")))?,
            );
        }
    }
    Ok((status, length))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(vpn_addrs: &[&str], groups: &[&str]) -> Identity {
        Identity {
            name: "host".into(),
            vpn_addrs: vpn_addrs.iter().map(|a| a.to_string()).collect(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        }
    }

    // Nebula refuses any other mask, GENERIC_READ (0x8000_0000) and GENERIC_WRITE
    // (0x4000_0000) in particular.
    #[test]
    fn pipe_access_is_exactly_what_nebula_grants() {
        assert_eq!(PIPE_CLIENT_ACCESS, 0x0012_0083);
    }

    #[test]
    fn group_comparison_is_exact() {
        let id = identity(&["10.42.0.2"], &["linux-old", "Linux"]);
        assert!(!id.has_group("linux"));
        assert!(identity(&[], &["laptop", "linux"]).has_group("linux"));
    }

    #[test]
    fn vpn_addr_takes_the_first_and_strips_a_prefix() {
        let addr = identity(&["10.42.0.3/24", "10.43.0.3"], &[])
            .vpn_addr()
            .unwrap();
        assert_eq!(addr, IpAddr::from([10, 42, 0, 3]));
        let addr = identity(&["fd00::3"], &[]).vpn_addr().unwrap();
        assert_eq!(addr, "fd00::3".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn vpn_addr_needs_an_address() {
        assert!(matches!(
            identity(&[], &[]).vpn_addr(),
            Err(NebulaError::NoAddress)
        ));
        assert!(matches!(
            identity(&["nope"], &[]).vpn_addr(),
            Err(NebulaError::Invalid(_))
        ));
    }

    #[test]
    fn head_gives_status_and_length() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ncontent-length: 42";
        assert_eq!(parse_head(head).unwrap(), (200, Some(42)));
        assert_eq!(parse_head("HTTP/1.1 404 Not Found").unwrap(), (404, None));
        assert!(parse_head("SSH-2.0 hello").is_err());
        assert!(parse_head("HTTP/1.1 200 OK\r\nContent-Length: x").is_err());
    }
}
