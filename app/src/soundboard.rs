//! Soundboard state: the sound list, key bindings and which devices the mix
//! uses. Audio runs in `audio_core::soundboard`; this module decides when to
//! start, stop or restart it and keeps `booster_soundboard.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_core::soundboard::{self as engine, Clip};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use serde::{Deserialize, Serialize};

use crate::devices::{Device, DeviceLists};

/// Name parts that identify the virtual microphone. Ours first, then VB-CABLE.
const VIRTUAL_MIC_PLAYBACK: [&str; 2] = ["Super Booster Virtual Mic", "CABLE Input"];
const VIRTUAL_MIC_RECORDING: [&str; 2] = ["Super Booster Virtual Mic", "CABLE Output"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sound {
    pub id: u64,
    pub name: String,
    pub path: String,
    /// Shortcut as shown, for example "Ctrl+Alt+1" or "F13". Empty: none.
    pub key: String,
    /// 0..2, where 1 is the file's own level.
    pub volume: f32,
}

impl Default for Sound {
    fn default() -> Self {
        Self { id: 0, name: String::new(), path: String::new(), key: String::new(), volume: 1.0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundboardSettings {
    pub enabled: bool,
    /// Microphone mixed in. Empty: the Windows communications microphone.
    pub mic_device: String,
    /// Playback device that feeds the virtual microphone. Empty: detect it.
    pub output_device: String,
    pub mic_enabled: bool,
    pub monitor: bool,
    pub mic_gain: f32,
    pub sounds_gain: f32,
    pub sounds: Vec<Sound>,
}

impl Default for SoundboardSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mic_device: String::new(),
            output_device: String::new(),
            mic_enabled: true,
            monitor: true,
            mic_gain: 1.0,
            sounds_gain: 0.8,
            sounds: Vec::new(),
        }
    }
}

/// What the engine was started with, to know when a restart is needed.
#[derive(Clone, PartialEq)]
struct Config {
    mic: Option<String>,
    output: String,
    monitor: Option<String>,
}

pub struct Soundboard {
    pub s: SoundboardSettings,
    path: PathBuf,
    clips: HashMap<u64, Result<Arc<Clip>, String>>,
    decode_tx: Sender<(u64, String, Result<Arc<Clip>, String>)>,
    decode_rx: Receiver<(u64, String, Result<Arc<Clip>, String>)>,
    active: Option<Config>,
    retry_at: Option<Instant>,
    pub status: String,
    /// The sound waiting for its new key, if any.
    pub capturing: Option<u64>,
    /// Sounds whose key Windows refused (another app uses it).
    pub key_conflicts: Vec<u64>,
    pub playing: Vec<u64>,
    pub dirty: bool,
    /// Whether the Super Booster mic effect is set up in Windows.
    pub effect_installed: bool,
    save_due: Option<Instant>,
}

impl Soundboard {
    pub fn new(app_dir: &Path) -> Self {
        let path = app_dir.join("booster_soundboard.json");
        let s: SoundboardSettings = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let (decode_tx, decode_rx) = channel();
        let mut board = Self {
            s,
            path,
            clips: HashMap::new(),
            decode_tx,
            decode_rx,
            active: None,
            retry_at: None,
            status: "Soundboard off".into(),
            capturing: None,
            key_conflicts: Vec::new(),
            playing: Vec::new(),
            dirty: true,
            effect_installed: false,
            save_due: None,
        };
        engine::set_mic_gain(board.s.mic_gain);
        engine::set_clip_gain(board.s.sounds_gain);
        engine::set_mic_enabled(board.s.mic_enabled);
        engine::set_monitor(board.s.monitor);
        for sound in board.s.sounds.clone() {
            board.decode(&sound);
        }
        board
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.save_due = Some(Instant::now() + Duration::from_millis(400));
    }

    pub fn save_now(&mut self) {
        self.save_due = None;
        let Ok(text) = serde_json::to_string_pretty(&self.s) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    fn decode(&mut self, sound: &Sound) {
        let (id, path, tx) = (sound.id, sound.path.clone(), self.decode_tx.clone());
        self.clips.remove(&id);
        std::thread::spawn(move || {
            let result = engine::decode_file(Path::new(&path));
            let _ = tx.send((id, path, result));
        });
    }

    /// Why a sound cannot play, or "" when it is ready.
    pub fn problem(&self, id: u64) -> String {
        match self.clips.get(&id) {
            None => "Loading…".into(),
            Some(Err(e)) => e.clone(),
            Some(Ok(clip)) if clip.truncated => "Only the first two minutes play".into(),
            Some(Ok(_)) => String::new(),
        }
    }

    // ----- Sound list ---------------------------------------------------------

    pub fn add_files(&mut self, files: Vec<PathBuf>) {
        let mut next = self.s.sounds.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        for file in files {
            let name = file.file_stem().and_then(|s| s.to_str()).unwrap_or("Sound").to_owned();
            let sound = Sound { id: next, name, path: file.display().to_string(), ..Default::default() };
            next += 1;
            self.decode(&sound);
            self.s.sounds.push(sound);
        }
        self.changed();
    }

    pub fn remove(&mut self, id: u64) {
        engine::stop_clip(id);
        self.s.sounds.retain(|s| s.id != id);
        self.clips.remove(&id);
        if self.capturing == Some(id) {
            self.capturing = None;
        }
        self.changed();
    }

    pub fn set_volume(&mut self, id: u64, volume: f32) {
        if let Some(sound) = self.s.sounds.iter_mut().find(|s| s.id == id) {
            sound.volume = volume.clamp(0.0, 2.0);
            self.changed();
        }
    }

    pub fn play(&mut self, id: u64) {
        if !engine::is_running() {
            self.status = "Turn the soundboard on to play sounds.".into();
            self.dirty = true;
            return;
        }
        let Some(sound) = self.s.sounds.iter().find(|s| s.id == id) else { return };
        if let Some(Ok(clip)) = self.clips.get(&id) {
            engine::play(id, clip.clone(), sound.volume);
        }
    }

    pub fn stop_all(&mut self) {
        engine::stop_all();
    }

    // ----- Keys ---------------------------------------------------------------

    pub fn begin_capture(&mut self, id: u64) {
        self.capturing = Some(id);
        self.dirty = true;
    }

    pub fn cancel_capture(&mut self) {
        self.capturing = None;
        self.dirty = true;
    }

    /// Applies a key the user pressed while a sound waited for one.
    /// Returns an error to show when the key cannot be used.
    pub fn capture_key(&mut self, text: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> Result<(), String> {
        let Some(id) = self.capturing else { return Ok(()) };
        match text {
            "\u{1b}" => {
                self.cancel_capture();
                return Ok(());
            }
            "\u{8}" | "\u{7f}" => {
                if let Some(sound) = self.s.sounds.iter_mut().find(|s| s.id == id) {
                    sound.key.clear();
                }
                self.capturing = None;
                self.changed();
                return Ok(());
            }
            _ => {}
        }
        let Some(key) = key_name(text) else {
            return Err("Use a letter, a number or F1–F24.".into());
        };
        let is_function = key.starts_with('F') && key.len() > 1;
        if !is_function && !(ctrl || alt) {
            return Err("Add Ctrl or Alt, so the key still types normally elsewhere.".into());
        }
        let mut parts = Vec::new();
        if ctrl {
            parts.push("Ctrl");
        }
        if alt {
            parts.push("Alt");
        }
        if shift {
            parts.push("Shift");
        }
        if win {
            parts.push("Win");
        }
        parts.push(&key);
        let shortcut = parts.join("+");
        if RESERVED.contains(&shortcut.as_str()) {
            return Err(format!("{shortcut} already controls the boost."));
        }
        if let Some(other) = self.s.sounds.iter().find(|s| s.id != id && s.key == shortcut) {
            return Err(format!("{shortcut} already plays “{}”.", other.name));
        }
        if let Some(sound) = self.s.sounds.iter_mut().find(|s| s.id == id) {
            sound.key = shortcut;
        }
        self.capturing = None;
        self.changed();
        Ok(())
    }

    /// Hot keys to register while the soundboard is on.
    pub fn hotkeys(&self) -> Vec<(HotKey, u64)> {
        // While a new key is being chosen, Windows must let every key reach the window.
        if !self.s.enabled || self.capturing.is_some() {
            return Vec::new();
        }
        self.s.sounds.iter().filter_map(|s| parse_shortcut(&s.key).map(|k| (k, s.id))).collect()
    }

    // ----- Settings -------------------------------------------------------------

    pub fn set_enabled(&mut self, on: bool) {
        self.s.enabled = on;
        self.retry_at = None;
        if !on {
            engine::stop();
            self.active = None;
            self.status = "Soundboard off".into();
        }
        self.changed();
    }

    pub fn set_mic_device(&mut self, id: String) {
        self.s.mic_device = id;
        self.changed();
    }

    pub fn set_output_device(&mut self, id: String) {
        self.s.output_device = id;
        self.changed();
    }

    pub fn set_mic_enabled(&mut self, on: bool) {
        self.s.mic_enabled = on;
        engine::set_mic_enabled(on);
        self.changed();
    }

    pub fn set_monitor(&mut self, on: bool) {
        self.s.monitor = on;
        engine::set_monitor(on);
        self.changed();
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.s.mic_gain = gain.clamp(0.0, 2.0);
        engine::set_mic_gain(self.s.mic_gain);
        self.changed();
    }

    pub fn set_sounds_gain(&mut self, gain: f32) {
        self.s.sounds_gain = gain.clamp(0.0, 2.0);
        engine::set_clip_gain(self.s.sounds_gain);
        self.changed();
    }

    // ----- Devices ----------------------------------------------------------------

    /// The playback device that feeds the virtual microphone.
    pub fn virtual_mic_output(devices: &DeviceLists) -> Option<&Device> {
        VIRTUAL_MIC_PLAYBACK
            .iter()
            .find_map(|needle| devices.outputs.iter().find(|d| d.name.contains(needle)))
    }

    pub fn is_virtual_recording(device: &Device) -> bool {
        VIRTUAL_MIC_RECORDING.iter().any(|needle| device.name.contains(needle))
    }

    /// Microphones the mix may use (never the virtual microphone itself).
    pub fn microphones(devices: &DeviceLists) -> Vec<&Device> {
        devices.inputs.iter().filter(|d| !Self::is_virtual_recording(d)).collect()
    }

    fn resolve(&self, devices: &DeviceLists) -> Result<Config, String> {
        // The mic effect adds the sounds inside Windows; the voice never passes through the app.
        let effect = engine::MIC_EFFECT_OUTPUT;
        if self.s.output_device == effect || (self.s.output_device.is_empty() && self.effect_installed) {
            if !self.effect_installed {
                return Err("The mic effect is not installed. Click \u{201c}Install mic effect\u{201d}.".into());
            }
            return Ok(Config { mic: None, output: effect.into(), monitor: self.s.monitor.then(String::new) });
        }
        let output = if !self.s.output_device.is_empty() {
            devices
                .outputs
                .iter()
                .find(|d| d.id == self.s.output_device)
                .map(|d| d.id.clone())
                .ok_or("The chosen soundboard output is unavailable. Pick another in the Soundboard tab.")?
        } else {
            Self::virtual_mic_output(devices)
                .map(|d| d.id.clone())
                .ok_or("Click \u{201c}Install mic effect\u{201d} so people in your calls hear the sounds.")?
        };
        let mics = Self::microphones(devices);
        let mic = if !self.s.mic_device.is_empty() {
            mics.iter().find(|d| d.id == self.s.mic_device).map(|d| d.id.clone())
        } else {
            mics.iter()
                .find(|d| d.is_communications_default)
                .or_else(|| mics.iter().find(|d| d.is_default))
                .or_else(|| mics.first())
                .map(|d| d.id.clone())
        };
        Ok(Config { mic, output, monitor: self.s.monitor.then(String::new) })
    }

    /// Runs every ~100 ms on the UI thread.
    pub fn tick(&mut self, devices: &DeviceLists) {
        while let Ok((id, path, result)) = self.decode_rx.try_recv() {
            // Ignore results for a sound that was removed or re-pointed since.
            if self.s.sounds.iter().any(|s| s.id == id && s.path == path) {
                self.clips.insert(id, result);
                self.dirty = true;
            }
        }
        if self.save_due.is_some_and(|t| Instant::now() >= t) {
            self.save_now();
        }
        let playing = engine::playing();
        if playing != self.playing {
            self.playing = playing;
            self.dirty = true;
        }

        let running = engine::is_running() || engine::is_starting();
        if !self.s.enabled {
            return;
        }
        let wanted = self.resolve(devices);
        match wanted {
            Err(problem) => {
                if running {
                    engine::stop();
                    self.active = None;
                }
                if self.status != problem {
                    self.status = problem;
                    self.dirty = true;
                }
            }
            Ok(config) => {
                let stale = self.active.as_ref() != Some(&config);
                if running && !stale {
                    let status = engine::status();
                    if status != self.status {
                        self.status = status;
                        self.dirty = true;
                    }
                    return;
                }
                if !running && !stale {
                    // It stopped on its own (a device vanished): retry after a pause.
                    let status = engine::status();
                    if status != self.status {
                        self.status = status;
                        self.dirty = true;
                    }
                    match self.retry_at {
                        None => {
                            self.retry_at = Some(Instant::now() + Duration::from_secs(3));
                            return;
                        }
                        Some(t) if Instant::now() < t => return,
                        Some(_) => {}
                    }
                }
                self.retry_at = None;
                engine::start(config.mic.clone(), config.output.clone(), config.monitor.clone());
                self.active = Some(config);
                self.status = engine::status();
                self.dirty = true;
            }
        }
    }

    pub fn shutdown(&mut self) {
        if self.save_due.is_some() {
            self.save_now();
        }
        engine::stop();
    }
}

/// Shortcuts the app already uses for the boost.
const RESERVED: [&str; 3] = ["Ctrl+Alt+Up", "Ctrl+Alt+Down", "Ctrl+Alt+B"];

/// Key text from Slint to the name used in shortcuts ("A", "7", "F5").
fn key_name(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match c {
        'a'..='z' | 'A'..='Z' | '0'..='9' => Some(c.to_ascii_uppercase().to_string()),
        // Slint's function keys use the private-use range from U+F704 (F1).
        '\u{F704}'..='\u{F71B}' => Some(format!("F{}", c as u32 - 0xF704 + 1)),
        _ => None,
    }
}

pub fn parse_shortcut(shortcut: &str) -> Option<HotKey> {
    if shortcut.is_empty() {
        return None;
    }
    let mut mods = Modifiers::empty();
    let mut code = None;
    for part in shortcut.split('+') {
        match part {
            "Ctrl" => mods |= Modifiers::CONTROL,
            "Alt" => mods |= Modifiers::ALT,
            "Shift" => mods |= Modifiers::SHIFT,
            "Win" => mods |= Modifiers::META,
            key => code = Some(key_code(key)?),
        }
    }
    Some(HotKey::new((!mods.is_empty()).then_some(mods), code?))
}

fn key_code(key: &str) -> Option<Code> {
    const LETTERS: [Code; 26] = [
        Code::KeyA, Code::KeyB, Code::KeyC, Code::KeyD, Code::KeyE, Code::KeyF, Code::KeyG, Code::KeyH,
        Code::KeyI, Code::KeyJ, Code::KeyK, Code::KeyL, Code::KeyM, Code::KeyN, Code::KeyO, Code::KeyP,
        Code::KeyQ, Code::KeyR, Code::KeyS, Code::KeyT, Code::KeyU, Code::KeyV, Code::KeyW, Code::KeyX,
        Code::KeyY, Code::KeyZ,
    ];
    const DIGITS: [Code; 10] = [
        Code::Digit0, Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4,
        Code::Digit5, Code::Digit6, Code::Digit7, Code::Digit8, Code::Digit9,
    ];
    const FUNCTION: [Code; 24] = [
        Code::F1, Code::F2, Code::F3, Code::F4, Code::F5, Code::F6, Code::F7, Code::F8,
        Code::F9, Code::F10, Code::F11, Code::F12, Code::F13, Code::F14, Code::F15, Code::F16,
        Code::F17, Code::F18, Code::F19, Code::F20, Code::F21, Code::F22, Code::F23, Code::F24,
    ];
    let bytes = key.as_bytes();
    match bytes {
        [c @ b'A'..=b'Z'] => Some(LETTERS[(c - b'A') as usize]),
        [c @ b'0'..=b'9'] => Some(DIGITS[(c - b'0') as usize]),
        [b'F', rest @ ..] if !rest.is_empty() => {
            let n: usize = std::str::from_utf8(rest).ok()?.parse().ok()?;
            FUNCTION.get(n.checked_sub(1)?).copied()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names() {
        assert_eq!(key_name("q").as_deref(), Some("Q"));
        assert_eq!(key_name("\u{11}"), None, "the Ctrl key alone is not a shortcut key");
        assert_eq!(key_name("\u{F704}").as_deref(), Some("F1"));
        assert_eq!(key_name("\u{F71B}").as_deref(), Some("F24"));
        assert_eq!(key_name("\u{1b}"), None);
        assert_eq!(key_name("ab"), None);
    }

    #[test]
    fn shortcuts_round_trip() {
        let k = parse_shortcut("Ctrl+Alt+7").unwrap();
        assert_eq!(k, HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Digit7));
        assert_eq!(parse_shortcut("F13").unwrap(), HotKey::new(None, Code::F13));
        assert!(parse_shortcut("Ctrl+F25").is_none());
        assert!(parse_shortcut("").is_none());
    }

    #[test]
    fn capture_rules() {
        let dir = std::env::temp_dir();
        let mut board = Soundboard::new(&dir.join("sb-capture-test-missing-dir"));
        board.s.sounds = vec![
            Sound { id: 1, name: "Horn".into(), key: "Ctrl+Alt+1".into(), ..Default::default() },
            Sound { id: 2, name: "Clap".into(), ..Default::default() },
        ];
        board.begin_capture(2);
        assert!(board.capture_key("q", false, false, false, false).is_err(), "letters need a modifier");
        assert!(board.capture_key("1", true, true, false, false).is_err(), "taken by another sound");
        assert!(board.capture_key("b", true, true, false, false).is_err(), "reserved for boost");
        assert!(board.capture_key("2", true, true, false, false).is_ok());
        assert_eq!(board.s.sounds[1].key, "Ctrl+Alt+2");
        assert_eq!(board.capturing, None);
    }
}
