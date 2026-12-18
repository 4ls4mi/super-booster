//! Saved settings, compatible with the Qt app's `booster_settings.json`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MATERIALS: [&str; 4] = ["acrylic", "mica", "tabbed", "solid"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub in_device: String,
    pub system_audio_source: String,
    pub out_device: String,
    pub output_selection_saved: bool,
    pub volume: f64,
    pub autostart: bool,
    pub engine_active: bool,
    pub direct_mode: bool,
    pub super_boost: bool,
    pub limiter_enabled: bool,
    pub bass_boost: f64,
    pub show_tray_msg: bool,
    pub hotkeys_enabled: bool,
    pub appearance_layout: String,
    pub appearance_material: String,
    pub window_geometry: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            in_device: String::new(),
            system_audio_source: String::new(),
            out_device: String::new(),
            output_selection_saved: true,
            volume: 100.0,
            autostart: false,
            engine_active: false,
            direct_mode: true,
            super_boost: false,
            limiter_enabled: true,
            bass_boost: 0.0,
            show_tray_msg: true,
            hotkeys_enabled: true,
            appearance_layout: "classic".into(),
            appearance_material: "acrylic".into(),
            window_geometry: String::new(),
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("booster_settings.json")
    }

    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let mut s: Settings = serde_json::from_value(raw.clone()).unwrap_or_default();
        s.volume = s.volume.clamp(0.0, 500.0);
        s.bass_boost = s.bass_boost.clamp(0.0, 1.0);
        // Older versions saved an automatic output id as if it were a choice.
        if s.direct_mode && raw.get("output_selection_saved").is_none() {
            s.out_device.clear();
        }
        if !MATERIALS.contains(&s.appearance_material.as_str()) {
            s.appearance_material = "acrylic".into();
        }
        s.output_selection_saved = true;
        s
    }

    pub fn save(&self, path: &Path) {
        let Ok(text) = serde_json::to_string_pretty(self) else { return };
        // Write to a temporary file first so a crash never leaves a half-written file.
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Parses "WxH+X+Y" (Tk-compatible, as saved by every earlier version).
    pub fn geometry(&self) -> Option<(u32, u32, Option<(i32, i32)>)> {
        let mut parts = self.window_geometry.split('+');
        let (w, h) = parts.next()?.split_once('x')?;
        let size = (w.parse().ok()?, h.parse().ok()?);
        let pos = match (parts.next(), parts.next()) {
            (Some(x), Some(y)) => Some((x.parse().ok()?, y.parse().ok()?)),
            _ => None,
        };
        Some((size.0, size.1, pos))
    }

    pub fn set_geometry(&mut self, w: u32, h: u32, x: i32, y: i32) {
        self.window_geometry = format!("{w}x{h}+{x}+{y}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_geometry() {
        let mut s = Settings::default();
        s.window_geometry = "1020x610+-5+40".into();
        assert_eq!(s.geometry(), Some((1020, 610, Some((-5, 40)))));
        s.window_geometry = "900x600".into();
        assert_eq!(s.geometry(), Some((900, 600, None)));
    }
}
