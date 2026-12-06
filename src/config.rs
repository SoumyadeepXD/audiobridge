use crate::control::{Control, MAX_GAIN_DB, NUM_BANDS};
use crate::engine::{CaptureMode, EngineConfig, ExclusiveFormat};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct EqPreset {
    pub name: &'static str,
    pub preamp_db: f32,
    pub gains_db: [f32; NUM_BANDS],
}

pub const EQ_PRESETS: [EqPreset; 5] = [
    EqPreset {
        name: "Flat",
        preamp_db: 0.0,
        gains_db: [0.0; NUM_BANDS],
    },
    EqPreset {
        name: "Bass boost",
        preamp_db: -3.0,
        gains_db: [5.5, 4.5, 3.0, 1.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    EqPreset {
        name: "Vocal",
        preamp_db: -1.5,
        gains_db: [-2.0, -1.5, 0.0, 1.5, 3.0, 4.0, 3.5, 2.0, 0.5, -1.0],
    },
    EqPreset {
        name: "Treble",
        preamp_db: -2.0,
        gains_db: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.5, 4.0, 5.0, 5.5],
    },
    EqPreset {
        name: "Loudness",
        preamp_db: -3.5,
        gains_db: [5.0, 4.0, 2.0, 0.0, -1.0, -1.0, 0.5, 2.5, 4.0, 4.5],
    },
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub capture_device: Option<String>,
    pub capture_mode: CaptureMode,
    pub output_device: Option<String>,
    pub latency_ms: u32,
    pub sample_rate: Option<u32>,
    pub volume: f32,
    pub muted: bool,
    pub eq_enabled: bool,
    pub eq_preset: String,
    pub preamp_db: f32,
    pub eq_bands: [f32; NUM_BANDS],
    pub include_lfe: bool,
    pub exclusive_mode: bool,
    pub exclusive_format: ExclusiveFormat,
    pub advanced_capture: bool,
    pub start_on_login: bool,
    pub first_run_acknowledged: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            capture_device: None,
            capture_mode: CaptureMode::Auto,
            output_device: None,
            latency_ms: 60,
            sample_rate: None,
            volume: 1.0,
            muted: false,
            eq_enabled: false,
            eq_preset: "Flat".to_string(),
            preamp_db: 0.0,
            eq_bands: [0.0; NUM_BANDS],
            include_lfe: false,
            exclusive_mode: false,
            exclusive_format: ExclusiveFormat::default(),
            advanced_capture: false,
            start_on_login: false,
            first_run_acknowledged: false,
        }
    }
}

impl AppSettings {
    pub fn sanitized(mut self) -> Self {
        self.latency_ms = self.latency_ms.clamp(30, 500);
        self.volume = self.volume.clamp(0.0, 2.0);
        self.preamp_db = self.preamp_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
        for g in &mut self.eq_bands {
            *g = g.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
        }
        if self.capture_device.as_deref() == Some("AudioBridge Tap Aggregate") {
            self.capture_device = None;
            self.capture_mode = CaptureMode::Auto;
        }
        if self.sample_rate == Some(0) {
            self.sample_rate = None;
        }
        if self.eq_preset.eq_ignore_ascii_case("Bass boost") {
            self.eq_preset = "Bass boost".to_string();
        }
        self
    }

    pub fn to_engine_config(&self) -> EngineConfig {
        EngineConfig {
            capture_device: self.capture_device.clone(),
            capture_mode: self.capture_mode,
            output_device: self.output_device.clone(),
            latency_ms: self.latency_ms.clamp(30, 500),
            sample_rate: self.sample_rate,
            exclusive_mode: self.exclusive_mode,
            exclusive_format: self.exclusive_format,
        }
    }

    pub fn apply_to_control(&self, ctl: &Control) {
        ctl.set_volume(self.volume);
        ctl.set_muted(self.muted);
        ctl.set_include_lfe(self.include_lfe);
        ctl.set_eq_enabled(self.eq_enabled);
        ctl.set_preamp_db(self.preamp_db);
        ctl.set_all_bands_db(&self.eq_bands);
    }

    pub fn default_config_path() -> PathBuf {
        config_base_dir().join("AudioBridge").join("settings.json")
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let parsed: AppSettings = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid JSON in {}", path.display()))?;
                Ok(parsed.sanitized())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let clean = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&clean)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).with_context(|| format!("failed to write {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to move {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }
}

fn config_base_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support");
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg);
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".config");
    }
    PathBuf::from(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_config_returns_defaults() {
        let dir =
            std::env::temp_dir().join(format!("audiobridge-test-missing-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        let cfg = AppSettings::load_from_path(&path).unwrap();
        assert_eq!(cfg, AppSettings::default());
        assert_eq!(cfg.latency_ms, 60);
        assert_eq!(cfg.volume, 1.0);
        assert!(!cfg.include_lfe);
    }

    #[test]
    fn config_round_trip_and_sanitization() {
        let dir = std::env::temp_dir().join(format!("audiobridge-test-rt-{}", std::process::id()));
        let path = dir.join("nested").join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let settings = AppSettings {
            capture_device: Some("BlackHole 2ch".to_string()),
            output_device: Some("External Headphones".to_string()),
            latency_ms: 900, // should clamp to 500
            sample_rate: Some(96000),
            volume: 3.5, // should clamp to 2.0
            muted: true,
            eq_enabled: true,
            eq_preset: "Bass Boost".to_string(),
            preamp_db: -20.0, // should clamp to -12.0
            eq_bands: [25.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -25.0],
            include_lfe: true,
            exclusive_mode: true,
            first_run_acknowledged: true,
            ..AppSettings::default()
        };

        settings.save_to_path(&path).unwrap();
        let loaded = AppSettings::load_from_path(&path).unwrap();
        assert_eq!(loaded.capture_device.as_deref(), Some("BlackHole 2ch"));
        assert_eq!(loaded.output_device.as_deref(), Some("External Headphones"));
        assert_eq!(loaded.latency_ms, 500);
        assert_eq!(loaded.sample_rate, Some(96000));
        assert_eq!(loaded.volume, 2.0);
        assert!(loaded.muted);
        assert!(loaded.eq_enabled);
        assert_eq!(loaded.preamp_db, -12.0);
        assert_eq!(loaded.eq_bands[0], 12.0);
        assert_eq!(loaded.eq_bands[9], -12.0);
        assert!(loaded.include_lfe);
        assert!(loaded.exclusive_mode);
        assert!(loaded.first_run_acknowledged);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_internal_tap_aggregate_capture_device() {
        let s = AppSettings {
            capture_device: Some("AudioBridge Tap Aggregate".to_string()),
            capture_mode: CaptureMode::CpalInput,
            ..AppSettings::default()
        }
        .sanitized();
        assert_eq!(s.capture_device, None);
        assert_eq!(s.capture_mode, CaptureMode::Auto);
    }
}
