//! The agent against a fake Windows agent speaking the real protocol on a local socket, and a
//! double of the GNOME extension. Delays run on tokio's virtual clock.
//!
//! Each test names the line of `docs/acceptance.md` it stands for, when there is one.

mod common;

use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use common::*;
use passerelle::agent::State;
use passerelle::session::{self, SessionError};
use passerelle::shell::ShellClipboard;
use passerelle_proto::{
    ClipboardContent, Hello, MAX_CONTENT_LEN, Message, MicDemand, PROTOCOL_VERSION, Role,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;
use tokio::time::{Instant, sleep};
// ---------------------------------------------------------------------------------------------
// Connection

#[tokio::test(start_paused = true)]
async fn hello_names_linux_and_accepts_the_windows_name_without_case() {
    let h = Harness::start().await;
    // accept() checks the agent's Hello: version, role and host name.
    let mut peer = h.windows.accept().await;
    // The connection holds past the 15 s liveness limit as long as Pings are answered.
    peer.quiet_for(Duration::from_secs(40)).await;
}

#[tokio::test(start_paused = true)]
async fn unexpected_windows_name_closes_then_retries() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept_raw().await;
    peer.send(Message::Hello(Hello::new(Role::Windows, "other-pc")))
        .await;
    peer.closed().await;
    let closed_at = Instant::now();
    h.windows.accept_raw().await;
    assert_eq!(closed_at.elapsed(), SECOND);
}

#[tokio::test(start_paused = true)]
async fn hello_with_the_linux_role_closes() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept_raw().await;
    peer.send(Message::Hello(Hello::new(Role::Linux, WINDOWS_NAME)))
        .await;
    peer.closed().await;
}

#[tokio::test(start_paused = true)]
async fn hello_from_another_protocol_version_closes() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept_raw().await;
    let hello = Hello {
        version: PROTOCOL_VERSION + 1,
        ..Hello::new(Role::Windows, WINDOWS_NAME)
    };
    peer.send(Message::Hello(hello)).await;
    peer.closed().await;
}

#[tokio::test(start_paused = true)]
async fn no_hello_within_5_s_closes() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept_raw().await;
    let start = Instant::now();
    peer.closed().await;
    assert_eq!(start.elapsed(), Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn pings_when_idle_and_answers_pings() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    let start = Instant::now();
    assert_eq!(peer.read().await, Some(Message::Ping));
    assert_eq!(start.elapsed(), Duration::from_secs(5));

    peer.send(Message::Ping).await;
    assert_eq!(peer.read().await, Some(Message::Pong));
}

#[tokio::test(start_paused = true)]
async fn silent_peer_is_dropped_after_15_s() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    let start = Instant::now();
    // Read the agent's Pings without answering anything.
    while let Some(message) = peer.read().await {
        assert_eq!(message, Message::Ping);
    }
    assert_eq!(start.elapsed(), Duration::from_secs(15));
}

/// A frame that trickles in over more than 15 s keeps the connection: silence counts in bytes,
/// not in whole frames (a 20 MiB clipboard on slow Wi-Fi).
#[tokio::test(start_paused = true)]
async fn slow_frame_keeps_the_connection() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    let frame = Message::MicDemand(MicDemand {
        active: false,
        process: Some("claude.exe".into()),
    })
    .encode()
    .unwrap();
    // One chunk every 6 s, 36 s in all; the agent's Pings wait unread meanwhile.
    for chunk in frame.chunks(frame.len().div_ceil(6)) {
        peer.writer.write_all(chunk).await.unwrap();
        sleep(Duration::from_secs(6)).await;
    }
    peer.quiet_for(Duration::from_secs(20)).await;
}

/// A frame that stops halfway: the connection closes 15 s after its last byte.
#[tokio::test(start_paused = true)]
async fn frame_stalled_halfway_closes_15_s_after_its_last_byte() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    let frame = Message::MicDemand(MicDemand {
        active: false,
        process: None,
    })
    .encode()
    .unwrap();
    sleep(Duration::from_secs(10)).await;
    peer.writer.write_all(&frame[..6]).await.unwrap();
    let last_byte = Instant::now();
    // No Pong: a frame of ours is half written.
    while let Some(message) = peer.read().await {
        assert_eq!(message, Message::Ping);
    }
    assert_eq!(last_byte.elapsed(), Duration::from_secs(15));
}

#[tokio::test(start_paused = true)]
async fn reconnection_delay_doubles() {
    let h = Harness::start().await;
    // Connections that close before Hello: 1 s, then 2 s, then 4 s between attempts.
    let mut attempts = Vec::new();
    for _ in 0..4 {
        drop(h.windows.accept_raw().await);
        attempts.push(Instant::now());
    }
    let delays: Vec<Duration> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(delays, [SECOND, 2 * SECOND, 4 * SECOND]);
}

#[tokio::test(start_paused = true)]
async fn connected_only_while_moonlight_runs() {
    let h = Harness::start_with(false).await;
    h.windows.no_connection_for(Duration::from_secs(60)).await;

    h.moonlight.send_replace(true);
    let mut peer = h.windows.accept().await;
    peer.quiet_for(SECOND).await;

    h.moonlight.send_replace(false);
    peer.closed().await;
    h.windows.no_connection_for(Duration::from_secs(60)).await;
}

// ---------------------------------------------------------------------------------------------
// Clipboard, Linux to Windows

/// Acceptance 1.
#[tokio::test(start_paused = true)]
async fn entering_sends_the_text_with_lf() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell.copy_text("line 1\r\nline 2\n");
    h.focus(MOONLIGHT).await;
    assert_eq!(
        peer.recv().await,
        Message::ClipboardData(text("line 1\nline 2\n"))
    );
}

/// Acceptance 3.
#[tokio::test(start_paused = true)]
async fn entering_sends_the_image() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    let image = png(4, 3);
    h.shell.copy(ShellClipboard::Png(image.clone()));
    // Moonlight's home window counts as well.
    h.focus(MOONLIGHT_HOME).await;
    assert_eq!(
        peer.recv().await,
        Message::ClipboardData(ClipboardContent::Png(image))
    );
}

/// Acceptance 7: the journal shows a single sending, and never the content.
#[tokio::test(start_paused = true)]
async fn same_content_goes_once_and_never_into_the_logs() {
    capture_logs();
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell.copy_text("content-marker-A");

    h.focus(MOONLIGHT).await;
    assert_eq!(
        peer.recv().await,
        Message::ClipboardData(text("content-marker-A"))
    );
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    peer.send(Message::ClipboardUnchanged).await;
    h.focus(MOONLIGHT).await;
    peer.quiet_for(Duration::from_secs(3)).await;

    let logs = logged();
    assert_eq!(
        logs.matches("clipboard sent (text, 16 bytes)").count(),
        1,
        "{logs}"
    );
    assert!(logs.contains("clipboard not sent: unchanged"), "{logs}");
    assert!(!logs.contains("content-marker"), "{logs}");
}

/// Acceptance 8.
#[tokio::test(start_paused = true)]
async fn secret_is_never_sent() {
    capture_logs();
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell.copy(ShellClipboard::Secret);
    h.focus(MOONLIGHT).await;
    peer.quiet_for(Duration::from_secs(3)).await;
    assert!(logged().contains("clipboard not sent: secret"));
}

/// Acceptance 10.
#[tokio::test(start_paused = true)]
async fn content_over_20_mib_is_not_sent() {
    capture_logs();
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell
        .copy(ShellClipboard::Png(vec![0; MAX_CONTENT_LEN + 1]));
    h.focus(MOONLIGHT).await;
    peer.quiet_for(Duration::from_secs(3)).await;
    assert!(logged().contains("clipboard not sent: too large"));
}

#[tokio::test(start_paused = true)]
async fn empty_clipboard_sends_nothing() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.quiet_for(Duration::from_secs(3)).await;
}

/// Acceptance 12: hovering GNOME's overview without leaving Moonlight.
#[tokio::test(start_paused = true)]
async fn brief_focus_changes_exchange_nothing() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell.copy_text("A");
    h.focus(MOONLIGHT).await;
    assert_eq!(peer.recv().await, Message::ClipboardData(text("A")));

    h.shell.copy_text("B");
    for app in ["", TERMINAL, MOONLIGHT] {
        h.report_focus(app).await;
        sleep(Duration::from_millis(100)).await;
    }
    peer.quiet_for(Duration::from_secs(3)).await;

    // A real departure still counts.
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
}

// ---------------------------------------------------------------------------------------------
// Clipboard, Windows to Linux

/// Acceptance 2.
#[tokio::test(start_paused = true)]
async fn leaving_sets_the_windows_text_without_cr() {
    capture_logs();
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    // LF is the rule on the wire; a CR that slips through does not reach Linux either.
    peer.send(Message::ClipboardData(text("from windows\r\nend")))
        .await;
    peer.quiet_for(SECOND).await;
    assert_eq!(h.shell.written(), [text("from windows\nend")]);
    let logs = logged();
    assert!(
        logs.contains("clipboard received (text, 16 bytes)"),
        "{logs}"
    );
    assert!(!logs.contains("from windows"), "{logs}");
}

/// Acceptance 4.
#[tokio::test(start_paused = true)]
async fn leaving_sets_the_windows_image_decoded_and_encoded_again() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    let mut sent = png(5, 4);
    sent.extend_from_slice(b"bytes after IEND");
    peer.send(Message::ClipboardData(ClipboardContent::Png(sent.clone())))
        .await;
    peer.quiet_for(SECOND).await;

    let written = h.shell.written();
    let [ClipboardContent::Png(set)] = written.as_slice() else {
        panic!("expected one image, got {written:?}");
    };
    assert_ne!(set, &sent);
    let image = image::load_from_memory_with_format(set, image::ImageFormat::Png).unwrap();
    assert_eq!((image.width(), image.height()), (5, 4));
}

#[tokio::test(start_paused = true)]
async fn broken_image_is_ignored_and_the_connection_stays() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    peer.send(Message::ClipboardData(ClipboardContent::Png(
        b"not a png".to_vec(),
    )))
    .await;
    peer.quiet_for(Duration::from_secs(20)).await;
    assert!(h.shell.written().is_empty());
}

/// Acceptance 6: what came from Windows does not go back and overwrite it.
#[tokio::test(start_paused = true)]
async fn windows_content_is_not_sent_back() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    peer.send(Message::ClipboardData(text("A"))).await;
    peer.quiet_for(SECOND).await;
    assert_eq!(h.shell.written(), [text("A")]);

    h.focus(MOONLIGHT).await;
    peer.quiet_for(Duration::from_secs(3)).await;
}

#[tokio::test(start_paused = true)]
async fn answer_arriving_after_returning_to_windows_is_ignored() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    h.focus(MOONLIGHT).await;
    peer.send(Message::ClipboardData(text("late"))).await;
    peer.quiet_for(Duration::from_secs(3)).await;
    assert!(h.shell.written().is_empty());
}

/// Out and back in with a new Linux copy, then out again before the first answer arrives: that
/// answer was read before Windows received the Linux copy, and must not replace it on Linux.
#[tokio::test(start_paused = true)]
async fn answer_older_than_a_push_is_ignored_after_leaving_again() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    h.shell.copy_text("newer on Linux");
    h.focus(MOONLIGHT).await;
    assert_eq!(
        peer.recv().await,
        Message::ClipboardData(text("newer on Linux"))
    );
    h.focus(TERMINAL).await;
    peer.send(Message::ClipboardData(text("older on Windows")))
        .await;
    peer.quiet_for(Duration::from_secs(3)).await;
    assert!(h.shell.written().is_empty());
}

/// Quitting Moonlight while it has the focus, before the focus change is reported.
#[tokio::test(start_paused = true)]
async fn quitting_moonlight_fetches_the_windows_clipboard_first() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.moonlight.send_replace(false);
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    peer.send(Message::ClipboardData(text("from windows")))
        .await;
    peer.closed().await;
    assert_eq!(h.shell.written(), [text("from windows")]);
}

/// A peer that keeps frames coming cannot hold a ClipboardPull open past its 5 s: the biased
/// `select!` never reaches the deadline branch then, so the deadline is also checked after each
/// frame. Real time: an endless stream of ready frames never lets the virtual clock move.
#[test]
fn pull_deadline_holds_against_a_flood_of_frames() {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (focus_tx, focus_rx) = watch::channel(true);
            let (_moonlight_tx, moonlight_rx) = watch::channel(true);
            let mut state = State {
                shell: FakeShell::new(),
                focus: focus_rx,
                moonlight: moonlight_rx,
                last_synced: None,
                hostname: LINUX_NAME.into(),
                peer_name: "payangar-pc".into(),
                mic_command: vec![NO_MIC.into()],
            };
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                focus_tx.send_replace(false);
                std::future::pending::<()>().await;
            });
            let start = Instant::now();
            let result = session::run(PongFlood::new(), &mut state, || {}).await;
            done_tx.send((result, start.elapsed())).unwrap();
        });
    });
    let (result, elapsed) = done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the ClipboardPull stayed open under the flood");
    assert!(
        matches!(result, Err(SessionError::PullTimeout)),
        "{result:?}"
    );
    assert!(elapsed < Duration::from_secs(7), "{elapsed:?}");
}

/// A Windows agent that answers Hello, then floods Pongs once it receives a ClipboardPull.
struct PongFlood {
    to_read: Vec<u8>,
    flooding: bool,
    written: Vec<u8>,
    reader: Option<Waker>,
}

impl PongFlood {
    fn new() -> Self {
        PongFlood {
            to_read: Message::Hello(Hello::new(Role::Windows, WINDOWS_NAME))
                .encode()
                .unwrap(),
            flooding: false,
            written: Vec::new(),
            reader: None,
        }
    }
}

impl AsyncRead for PongFlood {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.to_read.is_empty() {
            let n = self.to_read.len().min(buf.remaining());
            buf.put_slice(&self.to_read[..n]);
            self.to_read.drain(..n);
            return Poll::Ready(Ok(()));
        }
        if !self.flooding {
            self.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let pong = Message::Pong.encode().unwrap();
        while buf.remaining() >= pong.len() {
            buf.put_slice(&pong);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for PongFlood {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.written.extend_from_slice(data);
        let pull = Message::ClipboardPull.encode().unwrap();
        if !self.flooding && self.written.windows(pull.len()).any(|w| w == pull) {
            self.flooding = true;
            if let Some(reader) = self.reader.take() {
                reader.wake();
            }
        }
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn pull_without_answer_within_5_s_closes() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    // The request left during the 10 ms the test waits past the debounce.
    let start = Instant::now();
    peer.closed().await;
    let elapsed = start.elapsed();
    assert!(
        elapsed > Duration::from_millis(4980) && elapsed <= Duration::from_secs(5),
        "{elapsed:?}"
    );
    // The next connection starts with no request pending.
    let mut peer = h.windows.accept().await;
    peer.send(Message::ClipboardData(text("late"))).await;
    peer.closed().await;
    assert!(h.shell.written().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Security: Linux takes content only as the answer to its own request

#[tokio::test(start_paused = true)]
async fn unsolicited_clipboard_data_closes_the_connection() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    peer.send(Message::ClipboardData(text("pushed by Windows")))
        .await;
    peer.closed().await;
    assert!(h.shell.written().is_empty());
}

#[tokio::test(start_paused = true)]
async fn second_answer_to_one_pull_closes_the_connection() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    h.focus(TERMINAL).await;
    assert_eq!(peer.recv().await, Message::ClipboardPull);
    peer.send(Message::ClipboardUnchanged).await;
    peer.send(Message::ClipboardData(text("pushed by Windows")))
        .await;
    peer.closed().await;
    assert!(h.shell.written().is_empty());
}

#[tokio::test(start_paused = true)]
async fn message_meant_for_windows_closes_the_connection() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    peer.send(Message::ClipboardPull).await;
    peer.closed().await;
}

// ---------------------------------------------------------------------------------------------
// Reconnection

/// Acceptance 11: copied on Linux while the connection was down, Moonlight entered before it
/// came back.
#[tokio::test(start_paused = true)]
async fn after_reconnecting_the_clipboard_follows_into_moonlight() {
    let h = Harness::start().await;
    let peer = h.windows.accept().await;
    drop(peer);
    h.shell.copy_text("copied while offline");
    h.focus(MOONLIGHT).await;

    let mut peer = h.windows.accept().await;
    assert_eq!(
        peer.recv().await,
        Message::ClipboardData(text("copied while offline"))
    );
}

#[tokio::test(start_paused = true)]
async fn reconnecting_does_not_send_the_same_content_again() {
    let h = Harness::start().await;
    let mut peer = h.windows.accept().await;
    h.shell.copy_text("A");
    h.focus(MOONLIGHT).await;
    assert_eq!(peer.recv().await, Message::ClipboardData(text("A")));
    drop(peer);

    let mut peer = h.windows.accept().await;
    peer.quiet_for(Duration::from_secs(3)).await;
}
