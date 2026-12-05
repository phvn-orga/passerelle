// The IPolicyConfig interface, adapted from com-policy-config 0.6.0
// (https://github.com/sidit77/com-policy-config) and reduced to the one method
// passerelle calls. Its notice follows.
//
// MIT License
//
// Copyright (c) 2020 sidit77
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use std::ffi::c_void;

use windows::Win32::Media::Audio::ERole;
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR};

/// CLSID of the class that implements `IPolicyConfig`.
pub(crate) const POLICY_CONFIG_CLIENT: GUID =
    GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// The undocumented `IPolicyConfig` interface of Windows 10 and 11.
#[repr(transparent)]
#[derive(Clone)]
pub(crate) struct IPolicyConfig(IUnknown);

impl IPolicyConfig {
    /// Makes `device_id` the default endpoint for `role`.
    ///
    /// # Safety
    ///
    /// `device_id` must point to a NUL-terminated UTF-16 string that stays valid
    /// for the duration of the call.
    pub(crate) unsafe fn set_default_endpoint(
        &self,
        device_id: PCWSTR,
        role: ERole,
    ) -> windows::core::Result<()> {
        // SAFETY: `self` holds a live IPolicyConfig pointer, the slot has the
        // signature of SetDefaultEndpoint, and the caller vouches for `device_id`.
        unsafe { (self.vtable().SetDefaultEndpoint)(self.as_raw(), device_id, role) }.ok()
    }
}

// SAFETY: `IPolicyConfig` is a transparent wrapper over a COM pointer, the IID
// is the interface's, and its vtable is laid out as `IPolicyConfig_Vtbl`.
unsafe impl Interface for IPolicyConfig {
    type Vtable = IPolicyConfig_Vtbl;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}

#[repr(C)]
#[allow(non_snake_case, non_camel_case_types)]
pub(crate) struct IPolicyConfig_Vtbl {
    base__: IUnknown_Vtbl,
    // Methods passerelle never calls, kept as opaque slots so that the offset of
    // SetDefaultEndpoint holds: GetMixFormat, GetDeviceFormat, ResetDeviceFormat,
    // SetDeviceFormat, GetProcessingPeriod, SetProcessingPeriod, GetShareMode,
    // SetShareMode, GetPropertyValue, SetPropertyValue.
    _unused: [usize; 10],
    SetDefaultEndpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
}
