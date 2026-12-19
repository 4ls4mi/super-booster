//! Boost state machine, ported from the Qt `AppBackend`. It has no UI code:
//! `main.rs` copies its fields into the Slint windows after every change.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use audio_core::api as engine;
use serde::Deserialize;

use crate::devices::{self, DeviceLists, DIGITAL_SOURCE};
use crate::platform;
use crate::route::{Recovery, WindowsAudioRoute};
use crate::settings::Settings;

const AUDIBLE_PEAK: f32 = 0.0001;
const DIGITAL_HANDOFF_TIMEOUT: Duration = Duration::from_millis(2500);
const RESTORE_FAILED: &str =
    "Windows playback could not be restored. Close other copies of Super Booster and check Windows Sound settings.";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Session {
    pub pid: u32,
    pub name: String,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

struct PollResult {
    /// The device generation when the scan started. A synchronous refresh or a
    /// route change since then makes the scan stale.
    generation: u64,
    devices: Option<DeviceLists>,
    sessions: Option<Vec<Session>>,
    master: Option<f32>,
}

pub struct Backend {
    pub s: Settings,
    settings_path: PathBuf,
    route: WindowsAudioRoute,

    pub engine_active: bool,
    pub engine_starting: bool,
    pub status: String,
    pub devices: DeviceLists,
    pub sessions: Vec<Session>,
    pub master_volume: f64,

    pub in_l: f32,
    pub in_r: f32,
    pub out_l: f32,
    pub out_r: f32,
    pub limiter_reduction: f32,
    pub spectrum: [f32; engine::SPECTRUM_COUNT],

    /// The user's intent to keep boosting, kept apart from the live engine state
    /// so a transient failure never turns the saved setting off.
    want_boost: bool,
    active_direct_output: String,
    pending_digital_source: String,
    digital_signal_wait: Option<Instant>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    poll_tx: Sender<PollResult>,
    poll_rx: Receiver<PollResult>,
    poll_in_flight: bool,
    device_generation: u64,
    save_due: Option<Instant>,
    /// Set when something the UI shows has changed.
    pub ui_dirty: bool,
    pub show_setup_requested: bool,
    /// Keep scanning devices while hidden (the soundboard needs them).
    pub keep_devices_fresh: bool,
}

impl Backend {
    pub fn new() -> Self {
        engine::init();
        let settings_path = Settings::path();
        let mut s = Settings::load(&settings_path);
        s.autostart = platform::autostart_enabled();
        if s.autostart {
            platform::claim_autostart();
        }
        let route_path = settings_path.with_file_name("booster_audio_route.json");
        let (poll_tx, poll_rx) = channel();
        let mut b = Self {
            s,
            settings_path,
            route: WindowsAudioRoute::new(route_path),
            engine_active: false,
            engine_starting: false,
            status: String::new(),
            devices: DeviceLists::default(),
            sessions: Vec::new(),
            master_volume: 100.0,
            in_l: 0.0,
            in_r: 0.0,
            out_l: 0.0,
            out_r: 0.0,
            limiter_reduction: 0.0,
            spectrum: [0.0; engine::SPECTRUM_COUNT],
            want_boost: false,
            active_direct_output: String::new(),
            pending_digital_source: String::new(),
            digital_signal_wait: None,
            retry_at: None,
            retry_delay: Duration::from_secs(2),
            poll_tx,
            poll_rx,
            poll_in_flight: false,
            device_generation: 0,
            save_due: None,
            ui_dirty: true,
            show_setup_requested: false,
            keep_devices_fresh: false,
        };

        b.refresh_devices();
        b.sync_route_fallback();
        let recovery = b.route.recover();
        b.want_boost = b.s.engine_active;
        let resume = b.want_boost && recovery != Recovery::Unavailable;
        if b.s.direct_mode
            && b.s.system_audio_source.is_empty()
            && !devices::digital_source(&b.devices.outputs, &b.direct_output_id(), true).is_empty()
        {
            b.s.system_audio_source = DIGITAL_SOURCE.into();
        }
        b.refresh_sessions();
        b.master_volume = (engine::master_volume(&b.master_output_id()) as f64 * 100.0).round();

        if b.s.direct_mode {
            b.s.volume = b.s.volume.max(100.0);
        }
        engine::set_gain_percent(b.s.volume as f32);
        engine::set_super_boost(b.s.super_boost);
        engine::set_limiter(b.s.limiter_enabled);
        engine::set_bass_boost(b.s.bass_boost as f32);

        if resume {
            b.start_engine();
        } else if recovery == Recovery::Unavailable {
            b.status = RESTORE_FAILED.into();
        } else {
            b.status = b.ready_text().into();
        }
        b
    }

    fn ready_text(&self) -> &'static str {
        if self.s.direct_mode { "Ready — System Audio Boost" } else { "Ready — Device Routing Mode" }
    }

    fn engine_requested(&self) -> bool {
        self.engine_active || self.engine_starting
    }

    fn schedule_save(&mut self) {
        self.save_due = Some(Instant::now() + Duration::from_millis(350));
        self.ui_dirty = true;
    }

    pub fn save_now(&mut self) {
        self.s.engine_active = self.want_boost || self.engine_requested();
        self.s.save(&self.settings_path);
        self.save_due = None;
    }

    // ----- Simple setters -------------------------------------------------

    pub fn set_volume(&mut self, v: f64) {
        let v = v.clamp(if self.s.direct_mode { 100.0 } else { 0.0 }, 500.0);
        if (self.s.volume - v).abs() < 1e-6 {
            return;
        }
        self.s.volume = v;
        engine::set_gain_percent(v as f32);
        self.schedule_save();
    }

    pub fn step_volume(&mut self, delta: f64) {
        self.set_volume(self.s.volume + delta);
    }

    pub fn decibel_text(&self) -> String {
        let v = self.s.volume;
        if v <= 0.5 {
            return "-∞ dB".into();
        }
        let db = 20.0 * (v / 100.0).log10();
        if db >= 0.0 { format!("+{db:.1} dB") } else { format!("{db:.1} dB") }
    }

    pub fn apply_boost_level(&mut self, pct: f64) {
        self.set_volume(pct);
        if self.s.volume > 100.0 && !self.engine_requested() {
            self.toggle_engine();
        }
    }

    pub fn set_direct_mode(&mut self, d: bool) {
        if self.s.direct_mode == d {
            return;
        }
        self.s.direct_mode = d;
        let v = self.s.volume;
        self.s.volume = -1.0; // force set_volume to re-apply the mode's range
        self.set_volume(v);
        if self.engine_requested() {
            self.start_engine();
        } else {
            self.status = self.ready_text().into();
        }
        self.schedule_save();
    }

    pub fn set_super_boost(&mut self, on: bool) {
        self.s.super_boost = on;
        engine::set_super_boost(on);
        self.schedule_save();
    }

    pub fn set_limiter(&mut self, on: bool) {
        self.s.limiter_enabled = on;
        engine::set_limiter(on);
        self.schedule_save();
    }

    pub fn set_bass_boost(&mut self, b: f64) {
        self.s.bass_boost = b.clamp(0.0, 1.0);
        engine::set_bass_boost(self.s.bass_boost as f32);
        self.schedule_save();
    }

    pub fn set_autostart(&mut self, on: bool) {
        self.s.autostart = on;
        platform::set_autostart(on);
        self.schedule_save();
    }

    pub fn set_show_tray_msg(&mut self, on: bool) {
        self.s.show_tray_msg = on;
        self.schedule_save();
    }

    pub fn set_hotkeys_enabled(&mut self, on: bool) {
        self.s.hotkeys_enabled = on;
        self.schedule_save();
    }

    pub fn set_material(&mut self, m: &str) {
        self.s.appearance_material = m.into();
        self.schedule_save();
    }

    pub fn set_out_device(&mut self, id: String) {
        if self.s.out_device == id {
            return;
        }
        self.s.out_device = id;
        if self.engine_requested() {
            self.start_engine();
        }
        self.schedule_save();
    }

    pub fn set_in_device(&mut self, id: String) {
        if self.s.in_device == id {
            return;
        }
        self.s.in_device = id;
        if self.engine_requested() && !self.s.direct_mode {
            self.start_engine();
        }
        self.schedule_save();
    }

    pub fn set_source_device(&mut self, id: String) {
        if self.s.system_audio_source == id {
            return;
        }
        self.s.system_audio_source = id;
        if self.engine_requested() && self.s.direct_mode {
            self.start_engine();
        }
        self.schedule_save();
    }

    pub fn set_master_volume(&mut self, pct: f64) {
        let pct = pct.clamp(0.0, 100.0);
        engine::set_master_volume(&self.master_output_id(), (pct / 100.0) as f32);
        self.master_volume = pct;
        self.ui_dirty = true;
    }

    pub fn set_session_volume(&mut self, pid: u32, vol: f64) {
        engine::set_session_volume(pid, vol.clamp(0.0, 1.0) as f32);
        if let Some(s) = self.sessions.iter_mut().find(|s| s.pid == pid) {
            s.volume = vol as f32;
        }
        self.ui_dirty = true;
    }

    pub fn set_session_mute(&mut self, pid: u32, mute: bool) {
        engine::set_session_mute(pid, mute);
        self.refresh_sessions();
    }

    // ----- Devices --------------------------------------------------------

    pub fn refresh_devices(&mut self) {
        // Scans already running started before this point and must not override it.
        self.device_generation += 1;
        if let Some(lists) = DeviceLists::parse(&engine::list_devices_json()) {
            self.apply_devices(lists);
        }
    }

    fn apply_devices(&mut self, lists: DeviceLists) {
        if self.devices != lists {
            self.devices = lists;
            self.ui_dirty = true;
        }
        if self.s.in_device.is_empty() {
            if let Some(first) = self.devices.inputs.first() {
                self.s.in_device = first.id.clone();
                self.ui_dirty = true;
            }
        }
    }

    pub fn refresh_sessions(&mut self) {
        if let Ok(list) = serde_json::from_str::<Vec<Session>>(&engine::list_sessions_json()) {
            if list != self.sessions {
                self.sessions = list;
                self.ui_dirty = true;
            }
        }
    }

    pub fn direct_output_id(&self) -> String {
        if self.route.active() && devices::available(&self.devices.outputs, &self.active_direct_output) {
            return self.active_direct_output.clone();
        }
        let capture = if self.s.system_audio_source == DIGITAL_SOURCE { "" } else { &self.s.system_audio_source };
        devices::output(&self.devices.outputs, &self.s.out_device, capture)
    }

    pub fn automatic_playback_name(&self) -> String {
        if !self.s.direct_mode {
            return self.devices.windows_output().map(|d| d.name.clone()).unwrap_or_default();
        }
        let capture = if self.s.system_audio_source == DIGITAL_SOURCE { "" } else { &self.s.system_audio_source };
        let out = if self.route.active() && self.s.out_device.is_empty() {
            self.direct_output_id()
        } else {
            devices::output(&self.devices.outputs, "", capture)
        };
        self.devices.name_of(&out).unwrap_or_default().to_owned()
    }

    pub fn windows_output_name(&self) -> String {
        if self.route.active() && self.s.out_device.is_empty() {
            if let Some(n) = self.devices.name_of(&self.active_direct_output) {
                return n.to_owned();
            }
        }
        self.devices.windows_output().map(|d| d.name.clone()).unwrap_or_default()
    }

    fn digital_source_id(&self) -> String {
        if self.route.active() {
            return self.route.source().to_owned();
        }
        devices::digital_source(&self.devices.outputs, &self.direct_output_id(), false)
    }

    pub fn digital_source_name(&self) -> String {
        self.devices.name_of(&self.digital_source_id()).unwrap_or_default().to_owned()
    }

    fn master_output_id(&self) -> String {
        if self.s.direct_mode { self.direct_output_id() } else { String::new() }
    }

    pub fn audio_setup_issue(&self) -> String {
        if !self.s.direct_mode {
            // Windows would quietly hand over the default microphone instead,
            // and the user would hear their own voice through the speakers.
            if !devices::available(&self.devices.inputs, &self.s.in_device) {
                return "The input chosen for Device Routing Mode is unavailable. Pick another in Settings, or switch back to System Audio Boost.".into();
            }
            return String::new();
        }
        let out = self.direct_output_id();
        let src = &self.s.system_audio_source;
        if !devices::available(&self.devices.outputs, &out) {
            return "No suitable playback device was found. Connect or select your speakers or headphones.".into();
        }
        if src.is_empty() {
            return "Choose Automatic Digital Output or another silent audio source.".into();
        }
        if src == DIGITAL_SOURCE {
            return if self.digital_source_id().is_empty() {
                "Automatic routing needs an enabled digital audio output and separate speakers or headphones.".into()
            } else {
                String::new()
            };
        }
        if !devices::available(&self.devices.outputs, src) {
            return "Your saved audio source is unavailable. Choose a silent audio source.".into();
        }
        if out == *src {
            return "Choose different devices for the silent source and playback.".into();
        }
        String::new()
    }

    // ----- Engine ---------------------------------------------------------

    fn set_engine_state(&mut self, active: bool, starting: bool) {
        if active {
            self.retry_delay = Duration::from_secs(2);
            self.retry_at = None;
        }
        if self.engine_active != active || self.engine_starting != starting {
            self.ui_dirty = true;
        }
        self.engine_active = active;
        self.engine_starting = starting;
    }

    pub fn start_engine(&mut self) {
        if self.engine_requested() && !self.pause_engine() {
            return;
        }
        self.want_boost = true;
        if self.s.direct_mode
            && self.s.system_audio_source == DIGITAL_SOURCE
            && { self.refresh_devices(); self.sync_route_fallback(); self.route.recover() == Recovery::Unavailable }
        {
            self.status = RESTORE_FAILED.into();
            self.ui_dirty = true;
            return;
        }
        self.refresh_devices();
        let issue = self.audio_setup_issue();
        if !issue.is_empty() {
            self.status = issue;
            self.set_engine_state(false, false);
            self.schedule_save();
            return;
        }

        self.pending_digital_source = if self.s.direct_mode && self.s.system_audio_source == DIGITAL_SOURCE {
            self.digital_source_id()
        } else {
            String::new()
        };
        let input = if self.s.direct_mode {
            if self.pending_digital_source.is_empty() {
                self.s.system_audio_source.clone()
            } else {
                self.pending_digital_source.clone()
            }
        } else {
            self.s.in_device.clone()
        };
        self.active_direct_output = if self.s.direct_mode { self.direct_output_id() } else { String::new() };
        let output = if self.s.direct_mode {
            self.active_direct_output.clone()
        } else if devices::available(&self.devices.outputs, &self.s.out_device) {
            self.s.out_device.clone()
        } else {
            self.devices.windows_output().map(|d| d.id.clone()).unwrap_or_default()
        };
        let starting = engine::start_engine(self.s.direct_mode, &input, &output);
        self.status = engine::status_message();
        self.set_engine_state(false, starting);
        self.schedule_save();
    }

    pub fn stop_engine(&mut self) -> bool {
        self.want_boost = false;
        self.pause_engine()
    }

    /// The speakers or headphones boost plays through: where Windows playback goes back to
    /// if the output it used before boosting no longer exists.
    fn sync_route_fallback(&mut self) {
        let out = self.direct_output_id();
        self.route.set_fallback(&out);
    }

    fn pause_engine(&mut self) -> bool {
        self.sync_route_fallback();
        let used_digital = self.route.active();
        let restored = self.route.stop();
        self.pending_digital_source.clear();
        self.digital_signal_wait = None;
        engine::stop();
        self.status = if !restored {
            "Windows could not restore playback. Select your speakers in Windows Sound settings."
        } else if used_digital {
            "Boost paused — Windows playback restored"
        } else if self.s.direct_mode {
            "Boost paused — routed playback stopped"
        } else {
            "Boost paused"
        }
        .into();
        self.set_engine_state(false, false);
        if used_digital {
            self.refresh_devices();
        }
        self.schedule_save();
        restored
    }

    pub fn toggle_engine(&mut self) {
        if self.engine_requested() {
            self.stop_engine();
        } else {
            self.start_engine();
            if !self.audio_setup_issue().is_empty() {
                self.show_setup_requested = true;
            }
        }
    }

    // ----- Polling --------------------------------------------------------

    /// Called about 30 times a second while visible, 4 times while hidden.
    pub fn poll_meters(&mut self) {
        let (il, ir, ol, or, red) = engine::meters();
        let mut bands = [0.0f32; engine::SPECTRUM_COUNT];
        engine::spectrum(&mut bands);
        if (il, ir, ol, or, red) != (self.in_l, self.in_r, self.out_l, self.out_r, self.limiter_reduction)
            || bands != self.spectrum
        {
            self.in_l = il;
            self.in_r = ir;
            self.out_l = ol;
            self.out_r = or;
            self.limiter_reduction = red;
            self.spectrum = bands;
        }

        if let Some(due) = self.save_due {
            if Instant::now() >= due {
                self.save_now();
            }
        }

        if !self.engine_requested() {
            return;
        }
        let starting = engine::is_starting();
        let running = engine::is_running();
        let mut status = engine::status_message();
        if running && self.s.direct_mode {
            if self.engine_starting {
                status = "Connecting to Windows audio…".into();
            } else if il.max(ir) <= AUDIBLE_PEAK {
                status = if self.route.active() {
                    "Waiting for sound from apps using the Windows default output".into()
                } else {
                    "Waiting for sound on your selected source. Check Windows Volume Mixer.".into()
                };
            }
        }
        if status != self.status {
            self.status = status;
            self.ui_dirty = true;
        }

        if !running && !starting {
            if self.route.active() {
                if !self.route.stop() {
                    self.status = "Windows could not restore playback. Select your speakers in Windows Sound settings.".into();
                }
                self.refresh_devices();
            } else if self.s.direct_mode && self.pending_digital_source.is_empty() {
                self.refresh_devices();
                if self.direct_output_id() != self.active_direct_output {
                    self.start_engine();
                    return;
                }
            }
            self.pending_digital_source.clear();
            self.digital_signal_wait = None;
            self.set_engine_state(false, false);
            self.schedule_save();
        } else if running && self.engine_starting {
            if !self.pending_digital_source.is_empty() {
                if !self.route.active() {
                    let windows_out = self.devices.windows_output().map(|d| d.id.clone()).unwrap_or_default();
                    let playback_in_progress = engine::output_peak(&windows_out) > AUDIBLE_PEAK;
                    let source_silenced = engine::output_is_silenced(&self.pending_digital_source);
                    let playback_silenced = engine::output_is_silenced(&self.active_direct_output);
                    let pending = self.pending_digital_source.clone();
                    if source_silenced || playback_silenced || !self.route.start(&pending) {
                        self.stop_engine();
                        self.refresh_devices();
                        self.status = if source_silenced {
                            "The digital output is muted or at zero volume. Check Windows Sound settings."
                        } else if playback_silenced {
                            "Your playback device is muted or at zero volume. Check Windows Sound settings."
                        } else {
                            "Windows could not switch to the digital output. Check Windows Sound settings."
                        }
                        .into();
                        self.ui_dirty = true;
                        return;
                    }
                    self.refresh_devices();
                    if playback_in_progress {
                        self.digital_signal_wait = Some(Instant::now());
                        return;
                    }
                } else if let Some(since) = self.digital_signal_wait {
                    if ol.max(or) <= AUDIBLE_PEAK {
                        if since.elapsed() < DIGITAL_HANDOFF_TIMEOUT {
                            return;
                        }
                        if self.stop_engine() {
                            self.status = "Boost received no sound. Windows playback was restored.".into();
                        }
                        return;
                    }
                }
            }
            self.digital_signal_wait = None;
            self.set_engine_state(true, false);
            self.schedule_save();
        }
    }

    /// Every 1.2 s: device and session queries can block, so they run on a worker.
    pub fn poll_sessions(&mut self, visible: bool) {
        // Apply the previous worker result first.
        while let Ok(result) = self.poll_rx.try_recv() {
            self.poll_in_flight = false;
            self.apply_poll(result, visible);
        }
        if !visible && !self.engine_requested() && !self.want_boost && !self.keep_devices_fresh {
            return;
        }
        if self.poll_in_flight {
            return;
        }
        self.poll_in_flight = true;
        let tx = self.poll_tx.clone();
        let master = self.master_output_id();
        let generation = self.device_generation;
        std::thread::spawn(move || {
            let devices = DeviceLists::parse(&engine::list_devices_json());
            let (sessions, master) = if visible {
                (
                    serde_json::from_str(&engine::list_sessions_json()).ok(),
                    Some(engine::master_volume(&master)),
                )
            } else {
                (None, None)
            };
            let _ = tx.send(PollResult { generation, devices, sessions, master });
        });
    }

    fn apply_poll(&mut self, r: PollResult, visible: bool) {
        // A scan that began before the route switched still shows the old Windows
        // output. Acting on it would stop the boost the user just started.
        let current = r.generation == self.device_generation;
        if let Some(d) = r.devices.filter(|_| current) {
            self.apply_devices(d);
        }
        if !current {
            // Wait for the next scan.
        } else if self.route.active() {
            let source = self.route.source().to_owned();
            let console_changed = self.devices.outputs.iter().any(|e| e.is_console_default && e.id != source);
            let windows_out = self.devices.windows_output().map(|d| d.id.clone()).unwrap_or_default();
            if windows_out != source
                || console_changed
                || !devices::available(&self.devices.outputs, &self.active_direct_output)
            {
                self.stop_engine();
            }
        } else if self.s.direct_mode
            && self.engine_requested()
            && self.direct_output_id() != self.active_direct_output
        {
            self.start_engine();
        }
        if visible {
            if let Some(list) = r.sessions {
                if list != self.sessions {
                    self.sessions = list;
                    self.ui_dirty = true;
                }
            }
            if let Some(m) = r.master {
                let mv = (m as f64 * 100.0).round();
                if (mv - self.master_volume).abs() > 0.5 {
                    self.master_volume = mv;
                    self.ui_dirty = true;
                }
            }
        }
        // Boost the user asked for stopped on its own (devices not ready after
        // login, a device change, resume from sleep): retry with a growing delay.
        if self.want_boost && !self.engine_requested() && self.retry_at.map_or(true, |t| Instant::now() >= t) {
            self.retry_at = Some(Instant::now() + self.retry_delay);
            self.retry_delay = (self.retry_delay * 2).min(Duration::from_secs(30));
            self.start_engine();
        }
    }

    pub fn shutdown(&mut self) {
        self.save_now();
        self.route.stop();
        engine::stop();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decibels() {
        let db = |v: f64| {
            if v <= 0.5 {
                "-∞ dB".to_string()
            } else {
                let d = 20.0 * (v / 100.0f64).log10();
                if d >= 0.0 { format!("+{d:.1} dB") } else { format!("{d:.1} dB") }
            }
        };
        assert_eq!(db(100.0), "+0.0 dB");
        assert_eq!(db(200.0), "+6.0 dB");
        assert_eq!(db(50.0), "-6.0 dB");
    }
}
