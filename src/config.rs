use glob::glob;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use crate::pricing::is_tui_mode;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDirConfig {
    #[serde(default)]
    pub dirs: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub claude: ProviderDirConfig,
}

static ACTIVE_CONFIG: OnceLock<RwLock<Config>> = OnceLock::new();
static CLI_CLAUDE_DIRS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

pub fn get_config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("incinerator/config.toml"));
        }
    }
    Some(dirs::home_dir()?.join(".config/incinerator/config.toml"))
}

pub fn load_config_from_path(path: &Path) -> Config {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Config::default(),
    };
    match toml::from_str(&content) {
        Ok(cfg) => cfg,
        Err(e) => {
            if !is_tui_mode() {
                eprintln!(
                    "Warning: Failed to parse config file '{}': {}",
                    path.display(),
                    e
                );
            }
            Config::default()
        }
    }
}

pub fn save_config_to_path(config: &Config, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let serialized = toml::to_string_pretty(config).map_err(io::Error::other)?;
    let tmp_path = path.with_extension("toml.tmp");
    fs::write(&tmp_path, serialized)?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn config_lock() -> &'static RwLock<Config> {
    ACTIVE_CONFIG.get_or_init(|| {
        let loaded = get_config_path()
            .map(|p| load_config_from_path(&p))
            .unwrap_or_default();
        RwLock::new(loaded)
    })
}

pub fn get_config() -> Config {
    config_lock().read().map(|g| g.clone()).unwrap_or_default()
}

pub fn update_claude_dirs(dirs: Vec<String>) -> io::Result<Config> {
    let updated = {
        let mut guard = config_lock()
            .write()
            .map_err(|_| io::Error::other("config lock poisoned"))?;
        guard.claude.dirs = dirs;
        guard.clone()
    };

    if let Some(path) = get_config_path() {
        save_config_to_path(&updated, &path)?;
    }
    Ok(updated)
}

pub fn set_cli_claude_dirs(dirs: Vec<PathBuf>) {
    let lock = CLI_CLAUDE_DIRS.get_or_init(|| RwLock::new(Vec::new()));
    if let Ok(mut guard) = lock.write() {
        *guard = dirs;
    }
}

pub fn get_cli_claude_dirs() -> Vec<PathBuf> {
    CLI_CLAUDE_DIRS
        .get()
        .and_then(|l| l.read().ok().map(|g| g.clone()))
        .unwrap_or_default()
}

pub fn expand_tilde(raw: &str, home: Option<&Path>) -> String {
    let trimmed = raw.trim();
    let Some(home_dir) = home else {
        return trimmed.to_string();
    };
    if trimmed == "~" {
        home_dir.to_string_lossy().into_owned()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir.join(rest).to_string_lossy().into_owned()
    } else {
        trimmed.to_string()
    }
}

pub fn expand_dir_entry(raw: &str, home: Option<&Path>) -> Vec<PathBuf> {
    let expanded = expand_tilde(raw, home);
    if expanded.is_empty() {
        return Vec::new();
    }
    if expanded.contains('*') || expanded.contains('?') || expanded.contains('[') {
        match glob(&expanded) {
            Ok(paths) => paths.flatten().collect(),
            Err(_) => Vec::new(),
        }
    } else {
        vec![PathBuf::from(expanded)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_config_round_trip_and_atomic_save() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("incinerator/config.toml");

        let cfg = Config {
            claude: ProviderDirConfig {
                dirs: vec!["~/.claude".to_string(), "~/.claude-work".to_string()],
            },
        };
        save_config_to_path(&cfg, &cfg_path).unwrap();
        assert!(cfg_path.is_file());
        assert!(!cfg_path.with_extension("toml.tmp").exists());

        let reloaded = load_config_from_path(&cfg_path);
        assert_eq!(reloaded, cfg);
    }

    #[test]
    fn test_load_missing_and_malformed_config_defaults() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("nope.toml");
        assert_eq!(load_config_from_path(&missing), Config::default());

        let bad = dir.path().join("bad.toml");
        fs::write(&bad, "not valid toml = [[[").unwrap();
        assert_eq!(load_config_from_path(&bad), Config::default());
    }

    #[test]
    fn test_expand_tilde() {
        let home = Path::new("/tmp/fake-home");
        assert_eq!(expand_tilde("~", Some(home)), "/tmp/fake-home");
        assert_eq!(
            expand_tilde("~/.claude-work", Some(home)),
            "/tmp/fake-home/.claude-work"
        );
        assert_eq!(expand_tilde("/opt/claude", Some(home)), "/opt/claude");
    }

    #[test]
    fn test_expand_dir_entry_glob_and_literal() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".claude-work")).unwrap();
        fs::create_dir_all(home.join(".other")).unwrap();

        let mut matches = expand_dir_entry("~/.claude*", Some(home));
        matches.sort();
        assert_eq!(
            matches,
            vec![home.join(".claude"), home.join(".claude-work")]
        );

        let literal = expand_dir_entry("~/.claude-work", Some(home));
        assert_eq!(literal, vec![home.join(".claude-work")]);
    }
}
