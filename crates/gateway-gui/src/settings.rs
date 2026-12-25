//! Cross-platform GUI connection settings.
//!
//! Environment variables override values loaded from the platform config
//! file; the settings file lives at `<config_root>/mcp-gateway/gui.json`.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use gateway_api::paths;
use serde::{Deserialize, Serialize};

pub const DEFAULT_URL: &str = "http://127.0.0.1:8931";
pub const ENV_URL: &str = "MCP_GATEWAY_MANAGEMENT_URL";
pub const ENV_TOKEN: &str = "MCP_GATEWAY_ADMIN_TOKEN";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    pub url: String,
    pub token: String,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_string(),
            token: String::new(),
        }
    }
}

impl fmt::Debug for GuiSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuiSettings")
            .field("url", &self.url)
            .field("token", &if self.token.is_empty() { "" } else { "***" })
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSettings {
    pub settings: GuiSettings,
    pub path: Option<PathBuf>,
    pub warning: Option<String>,
    pub from_file: bool,
    pub env_override: bool,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve settings from an optional file path, environment overrides and
/// path-resolution error. Pure function to keep platform behavior testable.
pub fn resolve(
    path: Option<&Path>,
    env_url: Option<String>,
    env_token: Option<String>,
    path_error: Option<String>,
) -> ResolvedSettings {
    let mut settings = GuiSettings::default();
    let mut warnings = Vec::new();
    let mut from_file = false;

    if let Some(path) = path {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<GuiSettings>(&text) {
                Ok(parsed) => {
                    settings = parsed;
                    from_file = true;
                }
                Err(err) => warnings.push(format!("settings {}: {err}", path.display())),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => warnings.push(format!("settings {}: {err}", path.display())),
        }
    } else if let Some(err) = path_error {
        warnings.push(err);
    }

    let mut env_override = false;
    if let Some(url) = non_empty(env_url) {
        settings.url = url;
        env_override = true;
    }
    if let Some(token) = non_empty(env_token) {
        settings.token = token;
        env_override = true;
    }
    settings.url = settings.url.trim().trim_end_matches('/').to_string();
    if settings.url.is_empty() {
        settings.url = DEFAULT_URL.to_string();
    }

    ResolvedSettings {
        settings,
        path: path.map(Path::to_path_buf),
        warning: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("; "))
        },
        from_file,
        env_override,
    }
}

/// Resolve settings from the platform config path and process environment.
pub fn load_current() -> ResolvedSettings {
    let (path, path_error) = match paths::gui_settings_path() {
        Ok(path) => (Some(path), None),
        Err(err) => (None, Some(err)),
    };
    resolve(
        path.as_deref(),
        std::env::var(ENV_URL).ok(),
        std::env::var(ENV_TOKEN).ok(),
        path_error,
    )
}

/// Save settings atomically, creating parent directories and restricting Unix
/// permissions to 0600.
pub fn save_to(path: &Path, settings: &GuiSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("create {}: {err}", parent.display()))?;
    }
    let data = serde_json::to_vec_pretty(settings)
        .map_err(|err| format!("encode settings: {err}"))?;
    let tmp = path.with_extension("json.tmp");

    #[cfg(unix)]
    let write_result = (|| -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()
    })();
    #[cfg(not(unix))]
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {err}", tmp.display()));
    }

    if let Err(err) = gateway_api::fsutil::replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("replace {}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mcp-gateway-gui-settings-{}-{}-{tag}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("mcp-gateway").join("gui.json")
    }

    #[test]
    fn missing_file_uses_default_url() {
        let path = temp_file("missing");
        let resolved = resolve(Some(&path), None, None, None);
        assert_eq!(resolved.settings.url, DEFAULT_URL);
        assert!(!resolved.from_file);
        assert!(resolved.warning.is_none());
    }

    #[test]
    fn file_settings_load_and_env_overrides() {
        let path = temp_file("override");
        let saved = GuiSettings {
            url: "http://10.0.0.2:9999/".into(),
            token: "file-token".into(),
        };
        save_to(&path, &saved).unwrap();
        let resolved = resolve(Some(&path), None, None, None);
        let expected = GuiSettings {
            url: "http://10.0.0.2:9999".into(),
            token: "file-token".into(),
        };
        assert_eq!(resolved.settings, expected);
        assert!(resolved.from_file);
        assert!(!resolved.env_override);

        let resolved = resolve(
            Some(&path),
            Some(" http://127.0.0.1:8931/ ".into()),
            Some(" env-token ".into()),
            None,
        );
        assert_eq!(resolved.settings.url, "http://127.0.0.1:8931");
        assert_eq!(resolved.settings.token, "env-token");
        assert!(resolved.env_override);
    }

    #[test]
    fn save_to_replaces_existing_file() {
        let path = temp_file("replace");
        let first = GuiSettings {
            url: "http://127.0.0.1:8931".into(),
            token: "old".into(),
        };
        let second = GuiSettings {
            url: "http://127.0.0.1:9999".into(),
            token: "new".into(),
        };
        save_to(&path, &first).unwrap();
        save_to(&path, &second).unwrap();
        let resolved = resolve(Some(&path), None, None, None);
        assert_eq!(resolved.settings, second);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn malformed_file_reports_warning_and_keeps_defaults() {
        let path = temp_file("bad");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        let resolved = resolve(Some(&path), None, None, None);
        assert_eq!(resolved.settings.url, DEFAULT_URL);
        assert!(resolved.warning.is_some());
        assert!(!resolved.from_file);
    }

    #[test]
    fn settings_debug_redacts_token() {
        let settings = GuiSettings {
            url: "http://127.0.0.1:8931".into(),
            token: "super-secret".into(),
        };
        let text = format!("{settings:?}");
        assert!(!text.contains("super-secret"));
        assert!(text.contains("***"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("mode");
        save_to(
            &path,
            &GuiSettings {
                url: DEFAULT_URL.into(),
                token: "t".into(),
            },
        )
        .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }
}
