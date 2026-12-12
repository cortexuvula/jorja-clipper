use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{AppError, AppResult};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub buffer_before: f64,
    pub buffer_after: f64,
    pub clip_key: String,
    pub output_dir: Option<PathBuf>,
    pub theme: Theme,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: Theme::Dark,
        }
    }
}

impl Settings {
    /// Normalize `output_dir`: empty or whitespace-only paths become `None`,
    /// and surrounding whitespace on valid UTF-8 paths is trimmed.
    pub fn normalize_output_dir(&mut self) {
        if let Some(ref dir) = self.output_dir {
            if dir.as_os_str().is_empty() {
                self.output_dir = None;
            } else if let Some(s) = dir.to_str() {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    self.output_dir = None;
                } else if trimmed.len() != s.len() {
                    self.output_dir = Some(PathBuf::from(trimmed));
                }
            }
        }
    }

    /// Returns true if `key` is a single non-control, non-whitespace Unicode
    /// scalar value that does not conflict with the Open Video shortcut (`o`/`O`).
    pub fn is_valid_clip_key(key: &str) -> bool {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) => {
                !ch.is_control() && !ch.is_whitespace() && !ch.eq_ignore_ascii_case(&'o')
            }
            _ => false,
        }
    }

    /// Validate and clamp loaded settings in place so malformed or out-of-range
    /// persisted values cannot break application behavior.
    pub fn sanitize(&mut self) {
        let defaults = Self::default();
        if self.buffer_before.is_finite() {
            self.buffer_before = self.buffer_before.clamp(0.0, 60.0);
        } else {
            self.buffer_before = defaults.buffer_before;
        }
        if self.buffer_after.is_finite() {
            self.buffer_after = self.buffer_after.clamp(0.0, 60.0);
        } else {
            self.buffer_after = defaults.buffer_after;
        }
        if !Self::is_valid_clip_key(&self.clip_key) {
            self.clip_key = defaults.clip_key;
        }
        self.normalize_output_dir();
    }

    pub fn load() -> AppResult<Self> {
        let config_path = Self::config_path();
        Self::load_with_path(&config_path)
    }

    /// Load settings from a specific path (useful for testing).
    ///
    /// If the file does not exist, defaults are saved and returned.
    /// If the file contains corrupt JSON or invalid UTF-8, it is backed up to
    /// `<filename>.corrupt.<timestamp>`, a warning is logged, and defaults are
    /// returned so the app never crashes on startup.
    pub fn load_with_path(config_path: &Path) -> AppResult<Self> {
        let bytes = match std::fs::read(config_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let settings = Self::default();
                settings.save_to_path(config_path)?;
                return Ok(settings);
            }
            Err(e) => return Err(AppError::Io(e)),
        };

        match serde_json::from_slice::<Settings>(&bytes) {
            Ok(mut settings) => {
                settings.sanitize();
                Ok(settings)
            }
            Err(parse_err) => {
                let backup_path = backup_corrupt_config(config_path);
                match backup_path {
                    Some(ref bp) => eprintln!(
                        "[settings] Corrupt config at {} ({}); backed up to {} and reset to defaults",
                        config_path.display(),
                        parse_err,
                        bp.display()
                    ),
                    None => eprintln!(
                        "[settings] Corrupt config at {} ({}); failed to back up, resetting to defaults",
                        config_path.display(),
                        parse_err
                    ),
                }
                let defaults = Self::default();
                if let Err(save_err) = defaults.save_to_path(config_path) {
                    eprintln!(
                        "[settings] Failed to write default config to {}: {}",
                        config_path.display(),
                        save_err
                    );
                }
                Ok(defaults)
            }
        }
    }

    pub fn save(&self) -> AppResult<()> {
        let config_path = Self::config_path();
        self.save_to_path(&config_path)
    }

    /// Save settings atomically to a specific path via a unique temporary file
    /// in the same directory followed by `rename`.
    pub fn save_to_path(&self, config_path: &Path) -> AppResult<()> {
        let parent = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let content =
            serde_json::to_string_pretty(self).map_err(|e| AppError::Storage(e.to_string()))?;

        let file_name = config_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let pid = std::process::id();
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        let mut tmp_file = None;
        let mut tmp_path = PathBuf::new();
        let mut last_err = None;
        for attempt in 0..16u32 {
            tmp_path = parent.join(format!(
                ".{}.tmp.{}.{}.{}.{}",
                file_name, pid, seq, nanos, attempt
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(file) => {
                    tmp_file = Some(file);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(AppError::Io(e)),
            }
        }

        let mut file = match tmp_file {
            Some(f) => f,
            None => {
                return Err(AppError::Io(last_err.unwrap_or_else(|| {
                    std::io::Error::other("Failed to create temporary config file")
                })));
            }
        };

        if let Err(e) = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AppError::Io(e));
        }
        drop(file);

        if let Err(e) = std::fs::rename(&tmp_path, config_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AppError::Io(e));
        }

        Ok(())
    }

    pub(crate) fn config_path() -> PathBuf {
        crate::util::app_config_dir().join("config.json")
    }
}

/// Rename a corrupt config file to `<name>.corrupt.<epoch_secs>` (with a numeric
/// suffix if that backup name already exists). Returns the backup path on success.
fn backup_corrupt_config(config_path: &Path) -> Option<PathBuf> {
    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    for attempt in 0..16u32 {
        let candidate = if attempt == 0 {
            parent.join(format!("{}.corrupt.{}", file_name, ts))
        } else {
            parent.join(format!("{}.corrupt.{}.{}", file_name, ts, attempt))
        };
        if !candidate.exists() {
            if std::fs::rename(config_path, &candidate).is_ok() {
                return Some(candidate);
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_default_settings() {
        let settings = Settings::default();
        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn test_save_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        let settings = Settings {
            buffer_before: 10.0,
            buffer_after: 3.0,
            clip_key: "x".to_string(),
            output_dir: None,
            theme: Theme::Light,
        };

        settings.save_to_path(&config_path).unwrap();

        let loaded = Settings::load_with_path(&config_path).unwrap();
        assert_eq!(loaded.buffer_before, 10.0);
        assert_eq!(loaded.buffer_after, 3.0);
        assert_eq!(loaded.clip_key, "x");
        assert_eq!(loaded.theme, Theme::Light);
    }

    #[test]
    fn test_theme_serialization() {
        let dark = Theme::Dark;
        let light = Theme::Light;

        let dark_json = serde_json::to_string(&dark).unwrap();
        let light_json = serde_json::to_string(&light).unwrap();

        assert_eq!(dark_json, "\"dark\"");
        assert_eq!(light_json, "\"light\"");

        // Deserialization
        let dark_parsed: Theme = serde_json::from_str("\"dark\"").unwrap();
        let light_parsed: Theme = serde_json::from_str("\"light\"").unwrap();

        assert_eq!(dark_parsed, Theme::Dark);
        assert_eq!(light_parsed, Theme::Light);
    }

    #[test]
    fn test_settings_with_output_dir() {
        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: Some(PathBuf::from("/custom/output")),
            theme: Theme::Dark,
        };

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("/custom/output"));

        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.output_dir, Some(PathBuf::from("/custom/output")));
    }

    #[test]
    fn test_settings_none_output_dir() {
        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: Theme::Dark,
        };

        let json = serde_json::to_string(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.output_dir, None);
    }

    #[test]
    fn test_invalid_json_handling() {
        let invalid_json = "{ invalid json }";
        let result: Result<Settings, _> = serde_json::from_str(invalid_json);
        assert!(result.is_err());
    }

    #[test]
    fn test_theme_default() {
        let theme = Theme::default();
        assert_eq!(theme, Theme::Dark);
    }

    #[test]
    fn test_settings_save_and_load_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        let settings = Settings {
            buffer_before: 7.5,
            buffer_after: 2.5,
            clip_key: "z".to_string(),
            output_dir: Some(PathBuf::from("/custom/path")),
            theme: Theme::Light,
        };

        settings.save_to_path(&config_path).unwrap();
        let loaded = Settings::load_with_path(&config_path).unwrap();

        assert_eq!(loaded.buffer_before, 7.5);
        assert_eq!(loaded.buffer_after, 2.5);
        assert_eq!(loaded.clip_key, "z");
        assert_eq!(loaded.output_dir, Some(PathBuf::from("/custom/path")));
        assert_eq!(loaded.theme, Theme::Light);
    }

    #[test]
    fn test_settings_serialization_all_fields() {
        let settings = Settings {
            buffer_before: 0.0,
            buffer_after: 60.0,
            clip_key: " ".to_string(),
            output_dir: None,
            theme: Theme::Dark,
        };

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"buffer_before\":0.0"));
        assert!(json.contains("\"buffer_after\":60.0"));
        assert!(json.contains("\"clip_key\":\" \""));
        assert!(json.contains("\"output_dir\":null"));
        assert!(json.contains("\"theme\":\"dark\""));
    }

    #[test]
    fn test_settings_default() {
        let settings = Settings::default();
        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
        assert!(settings.output_dir.is_none());
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn test_settings_load_and_save_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.json");

        let original_settings = Settings {
            buffer_before: 15.0,
            buffer_after: 20.0,
            clip_key: "x".to_string(),
            output_dir: Some(PathBuf::from("/custom/output")),
            theme: Theme::Light,
        };

        original_settings.save_to_path(&config_path).unwrap();
        let loaded_settings = Settings::load_with_path(&config_path).unwrap();

        assert_eq!(loaded_settings.buffer_before, 15.0);
        assert_eq!(loaded_settings.buffer_after, 20.0);
        assert_eq!(loaded_settings.clip_key, "x");
        assert_eq!(
            loaded_settings.output_dir,
            Some(PathBuf::from("/custom/output"))
        );
        assert_eq!(loaded_settings.theme, Theme::Light);
    }

    #[test]
    fn test_settings_default_implementation() {
        let settings = Settings::default();

        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
        assert_eq!(settings.output_dir, None);
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn test_settings_load_nonexistent_file() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("nonexistent_config.json");

        let settings = Settings::load_with_path(&config_path).unwrap();

        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
        assert_eq!(settings.output_dir, None);
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn test_settings_load_corrupt_json_backs_up_and_recovers() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        fs::write(&config_path, "{ invalid json }").unwrap();

        let loaded = Settings::load_with_path(&config_path).unwrap();
        assert_eq!(loaded, Settings::default());

        // Original corrupt file should have been backed up
        let backups: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains("config.json.corrupt.")
            })
            .collect();
        assert_eq!(backups.len(), 1, "Expected exactly one corrupt backup file");
        assert_eq!(
            fs::read_to_string(backups[0].path()).unwrap(),
            "{ invalid json }"
        );

        // Fresh valid default config should now exist at config_path
        let reloaded: Settings =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(reloaded, Settings::default());
    }

    #[test]
    fn test_settings_load_legacy_partial_json_fills_defaults() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        // Older schema missing `theme` and `output_dir`
        fs::write(
            &config_path,
            r#"{"buffer_before": 12.0, "buffer_after": 8.0, "clip_key": "k"}"#,
        )
        .unwrap();

        let loaded = Settings::load_with_path(&config_path).unwrap();
        assert_eq!(loaded.buffer_before, 12.0);
        assert_eq!(loaded.buffer_after, 8.0);
        assert_eq!(loaded.clip_key, "k");
        assert_eq!(loaded.output_dir, None);
        assert_eq!(loaded.theme, Theme::Dark);
    }

    #[test]
    fn test_settings_load_clamps_and_sanitizes_invalid_values() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        fs::write(
            &config_path,
            r#"{
                "buffer_before": -5.0,
                "buffer_after": 999.0,
                "clip_key": "o",
                "output_dir": "   ",
                "theme": "light"
            }"#,
        )
        .unwrap();

        let loaded = Settings::load_with_path(&config_path).unwrap();
        assert_eq!(loaded.buffer_before, 0.0);
        assert_eq!(loaded.buffer_after, 60.0);
        assert_eq!(loaded.clip_key, "c");
        assert_eq!(loaded.output_dir, None);
        assert_eq!(loaded.theme, Theme::Light);
    }

    #[test]
    fn test_settings_save_atomic_leaves_no_temp_files() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");

        let settings = Settings::default();
        settings.save_to_path(&config_path).unwrap();

        let entries: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json"]);
    }

    #[test]
    fn test_settings_save_to_path_creates_directories() {
        let temp_dir = TempDir::new().unwrap();
        let nested_path = temp_dir
            .path()
            .join("level1")
            .join("level2")
            .join("config.json");

        let settings = Settings::default();

        let result = settings.save_to_path(&nested_path);
        assert!(result.is_ok());
        assert!(nested_path.exists());
    }

    #[test]
    fn test_settings_load_with_path_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.json");

        let original = Settings {
            buffer_before: 12.5,
            buffer_after: 8.3,
            clip_key: "z".to_string(),
            output_dir: None,
            theme: Theme::Light,
        };

        let save_result = original.save_to_path(&config_path);
        assert!(save_result.is_ok());

        let loaded_result = Settings::load_with_path(&config_path);
        assert!(loaded_result.is_ok());

        let loaded = loaded_result.unwrap();
        assert_eq!(loaded.buffer_before, 12.5);
        assert_eq!(loaded.buffer_after, 8.3);
        assert_eq!(loaded.clip_key, "z");
        assert_eq!(loaded.theme, Theme::Light);
    }

    #[test]
    fn test_settings_save_to_path_with_nested_directories() {
        let temp_dir = TempDir::new().unwrap();
        let nested_path = temp_dir
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("config.json");

        let settings = Settings::default();

        let result = settings.save_to_path(&nested_path);
        assert!(result.is_ok());
        assert!(nested_path.exists());

        let loaded = Settings::load_with_path(&nested_path).unwrap();
        assert_eq!(loaded.buffer_before, settings.buffer_before);
    }

    #[test]
    fn test_settings_load_with_path_nonexistent_creates_default() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("nonexistent.json");

        assert!(!config_path.exists());

        let result = Settings::load_with_path(&config_path);
        assert!(result.is_ok());
        assert!(config_path.exists());

        let settings = result.unwrap();
        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
    }
}
