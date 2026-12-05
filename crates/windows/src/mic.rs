//! Microphone demand, as described in `docs/design.md`, section "Microphone": every 200 ms,
//! the audio sessions of the capture device (VB-Cable's `CABLE Output`) tell whether an
//! allowed program records on it.
//!
//! WASAPI is COM, and COM is per thread: the watch runs on a dedicated std thread, in the
//! multithreaded apartment, and publishes the demand through a `tokio::sync::watch` channel.
//! A missing device never stops the agent: it is logged once, the demand stays inactive, and
//! the next poll looks for it again.

use std::thread;
use std::time::Duration;

use passerelle_proto::MicDemand;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::watch;
use tracing::{info, warn};
use wasapi::{Device, DeviceEnumerator, Direction, SessionState};

/// Time between two looks at the capture device's sessions.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Starts watching the sessions of the capture device whose friendly name contains
/// `capture_device`. The receiver starts inactive and changes only when the demand does.
/// The thread ends once every receiver is dropped.
pub fn spawn_watch(capture_device: String, allowlist: Vec<String>) -> watch::Receiver<MicDemand> {
    let (sender, receiver) = watch::channel(inactive());
    let spawned = thread::Builder::new()
        .name("mic-demand".into())
        .spawn(move || watch_loop(&capture_device, &allowlist, &sender));
    if let Err(err) = spawned {
        warn!("microphone demand not watched: {err}");
    }
    receiver
}

/// The demand for the sessions seen, each one a process name and whether it records: the
/// first allowed process (case-insensitive) that records, or inactive.
pub fn decide(sessions: &[(String, bool)], allowlist: &[String]) -> MicDemand {
    sessions
        .iter()
        .find(|(name, active)| {
            *active
                && allowlist
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
        })
        .map_or_else(inactive, |(name, _)| MicDemand {
            active: true,
            process: Some(name.clone()),
        })
}

fn inactive() -> MicDemand {
    MicDemand {
        active: false,
        process: None,
    }
}

/// Outcome of one look at the device, logged only when it changes.
#[derive(Debug, PartialEq, Eq)]
enum Status {
    Watched,
    Missing,
    Failed(String),
}

fn watch_loop(capture_device: &str, allowlist: &[String], sender: &watch::Sender<MicDemand>) {
    if let Err(err) = wasapi::initialize_mta().ok() {
        warn!("microphone demand not watched: COM not initialized: {err}");
        return;
    }
    let mut last_status = None;
    while !sender.is_closed() {
        // Sessions that cannot be seen are no demand: Linux never sends audio on a guess.
        let (status, demand) = match sessions(capture_device) {
            Ok(Some(sessions)) => (Status::Watched, decide(&sessions, allowlist)),
            Ok(None) => (Status::Missing, inactive()),
            Err(err) => (Status::Failed(err.to_string()), inactive()),
        };
        if last_status.as_ref() != Some(&status) {
            match &status {
                Status::Watched => info!("capture device {capture_device} watched"),
                Status::Missing => warn!("capture device {capture_device} not found"),
                Status::Failed(err) => warn!("capture device {capture_device} not read: {err}"),
            }
            last_status = Some(status);
        }
        sender.send_if_modified(|current| {
            // Only the state is a change (protocol.md): with several allowed processes
            // recording, the session order may vary and must not resend the demand.
            if current.active == demand.active {
                return false;
            }
            match &demand.process {
                Some(process) => info!("mic demand: {process} recording"),
                None => info!("mic demand ended"),
            }
            *current = demand;
            true
        });
        thread::sleep(POLL_INTERVAL);
    }
}

/// The sessions of the capture device, as (process name, records), or `None` when no active
/// capture device matches. Names are resolved only when a session records: a process
/// snapshot is not free, and the decision needs no name otherwise.
fn sessions(capture_device: &str) -> Result<Option<Vec<(String, bool)>>, wasapi::WasapiError> {
    let Some(device) = find_capture_device(capture_device)? else {
        return Ok(None);
    };
    let enumerator = device
        .get_iaudiosessionmanager()?
        .get_audiosessionenumerator()?;
    let mut recording = Vec::new();
    for session in &enumerator {
        // A session that cannot be read is skipped: it does not cancel the demand of another.
        if let Ok(session) = session
            && session.get_state().ok() == Some(SessionState::Active)
            && let Ok(pid) = session.get_process_id()
        {
            recording.push(Pid::from_u32(pid));
        }
    }
    if recording.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // `System::new` cannot fail on Windows; were it to, no name means no demand.
    let Ok(mut system) = System::new() else {
        return Ok(Some(Vec::new()));
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&recording),
        true,
        ProcessRefreshKind::nothing(),
    );
    Ok(Some(
        recording
            .iter()
            .filter_map(|pid| system.process(*pid))
            .map(|process| (process.name().to_string_lossy().into_owned(), true))
            .collect(),
    ))
}

/// The first active capture endpoint whose friendly name contains `name`.
pub(crate) fn find_capture_device(name: &str) -> Result<Option<Device>, wasapi::WasapiError> {
    let devices = DeviceEnumerator::new()?.get_device_collection(Direction::Capture)?;
    for device in &devices {
        // An endpoint that cannot be read (removed meanwhile) is not the one looked for.
        if let Ok(device) = device
            && device
                .get_friendlyname()
                .is_ok_and(|found| found.contains(name))
        {
            return Ok(Some(device));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowlist() -> Vec<String> {
        vec!["claude.exe".into()]
    }

    fn session(name: &str, active: bool) -> (String, bool) {
        (name.into(), active)
    }

    fn recording(name: &str) -> MicDemand {
        MicDemand {
            active: true,
            process: Some(name.into()),
        }
    }

    #[test]
    fn allowed_process_recording_is_a_demand() {
        let sessions = [session("claude.exe", true)];
        assert_eq!(decide(&sessions, &allowlist()), recording("claude.exe"));
    }

    #[test]
    fn allowed_process_not_recording_is_no_demand() {
        let sessions = [session("claude.exe", false)];
        assert_eq!(decide(&sessions, &allowlist()), inactive());
    }

    #[test]
    fn process_not_allowed_is_no_demand() {
        let sessions = [session("Discord.exe", true)];
        assert_eq!(decide(&sessions, &allowlist()), inactive());
    }

    #[test]
    fn no_session_is_no_demand() {
        assert_eq!(decide(&[], &allowlist()), inactive());
    }

    #[test]
    fn names_compare_case_insensitively() {
        let sessions = [session("Claude.EXE", true)];
        assert_eq!(decide(&sessions, &allowlist()), recording("Claude.EXE"));
    }

    #[test]
    fn the_first_allowed_recording_process_is_reported() {
        let allowlist = vec!["claude.exe".into(), "other.exe".into()];
        let sessions = [
            session("Discord.exe", true),
            session("claude.exe", false),
            session("other.exe", true),
            session("claude.exe", true),
        ];
        assert_eq!(decide(&sessions, &allowlist), recording("other.exe"));
    }
}
