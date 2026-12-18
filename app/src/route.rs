#![allow(non_snake_case)]
//! Switches the Windows default output to an unused digital port while
//! "Automatic Digital Output" boost runs, and restores it afterwards.
//! A recovery file lets a later launch undo the switch after a crash.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::core::{interface, Interface, IUnknown, IUnknown_Vtbl, GUID, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::{
    eConsole, eMultimedia, eRender, ERole, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED,
};

const POLICY_CLASS: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const ROLES: [ERole; 2] = [eConsole, eMultimedia];

// The interface the Windows Sound control panel uses to change the default output.
// Only SetDefaultEndpoint is called; the earlier slots keep the vtable layout.
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn GetMixFormat(&self, a: PCWSTR, b: *mut *mut core::ffi::c_void) -> HRESULT;
    fn GetDeviceFormat(&self, a: PCWSTR, b: i32, c: *mut *mut core::ffi::c_void) -> HRESULT;
    fn ResetDeviceFormat(&self, a: PCWSTR) -> HRESULT;
    fn SetDeviceFormat(&self, a: PCWSTR, b: *mut core::ffi::c_void, c: *mut core::ffi::c_void) -> HRESULT;
    fn GetProcessingPeriod(&self, a: PCWSTR, b: i32, c: *mut i64, d: *mut i64) -> HRESULT;
    fn SetProcessingPeriod(&self, a: PCWSTR, b: *mut i64) -> HRESULT;
    fn GetShareMode(&self, a: PCWSTR, b: *mut core::ffi::c_void) -> HRESULT;
    fn SetShareMode(&self, a: PCWSTR, b: *mut core::ffi::c_void) -> HRESULT;
    fn GetPropertyValue(&self, a: PCWSTR, b: *const core::ffi::c_void, c: *mut core::ffi::c_void) -> HRESULT;
    fn SetPropertyValue(&self, a: PCWSTR, b: *const core::ffi::c_void, c: *mut core::ffi::c_void) -> HRESULT;
    fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
}

struct Policy {
    com: bool,
    devices: Option<IMMDeviceEnumerator>,
    config: Option<IPolicyConfig>,
}

impl Policy {
    fn new() -> Self {
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            let devices = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
            let config = CoCreateInstance::<_, IUnknown>(&POLICY_CLASS, None, CLSCTX_ALL)
                .ok()
                .and_then(|unknown| unknown.cast::<IPolicyConfig>().ok());
            Self { com, devices, config }
        }
    }

    fn default_id(&self, role: ERole) -> String {
        unsafe {
            let Some(devices) = &self.devices else { return String::new() };
            let Ok(device) = devices.GetDefaultAudioEndpoint(eRender, role) else {
                return String::new();
            };
            match device.GetId() {
                Ok(id) => {
                    let s = id.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(id.0 as _));
                    s
                }
                Err(_) => String::new(),
            }
        }
    }

    /// Whether the output exists and is enabled. Device IDs can change, for
    /// example when a USB headset is plugged into another port.
    fn is_active(&self, id: &str) -> bool {
        let Some(devices) = &self.devices else { return false };
        if id.is_empty() {
            return false;
        }
        let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        unsafe {
            devices
                .GetDevice(PCWSTR(wide.as_ptr()))
                .and_then(|d| d.GetState())
                .is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
        }
    }

    fn set_default(&self, id: &str, role: ERole) -> bool {
        let Some(config) = &self.config else { return false };
        let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        unsafe { config.SetDefaultEndpoint(PCWSTR(wide.as_ptr()), role).is_ok() }
    }
}

impl Drop for Policy {
    fn drop(&mut self) {
        self.config = None;
        self.devices = None;
        if self.com {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RecoveryFile {
    source: String,
    previous: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    None,
    Restored,
    Unavailable,
}

pub struct WindowsAudioRoute {
    path: PathBuf,
    lock: Option<File>,
    source: String,
    /// Where to send Windows playback if the saved previous output is gone.
    fallback: String,
}

impl WindowsAudioRoute {
    pub fn new(path: PathBuf) -> Self {
        Self { path, lock: None, source: String::new(), fallback: String::new() }
    }

    pub fn active(&self) -> bool {
        !self.source.is_empty()
    }

    /// The output to restore to when the one saved before boosting no longer exists.
    pub fn set_fallback(&mut self, id: &str) {
        self.fallback = id.to_owned();
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    fn try_lock(&mut self) -> bool {
        if self.lock.is_some() {
            return true;
        }
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        // No sharing: a second Super Booster cannot take the lock while we hold it.
        self.lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(lock_path)
            .ok();
        self.lock.is_some()
    }

    fn unlock(&mut self) {
        self.lock = None;
    }

    pub fn recover(&mut self) -> Recovery {
        if !self.path.exists() {
            return Recovery::None;
        }
        let held = self.lock.is_some();
        if !self.try_lock() {
            return Recovery::Unavailable;
        }
        let restored = !self.path.exists() || self.restore();
        if !held {
            self.unlock();
        }
        if restored { Recovery::Restored } else { Recovery::Unavailable }
    }

    pub fn start(&mut self, source: &str) -> bool {
        if source.is_empty() || !self.try_lock() {
            return false;
        }
        if self.path.exists() && !self.restore() {
            self.unlock();
            return false;
        }
        let policy = Policy::new();
        let previous: Vec<String> = ROLES.iter().map(|&r| policy.default_id(r)).collect();
        if previous.iter().any(String::is_empty) {
            self.unlock();
            return false;
        }
        // Save the previous outputs before changing Windows.
        let data = serde_json::to_vec(&RecoveryFile { source: source.into(), previous: previous.clone() })
            .unwrap_or_default();
        if std::fs::write(&self.path, data).is_err() {
            self.unlock();
            return false;
        }
        self.source = source.to_owned();
        for (i, &role) in ROLES.iter().enumerate() {
            if (previous[i] != source && !policy.set_default(source, role))
                || policy.default_id(role) != source
            {
                drop(policy);
                self.stop();
                return false;
            }
        }
        true
    }

    pub fn stop(&mut self) -> bool {
        if !self.active() {
            return true;
        }
        let restored = self.restore();
        self.source.clear();
        self.unlock();
        restored
    }

    fn restore(&self) -> bool {
        let Ok(text) = std::fs::read(&self.path) else { return false };
        let Ok(rec) = serde_json::from_slice::<RecoveryFile>(&text) else { return false };
        if rec.source.is_empty() || rec.previous.len() != 2 {
            return false;
        }
        let policy = Policy::new();
        let mut restored = true;
        for (i, id) in rec.previous.iter().enumerate() {
            if *id == rec.source {
                continue;
            }
            let current = policy.default_id(ROLES[i]);
            if current.is_empty() {
                restored = false;
            }
            if current != rec.source {
                continue;
            }
            // The saved output is gone (unplugged, or a new ID after a restart). Use the
            // fallback, or leave Windows as it is: never trap the user in a failed restore.
            let id = if policy.is_active(id) {
                id
            } else if self.fallback != rec.source && policy.is_active(&self.fallback) {
                &self.fallback
            } else {
                continue;
            };
            if !policy.set_default(id, ROLES[i]) || policy.default_id(ROLES[i]) != *id {
                restored = false;
            }
        }
        restored && std::fs::remove_file(&self.path).is_ok()
    }
}
