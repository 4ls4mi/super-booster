//! Installs and removes the Super Booster mic effect: an audio effect that the
//! Windows audio engine runs on each microphone, which adds the soundboard to
//! the voice. Setting it up writes to protected parts of the registry and
//! Program Files, so it runs in a second copy of the app started with
//! administrator rights (one Windows prompt). No driver and no restart.
//!
//! What install does, all undone by remove:
//! 1. copies `super_booster_mic_effect.dll` to Program Files;
//! 2. registers it as a COM class and as an audio processing object;
//! 3. adds it to every active microphone's effect list and switches on
//!    Windows "Audio enhancements" for that microphone if it was off;
//! 4. restarts the Windows audio service so the effect loads (a second of silence).

use std::path::{Path, PathBuf};
use std::process::Command;

use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

pub const CLSID: &str = "{F7B3F5D8-15A0-4FE6-A464-0BEB06561A28}";
pub const DLL_NAME: &str = "super_booster_mic_effect.dll";
const IID_AUDIO_PROCESSING_OBJECT: &str = "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}";
const STATE_KEY: &str = r"SOFTWARE\Super Booster\Mic Effect";
const CAPTURE_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture";
const FX_PREFIX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d}";
/// "Audio enhancements" switch: 1 turns every effect on the device off.
const DISABLE_SYSFX: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";
const LOG_DIR: &str = r"C:\ProgramData\Super Booster";

/// Where in a microphone's effect chain the effect goes: a comma-separated
/// list such as `sfx1,modes`. Single forms hold one effect, list forms several.
#[derive(Clone, Debug)]
struct Plan {
    /// (FX property id, list form).
    slots: Vec<(u32, bool)>,
    /// Also declare the processing modes the effect runs in (Windows 8.1+).
    modes: bool,
}

/// Default, communications, speech and raw recording.
const ALL_MODES: [&str; 4] = [
    "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}",
    "{98951333-B9CD-48B1-A0A3-FF40682D73F7}",
    "{FC1CFC9B-B9D6-4CFA-B5E0-4BB2166878B2}",
    "{9E90EA20-B493-4FD1-A1A8-7E1361A956CF}",
];
const MODES_PREFIX: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b}";
/// The legacy pre-mix slot: the one Windows 11 24H2 loads for microphones that
/// also use Microsoft's Voice Clarity effect pack (the newer slots are ignored there).
const DEFAULT_PLAN: &str = "lfx";

impl Plan {
    fn parse(text: &str) -> Option<Plan> {
        let mut plan = Plan { slots: Vec::new(), modes: false };
        for token in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            match token {
                "lfx" => plan.slots.push((1, false)),
                "gfx" => plan.slots.push((2, false)),
                "sfx1" => plan.slots.push((5, false)),
                "mfx1" => plan.slots.push((6, false)),
                "efx1" => plan.slots.push((7, false)),
                "sfx" => plan.slots.push((13, true)),
                "mfx" => plan.slots.push((14, true)),
                "efx" => plan.slots.push((15, true)),
                "modes" => plan.modes = true,
                _ => return None,
            }
        }
        (!plan.slots.is_empty()).then_some(plan)
    }
}

/// The FX property whose processing-mode list goes with a slot, if any.
fn modes_pid(slot: u32) -> Option<u32> {
    match slot {
        5 | 13 => Some(5),
        6 | 14 => Some(6),
        7 | 15 => Some(7),
        _ => None,
    }
}
fn hklm() -> RegKey {
    RegKey::predef(HKEY_LOCAL_MACHINE)
}

/// True when the effect is set up on at least one microphone.
pub fn is_installed() -> bool {
    let Ok(state) = hklm().open_subkey_with_flags(STATE_KEY, KEY_READ) else { return false };
    let path: String = state.get_value("Path").unwrap_or_default();
    let endpoints = state
        .open_subkey_with_flags("Endpoints", KEY_READ)
        .map(|k| k.enum_keys().count())
        .unwrap_or(0);
    !path.is_empty() && Path::new(&path).is_file() && endpoints > 0
}

// ----- Asking for administrator rights ----------------------------------------------

/// Runs `super_booster.exe --mic-effect <action>` with administrator rights and
/// waits for it. Blocks: call it off the UI thread.
pub fn run_elevated(action: &str) -> Result<(), String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let result_file = std::env::temp_dir().join(format!("super-booster-mic-effect-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&result_file);
    let params = format!("--mic-effect {action} \"{}\"", result_file.display());
    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(params);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if ShellExecuteExW(&mut info).is_err() {
            return Err("Windows did not get permission to set up the mic effect.".into());
        }
        if info.hProcess.is_invalid() {
            return Err("The setup did not start.".into());
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        let message = std::fs::read_to_string(&result_file).unwrap_or_default();
        let _ = std::fs::remove_file(&result_file);
        if code == 0 {
            Ok(())
        } else if message.trim().is_empty() {
            Err(format!("The mic effect setup failed (code {code})."))
        } else {
            Err(message.trim().to_string())
        }
    }
}

// ----- The administrator side -----------------------------------------------------

/// Entry point for `super_booster.exe --mic-effect install|remove <result-file> [plan]`.
pub fn elevated_main(args: &[String]) -> i32 {
    let action = args.first().map(String::as_str).unwrap_or_default();
    let result_file = args.get(1).map(PathBuf::from);
    let plan = Plan::parse(args.get(2).map(String::as_str).unwrap_or(DEFAULT_PLAN));
    let result = match (action, plan) {
        (_, None) => Err("Unknown effect placement.".to_string()),
        ("install", Some(plan)) => install(&plan),
        ("remove", _) => remove(),
        _ => Err(format!("Unknown action {action:?}")),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            if let Some(path) = result_file {
                let _ = std::fs::write(path, &message);
            }
            1
        }
    }
}

fn program_files_dir() -> PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("Super Booster").join("Mic Effect")
}

fn run_quiet(program: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn restart_audio_service() {
    // Stopping the service also ends the audio engine process, which loads
    // effects again when it starts.
    // The endpoint builder caches each device's effect settings, so restart it too.
    run_quiet("net", &["stop", "audioendpointbuilder", "/y"]);
    run_quiet("net", &["stop", "audiosrv", "/y"]);
    for service in ["audioendpointbuilder", "audiosrv"] {
        if !run_quiet("net", &["start", service]) {
            std::thread::sleep(std::time::Duration::from_secs(1));
            run_quiet("net", &["start", service]);
        }
    }
}

fn reg_err(what: &str) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("Could not {what} ({e}).")
}

fn install(plan: &Plan) -> Result<(), String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .ok_or("Could not find the app folder.")?;
    let source = exe_dir.join(DLL_NAME);
    if !source.is_file() {
        return Err(format!("{DLL_NAME} is missing from the app folder. Reinstall Super Booster."));
    }

    // 1. Copy the effect where the audio engine (Local Service) can read it.
    // A loaded copy cannot be overwritten, but it can be renamed out of the way.
    let dir = program_files_dir();
    std::fs::create_dir_all(&dir).map_err(reg_err("create the mic effect folder"))?;
    let target = dir.join(DLL_NAME);
    if target.is_file() {
        let old = dir.join(format!("{DLL_NAME}.{}.old", std::process::id()));
        let _ = std::fs::rename(&target, &old);
    }
    std::fs::copy(&source, &target).map_err(reg_err("copy the mic effect"))?;
    let target_text = target.display().to_string();

    // A log the effect may write to (it runs as Local Service).
    if std::fs::create_dir_all(LOG_DIR).is_ok() {
        run_quiet("icacls", &[LOG_DIR, "/grant", "*S-1-5-19:(OI)(CI)M"]);
    }

    // 2. Register the class and the effect.
    let root = hklm();
    let (class, _) = root
        .create_subkey(format!(r"SOFTWARE\Classes\CLSID\{CLSID}"))
        .map_err(reg_err("register the mic effect"))?;
    class.set_value("", &"Super Booster Mic Effect").map_err(reg_err("register the mic effect"))?;
    let (server, _) = class.create_subkey("InprocServer32").map_err(reg_err("register the mic effect"))?;
    server.set_value("", &target_text).map_err(reg_err("register the mic effect"))?;
    server.set_value("ThreadingModel", &"Both").map_err(reg_err("register the mic effect"))?;

    let (apo, _) = root
        .create_subkey(format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{CLSID}"))
        .map_err(reg_err("register the mic effect"))?;
    let strings = [
        ("FriendlyName", "Super Booster Mic Effect"),
        ("Copyright", "Copyright (c) Super Booster"),
        ("APOInterface0", IID_AUDIO_PROCESSING_OBJECT),
    ];
    for (name, value) in strings {
        apo.set_value(name, &value).map_err(reg_err("register the mic effect"))?;
    }
    let numbers: [(&str, u32); 9] = [
        ("MajorVersion", 1),
        ("MinorVersion", 0),
        ("Flags", 0x0E), // APO_FLAG_DEFAULT
        ("MinInputConnections", 1),
        ("MaxInputConnections", 1),
        ("MinOutputConnections", 1),
        ("MaxOutputConnections", 1),
        ("MaxInstances", u32::MAX),
        ("NumAPOInterfaces", 1),
    ];
    for (name, value) in numbers {
        apo.set_value(name, &value).map_err(reg_err("register the mic effect"))?;
    }

    // 3. Add it to each active microphone.
    let (state, _) = root.create_subkey(STATE_KEY).map_err(reg_err("save the mic effect state"))?;
    state.set_value("Path", &target_text).map_err(reg_err("save the mic effect state"))?;
    let (saved, _) = state.create_subkey("Endpoints").map_err(reg_err("save the mic effect state"))?;
    let capture = root.open_subkey_with_flags(CAPTURE_KEY, KEY_READ).map_err(reg_err("read the microphones"))?;
    let mut added = 0;
    let mut errors = Vec::new();
    for guid in capture.enum_keys().flatten() {
        let Ok(device) = capture.open_subkey_with_flags(&guid, KEY_READ) else { continue };
        let device_state: u32 = device.get_value("DeviceState").unwrap_or(0);
        if device_state != 1 {
            continue; // only microphones that are plugged in and enabled
        }
        match add_to_endpoint(&guid, plan, &saved) {
            Ok(()) => added += 1,
            Err(e) => errors.push(e),
        }
    }
    if added == 0 {
        return Err(if errors.is_empty() { "No microphone found.".to_string() } else { errors.join(" ") });
    }

    // 4. Load it, then make sure every changed microphone still records. If one
    // does not, undo everything: a broken effect must never cost the user their mic.
    restart_audio_service();
    let touched: Vec<String> = saved.enum_keys().flatten().collect();
    if let Some(guid) = touched.iter().find(|g| !recording_works(g)) {
        let name = device_name(guid);
        let _ = remove();
        return Err(format!(
            "Windows could not record from {name} with the mic effect, so it was removed again. Your microphones work as before."
        ));
    }    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|e| e == "old") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

fn add_to_endpoint(guid: &str, plan: &Plan, saved: &RegKey) -> Result<(), String> {
    let path = format!(r"{CAPTURE_KEY}\{guid}\FxProperties");
    let root = hklm();
    // Administrators may only read and set values here (not create keys).
    let fx = root
        .open_subkey_with_flags(&path, KEY_QUERY_VALUE | KEY_SET_VALUE)
        .map_err(reg_err("change a microphone's effects"))?;
    let (record, _) = saved.create_subkey(guid).map_err(reg_err("save the mic effect state"))?;
    let change = reg_err("change a microphone's effects");

    for &(pid, list_form) in &plan.slots {
        let name = format!("{FX_PREFIX},{pid}");
        backup(&fx, &record, &name)?;
        if list_form {
            let mut list: Vec<String> = fx.get_value(&name).unwrap_or_default();
            if list.is_empty() {
                // Keep an effect the device already had in the single form.
                let single = format!("{FX_PREFIX},{}", pid - 8);
                if let Ok(existing) = fx.get_value::<String, _>(&single) {
                    if !existing.is_empty() && !existing.eq_ignore_ascii_case(CLSID) {
                        list.push(existing);
                    }
                }
            }
            if !list.iter().any(|c| c.eq_ignore_ascii_case(CLSID)) {
                list.push(CLSID.to_string()); // last: after the device's own noise filters
            }
            fx.set_value(&name, &list).map_err(&change)?;
        } else {
            let existing: String = fx.get_value(&name).unwrap_or_default();
            if !existing.is_empty() && !existing.eq_ignore_ascii_case(CLSID) {
                return Err("A microphone already has its own effect in that place.".into());
            }
            fx.set_value(&name, &CLSID).map_err(&change)?;
        }
        if let Some(mpid) = modes_pid(pid).filter(|_| plan.modes) {
            let name = format!("{MODES_PREFIX},{mpid}");
            backup(&fx, &record, &name)?;
            let mut modes: Vec<String> = fx.get_value(&name).unwrap_or_default();
            for mode in ALL_MODES {
                if !modes.iter().any(|m| m.eq_ignore_ascii_case(mode)) {
                    modes.push(mode.to_string());
                }
            }
            fx.set_value(&name, &modes).map_err(&change)?;
        }
    }

    // Effects only run with "Audio enhancements" on.
    if fx.get_value::<u32, _>(DISABLE_SYSFX).unwrap_or(0) != 0 {
        backup(&fx, &record, DISABLE_SYSFX)?;
        fx.set_value(DISABLE_SYSFX, &0u32).map_err(reg_err("turn on audio enhancements"))?;
    }
    Ok(())
}

/// Saves a value's original state the first time it is changed, so removal can
/// put back exactly what was there (or delete it if it was not).
fn backup(fx: &RegKey, record: &RegKey, name: &str) -> Result<(), String> {
    let save = reg_err("save the mic effect state");
    let (originals, _) = record.create_subkey("Original").map_err(&save)?;
    let mut absent: Vec<String> = record.get_value("Absent").unwrap_or_default();
    if originals.get_raw_value(name).is_ok() || absent.iter().any(|a| a == name) {
        return Ok(());
    }
    match fx.get_raw_value(name) {
        Ok(raw) => originals.set_raw_value(name, &raw).map_err(&save)?,
        Err(_) => {
            absent.push(name.to_string());
            record.set_value("Absent", &absent).map_err(&save)?;
        }
    }
    Ok(())
}

fn remove() -> Result<(), String> {
    let root = hklm();
    if let Ok(state) = root.open_subkey_with_flags(STATE_KEY, KEY_READ) {
        if let Ok(saved) = state.open_subkey_with_flags("Endpoints", KEY_READ) {
            for guid in saved.enum_keys().flatten() {
                let Ok(record) = saved.open_subkey_with_flags(&guid, KEY_READ) else { continue };
                let path = format!(r"{CAPTURE_KEY}\{guid}\FxProperties");
                let Ok(fx) = root.open_subkey_with_flags(&path, KEY_QUERY_VALUE | KEY_SET_VALUE) else { continue };
                if let Ok(originals) = record.open_subkey_with_flags("Original", KEY_READ) {
                    for (name, raw) in originals.enum_values().flatten() {
                        let _ = fx.set_raw_value(&name, &raw);
                    }
                }
                let absent: Vec<String> = record.get_value("Absent").unwrap_or_default();
                for name in absent {
                    let _ = fx.delete_value(&name);
                }
                // Records from the first test build: one value plus the old enhancements switch.
                if let Ok(name) = record.get_value::<String, _>("Value") {
                    if let Ok(list) = fx.get_value::<Vec<String>, _>(&name) {
                        let kept: Vec<String> = list.into_iter().filter(|c| !c.eq_ignore_ascii_case(CLSID)).collect();
                        let _ = if kept.is_empty() { fx.delete_value(&name) } else { fx.set_value(&name, &kept) };
                    } else if fx.get_value::<String, _>(&name).is_ok_and(|v| v.eq_ignore_ascii_case(CLSID)) {
                        let _ = fx.delete_value(&name);
                    }
                    match record.get_value::<u32, _>("SysFx") {
                        Ok(u32::MAX) => {
                            let _ = fx.delete_value(DISABLE_SYSFX);
                        }
                        Ok(v) => {
                            let _ = fx.set_value(DISABLE_SYSFX, &v);
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }    let _ = root.delete_subkey_all(format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{CLSID}"));
    let _ = root.delete_subkey_all(format!(r"SOFTWARE\Classes\CLSID\{CLSID}"));
    let _ = root.delete_subkey_all(STATE_KEY);
    let _ = root.delete_subkey(r"SOFTWARE\Super Booster");

    // Unload it, then delete the files.
    restart_audio_service();
    let dir = program_files_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(&dir);
    if let Some(parent) = dir.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}


fn device_name(guid: &str) -> String {
    hklm()
        .open_subkey_with_flags(format!(r"{CAPTURE_KEY}\{guid}\Properties"), KEY_READ)
        .and_then(|k| k.get_value::<String, _>("{b3f8fa53-0004-438e-9003-51a46e139bfc},6"))
        .unwrap_or_else(|_| "a microphone".into())
}

/// Opens the microphone the way call apps do (normal and communications
/// recording) and checks that audio arrives without errors.
fn recording_works(guid: &str) -> bool {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::*;

    let id = HSTRING::from(format!("{{0.0.1.00000000}}.{guid}"));
    let attempt = |communications: bool| -> windows::core::Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDevice(&id)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            if communications {
                let client2: IAudioClient2 = client.cast()?;
                let props = AudioClientProperties {
                    cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Communications,
                    Options: AUDCLNT_STREAMOPTIONS_NONE,
                };
                client2.SetClientProperties(&props)?;
            }
            let format = client.GetMixFormat()?;
            let result = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            result?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            std::thread::sleep(std::time::Duration::from_millis(400));
            let packet = capture.GetNextPacketSize();
            let _ = client.Stop();
            packet.map(|_| ())
        }
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // The audio service may need a moment after restarting.
    (0..4).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        attempt(false).is_ok() && attempt(true).is_ok()
    })
}
/// Microphones whose "Audio enhancements" setting picks a Windows effect pack
/// (such as Voice Clarity). Windows then runs only that pack and skips the
/// mic effect; "Device Default Effects" lets it run.
pub fn mics_using_effect_pack() -> Vec<String> {
    /// The selection Windows stores for "Device Default Effects".
    const DEVICE_DEFAULT: [u8; 16] = [
        0x6C, 0xB2, 0xD5, 0x00, 0x0F, 0x4D, 0x83, 0x4A, 0xBB, 0x69, 0xC2, 0xF1, 0x2D, 0xC5, 0xFB, 0x10,
    ];
    let Ok(capture) = hklm().open_subkey_with_flags(CAPTURE_KEY, KEY_READ) else { return Vec::new() };
    let mut names = Vec::new();
    for guid in capture.enum_keys().flatten() {
        let Ok(device) = capture.open_subkey_with_flags(&guid, KEY_READ) else { continue };
        if device.get_value::<u32, _>("DeviceState").unwrap_or(0) != 1 {
            continue;
        }
        let Ok(props) = device.open_subkey_with_flags("Properties", KEY_READ) else { continue };
        let Ok(raw) = props.get_raw_value("{c876062a-a276-4ed6-b15b-3962e69007f8},3") else { continue };
        // A stored value: 8 bytes of header, then the selected pack's id.
        if raw.bytes.len() >= 24 && raw.bytes[8..24] != DEVICE_DEFAULT {
            names.push(device_name(&guid));
        }
    }
    names
}
