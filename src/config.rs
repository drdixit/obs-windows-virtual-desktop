use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const APP_DIR_NAME: &str = "obs-windows-virtual-desktop";
const CONFIG_FILE_NAME: &str = "config.toml";

/// Root configuration persisted in TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub obs: ObsConfig,
    pub target: TargetConfig,
    pub behavior: BehaviorConfig,
}

/// OBS WebSocket v5 connection and target source settings.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObsConfig {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub scene: String,
    pub source: String,
}

impl Default for ObsConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 4455,
            password: String::new(),
            scene: String::new(),
            source: "blur_display".to_string(),
        }
    }
}

impl fmt::Debug for ObsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObsConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("password", &if self.password.is_empty() { "<empty>" } else { "<redacted>" })
            .field("scene", &self.scene)
            .field("source", &self.source)
            .finish()
    }
}

/// Target Windows 11 virtual desktop identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetConfig {
    /// Canonical Windows GUID string `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
    pub desktop_guid: Option<String>,
    /// Last known display label (e.g. "Desktop 4") used when the desktop is absent.
    pub desktop_label: Option<String>,
}

/// Automation and timing preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    pub automation_enabled: bool,
    /// Settle delay (ms) before hiding the blur source when entering the target desktop.
    pub unblur_delay_ms: u64,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            automation_enabled: true,
            unblur_delay_ms: 50,
        }
    }
}

/// Returns `%APPDATA%\obs-windows-virtual-desktop\config.toml`.
pub fn default_config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_DIR_NAME).join(CONFIG_FILE_NAME)
}

/// Loads `config.toml` from `path`, creating it with defaults if missing.
pub fn load_or_create(path: &Path) -> Result<AppConfig, String> {
    if !path.exists() {
        let cfg = AppConfig::default();
        save_atomic(path, &cfg)?;
        return Ok(cfg);
    }

    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
    toml::from_str::<AppConfig>(&raw)
        .map_err(|e| format!("failed to parse config {}: {e}", path.display()))
}

/// Writes `cfg` to `path` atomically via a sibling temporary file.
pub fn save_atomic(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
    }

    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| format!("failed to serialize config: {e}"))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(CONFIG_FILE_NAME);
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp config {}: {e}", tmp_path.display()));
    }

    // On Windows, std::fs::rename uses MoveFileExW with REPLACE_EXISTING.
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to replace config {}: {e}", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("obs_wvd_test_{tag}_{nanos}"))
            .join("config.toml")
    }

    #[test]
    fn load_or_create_creates_default_file_and_roundtrips() {
        let path = temp_config_path("create");
        let cfg = load_or_create(&path).expect("load_or_create should succeed");
        assert_eq!(cfg, AppConfig::default());
        assert!(path.exists());

        let reloaded = load_or_create(&path).expect("reload should succeed");
        assert_eq!(reloaded, cfg);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_toml_uses_defaults_for_missing_fields() {
        let path = temp_config_path("partial");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
[obs]
port = 4456
scene = "Main"
"#,
        )
        .unwrap();

        let cfg = load_or_create(&path).expect("partial toml should parse");
        assert_eq!(cfg.obs.host, "127.0.0.1");
        assert_eq!(cfg.obs.port, 4456);
        assert_eq!(cfg.obs.scene, "Main");
        assert_eq!(cfg.obs.source, "blur_display");
        assert!(cfg.behavior.automation_enabled);
        assert_eq!(cfg.behavior.unblur_delay_ms, 50);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn save_atomic_overwrites_existing_config() {
        let path = temp_config_path("overwrite");
        let mut cfg = AppConfig::default();
        save_atomic(&path, &cfg).unwrap();

        cfg.target.desktop_guid = Some("{53707B9A-4BD5-4ACC-8EC9-BCF1577211AC}".to_string());
        cfg.target.desktop_label = Some("Desktop 4".to_string());
        cfg.obs.scene = "Stream".to_string();
        cfg.behavior.automation_enabled = false;
        save_atomic(&path, &cfg).unwrap();

        let loaded = load_or_create(&path).unwrap();
        assert_eq!(loaded, cfg);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn obs_config_debug_redacts_password() {
        let obs = ObsConfig {
            password: "super-secret-password".to_string(),
            ..Default::default()
        };
        let formatted = format!("{obs:?}");
        assert!(!formatted.contains("super-secret-password"));
        assert!(formatted.contains("<redacted>"));
    }
}
