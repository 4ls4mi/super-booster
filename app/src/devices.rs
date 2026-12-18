//! Audio endpoint lists and the automatic playback/source choice
//! (a port of the Qt app's `PlaybackSelection`).

use serde::Deserialize;

pub const DIGITAL_SOURCE: &str = "windows-digital";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_digital: bool,
    pub is_physical_playback: bool,
    pub is_console_default: bool,
    pub is_multimedia_default: bool,
    pub is_communications_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct DeviceLists {
    pub outputs: Vec<Device>,
    pub inputs: Vec<Device>,
}

impl DeviceLists {
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    pub fn windows_output(&self) -> Option<&Device> {
        self.outputs.iter().find(|d| d.is_default)
    }

    pub fn name_of(&self, id: &str) -> Option<&str> {
        self.outputs.iter().find(|d| d.id == id).map(|d| d.name.as_str())
    }
}

pub fn available(outputs: &[Device], id: &str) -> bool {
    !id.is_empty() && outputs.iter().any(|d| d.id == id)
}

/// The saved playback device, or the best automatic choice that is not `capture`.
pub fn output(outputs: &[Device], saved: &str, capture: &str) -> String {
    if available(outputs, saved) {
        return saved.to_owned();
    }
    let (mut comms, mut media, mut console, mut physical, mut other) =
        (String::new(), String::new(), String::new(), String::new(), String::new());
    for d in outputs {
        if d.id.is_empty() || d.id == capture || d.is_digital {
            continue;
        }
        if d.is_communications_default {
            if d.is_default || (d.is_console_default && comms.is_empty()) {
                comms = d.id.clone();
            }
            continue;
        }
        if d.is_default {
            media = d.id.clone();
        }
        if d.is_console_default {
            console = d.id.clone();
        }
        if physical.is_empty() && d.is_physical_playback {
            physical = d.id.clone();
        }
        if other.is_empty() {
            other = d.id.clone();
        }
    }
    [media, console, physical, comms, other]
        .into_iter()
        .find(|c| !c.is_empty())
        .unwrap_or_default()
}

/// An enabled digital output (other than `playback`) that can carry Windows audio.
pub fn digital_source(outputs: &[Device], playback: &str, require_unique: bool) -> String {
    if !available(outputs, playback) {
        return String::new();
    }
    let mut first = String::new();
    let mut windows_digital = String::new();
    for d in outputs {
        if d.id.is_empty() || d.id == playback || !d.is_digital {
            continue;
        }
        if !first.is_empty() && require_unique {
            return String::new();
        }
        if first.is_empty() {
            first = d.id.clone();
        }
        if d.is_default || (windows_digital.is_empty() && d.is_console_default) {
            windows_digital = d.id.clone();
        }
    }
    if windows_digital.is_empty() { first } else { windows_digital }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, f: impl FnOnce(&mut Device)) -> Device {
        let mut d = Device { id: id.into(), name: id.into(), ..Default::default() };
        f(&mut d);
        d
    }

    #[test]
    fn prefers_media_default_and_skips_capture_and_digital() {
        let outs = vec![
            dev("spdif", |d| { d.is_digital = true; d.is_default = true; }),
            dev("phones", |d| d.is_physical_playback = true),
            dev("speakers", |d| d.is_default = true),
        ];
        assert_eq!(output(&outs, "", ""), "speakers");
        assert_eq!(output(&outs, "", "speakers"), "phones");
        assert_eq!(output(&outs, "phones", ""), "phones");
        assert_eq!(digital_source(&outs, "phones", false), "spdif");
    }
}
