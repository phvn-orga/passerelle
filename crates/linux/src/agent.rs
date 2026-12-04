//! Keeps one connection to the Windows agent open while Moonlight runs.

use std::future::pending;
use std::time::Duration;

use passerelle_proto::Fingerprint;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::config::Config;
use crate::session::{self, SessionError};
use crate::shell::Shell;

/// First delay before connecting again after a failure.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// The delay doubles after each failure up to this.
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Longest wait for the TCP connection itself.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// What outlives one connection.
pub struct State<S> {
    pub shell: S,
    /// Moonlight has the focus (debounced).
    pub focus: watch::Receiver<bool>,
    /// A Moonlight process runs.
    pub moonlight: watch::Receiver<bool>,
    /// Fingerprint of the last content synchronized in either direction.
    pub last_synced: Option<Fingerprint>,
    /// This machine's name, sent in `Hello`.
    pub hostname: String,
    /// Name the Windows agent must announce.
    pub peer_name: String,
    /// Command that records the microphone to its stdout (see [`crate::mic`]).
    pub mic_command: Vec<String>,
}

/// Delay before the next connection: 1 s, 2 s, 4 s... up to 30 s.
#[derive(Debug)]
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff { next: BACKOFF_MIN }
    }
}

impl Backoff {
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(BACKOFF_MAX);
        delay
    }

    pub fn reset(&mut self) {
        self.next = BACKOFF_MIN;
    }
}

/// Runs the agent: never returns.
pub async fn run<S: Shell>(
    config: Config,
    hostname: String,
    shell: S,
    focus: watch::Receiver<bool>,
    moonlight: watch::Receiver<bool>,
    mic_command: Vec<String>,
) {
    let mut state = State {
        shell,
        focus,
        moonlight,
        last_synced: None,
        hostname,
        peer_name: config.peer_name.clone(),
        mic_command,
    };
    let mut backoff = Backoff::default();
    loop {
        wait_for(&mut state.moonlight, true).await;
        info!(
            "connecting to the Windows agent at {}:{}",
            config.peer, config.port
        );
        let result = match timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((config.peer.as_str(), config.port)),
        )
        .await
        {
            Err(_) => Err(SessionError::ConnectTimeout(CONNECT_TIMEOUT)),
            Ok(Err(err)) => Err(SessionError::Connect(err)),
            Ok(Ok(stream)) => {
                // Small control messages must not wait for Nagle's algorithm.
                let _ = stream.set_nodelay(true);
                session::run(stream, &mut state, || backoff.reset()).await
            }
        };
        match result {
            Ok(()) => info!("Moonlight stopped: connection closed"),
            Err(err) => {
                let delay = backoff.next_delay();
                warn!(
                    "connection to the Windows agent: {err}; next attempt in {} s",
                    delay.as_secs()
                );
                tokio::select! {
                    () = sleep(delay) => {}
                    () = wait_for(&mut state.moonlight, false) => {
                        info!("Moonlight stopped");
                    }
                }
            }
        }
    }
}

async fn wait_for(rx: &mut watch::Receiver<bool>, value: bool) {
    if rx.wait_for(|current| *current == value).await.is_err() {
        pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_30_s_and_resets() {
        let mut backoff = Backoff::default();
        let delays: Vec<u64> = (0..7).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
        backoff.reset();
        assert_eq!(backoff.next_delay(), BACKOFF_MIN);
    }
}
