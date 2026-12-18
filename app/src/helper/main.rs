//! super_booster_update_helper: installs a verified update after Super Booster closes.
//! A port of the Qt release's C++ helper that keeps its command line and marker files:
//!
//!   helper <pid> <installDir> <installer> <sha256hex> <size> <version> [--background]
//!
//! It runs from the update's temporary folder. It checks that the installer, the
//! installed app and the registered install location all match, writes
//! `update-ready`, waits for the app to exit and for `update-confirm` (or
//! `update-cancel` in background mode), runs the installer silently and reopens the app.
#![windows_subsystem = "windows"]

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, HANDLE, MAX_PATH, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, GetFinalPathNameByHandleW, GetFullPathNameW, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GETFINALPATHNAMEBYHANDLE_FLAGS, VOLUME_NAME_DOS,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
    PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, SW_HIDE};

const APP_EXECUTABLE: &str = "super_booster.exe";
const UNINSTALL_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{2FB21D94-87B2-432C-A6D9-6359C478234D}_is1";
const READ_SHARING: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;
const APP_EXIT_TIMEOUT: Duration = Duration::from_secs(90);
const ERROR_SUCCESS_REBOOT_REQUIRED: u32 = 3010;
const PATH_CAPACITY: usize = 32768;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn path_equals(a: &str, b: &str) -> bool {
    let (a, b): (Vec<u16>, Vec<u16>) = (a.encode_utf16().collect(), b.encode_utf16().collect());
    unsafe { CompareStringOrdinal(&a, &b, true) == CSTR_EQUAL }
}

/// Normalizes a drive-letter path, rejecting anything else (UNC, devices, wildcards).
fn local_path(path: &str) -> String {
    let mut path = path.strip_prefix("\\\\?\\").unwrap_or(path).replace('/', "\\");
    let b = path.as_bytes();
    if b.len() < 3 || b[1] != b':' || b[2] != b'\\' || !b[0].is_ascii_alphabetic() {
        return String::new();
    }
    if path[2..].contains([':', '"', '*', '?', '<', '>', '|', '\r', '\n']) {
        return String::new();
    }
    let mut full = vec![0u16; PATH_CAPACITY];
    let len = unsafe { GetFullPathNameW(&HSTRING::from(path.as_str()), Some(&mut full), None) } as usize;
    if len == 0 || len >= full.len() {
        return String::new();
    }
    path = String::from_utf16_lossy(&full[..len]);
    if path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

fn long_path(path: &str) -> String {
    format!("\\\\?\\{path}")
}

fn directory_of(path: &str) -> String {
    match path.rfind('\\') {
        Some(2) => path[..3].to_owned(),
        Some(i) => path[..i].to_owned(),
        None => String::new(),
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or(path)
}

fn child_path(dir: &str, name: &str) -> String {
    if dir.ends_with('\\') { format!("{dir}{name}") } else { format!("{dir}\\{name}") }
}

fn final_path(file: &File) -> String {
    let mut buf = vec![0u16; PATH_CAPACITY];
    let handle = HANDLE(file.as_raw_handle());
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0)) } as usize;
    if len == 0 || len >= buf.len() {
        return String::new();
    }
    local_path(&String::from_utf16_lossy(&buf[..len]))
}

/// Opens a path without following reparse points, and only if it is the expected kind.
fn open_path(path: &str, access: u32, sharing: u32, directory: bool) -> Option<File> {
    if path.is_empty() {
        return None;
    }
    let flags = FILE_FLAG_OPEN_REPARSE_POINT.0
        | if directory { FILE_FLAG_BACKUP_SEMANTICS.0 } else { FILE_FLAG_SEQUENTIAL_SCAN.0 };
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(sharing)
        .custom_flags(flags)
        .open(long_path(path))
        .ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    let is_reparse = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let is_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    (!is_reparse && is_dir == directory).then_some(file)
}

fn registry_string(name: &str) -> String {
    let mut buf = vec![0u16; PATH_CAPACITY];
    let mut bytes = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(UNINSTALL_KEY),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    }
    .is_ok();
    if !ok || bytes < 2 || bytes % 2 != 0 {
        return String::new();
    }
    let chars = &buf[..bytes as usize / 2 - 1];
    if chars.contains(&0) {
        return String::new();
    }
    String::from_utf16_lossy(chars)
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn process_image(process: HANDLE) -> String {
    let mut buf = vec![0u16; PATH_CAPACITY];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.is_err() {
        return String::new();
    }
    local_path(&String::from_utf16_lossy(&buf[..len as usize]))
}

fn parse_number(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

fn parse_version(v: &str) -> Option<[u64; 3]> {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.len() > 1 && p.starts_with('0') {
            return None;
        }
        out[i] = parse_number(p).filter(|n| *n <= 65535)?;
    }
    Some(out)
}

fn parse_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn candidate_matches(file: &mut File, size: u64, expected: &[u8; 32]) -> bool {
    if file.metadata().map(|m| m.len()).ok() != Some(size) {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 65536];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                hasher.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    let actual: [u8; 32] = hasher.finalize().into();
    total == size && &actual == expected
}

fn write_marker(dir: &str, name: &str, message: &str) -> bool {
    let target = long_path(&child_path(dir, name));
    let temporary = format!("{target}.partial");
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&temporary)
        .and_then(|mut f| std::io::Write::write_all(&mut f, message.as_bytes()))
        .is_ok();
    if written && std::fs::rename(&temporary, &target).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&temporary);
    false
}

fn launch(exe: &str, arguments: &str, cwd: &str, hidden: bool) -> Option<OwnedHandle> {
    let image = if exe.len() < MAX_PATH as usize { exe.to_owned() } else { long_path(exe) };
    let mut command = format!("\"{image}\"");
    if !arguments.is_empty() {
        command.push(' ');
        command.push_str(arguments);
    }
    let mut command = wide(&command);
    let mut startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    if hidden {
        startup.dwFlags = STARTF_USESHOWWINDOW;
        startup.wShowWindow = SW_HIDE.0 as u16;
    }
    let mut child = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            &HSTRING::from(image.as_str()),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            Default::default(),
            None,
            &HSTRING::from(cwd),
            &startup,
            &mut child,
        )
    }
    .is_ok();
    if !ok {
        return None;
    }
    unsafe {
        let _ = CloseHandle(child.hThread);
    }
    Some(OwnedHandle(child.hProcess))
}

/// Some(true) if a super_booster.exe from `app` is running, None if that could not be checked.
fn app_still_running(app: &str) -> Option<bool> {
    unsafe {
        let snapshot = OwnedHandle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?);
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snapshot.0, &mut entry).is_err() {
            return None;
        }
        loop {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if path_equals(&exe, APP_EXECUTABLE) {
                if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, entry.th32ProcessID) {
                    let process = OwnedHandle(process);
                    if let Some(image) = open_path(&process_image(process.0), FILE_READ_ATTRIBUTES.0, READ_SHARING, false) {
                        if path_equals(&final_path(&image), app) {
                            return Some(true);
                        }
                    }
                }
            }
            if let Err(e) = Process32NextW(snapshot.0, &mut entry) {
                return (e.code() == ERROR_NO_MORE_FILES.to_hresult()).then_some(false);
            }
        }
    }
}

fn message_box(text: &str) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("Super Booster update"), MB_OK | MB_ICONWARNING);
    }
}

struct Handoff {
    scratch: String,
    installed_directory: String,
    installed_app: String,
    previous_version: String,
    scratch_lock: Option<File>,
    ready: bool,
    background: bool,
}

impl Handoff {
    fn registered_directory_matches(&self) -> bool {
        open_path(&local_path(&registry_string("InstallLocation")), FILE_READ_ATTRIBUTES.0, READ_SHARING, true)
            .is_some_and(|d| path_equals(&final_path(&d), &self.installed_directory))
    }

    fn reopen(&self) -> bool {
        match app_still_running(&self.installed_app) {
            None => false,
            Some(true) => true,
            Some(false) => {
                let Some(app) = open_path(&self.installed_app, FILE_READ_ATTRIBUTES.0, READ_SHARING, false) else {
                    return false;
                };
                self.registered_directory_matches()
                    && path_equals(&final_path(&app), &self.installed_app)
                    && launch(
                        &self.installed_app,
                        if self.background { "--minimized" } else { "" },
                        &self.installed_directory,
                        self.background,
                    )
                    .is_some()
            }
        }
    }

    fn fail(&self, message: &str, caption: &str, recover: bool) -> u32 {
        if self.scratch_lock.is_some() {
            write_marker(&self.scratch, "update-error.txt", message);
        }
        if self.ready {
            if recover && registry_string("DisplayVersion") == self.previous_version {
                self.reopen();
            }
            if !self.background {
                message_box(caption);
            }
        }
        1
    }
}

fn perform_update(args: &[String], background: bool) -> u32 {
    let mut h = Handoff {
        scratch: String::new(),
        installed_directory: String::new(),
        installed_app: String::new(),
        previous_version: String::new(),
        scratch_lock: None,
        ready: false,
        background,
    };
    let installer = local_path(&args[3]);
    if installer.is_empty() {
        return 1;
    }
    let scratch = directory_of(&installer);
    let helper = std::env::current_exe().map(|p| local_path(&p.display().to_string())).unwrap_or_default();
    let helper_file = open_path(&helper, FILE_READ_ATTRIBUTES.0, READ_SHARING, false);
    // Holding the scratch folder open stops it from being renamed or replaced.
    h.scratch_lock = open_path(&scratch, FILE_READ_ATTRIBUTES.0, FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0, true);
    let (Some(helper_file), Some(lock)) = (helper_file, h.scratch_lock.as_ref()) else { return 1 };
    h.scratch = final_path(lock);
    if h.scratch.is_empty() || !path_equals(&directory_of(&final_path(&helper_file)), &h.scratch) {
        return 1;
    }

    let version = args[6].clone();
    const INVALID: &str = "The staged Super Booster update could not be verified.";
    const INVALID_DETAILS: &str = "The update could not be verified. Download the update again.";
    let pid = parse_number(&args[1]).filter(|p| *p != 0 && *p <= u32::MAX as u64);
    let size = parse_number(&args[5]).filter(|s| *s != 0);
    let expected = parse_digest(&args[4]);
    let target = parse_version(&version);
    let (Some(pid), Some(size), Some(expected), Some(target)) = (pid, size, expected, target) else {
        return h.fail(INVALID, INVALID_DETAILS, false);
    };
    if name_of(&installer) != format!("SuperBooster-{version}-windows-x64-setup.exe") {
        return h.fail(INVALID, INVALID_DETAILS, false);
    }

    let install_folder = open_path(&local_path(&args[2]), FILE_READ_ATTRIBUTES.0, READ_SHARING, true);
    h.installed_directory = install_folder.as_ref().map(final_path).unwrap_or_default();
    if h.installed_directory.is_empty()
        || !h.registered_directory_matches()
        || path_equals(&h.scratch, &h.installed_directory)
    {
        return h.fail(INVALID, INVALID_DETAILS, false);
    }
    h.installed_app = child_path(&h.installed_directory, APP_EXECUTABLE);
    h.previous_version = registry_string("DisplayVersion");
    let parent = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid as u32) }
        .ok()
        .map(OwnedHandle);
    let running_image = parent
        .as_ref()
        .and_then(|p| open_path(&process_image(p.0), FILE_READ_ATTRIBUTES.0, READ_SHARING, false));
    let installed_version = parse_version(&h.previous_version);
    let (Some(parent), Some(running_image), Some(installed_version)) = (parent, running_image, installed_version) else {
        return h.fail(INVALID, INVALID_DETAILS, false);
    };
    if target <= installed_version
        || !path_equals(&final_path(&running_image), &h.installed_app)
        || unsafe { WaitForSingleObject(parent.0, 0) } != WAIT_TIMEOUT
    {
        return h.fail(INVALID, INVALID_DETAILS, false);
    }
    drop((running_image, install_folder, helper_file));

    let candidate = child_path(&h.scratch, name_of(&installer));
    // Keep the verified installer open without write sharing so it cannot change before setup runs.
    let Some(mut verified) = open_path(&candidate, 0x8000_0000 /* GENERIC_READ */, FILE_SHARE_READ.0, false) else {
        return h.fail(INVALID, INVALID_DETAILS, false);
    };
    if !path_equals(&final_path(&verified), &candidate) || !candidate_matches(&mut verified, size, &expected) {
        return h.fail(INVALID, INVALID_DETAILS, false);
    }
    let mut system_dir = vec![0u16; PATH_CAPACITY];
    let len = unsafe { GetSystemDirectoryW(Some(&mut system_dir)) } as usize;
    if len == 0 || len >= system_dir.len() {
        return h.fail(INVALID, INVALID_DETAILS, false);
    }
    let system_dir = String::from_utf16_lossy(&system_dir[..len]);

    if !write_marker(&h.scratch, "update-ready", "ready\n") {
        let m = "The updater could not prepare the installation.";
        return h.fail(m, m, false);
    }
    h.ready = true;
    let cancel_path = child_path(&h.scratch, "update-cancel");
    let started = Instant::now();
    loop {
        let wait_ms = if background { 100 } else { APP_EXIT_TIMEOUT.as_millis() as u32 };
        let result = unsafe { WaitForSingleObject(parent.0, wait_ms) };
        if result == WAIT_OBJECT_0 {
            break;
        }
        if result != WAIT_TIMEOUT || started.elapsed() >= APP_EXIT_TIMEOUT {
            return h.fail(
                "Super Booster did not finish closing.",
                "Super Booster did not finish closing. Close it and try again.",
                false,
            );
        }
        if background {
            let cancel = open_path(&cancel_path, FILE_READ_ATTRIBUTES.0, FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0, false);
            if cancel.is_some_and(|c| path_equals(&final_path(&c), &cancel_path)) {
                return if write_marker(&h.scratch, "update-cancelled", "cancelled\n") { 0 } else { 1 };
            }
        }
    }
    let confirm_path = child_path(&h.scratch, "update-confirm");
    let confirmed = open_path(&confirm_path, FILE_READ_ATTRIBUTES.0, FILE_SHARE_READ.0, false)
        .is_some_and(|c| path_equals(&final_path(&c), &confirm_path));
    if !confirmed {
        write_marker(&h.scratch, "update-error.txt", "The update was not confirmed.");
        return 1;
    }
    if !h.registered_directory_matches() {
        return h.fail(
            "The active Super Booster installation changed.",
            "The active installation changed. Reopen Super Booster and try again.",
            false,
        );
    }
    match app_still_running(&h.installed_app) {
        None => {
            return h.fail(
                "The updater could not check whether Super Booster was closed.",
                "The updater could not check whether Super Booster was closed. Try again.",
                false,
            )
        }
        Some(true) => {
            return h.fail(
                "Another Super Booster window is still running.",
                "Close the other Super Booster window and try the update again.",
                false,
            )
        }
        Some(false) => {}
    }

    let setup_log = child_path(&h.scratch, "setup.log");
    // A fresh log only: an existing file, or any error other than "not found", stops here.
    let log_blocked = match std::fs::symlink_metadata(long_path(&setup_log)) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    if log_blocked {
        return h.fail(
            "The updater could not create a new installation log.",
            "The updater could not prepare its installation log. Download the update again.",
            true,
        );
    }
    if !path_equals(&final_path(&verified), &candidate) {
        return h.fail(
            "The verified installer location changed.",
            "The installer location changed. Download the update again.",
            true,
        );
    }
    let flags = format!(
        "/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /RESTARTEXITCODE=3010 /NOCLOSEAPPLICATIONS \
         /NORESTARTAPPLICATIONS /DIR=\"{}\" /LOG=\"{}\"",
        h.installed_directory, setup_log
    );
    let mut setup_result: u32 = 1;
    let finished = launch(&candidate, &flags, &system_dir, true).is_some_and(|setup| unsafe {
        WaitForSingleObject(setup.0, INFINITE) == WAIT_OBJECT_0 && GetExitCodeProcess(setup.0, &mut setup_result).is_ok()
    });
    if !finished {
        return h.fail(
            "The Super Booster installer could not finish.",
            "The installer could not finish. Try again or run the installer manually.",
            true,
        );
    }
    drop(verified);
    if setup_result == ERROR_SUCCESS_REBOOT_REQUIRED {
        let m = "Restart Windows to finish updating Super Booster.";
        h.fail(m, m, false);
        return ERROR_SUCCESS_REBOOT_REQUIRED;
    }
    if setup_result != 0 || registry_string("DisplayVersion") != version {
        return h.fail(
            "The Super Booster installer did not complete the update.",
            "The installer did not complete the update. Try again or run it manually.",
            true,
        );
    }
    if !h.reopen() {
        return h.fail(
            "The update installed, but Super Booster could not be reopened.",
            "The update installed. Open Super Booster from the Start menu or its installation folder.",
            false,
        );
    }
    if background {
        let _ = std::fs::remove_file(long_path(&candidate));
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let background = args.len() == 8 && args[7] == "--background";
    if background {
        use windows::Win32::System::Diagnostics::Debug::{
            SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX,
        };
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX | SEM_NOGPFAULTERRORBOX);
        }
    }
    let code = if args.len() == 7 || background { perform_update(&args, background) } else { 1 };
    std::process::exit(code as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(local_path("C:/Users/x/./app/"), "C:\\Users\\x\\app");
        assert_eq!(local_path("\\\\server\\share"), "");
        assert_eq!(local_path("C:\\a*b"), "");
        assert_eq!(directory_of("C:\\a\\b.exe"), "C:\\a");
        assert_eq!(directory_of("C:\\b.exe"), "C:\\");
        assert_eq!(name_of("C:\\a\\b.exe"), "b.exe");
    }

    #[test]
    fn versions_and_digests() {
        assert_eq!(parse_version("3.0.1"), Some([3, 0, 1]));
        assert_eq!(parse_version("3.01.1"), None);
        assert_eq!(parse_version("3.0"), None);
        assert_eq!(parse_version("70000.0.0"), None);
        assert!(parse_digest(&"0f".repeat(32)).is_some());
        assert!(parse_digest(&"0F".repeat(32)).is_none());
    }
}
