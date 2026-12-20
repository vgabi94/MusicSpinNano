use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;

pub const DEFAULT_RECORD_SPEED_RPM: f64 = 16.667;
pub const MIN_SPIN_SPEED_RPM: f64 = 1.0;
pub const MAX_SPIN_SPEED_RPM: f64 = 500.0;
pub const DEFAULT_SPIN_SPEED_RPM: f64 = 45.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppSettings {
    pub schema_version: u32,
    pub output_device: Option<String>,
    pub exclusive_mode: bool,
    pub volume: f64,
    pub muted: bool,
    pub watch_library: bool,
    pub repeat: String,
    pub shuffle: bool,
    pub playback_buffer_ms: u32,
    pub tray_icon: bool,
    pub gapless: bool,
    pub normalization: String,
    pub normalization_target_lufs: f64,
    pub normalization_preamp_db: f64,
    pub theme: String,
    pub disc_art_mode: String,
    pub disc_skin: Option<String>,
    pub volume_in_decibels: bool,
    pub record_speed_rpm: f64,
    pub spin_enabled: bool,
    pub spin_speed_rpm: f64,
    pub spin_scale: f64,
    pub equalizer_enabled: bool,
    pub equalizer_gains: Option<Vec<f64>>,
    pub equalizer_preamp_db: f64,
    pub equalizer_preset: Option<String>,
    pub equalizer_presets: Option<BTreeMap<String, Vec<f64>>>,
    pub check_updates_at_startup: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            output_device: None,
            exclusive_mode: false,
            volume: 1.0,
            muted: false,
            watch_library: false,
            repeat: "off".to_string(),
            shuffle: false,
            playback_buffer_ms: 2000,
            tray_icon: true,
            gapless: true,
            normalization: "off".to_string(),
            normalization_target_lufs: -18.0,
            normalization_preamp_db: 0.0,
            theme: "dark".to_string(),
            disc_art_mode: "full".to_string(),
            disc_skin: None,
            volume_in_decibels: false,
            record_speed_rpm: DEFAULT_RECORD_SPEED_RPM,
            spin_enabled: true,
            spin_speed_rpm: DEFAULT_SPIN_SPEED_RPM,
            spin_scale: 100.0,
            equalizer_enabled: false,
            equalizer_gains: None,
            equalizer_preamp_db: 0.0,
            equalizer_preset: Some("flat".to_string()),
            equalizer_presets: None,
            check_updates_at_startup: true,
            extra: BTreeMap::new(),
        }
    }
}

impl AppSettings {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let settings = serde_json::from_str(&raw)?;
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn is_dark(&self) -> bool {
        !self.theme.eq_ignore_ascii_case("light")
    }

    pub fn is_full_disc_art(&self) -> bool {
        self.disc_art_mode.eq_ignore_ascii_case("full")
    }

    pub fn effective_spin_speed_rpm(&self) -> f64 {
        if self.spin_speed_rpm.is_finite() {
            self.spin_speed_rpm.clamp(MIN_SPIN_SPEED_RPM, MAX_SPIN_SPEED_RPM)
        } else {
            DEFAULT_SPIN_SPEED_RPM
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_unknown_musicspin_desktop_fields_on_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("settings.json");
        std::fs::write(
            &file,
            r#"{
                "SchemaVersion": 1,
                "Theme": "light",
                "ExclusiveMode": true,
                "TurntableDesign": "walnut",
                "ShelfTilt": 62.0
            }"#,
        )
        .unwrap();

        let mut loaded = AppSettings::load(&file).unwrap();
        assert!(!loaded.is_dark());
        assert!(loaded.exclusive_mode);
        assert_eq!(loaded.extra.get("TurntableDesign"), Some(&Value::from("walnut")));

        loaded.spin_scale = 50.0;
        loaded.save(&file).unwrap();

        let reloaded = AppSettings::load(&file).unwrap();
        assert_eq!(reloaded.spin_scale, 50.0);
        assert_eq!(reloaded.extra.get("TurntableDesign"), Some(&Value::from("walnut")));
        assert_eq!(reloaded.extra.get("ShelfTilt"), Some(&Value::from(62.0)));
    }

    #[test]
    fn missing_file_returns_default_and_corrupt_json_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist.json");
        assert_eq!(AppSettings::load(&missing).unwrap(), AppSettings::default());

        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, "{ not valid json").unwrap();
        assert!(AppSettings::load(&bad).is_err());
    }

    #[test]
    fn disc_skin_and_spin_settings_default_and_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("settings.json");

        let mut s = AppSettings::default();
        assert_eq!(s.disc_art_mode, "full");
        assert!(s.is_full_disc_art());
        assert_eq!(s.disc_skin, None);
        assert_eq!(s.spin_speed_rpm, DEFAULT_SPIN_SPEED_RPM);
        assert_eq!(s.effective_spin_speed_rpm(), DEFAULT_SPIN_SPEED_RPM);

        s.disc_skin = Some("cd-graphite-square".to_string());
        s.spin_speed_rpm = 180.0;
        s.save(&file).unwrap();

        let reloaded = AppSettings::load(&file).unwrap();
        assert!(reloaded.is_full_disc_art());
        assert_eq!(reloaded.disc_skin.as_deref(), Some("cd-graphite-square"));
        assert_eq!(reloaded.spin_speed_rpm, 180.0);
        assert!(reloaded.spin_enabled);

        let mut no_spin = reloaded;
        no_spin.spin_enabled = false;
        no_spin.disc_skin = Some("jewel-case".to_string());
        no_spin.spin_speed_rpm = 999.0;
        assert_eq!(no_spin.effective_spin_speed_rpm(), MAX_SPIN_SPEED_RPM);
        no_spin.spin_speed_rpm = 0.0;
        assert_eq!(no_spin.effective_spin_speed_rpm(), MIN_SPIN_SPEED_RPM);
        no_spin.spin_speed_rpm = f64::NAN;
        assert_eq!(no_spin.effective_spin_speed_rpm(), DEFAULT_SPIN_SPEED_RPM);
        no_spin.spin_speed_rpm = 33.0;
        no_spin.save(&file).unwrap();
        let reloaded2 = AppSettings::load(&file).unwrap();
        assert!(!reloaded2.spin_enabled);
        assert_eq!(reloaded2.disc_skin.as_deref(), Some("jewel-case"));
        assert_eq!(reloaded2.spin_speed_rpm, 33.0);
    }

    #[test]
    fn recent_playback_equalizer_normalization_and_watch_settings_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("settings.json");

        let mut s = AppSettings::default();
        s.volume = 0.725;
        s.muted = true;
        s.volume_in_decibels = true;
        s.repeat = "one".to_string();
        s.shuffle = true;
        s.normalization = "auto".to_string();
        s.normalization_target_lufs = -20.0;
        s.normalization_preamp_db = -1.5;
        s.equalizer_enabled = true;
        s.equalizer_gains = Some(vec![5.0, 4.0, 2.0, -1.0, -2.0, -1.0, 1.0, 3.0, 4.0, 5.0]);
        s.equalizer_preamp_db = -2.0;
        s.equalizer_preset = Some("rock".to_string());
        s.watch_library = true;
        s.check_updates_at_startup = false;
        s.save(&file).unwrap();

        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(raw.contains("\"Muted\": true"));
        assert!(raw.contains("\"VolumeInDecibels\": true"));
        assert!(raw.contains("\"EqualizerEnabled\": true"));
        assert!(raw.contains("\"WatchLibrary\": true"));
        assert!(raw.contains("\"CheckUpdatesAtStartup\": false"));

        let loaded = AppSettings::load(&file).unwrap();
        assert_eq!(loaded, s);

        // Older settings.json missing newer fields loads cleanly with sensible defaults
        let legacy = tmp.path().join("legacy.json");
        std::fs::write(&legacy, r#"{"SchemaVersion": 1, "Volume": 0.8}"#).unwrap();
        let l = AppSettings::load(&legacy).unwrap();
        assert!((l.volume - 0.8).abs() < 1e-9);
        assert!(!l.muted);
        assert!(l.spin_enabled);
        assert_eq!(l.disc_art_mode, "full");
        assert_eq!(l.disc_skin, None);
        assert_eq!(l.normalization, "off");
        assert!(!l.equalizer_enabled);
        assert!(!l.watch_library);
        assert!(l.check_updates_at_startup);
    }
}
