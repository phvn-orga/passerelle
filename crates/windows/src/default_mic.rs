//! Default microphone while a Linux client is connected (issue #18): Claude Code records from
//! Windows' default capture device, which must then be the capture device (VB-Cable's
//! `CABLE Output`), and only then.
//!
//! - The first client connected (`Hello` accepted) records the default capture device of
//!   each role, then makes the capture device the default for all three.
//! - A connection replacing another one changes nothing.
//! - Once no client is connected, each role still on the capture device gets its recorded
//!   device back; a role the user changed meanwhile is left alone.
//! - The record lives in `%LOCALAPPDATA%\passerelle\default-mic.json` until restored, so that
//!   an agent that died while connected restores at its next start. Nothing is switched when
//!   it cannot be saved. A role whose default cannot be read at restore stays in it, for the
//!   next restore.
//! - A missing device is logged once (until found again for the capture device, once per
//!   restore for the recorded ones) and never stops the agent.
//!
//! The rules live in [`DefaultMic`], against the [`DefaultDevices`] trait. The devices are
//! COM: [`spawn`] runs them on a dedicated std thread fed by the server's [`Presence`] events.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, warn};
use wasapi::{DeviceEnumerator, Direction, Role, WasapiError};

/// The roles switched, in the order they are handled.
pub const ROLES: [Role; 3] = [Role::Console, Role::Multimedia, Role::Communications];

/// What the server reports about Linux clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// A client's `Hello` was accepted.
    Connected,
    /// The current session ended and none replaced it: no client any more.
    Disconnected,
}

/// Windows' default capture devices, by endpoint id. [`WasapiDevices`] in the agent, a double
/// in tests.
pub trait DefaultDevices {
    type Error: fmt::Display;
    /// The default capture device of `role`, if there is one.
    fn get(&self, role: Role) -> Result<Option<String>, Self::Error>;
    /// Makes `id` the default capture device of `role`.
    fn set(&self, role: Role, id: &str) -> Result<(), Self::Error>;
    /// The first active capture device whose friendly name contains `name`.
    fn find_capture(&self, name: &str) -> Result<Option<String>, Self::Error>;
}

/// The devices to put back, saved as the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// The capture device made the default.
    pub capture: String,
    pub console: Option<String>,
    pub multimedia: Option<String>,
    pub communications: Option<String>,
}

impl Recorded {
    fn new(capture: String) -> Self {
        Recorded {
            capture,
            console: None,
            multimedia: None,
            communications: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.console.is_none() && self.multimedia.is_none() && self.communications.is_none()
    }

    fn slot(&mut self, role: Role) -> &mut Option<String> {
        match role {
            Role::Console => &mut self.console,
            Role::Multimedia => &mut self.multimedia,
            Role::Communications => &mut self.communications,
        }
    }
}

/// The switching rules, with the record kept both here and in the state file.
pub struct DefaultMic<D> {
    devices: D,
    capture_device: String,
    path: PathBuf,
    recorded: Option<Recorded>,
    /// The capture device was reported missing, and has not been found since.
    capture_missing: bool,
}

impl<D: DefaultDevices> DefaultMic<D> {
    /// Takes over the record a previous run left at `path`, and restores from it: no client
    /// is connected at start. `capture_device` is a substring of the capture device's name.
    pub fn start(devices: D, capture_device: String, path: PathBuf) -> Self {
        let recorded = load(&path);
        let mut mic = DefaultMic {
            devices,
            capture_device,
            path,
            recorded,
            capture_missing: false,
        };
        mic.disconnected();
        mic
    }

    /// A client is connected: switches, unless already switched.
    pub fn connected(&mut self) {
        if self.recorded.is_some() {
            return;
        }
        let name = &self.capture_device;
        let capture = match self.devices.find_capture(name) {
            Ok(Some(id)) => id,
            Ok(None) => {
                if !self.capture_missing {
                    warn!("default microphone not switched: capture device {name} not found");
                    self.capture_missing = true;
                }
                return;
            }
            Err(err) => {
                warn!("default microphone not switched: capture device {name} not read: {err}");
                return;
            }
        };
        self.capture_missing = false;
        // Roles a previous restore could not read, still in the file.
        let mut left = load(&self.path);
        let mut recorded = Recorded::new(capture);
        for role in ROLES {
            match self.devices.get(role) {
                Ok(current) => {
                    let previous = left.as_mut().and_then(|left| {
                        let previous = left.slot(role).take()?;
                        // Still on a capture device since then (the one recorded with it, or
                        // today's): its device is the one left.
                        current
                            .as_deref()
                            .is_some_and(|id| id == recorded.capture || id == left.capture)
                            .then_some(previous)
                    });
                    *recorded.slot(role) = previous.or(current);
                }
                // Switching without knowing what to put back would lose the user's device.
                Err(err) => {
                    warn!("default microphone not switched: default for {role} not read: {err}");
                    return;
                }
            }
        }
        // Saved before switching: an agent that dies in between still restores. Unsaved, a
        // crash would lose the user's devices.
        if let Err(err) = save(&self.path, &recorded) {
            warn!(
                "default microphone not switched: record not saved to {}: {err}",
                self.path.display()
            );
            return;
        }
        let capture = recorded.capture.clone();
        for role in ROLES {
            if recorded.slot(role).as_deref() == Some(capture.as_str()) {
                continue;
            }
            match self.devices.set(role, &capture) {
                Ok(()) => info!("default microphone for {role}: {name}"),
                Err(err) => warn!("default microphone for {role} not switched: {err}"),
            }
        }
        self.recorded = Some(recorded);
    }

    /// No client is connected any more: restores the roles still on the capture device.
    pub fn disconnected(&mut self) {
        let Some(mut recorded) = self.recorded.take() else {
            return;
        };
        let capture = recorded.capture.clone();
        // Roles whose default could not be read or set back: kept in the file for the next
        // restore, so that an unplugged microphone is not forgotten.
        let mut left = Recorded::new(capture.clone());
        // Roles whose device could not be set back, typically unplugged: logged once.
        let mut unset = Vec::new();
        let mut unset_error = None;
        for role in ROLES {
            let Some(previous) = recorded.slot(role).take().filter(|id| *id != capture) else {
                continue;
            };
            match self.devices.get(role) {
                Ok(Some(current)) if current == capture => {
                    match self.devices.set(role, &previous) {
                        Ok(()) => info!("default microphone for {role} restored"),
                        Err(err) => {
                            unset.push(role.to_string());
                            unset_error.get_or_insert(err.to_string());
                            *left.slot(role) = Some(previous);
                        }
                    }
                }
                // Already back: Windows moves the multimedia default along with the console one.
                Ok(Some(current)) if current == previous => {}
                Ok(_) => info!("default microphone for {role} left alone: changed meanwhile"),
                Err(err) => {
                    warn!("default microphone for {role} not restored, kept for later: {err}");
                    *left.slot(role) = Some(previous);
                }
            }
        }
        if let Some(err) = unset_error {
            warn!(
                "default microphone not restored for {} (recorded device missing?): {err}",
                unset.join(", ")
            );
        }
        if left.is_empty() {
            remove(&self.path);
        } else if let Err(err) = save(&self.path, &left) {
            warn!(
                "default microphone record not saved to {}: {err}",
                self.path.display()
            );
        }
    }
}

/// The record at `path`, if any. An unreadable or invalid file is logged and ignored.
fn load(path: &Path) -> Option<Recorded> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                "default microphone record {} not read: {err}",
                path.display()
            );
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(recorded) => Some(recorded),
        Err(err) => {
            // Removed, or it would be reported again at every start.
            warn!(
                "default microphone record {} invalid, removed: {err}",
                path.display()
            );
            remove(path);
            None
        }
    }
}

fn remove(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => warn!(
            "default microphone record {} not removed: {err}",
            path.display()
        ),
    }
}

fn save(path: &Path, recorded: &Recorded) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec(recorded)?)
}

/// `%LOCALAPPDATA%\passerelle\default-mic.json`.
pub fn default_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|dir| Path::new(dir).is_absolute())?;
    Some(
        Path::new(&local)
            .join("passerelle")
            .join("default-mic.json"),
    )
}

/// Starts the thread that applies the rules to the real devices, restoring from the state
/// file first. The server sends it [`Presence`] events; the thread ends once every sender is
/// dropped. Without a thread, the events go nowhere.
pub fn spawn(capture_device: String) -> mpsc::UnboundedSender<Presence> {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let Some(path) = default_path() else {
        warn!("default microphone not switched: LOCALAPPDATA is not set");
        return sender;
    };
    let spawned = thread::Builder::new()
        .name("default-mic".into())
        .spawn(move || {
            if let Err(err) = wasapi::initialize_mta().ok() {
                warn!("default microphone not switched: COM not initialized: {err}");
                return;
            }
            let mut mic = DefaultMic::start(WasapiDevices, capture_device, path);
            while let Some(presence) = receiver.blocking_recv() {
                match presence {
                    Presence::Connected => mic.connected(),
                    Presence::Disconnected => mic.disconnected(),
                }
            }
        });
    if let Err(err) = spawned {
        warn!("default microphone not switched: {err}");
    }
    sender
}

/// The real devices: read through WASAPI, written through `IPolicyConfig`. COM must be
/// initialized on the calling thread.
pub struct WasapiDevices;

#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error(transparent)]
    Read(#[from] WasapiError),
    #[error(transparent)]
    Write(#[from] passerelle_policy_config::Error),
}

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`: no default device for the role.
const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;

impl DefaultDevices for WasapiDevices {
    type Error = DeviceError;

    fn get(&self, role: Role) -> Result<Option<String>, DeviceError> {
        match DeviceEnumerator::new()?.get_default_device_for_role(Direction::Capture, role) {
            Ok(device) => Ok(Some(device.get_id()?)),
            Err(WasapiError::Windows(err)) if err.code().0 == E_NOTFOUND => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn set(&self, role: Role, id: &str) -> Result<(), DeviceError> {
        let role = match role {
            Role::Console => passerelle_policy_config::Role::Console,
            Role::Multimedia => passerelle_policy_config::Role::Multimedia,
            Role::Communications => passerelle_policy_config::Role::Communications,
        };
        Ok(passerelle_policy_config::set_default_endpoint(id, role)?)
    }

    fn find_capture(&self, name: &str) -> Result<Option<String>, DeviceError> {
        match crate::mic::find_capture_device(name)? {
            Some(device) => Ok(Some(device.get_id()?)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tracing::Level;

    use super::*;

    const KLIM: &str = "{klim}";
    const HEADSET: &str = "{headset}";
    const CABLE: &str = "{cable}";

    /// Capture devices by name, and the default of each role.
    #[derive(Default)]
    struct FakeDevices {
        present: RefCell<Vec<(&'static str, &'static str)>>,
        defaults: RefCell<HashMap<Role, String>>,
        sets: RefCell<Vec<(Role, String)>>,
        /// Roles whose default cannot be read.
        unreadable: RefCell<Vec<Role>>,
    }

    impl FakeDevices {
        /// KLIM Talk the default for every role, VB-Cable installed.
        fn usual() -> Self {
            let devices = FakeDevices::default();
            devices.plug("Microphone (KLIM Talk)", KLIM);
            devices.plug("CABLE Output (VB-Audio Virtual Cable)", CABLE);
            for role in ROLES {
                devices.user_sets(role, KLIM);
            }
            devices
        }

        fn plug(&self, name: &'static str, id: &'static str) {
            self.present.borrow_mut().push((name, id));
        }

        fn unplug(&self, id: &str) {
            self.present.borrow_mut().retain(|(_, found)| *found != id);
        }

        /// The user picks a default in Windows' settings.
        fn user_sets(&self, role: Role, id: &str) {
            self.defaults.borrow_mut().insert(role, id.into());
        }

        fn default_of(&self, role: Role) -> Option<String> {
            self.defaults.borrow().get(&role).cloned()
        }

        fn all_defaults(&self) -> Vec<Option<String>> {
            ROLES.iter().map(|role| self.default_of(*role)).collect()
        }

        fn sets(&self) -> usize {
            self.sets.borrow().len()
        }
    }

    impl DefaultDevices for &FakeDevices {
        type Error = String;

        fn get(&self, role: Role) -> Result<Option<String>, String> {
            if self.unreadable.borrow().contains(&role) {
                return Err(format!("default for {role} unreadable"));
            }
            Ok(self.default_of(role))
        }

        fn set(&self, role: Role, id: &str) -> Result<(), String> {
            if !self.present.borrow().iter().any(|(_, found)| *found == id) {
                return Err(format!("device {id} not found"));
            }
            self.sets.borrow_mut().push((role, id.into()));
            self.user_sets(role, id);
            Ok(())
        }

        fn find_capture(&self, name: &str) -> Result<Option<String>, String> {
            Ok(self
                .present
                .borrow()
                .iter()
                .find(|(found, _)| found.contains(name))
                .map(|(_, id)| (*id).to_owned()))
        }
    }

    /// A state file path of its own for each test.
    fn state_path(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "passerelle-default-mic-{test}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("default-mic.json")
    }

    fn all(id: &str) -> Vec<Option<String>> {
        vec![Some(id.to_owned()); 3]
    }

    fn start<'a>(devices: &'a FakeDevices, path: &Path) -> DefaultMic<&'a FakeDevices> {
        DefaultMic::start(devices, "CABLE Output".into(), path.to_owned())
    }

    /// The warnings `f` logs, one per line.
    fn warnings(f: impl FnOnce()) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Logs(Arc<Mutex<Vec<u8>>>);

        impl io::Write for Logs {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(Level::WARN)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        text.lines().map(String::from).collect()
    }

    #[test]
    fn first_client_switches_every_role_and_saves_the_record() {
        let devices = FakeDevices::usual();
        let path = state_path("switch");
        let mut mic = start(&devices, &path);
        mic.connected();
        assert_eq!(devices.all_defaults(), all(CABLE));
        assert_eq!(
            load(&path),
            Some(Recorded {
                capture: CABLE.into(),
                console: Some(KLIM.into()),
                multimedia: Some(KLIM.into()),
                communications: Some(KLIM.into()),
            })
        );
    }

    #[test]
    fn a_replacing_client_changes_nothing() {
        let devices = FakeDevices::usual();
        let path = state_path("replace");
        let mut mic = start(&devices, &path);
        mic.connected();
        // The user picks another device while connected: a new connection keeps the record.
        devices.user_sets(Role::Console, HEADSET);
        let sets = devices.sets();
        mic.connected();
        assert_eq!(devices.sets(), sets);
        assert_eq!(devices.default_of(Role::Console).as_deref(), Some(HEADSET));
        assert_eq!(load(&path).unwrap().console.as_deref(), Some(KLIM));
    }

    #[test]
    fn last_disconnect_restores_and_removes_the_record() {
        let devices = FakeDevices::usual();
        let path = state_path("restore");
        let mut mic = start(&devices, &path);
        mic.connected();
        mic.disconnected();
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
        // Nothing left to restore.
        let sets = devices.sets();
        mic.disconnected();
        assert_eq!(devices.sets(), sets);
    }

    #[test]
    fn a_role_changed_by_the_user_is_left_alone() {
        let devices = FakeDevices::usual();
        devices.plug("Headset", HEADSET);
        let path = state_path("user-choice");
        let mut mic = start(&devices, &path);
        mic.connected();
        devices.user_sets(Role::Communications, HEADSET);
        mic.disconnected();
        assert_eq!(devices.default_of(Role::Console).as_deref(), Some(KLIM));
        assert_eq!(devices.default_of(Role::Multimedia).as_deref(), Some(KLIM));
        assert_eq!(
            devices.default_of(Role::Communications).as_deref(),
            Some(HEADSET)
        );
    }

    #[test]
    fn start_restores_from_the_record_of_a_previous_run() {
        let devices = FakeDevices::usual();
        let path = state_path("start");
        start(&devices, &path).connected();
        // The agent dies while connected: the next one restores at start.
        assert_eq!(devices.all_defaults(), all(CABLE));
        let _mic = start(&devices, &path);
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
    }

    #[test]
    fn start_without_a_record_changes_nothing() {
        let devices = FakeDevices::usual();
        let path = state_path("no-record");
        let _mic = start(&devices, &path);
        assert_eq!(devices.sets(), 0);
    }

    #[test]
    fn an_invalid_record_is_ignored() {
        let devices = FakeDevices::usual();
        let path = state_path("invalid");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let mut mic = start(&devices, &path);
        assert_eq!(devices.sets(), 0);
        // Removed, so that the next start does not report it again.
        assert!(!path.exists());
        mic.connected();
        assert_eq!(devices.all_defaults(), all(CABLE));
    }

    #[test]
    fn missing_capture_device_switches_nothing_until_it_appears() {
        let devices = FakeDevices::usual();
        devices.unplug(CABLE);
        let path = state_path("no-cable");
        let mut mic = start(&devices, &path);
        let logged = warnings(|| {
            mic.connected();
            mic.connected();
        });
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
        mic.disconnected();
        assert_eq!(devices.sets(), 0);
        devices.plug("CABLE Output (VB-Audio Virtual Cable)", CABLE);
        mic.connected();
        assert_eq!(devices.all_defaults(), all(CABLE));
    }

    #[test]
    fn missing_recorded_microphone_is_not_fatal() {
        let devices = FakeDevices::usual();
        let path = state_path("unplugged");
        let mut mic = start(&devices, &path);
        mic.connected();
        devices.unplug(KLIM);
        let logged = warnings(|| mic.disconnected());
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains("Console, Multimedia, Communications"),
            "{logged:?}"
        );
        assert_eq!(devices.all_defaults(), all(CABLE));
        // Kept for later: the microphone is not forgotten.
        assert!(path.exists());
        // Still unplugged at the next client: the record keeps it.
        mic.connected();
        mic.disconnected();
        assert_eq!(devices.all_defaults(), all(CABLE));
        assert!(path.exists());
        // Plugged back: the next disconnection restores it.
        devices.plug("Microphone (KLIM Talk)", KLIM);
        mic.connected();
        mic.disconnected();
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
    }

    #[test]
    fn an_unsaved_record_switches_nothing() {
        let devices = FakeDevices::usual();
        let path = state_path("unsaved");
        // The record's folder is a file: the record cannot be written.
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(dir, "").unwrap();
        let mut mic = start(&devices, &path);
        mic.connected();
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert_eq!(devices.sets(), 0);
        std::fs::remove_file(dir).unwrap();
    }

    #[test]
    fn an_unreadable_role_is_kept_for_the_next_start() {
        let devices = FakeDevices::usual();
        let path = state_path("unreadable-start");
        let mut mic = start(&devices, &path);
        mic.connected();
        devices.unreadable.borrow_mut().push(Role::Communications);
        mic.disconnected();
        assert_eq!(devices.default_of(Role::Console).as_deref(), Some(KLIM));
        assert_eq!(
            devices.default_of(Role::Communications).as_deref(),
            Some(CABLE)
        );
        devices.unreadable.borrow_mut().clear();
        let _mic = start(&devices, &path);
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
    }

    #[test]
    fn an_unreadable_role_is_restored_after_the_next_client() {
        let devices = FakeDevices::usual();
        let path = state_path("unreadable-client");
        let mut mic = start(&devices, &path);
        mic.connected();
        devices.unreadable.borrow_mut().push(Role::Communications);
        mic.disconnected();
        devices.unreadable.borrow_mut().clear();
        // Still on the capture device: the next record keeps the device recorded before.
        mic.connected();
        assert_eq!(devices.all_defaults(), all(CABLE));
        mic.disconnected();
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
    }

    #[test]
    fn a_role_left_on_a_former_capture_device_gets_its_device_back() {
        const FORMER: &str = "{former-cable}";
        let devices = FakeDevices::usual();
        devices.plug("Former cable", FORMER);
        devices.user_sets(Role::Communications, FORMER);
        let path = state_path("former-capture");
        let record = Recorded {
            communications: Some(KLIM.into()),
            ..Recorded::new(FORMER.into())
        };
        save(&path, &record).unwrap();
        // Unreadable at start: the role stays in the record, under the former capture device.
        devices.unreadable.borrow_mut().push(Role::Communications);
        let mut mic = start(&devices, &path);
        devices.unreadable.borrow_mut().clear();
        mic.connected();
        mic.disconnected();
        assert_eq!(devices.all_defaults(), all(KLIM));
        assert!(!path.exists());
    }

    #[test]
    fn a_role_already_on_the_capture_device_is_not_touched() {
        let devices = FakeDevices::usual();
        devices.user_sets(Role::Multimedia, CABLE);
        let path = state_path("already");
        let mut mic = start(&devices, &path);
        mic.connected();
        assert!(
            devices
                .sets
                .borrow()
                .iter()
                .all(|(role, _)| *role != Role::Multimedia)
        );
        mic.disconnected();
        assert_eq!(devices.default_of(Role::Multimedia).as_deref(), Some(CABLE));
        assert_eq!(devices.default_of(Role::Console).as_deref(), Some(KLIM));
    }

    #[test]
    #[ignore = "switches the machine's default microphone to VB-Cable's CABLE Output, then back"]
    fn switches_and_restores_the_real_default_microphone() {
        wasapi::initialize_mta().ok().unwrap();
        let defaults = || -> Vec<Option<String>> {
            ROLES
                .iter()
                .map(|role| WasapiDevices.get(*role).unwrap())
                .collect()
        };
        let capture = WasapiDevices.find_capture("CABLE Output").unwrap().unwrap();
        let before = defaults();
        let mut mic = DefaultMic::start(WasapiDevices, "CABLE Output".into(), state_path("real"));
        mic.connected();
        let during = defaults();
        mic.disconnected();
        assert_eq!(during, all(&capture));
        assert_eq!(defaults(), before);
    }
}
