//! User preferences, stored as one readable JSON file and written atomically.
//
// Follows Spotifast (MIT), src/settings.rs: plain JSON with `#[serde(default)]`
// so missing or unknown fields stay backward compatible.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::write_file_atomic;
use crate::theme::ThemeMode;

pub const SETTINGS_PATH: &str = "cache/settings.json";

fn default_volume() -> f32 {
    1.0
}

fn default_autoplay() -> bool {
    true
}

/// Saved user preferences for the app window.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeMode,
    /// Remembered listening volume from `0.0` to `1.0`.
    #[serde(default = "default_volume")]
    pub volume: f32,
    /// Whether audio output is muted (preserving `volume` for unmute).
    #[serde(default)]
    pub muted: bool,
    /// Whether a radio of the last song carries on when the queue ends.
    #[serde(default = "default_autoplay")]
    pub autoplay: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            volume: default_volume(),
            muted: false,
            autoplay: default_autoplay(),
        }
    }
}

impl Settings {
    /// Active output volume (`0.0` when muted, otherwise `volume`).
    pub fn effective_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }
    /// Load settings from `path`, falling back to defaults if the file is
    /// missing, unreadable, or malformed.
    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut parsed: Self = serde_json::from_str(&raw).unwrap_or_default();
        if !parsed.volume.is_finite() {
            parsed.volume = default_volume();
        } else {
            parsed.volume = parsed.volume.clamp(0.0, 1.0);
        }
        parsed
    }

    /// Write settings atomically to `path` as pretty-printed JSON.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        write_file_atomic(path, &json, false)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "yumu-settings-test-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_returns_defaults() {
        let dir = TestDir::new("missing");
        let loaded = Settings::load_from(&dir.path("settings.json"));
        assert_eq!(loaded, Settings::default());
        assert_eq!(loaded.theme, ThemeMode::Dark);
    }

    #[test]
    fn save_and_load_round_trip_light_and_dark() {
        let dir = TestDir::new("roundtrip");
        let path = dir.path("nested/settings.json");

        let light = Settings {
            theme: ThemeMode::Light,
            volume: 0.75,
            muted: false,
            autoplay: true,
        };
        light.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), light);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"theme\": \"light\""));
        assert!(raw.ends_with('\n'));

        let dark_muted = Settings {
            theme: ThemeMode::Dark,
            volume: 0.2,
            muted: true,
            autoplay: false,
        };
        dark_muted.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded, dark_muted);
        assert_eq!(loaded.effective_volume(), 0.0);
    }

    #[test]
    fn corrupt_and_unknown_values_fall_back_to_defaults() {
        let dir = TestDir::new("corrupt");
        let path = dir.path("settings.json");

        fs::write(&path, "{ not valid json").unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());

        fs::write(&path, r#"{"theme": "neon-future"}"#).unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());

        fs::write(&path, r#"{"theme": "dark", "volume": 5.0}"#).unwrap();
        assert_eq!(Settings::load_from(&path).volume, 1.0);

        fs::write(&path, r#"{"theme": "dark", "volume": -2.0}"#).unwrap();
        assert_eq!(Settings::load_from(&path).volume, 0.0);
    }

    #[test]
    fn unknown_and_missing_fields_are_tolerated() {
        let dir = TestDir::new("compat");
        let path = dir.path("settings.json");

        fs::write(&path, r#"{"theme": "light", "future_flag": true}"#).unwrap();
        assert_eq!(
            Settings::load_from(&path),
            Settings {
                theme: ThemeMode::Light,
                volume: 1.0,
                muted: false,
                autoplay: true,
            }
        );

        fs::write(&path, r#"{"future_flag": true}"#).unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
    }
}
