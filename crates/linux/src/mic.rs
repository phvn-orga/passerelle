//! The microphone: `pw-record` runs only while Windows asks for it and Moonlight has the focus.

use std::io;
use std::process::{ExitStatus, Stdio};

use passerelle_proto::MIC_FRAME_BYTES;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout, Command};

/// Records the default microphone in the protocol's format (PCM s16le, 48 kHz, mono) to stdout.
/// `--raw` matters: without it, `pw-record` puts a 24-byte AU header before the samples.
pub const DEFAULT_COMMAND: [&str; 9] = [
    "pw-record",
    "--raw",
    "--format",
    "s16",
    "--rate",
    "48000",
    "--channels",
    "1",
    "-",
];

pub fn default_command() -> Vec<String> {
    DEFAULT_COMMAND.iter().map(|arg| arg.to_string()).collect()
}

/// A running capture command.
pub struct Capture {
    child: Child,
    stdout: ChildStdout,
    buf: Vec<u8>,
}

impl Capture {
    /// Starts the capture command, its output piped.
    ///
    /// The command is killed when the agent dies, however it dies (`PR_SET_PDEATHSIG`). Linux
    /// sends that signal when the *thread* that started the command ends, not the process: call
    /// this from a thread that lives as long as the agent. The agent runs on a current-thread
    /// runtime, so it starts the command from the main thread.
    pub fn start(command: &[String]) -> io::Result<Capture> {
        let (program, args) = command
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut cmd);
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped");
        Ok(Capture {
            child,
            stdout,
            buf: Vec::with_capacity(4 * MIC_FRAME_BYTES),
        })
    }

    /// Process id of the command, while it runs.
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// The next 20 ms frame, exactly [`MIC_FRAME_BYTES`]; `None` once the command closed its
    /// output. Cancel safe: bytes already read stay in the buffer.
    pub async fn next_frame(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.buf.len() >= MIC_FRAME_BYTES {
                return Some(self.buf.drain(..MIC_FRAME_BYTES).collect());
            }
            self.buf.reserve(MIC_FRAME_BYTES);
            match self.stdout.read_buf(&mut self.buf).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    /// Kills the command, unless it already exited, and waits for it: no zombie stays behind.
    pub async fn stop(mut self) -> io::Result<ExitStatus> {
        // Fails only when it already exited, which `wait` reports.
        let _ = self.child.start_kill();
        self.child.wait().await
    }
}

// The one unsafe block of the agent. `pre_exec` is unsafe because its closure runs in the
// child between fork and exec, where only async-signal-safe calls are allowed; this one
// makes two system calls, prctl and getppid, and allocates nothing.
#[allow(unsafe_code)]
fn die_with_parent(cmd: &mut Command) {
    let parent = std::process::id();
    // SAFETY: see above; the closure captures a plain integer only.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) == -1 {
                return Err(io::Error::last_os_error());
            }
            // The agent may have died before prctl: then nobody would send the signal.
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn output_is_cut_into_whole_frames() {
        // 3 frames and a half, written 700 bytes at a time: chunks never match frames.
        let len = 3 * MIC_FRAME_BYTES + MIC_FRAME_BYTES / 2;
        let script = format!(
            "i=0; while [ $i -lt {len} ]; do printf '\\001\\002\\003\\004\\005\\006\\007'; i=$((i+7)); done \
             | dd bs=700 status=none"
        );
        let mut capture = Capture::start(&sh(&script)).unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = capture.next_frame().await {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 3);
        let pattern: Vec<u8> = (1..=7).cycle().take(3 * MIC_FRAME_BYTES).collect();
        assert_eq!(frames.concat(), pattern);
        assert!(capture.stop().await.unwrap().success());
    }

    #[tokio::test]
    async fn stop_kills_and_reaps() {
        let capture = Capture::start(&sh("exec sleep 600")).unwrap();
        let pid = capture.id().unwrap();
        let status = capture.stop().await.unwrap();
        assert!(!status.success());
        // Reaped: not even a zombie is left.
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    /// Checks the real `pw-record` on this machine: it opens the default microphone for a
    /// moment, and keeps nothing.
    #[tokio::test]
    #[ignore = "opens the real microphone"]
    async fn real_pw_record_gives_bare_samples() {
        let mut capture = Capture::start(&default_command()).unwrap();
        let first = capture.next_frame().await.unwrap();
        let mut frames = 1;
        let start = tokio::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(1) {
            capture.next_frame().await.unwrap();
            frames += 1;
        }
        capture.stop().await.unwrap();
        // No AU header (".snd", little or big endian) before the samples.
        assert!(!first.starts_with(b".snd") && !first.starts_with(b"dns."));
        // 50 frames a second, give or take the start-up.
        assert!((40..=60).contains(&frames), "{frames} frames in 1 s");
    }

    #[tokio::test]
    async fn missing_program_fails_to_start() {
        assert!(Capture::start(&["/nonexistent/pw-record".into()]).is_err());
        assert!(Capture::start(&[]).is_err());
    }
}
