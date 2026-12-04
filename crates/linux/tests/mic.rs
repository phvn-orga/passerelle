//! The microphone, with doubles of `pw-record`. Real time: the doubles are real processes, and
//! tokio's virtual clock would run ahead while they start. A test binary of its own, so that
//! these processes do not load the machine while the virtual-clock tests of `agent.rs` run.

mod common;

use std::time::Duration;

use common::*;
use passerelle_proto::{MIC_FRAME_BYTES, Message, MicDemand};
use tokio::time::{Instant, sleep};
// ---------------------------------------------------------------------------------------------
// Microphone, with a double of pw-record. Real time: the doubles are real processes, and the
// virtual clock would run ahead while they start.

/// A directory for one double of `pw-record`, removed at the end of the test.
struct Double {
    dir: std::path::PathBuf,
}

impl Double {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("passerelle-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Double { dir }
    }

    /// `sh -c` running `script` after noting its pid in `starts`, one line per start.
    fn command(&self, script: &str) -> Vec<String> {
        let starts = self.dir.join("starts");
        vec![
            "sh".into(),
            "-c".into(),
            format!("echo $$ >> '{}'; {script}", starts.display()),
        ]
    }

    /// Emits silence until killed, 1000 bytes every 10 ms.
    fn endless(&self) -> Vec<String> {
        self.command("while :; do head -c 1000 /dev/zero; sleep 0.01; done")
    }

    /// Pids of the doubles started so far.
    fn starts(&self) -> Vec<u32> {
        std::fs::read_to_string(self.dir.join("starts"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }
}

impl Drop for Double {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether the process runs, zombies excluded.
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
    })
}

/// Whether the process is gone entirely: dead and reaped.
fn reaped(pid: u32) -> bool {
    !std::path::Path::new(&format!("/proc/{pid}")).exists()
}

fn demand(active: bool) -> Message {
    Message::MicDemand(MicDemand {
        active,
        process: active.then(|| "claude.exe".into()),
    })
}

#[tokio::test]
async fn microphone_waits_for_the_focus() {
    capture_logs();
    let double = Double::new("waits-for-focus");
    let h = Harness::start_with_mic(double.endless()).await;
    let mut peer = h.windows.accept().await;
    peer.send(demand(true)).await;
    peer.quiet_for(Duration::from_millis(500)).await;
    assert!(double.starts().is_empty());

    h.focus(MOONLIGHT).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(pcm) if pcm.len() == MIC_FRAME_BYTES));
    assert_eq!(double.starts().len(), 1);
    assert!(logged().contains("microphone: sending started (requested by claude.exe)"));
}

#[tokio::test]
async fn microphone_waits_for_the_demand() {
    let double = Double::new("waits-for-demand");
    let h = Harness::start_with_mic(double.endless()).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    // Sent by Windows right after Hello.
    peer.send(demand(false)).await;
    peer.quiet_for(Duration::from_millis(500)).await;
    assert!(double.starts().is_empty());

    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));
}

#[tokio::test]
async fn microphone_stops_when_the_demand_ends() {
    let double = Double::new("demand-ends");
    let h = Harness::start_with_mic(double.endless()).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));

    peer.send(demand(false)).await;
    assert_eq!(peer.recv_skipping_audio().await, Message::MicStop);
    // MicStop goes out once the command is killed and reaped.
    assert!(reaped(double.starts()[0]));
    peer.quiet_for(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn microphone_stops_when_moonlight_loses_the_focus() {
    let double = Double::new("focus-leaves");
    let h = Harness::start_with_mic(double.endless()).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));

    h.focus(TERMINAL).await;
    assert_eq!(peer.recv_skipping_audio().await, Message::MicStop);
    assert!(reaped(double.starts()[0]));
    assert_eq!(peer.recv().await, Message::ClipboardPull);
}

#[tokio::test]
async fn microphone_stops_when_the_connection_closes() {
    let double = Double::new("connection-closes");
    let h = Harness::start_with_mic(double.endless()).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));
    let pid = double.starts()[0];

    drop(peer);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !reaped(pid) {
        assert!(
            Instant::now() < deadline,
            "the capture outlived the connection"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn capture_that_ends_alone_is_not_restarted_in_a_loop() {
    capture_logs();
    let double = Double::new("ends-alone");
    // Two frames, then the command exits.
    let h = Harness::start_with_mic(double.command("head -c 3840 /dev/zero")).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));
    assert_eq!(peer.recv().await, Message::MicStop);
    peer.quiet_for(SECOND).await;
    assert_eq!(double.starts().len(), 1);
    assert!(reaped(double.starts()[0]));
    assert!(logged().contains("ended on its own"));

    // A new demand starts it again.
    peer.send(demand(false)).await;
    peer.send(demand(true)).await;
    assert!(matches!(peer.recv().await, Message::MicAudio(_)));
    assert_eq!(double.starts().len(), 2);
}

#[tokio::test]
async fn capture_that_cannot_start_sends_mic_stop_once() {
    capture_logs();
    let h = Harness::start_with_mic(vec![NO_MIC.into()]).await;
    let mut peer = h.windows.accept().await;
    h.focus(MOONLIGHT).await;
    peer.send(demand(true)).await;
    assert_eq!(peer.recv().await, Message::MicStop);
    peer.quiet_for(SECOND).await;
    assert!(logged().contains("microphone: cannot start /nonexistent/pw-record"));
}

/// The capture command started by a process that is then killed with SIGKILL: run in a child
/// process by `capture_dies_with_the_agent`.
#[test]
#[ignore = "run by capture_dies_with_the_agent in a child process"]
fn capture_stub() {
    let Some(pid_file) = std::env::var_os("PASSERELLE_STUB_PID_FILE") else {
        return;
    };
    let pid_file = std::path::PathBuf::from(pid_file);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let command = vec![
            "sh".to_string(),
            "-c".into(),
            format!("echo $$ > '{}'; exec sleep 600", pid_file.display()),
        ];
        let _capture = passerelle::mic::Capture::start(&command).unwrap();
        std::future::pending::<()>().await;
    });
}

#[test]
fn capture_dies_with_the_agent() {
    let double = Double::new("agent-killed");
    let pid_file = double.dir.join("pid");
    let mut stub = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["capture_stub", "--exact", "--ignored", "--test-threads=1"])
        .env("PASSERELLE_STUB_PID_FILE", &pid_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let wait_until = |condition: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !condition() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    let read_pid = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
    };
    assert!(
        wait_until(&|| read_pid().is_some()),
        "the stub did not start"
    );
    let pid = read_pid().unwrap();
    assert!(alive(pid));

    stub.kill().unwrap(); // SIGKILL
    stub.wait().unwrap();
    if !wait_until(&|| !alive(pid)) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
        panic!("the capture command outlived the agent killed with SIGKILL");
    }
}
