//! Changes Windows' default audio endpoint, behind a safe API.
//!
//! Windows has no public API for this: every tool goes through the undocumented
//! COM interface `IPolicyConfig`, stable since Windows 10 RS1. Calling it takes
//! `unsafe`, so this is the only crate of the workspace whose lints allow
//! `unsafe_code` (one older `#[allow]` remains in the Linux agent); every
//! `unsafe` block carries a `SAFETY` comment.
//!
//! `src/policy_config.rs` is adapted from com-policy-config 0.6.0 (MIT,
//! Copyright (c) 2020 sidit77) and keeps its copyright and permission notice.
//!
//! The crate is empty on targets other than Windows.

#![cfg(windows)]

mod policy_config;

use std::fmt;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{ERole, eCommunications, eConsole, eMultimedia};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::PCWSTR;

use policy_config::{IPolicyConfig, POLICY_CONFIG_CLIENT};

/// The role a default endpoint is the default for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Console,
    Multimedia,
    Communications,
}

impl From<Role> for ERole {
    fn from(role: Role) -> Self {
        match role {
            Role::Console => eConsole,
            Role::Multimedia => eMultimedia,
            Role::Communications => eCommunications,
        }
    }
}

/// A failed COM call, with its `HRESULT`.
#[derive(Debug)]
pub struct Error(windows::core::Error);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot set the default audio endpoint: {}", self.0)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Self(error)
    }
}

/// Makes `device_id` the default endpoint for `role`.
///
/// `device_id` is the MMDevice endpoint id, as `wasapi::Device::get_id` returns
/// it. Callable from any thread: COM is initialized on it if needed.
pub fn set_default_endpoint(device_id: &str, role: Role) -> Result<(), Error> {
    let _com = Com::init()?;
    // SAFETY: COM is initialized on this thread until `_com` drops, after
    // `config` (locals drop in reverse order).
    let config: IPolicyConfig =
        unsafe { CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }?;
    let id: Vec<u16> = device_id.encode_utf16().chain([0]).collect();
    // SAFETY: `id` is NUL-terminated and outlives the call.
    unsafe { config.set_default_endpoint(PCWSTR(id.as_ptr()), role.into()) }?;
    Ok(())
}

/// COM initialized on the current thread for as long as it lives.
struct Com {
    uninitialize: bool,
}

impl Com {
    fn init() -> Result<Self, Error> {
        // SAFETY: no reserved pointer; every outcome is handled below.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            // The thread is already in a single-threaded apartment, where COM is
            // usable as is, and the call took no reference to release.
            return Ok(Self {
                uninitialize: false,
            });
        }
        // S_OK and S_FALSE (already initialized) both take a reference.
        result.ok()?;
        Ok(Self { uninitialize: true })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: balances the successful CoInitializeEx of `init`, on the same
            // thread since the guard never leaves the function that made it.
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasapi::{DeviceEnumerator, Direction};

    const ROLES: [(Role, wasapi::Role); 3] = [
        (Role::Console, wasapi::Role::Console),
        (Role::Multimedia, wasapi::Role::Multimedia),
        (Role::Communications, wasapi::Role::Communications),
    ];

    fn default_capture_ids() -> Vec<String> {
        wasapi::initialize_mta().ok().unwrap();
        let enumerator = DeviceEnumerator::new().unwrap();
        ROLES
            .iter()
            .map(|(_, role)| {
                let device = enumerator
                    .get_default_device_for_role(Direction::Capture, *role)
                    .unwrap();
                device.get_id().unwrap()
            })
            .collect()
    }

    #[test]
    #[ignore = "calls IPolicyConfig on the machine's real audio devices"]
    fn setting_the_current_default_capture_device_changes_nothing() {
        let before = default_capture_ids();

        for ((role, _), id) in ROLES.iter().zip(&before) {
            set_default_endpoint(id, *role).unwrap();
        }

        assert_eq!(default_capture_ids(), before);
    }
}
