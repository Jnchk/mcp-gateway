//! Platform-specific user config and cache paths for mcp-gateway.
//!
//! Linux/other Unix follows XDG (`XDG_CONFIG_HOME` / `XDG_CACHE_HOME`) with
//! `~/.config` / `~/.cache` fallbacks. macOS uses
//! `~/Library/Application Support` and `~/Library/Caches`. Windows uses
//! `%APPDATA%` and `%LOCALAPPDATA%`, falling back to `%USERPROFILE%`.

use std::ffi::OsString;
use std::path::PathBuf;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Linux,
    MacOs,
    Windows,
}

fn current_platform() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        Platform::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Platform::Linux
    }
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|v| !v.to_string_lossy().trim().is_empty())
}

fn config_root_for<F>(platform: Platform, get: &F) -> Result<PathBuf, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    match platform {
        Platform::Windows => {
            if let Some(appdata) = non_empty(get("APPDATA")) {
                return Ok(PathBuf::from(appdata));
            }
            let profile = non_empty(get("USERPROFILE")).ok_or_else(|| {
                "cannot resolve Windows config directory: set APPDATA or USERPROFILE".to_string()
            })?;
            Ok(PathBuf::from(profile)
                .join("AppData")
                .join("Roaming"))
        }
        Platform::MacOs => {
            let home = non_empty(get("HOME")).ok_or_else(|| {
                "cannot resolve macOS config directory: set HOME".to_string()
            })?;
            Ok(PathBuf::from(home)
                .join("Library")
                .join("Application Support"))
        }
        Platform::Linux => {
            if let Some(xdg) = non_empty(get("XDG_CONFIG_HOME")) {
                return Ok(PathBuf::from(xdg));
            }
            let home = non_empty(get("HOME")).ok_or_else(|| {
                "cannot resolve config directory: set XDG_CONFIG_HOME or HOME".to_string()
            })?;
            Ok(PathBuf::from(home).join(".config"))
        }
    }
}

fn cache_root_for<F>(platform: Platform, get: &F) -> Result<PathBuf, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    match platform {
        Platform::Windows => {
            if let Some(local) = non_empty(get("LOCALAPPDATA")) {
                return Ok(PathBuf::from(local));
            }
            let profile = non_empty(get("USERPROFILE")).ok_or_else(|| {
                "cannot resolve Windows cache directory: set LOCALAPPDATA or USERPROFILE"
                    .to_string()
            })?;
            Ok(PathBuf::from(profile).join("AppData").join("Local"))
        }
        Platform::MacOs => {
            let home = non_empty(get("HOME")).ok_or_else(|| {
                "cannot resolve macOS cache directory: set HOME".to_string()
            })?;
            Ok(PathBuf::from(home).join("Library").join("Caches"))
        }
        Platform::Linux => {
            if let Some(xdg) = non_empty(get("XDG_CACHE_HOME")) {
                return Ok(PathBuf::from(xdg));
            }
            let home = non_empty(get("HOME")).ok_or_else(|| {
                "cannot resolve cache directory: set XDG_CACHE_HOME or HOME".to_string()
            })?;
            Ok(PathBuf::from(home).join(".cache"))
        }
    }
}

fn upload_dir_for<F>(platform: Platform, get: &F) -> Result<PathBuf, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    Ok(cache_root_for(platform, get)?
        .join("mcp-gateway")
        .join("uploads"))
}

/// Platform user config root (`~/.config`, `~/Library/Application Support`,
/// `%APPDATA%`).
pub fn config_root() -> Result<PathBuf, String> {
    config_root_for(current_platform(), &|key| std::env::var_os(key))
}

/// Platform user cache root (`~/.cache`, `~/Library/Caches`,
/// `%LOCALAPPDATA%`).
pub fn cache_root() -> Result<PathBuf, String> {
    cache_root_for(current_platform(), &|key| std::env::var_os(key))
}

/// Directory holding this application's config files (`mcp-gateway`).
pub fn app_config_dir() -> Result<PathBuf, String> {
    Ok(config_root()?.join("mcp-gateway"))
}

/// Default gateway config path:
/// `<config_root>/mcp-gateway/config.json`.
pub fn default_config_path() -> Result<PathBuf, String> {
    Ok(app_config_dir()?.join("config.json"))
}

/// GUI connection/settings file:
/// `<config_root>/mcp-gateway/gui.json`.
pub fn gui_settings_path() -> Result<PathBuf, String> {
    Ok(app_config_dir()?.join("gui.json"))
}

/// Default gateway-local upload staging directory:
/// `<cache_root>/mcp-gateway/uploads`.
pub fn upload_dir() -> Result<PathBuf, String> {
    upload_dir_for(current_platform(), &|key| std::env::var_os(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(env: &'a [(&'a str, &'a str)], key: &str) -> Option<OsString> {
        env.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| OsString::from(*v))
    }

    fn lookup<'a>(env: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| get(env, key)
    }

    #[test]
    fn linux_paths_follow_xdg_with_home_fallback() {
        let env = [("HOME", "/home/alice"), ("XDG_CONFIG_HOME", "/cfg "), ("XDG_CACHE_HOME", "/cache")];
        let get = lookup(&env);
        assert_eq!(
            config_root_for(Platform::Linux, &get).unwrap(),
            PathBuf::from("/cfg ")
        );
        assert_eq!(
            cache_root_for(Platform::Linux, &get).unwrap(),
            PathBuf::from("/cache")
        );
        assert_eq!(
            upload_dir_for(Platform::Linux, &get).unwrap(),
            PathBuf::from("/cache").join("mcp-gateway").join("uploads")
        );

        let env = [("HOME", "/home/alice"), ("XDG_CONFIG_HOME", "   ")];
        let get = lookup(&env);
        assert_eq!(
            config_root_for(Platform::Linux, &get).unwrap(),
            PathBuf::from("/home/alice").join(".config")
        );
        assert_eq!(
            cache_root_for(Platform::Linux, &get).unwrap(),
            PathBuf::from("/home/alice").join(".cache")
        );
    }

    #[test]
    fn macos_paths_use_application_support_and_caches() {
        let env = [("HOME", "/Users/alice"), ("XDG_CONFIG_HOME", "/ignored")];
        let get = lookup(&env);
        let config = config_root_for(Platform::MacOs, &get).unwrap();
        assert_eq!(
            config,
            PathBuf::from("/Users/alice")
                .join("Library")
                .join("Application Support")
        );
        assert_eq!(
            upload_dir_for(Platform::MacOs, &get).unwrap(),
            PathBuf::from("/Users/alice/Library/Caches")
                .join("mcp-gateway")
                .join("uploads")
        );
    }

    #[test]
    fn windows_paths_use_appdata_and_localappdata_with_fallbacks() {
        let env = [
            ("APPDATA", "C:\\Users\\alice\\AppData\\Roaming"),
            ("LOCALAPPDATA", "C:\\Users\\alice\\AppData\\Local"),
        ];
        let get = lookup(&env);
        assert_eq!(
            config_root_for(Platform::Windows, &get).unwrap(),
            PathBuf::from("C:\\Users\\alice\\AppData\\Roaming")
        );
        assert_eq!(
            upload_dir_for(Platform::Windows, &get).unwrap(),
            PathBuf::from("C:\\Users\\alice\\AppData\\Local")
                .join("mcp-gateway")
                .join("uploads")
        );

        let env = [("USERPROFILE", "D:\\Users\\bob"), ("APPDATA", "")];
        let get = lookup(&env);
        assert_eq!(
            config_root_for(Platform::Windows, &get).unwrap(),
            PathBuf::from("D:\\Users\\bob").join("AppData").join("Roaming")
        );
        assert_eq!(
            cache_root_for(Platform::Windows, &get).unwrap(),
            PathBuf::from("D:\\Users\\bob").join("AppData").join("Local")
        );
    }

    #[test]
    fn missing_roots_report_the_environment_variables() {
        let env: [(&str, &str); 0] = [];
        let get = lookup(&env);
        let err = config_root_for(Platform::Linux, &get).unwrap_err();
        assert!(err.contains("XDG_CONFIG_HOME") && err.contains("HOME"), "err: {err}");
        let err = cache_root_for(Platform::Windows, &get).unwrap_err();
        assert!(err.contains("LOCALAPPDATA") && err.contains("USERPROFILE"), "err: {err}");
        let err = config_root_for(Platform::MacOs, &get).unwrap_err();
        assert!(err.contains("HOME"), "err: {err}");
    }
}
