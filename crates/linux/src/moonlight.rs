//! Whether a Moonlight process exists: the connection to Windows lives only while one does.

use std::path::Path;
use std::time::Duration;

use tokio::sync::watch;
use tracing::info;

/// How often `/proc` is scanned.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Whether a process whose name (`/proc/<pid>/comm`) contains `pattern`, without case, runs.
pub fn is_running(proc_dir: &Path, pattern: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let Ok(entries) = std::fs::read_dir(proc_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let is_pid = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()));
        is_pid
            && std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|comm| comm.trim_end().to_lowercase().contains(&pattern))
    })
}

/// Scans `/proc` every [`POLL_INTERVAL`] and reports whether Moonlight runs.
pub fn spawn_watch(pattern: String) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        loop {
            interval.tick().await;
            let running = is_running(Path::new("/proc"), &pattern);
            tx.send_if_modified(|current| {
                if *current == running {
                    return false;
                }
                *current = running;
                info!(
                    "Moonlight {}",
                    if running { "is running" } else { "stopped" }
                );
                true
            });
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_process_by_name() {
        let own = std::fs::read_to_string("/proc/self/comm").unwrap();
        let own = own.trim_end();
        assert!(is_running(Path::new("/proc"), &own.to_uppercase()));
        assert!(!is_running(
            Path::new("/proc"),
            "no-process-is-called-like-this"
        ));
    }
}
