use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::backend::HostId;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read or write config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse config TOML: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("failed to serialize config TOML: {0}")]
    TomlSer(#[from] toml::ser::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: ThemeMode,
    pub font_size: f32,
    pub sidebar_sessions_width: f32,
    pub sidebar_files_width: f32,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            font_size: 16.0,
            sidebar_sessions_width: 220.0,
            sidebar_files_width: 260.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub font_family: String,
    pub font_size: f32,
    pub line_height: f32,
    pub ligatures: bool,
    pub scrollback_lines: usize,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            font_family: "JetBrains Mono".to_string(),
            font_size: 16.0,
            line_height: 1.35,
            ligatures: true,
            scrollback_lines: 10_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerConfig {
    pub max_inline_file_mb: u64,
    pub preview_head_kb: u64,
    pub max_dir_entries: usize,
    pub show_hidden_files: bool,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        Self {
            max_inline_file_mb: 2,
            preview_head_kb: 200,
            max_dir_entries: 2_000,
            show_hidden_files: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LocalConfig {
    pub agy_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub control_persist: String,
    pub server_alive_interval: u64,
    pub server_alive_count_max: u64,
    pub brain_poll_interval_secs: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            control_persist: "10m".to_string(),
            server_alive_interval: 30,
            server_alive_count_max: 3,
            brain_poll_interval_secs: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HostOverrideConfig {
    pub agy_path: Option<String>,
}

/// User configuration persisted at `~/.config/agyer/config.toml` (GEMINI.md §9.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub ui: UiConfig,
    pub terminal: TerminalConfig,
    pub viewer: ViewerConfig,
    pub local: LocalConfig,
    pub ssh: SshConfig,
    pub hosts: BTreeMap<String, HostOverrideConfig>,
}

impl AppConfig {
    /// Returns `~/.config/agyer/config.toml`.
    pub fn config_path() -> PathBuf {
        let base = dirs::home_dir()
            .map(|h| h.join(".config"))
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("agyer").join("config.toml")
    }

    /// Commented default configuration template written on first launch (GEMINI.md §9.1).
    pub fn default_template() -> &'static str {
        r#"[ui]
theme = "system"             # "system" | "dark" | "light"
font_size = 16.0             # UI 基础字号（12.0 ~ 24.0）
sidebar_sessions_width = 220
sidebar_files_width = 260

[terminal]
font_family = "JetBrains Mono"
font_size = 16.0
line_height = 1.35
ligatures = true
scrollback_lines = 10000

[viewer]
max_inline_file_mb = 2       # 超过此大小默认仅加载前 200KB 预览
preview_head_kb = 200
max_dir_entries = 2000       # 单层目录最大展示条目数
show_hidden_files = false

[local]
# 可选：若本机 agy 不在默认登录 Shell PATH 中，可手动指定绝对路径
# agy_path = "/Users/yourname/.local/bin/agy"

[ssh]
control_persist = "10m"
server_alive_interval = 30
server_alive_count_max = 3
brain_poll_interval_secs = 5 # SSH 模式下已展开 brain 目录的轮询间隔

# 可选：按 ~/.ssh/config 的 Host 别名单独指定远端 agy 路径
# [hosts.prod-gpu]
# agy_path = "/home/ubuntu/.local/bin/agy"
"#
    }

    /// Loads config from `~/.config/agyer/config.toml`, creating the default template if absent.
    pub fn load_or_create() -> Result<Self, ConfigError> {
        Self::load_or_create_at(&Self::config_path())
    }

    /// Loads config from `path`, creating parent directories and writing the commented template if absent.
    pub fn load_or_create_at(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            atomic_write_text(path, Self::default_template())?;
        }
        Self::load_from(path)
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        let cfg: AppConfig = toml::from_str(&raw)?;
        Ok(cfg.sanitized())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        let body = toml::to_string_pretty(self)?;
        atomic_write_text(path, &body)?;
        Ok(())
    }

    /// Applies graceful fallback defaults for invalid/non-positive numeric or blank string fields.
    pub fn sanitized(mut self) -> Self {
        let defaults = Self::default();
        if !self.ui.sidebar_sessions_width.is_finite() || self.ui.sidebar_sessions_width <= 0.0 {
            self.ui.sidebar_sessions_width = defaults.ui.sidebar_sessions_width;
        }
        if !self.ui.sidebar_files_width.is_finite() || self.ui.sidebar_files_width <= 0.0 {
            self.ui.sidebar_files_width = defaults.ui.sidebar_files_width;
        }
        if self.terminal.font_family.trim().is_empty() {
            self.terminal.font_family = defaults.terminal.font_family;
        }
        if !self.terminal.font_size.is_finite() || self.terminal.font_size <= 0.0 {
            self.terminal.font_size = defaults.terminal.font_size;
        }
        if !self.terminal.line_height.is_finite() || self.terminal.line_height <= 0.0 {
            self.terminal.line_height = defaults.terminal.line_height;
        }
        if self.viewer.max_dir_entries == 0 {
            self.viewer.max_dir_entries = defaults.viewer.max_dir_entries;
        }
        if self.viewer.preview_head_kb == 0 {
            self.viewer.preview_head_kb = defaults.viewer.preview_head_kb;
        }
        if self.ssh.control_persist.trim().is_empty() {
            self.ssh.control_persist = defaults.ssh.control_persist;
        }
        if self.ssh.server_alive_count_max == 0 {
            self.ssh.server_alive_count_max = defaults.ssh.server_alive_count_max;
        }
        if self.ssh.brain_poll_interval_secs == 0 {
            self.ssh.brain_poll_interval_secs = defaults.ssh.brain_poll_interval_secs;
        }
        self
    }

    /// Resolves the `agy` executable name/path configured for a host.
    /// Per GEMINI.md §4.3, never injects or mutates remote shell profiles; defaults to `"agy"`.
    pub fn agy_binary_for(&self, host: &HostId) -> &str {
        match host {
            HostId::Local => self
                .local
                .agy_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("agy"),
            HostId::Ssh(alias) => self
                .hosts
                .get(alias)
                .or_else(|| self.hosts.get(&host.storage_key()))
                .and_then(|h| h.agy_path.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("agy"),
        }
    }

    pub fn max_inline_bytes(&self) -> u64 {
        self.viewer.max_inline_file_mb.saturating_mul(1024 * 1024)
    }

    pub fn preview_head_bytes(&self) -> u64 {
        self.viewer.preview_head_kb.saturating_mul(1024)
    }
}

fn atomic_write_text(path: &Path, content: &str) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let tmp_name = format!(".{file_name}.{}.{}.tmp", std::process::id(), Uuid::new_v4());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("agyer-core-config-test-{tag}-{}", Uuid::new_v4()))
            .join("config.toml")
    }

    #[test]
    fn default_template_has_all_spec_sections_and_defaults() {
        let tpl = AppConfig::default_template();
        assert!(tpl.contains("[ui]"));
        assert!(tpl.contains("[terminal]"));
        assert!(tpl.contains("[viewer]"));
        assert!(tpl.contains("[local]"));
        assert!(tpl.contains("[ssh]"));
        assert!(tpl.contains("# [hosts.prod-gpu]"));

        let cfg: AppConfig = toml::from_str(tpl).expect("template parses");
        assert_eq!(cfg, AppConfig::default());
        assert_eq!(cfg.max_inline_bytes(), 2 * 1024 * 1024);
        assert_eq!(cfg.preview_head_bytes(), 200 * 1024);
    }

    #[test]
    fn partial_toml_uses_graceful_defaults() {
        let raw = r#"
[ui]
theme = "dark"

[hosts.prod-gpu]
agy_path = "/home/ubuntu/.local/bin/agy"
"#;
        let cfg: AppConfig = toml::from_str(raw).expect("partial toml parses");
        assert_eq!(cfg.ui.theme, ThemeMode::Dark);
        assert_eq!(cfg.ui.sidebar_sessions_width, 220.0);
        assert_eq!(cfg.ui.sidebar_files_width, 260.0);
        assert_eq!(cfg.terminal.font_family, "JetBrains Mono");
        assert_eq!(cfg.terminal.scrollback_lines, 10_000);
        assert_eq!(cfg.viewer.max_dir_entries, 2_000);
        assert_eq!(cfg.ssh.control_persist, "10m");
        assert_eq!(cfg.ssh.server_alive_interval, 30);
        assert_eq!(cfg.ssh.server_alive_count_max, 3);
        assert_eq!(cfg.ssh.brain_poll_interval_secs, 5);
        assert_eq!(
            cfg.agy_binary_for(&HostId::Ssh("prod-gpu".into())),
            "/home/ubuntu/.local/bin/agy"
        );
        assert_eq!(cfg.agy_binary_for(&HostId::Ssh("other".into())), "agy");
        assert_eq!(cfg.agy_binary_for(&HostId::Local), "agy");
    }

    #[test]
    fn agy_binary_resolution_handles_blank_and_local_override() {
        let mut cfg = AppConfig::default();
        cfg.local.agy_path = Some("   ".into());
        assert_eq!(cfg.agy_binary_for(&HostId::Local), "agy");

        cfg.local.agy_path = Some("  /opt/bin/agy  ".into());
        assert_eq!(cfg.agy_binary_for(&HostId::Local), "/opt/bin/agy");

        cfg.hosts.insert(
            "gpu".into(),
            HostOverrideConfig {
                agy_path: Some("".into()),
            },
        );
        assert_eq!(cfg.agy_binary_for(&HostId::Ssh("gpu".into())), "agy");

        cfg.hosts.insert(
            "ssh:box".into(),
            HostOverrideConfig {
                agy_path: Some("/usr/local/bin/agy".into()),
            },
        );
        assert_eq!(
            cfg.agy_binary_for(&HostId::Ssh("box".into())),
            "/usr/local/bin/agy"
        );
    }

    #[test]
    fn load_or_create_at_creates_template_and_preserves_edits() {
        let path = temp_config_path("create");
        let dir = path.parent().unwrap().to_path_buf();

        let cfg = AppConfig::load_or_create_at(&path).expect("creates default config");
        assert!(path.exists());
        assert_eq!(cfg.ui.theme, ThemeMode::System);
        let raw = std::fs::read_to_string(&path).expect("read template");
        assert!(raw.contains("# 可选"));

        let mut edited = cfg;
        edited.ui.theme = ThemeMode::Light;
        edited.local.agy_path = Some("/Users/test/.local/bin/agy".into());
        edited.save_to(&path).expect("save edited config");

        let reloaded = AppConfig::load_or_create_at(&path).expect("reload edited config");
        assert_eq!(reloaded.ui.theme, ThemeMode::Light);
        assert_eq!(
            reloaded.agy_binary_for(&HostId::Local),
            "/Users/test/.local/bin/agy"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitized_recovers_invalid_values() {
        let raw = r#"
[ui]
sidebar_sessions_width = -10.0
sidebar_files_width = 0.0

[terminal]
font_family = "   "
font_size = 0.0
line_height = -1.0

[viewer]
max_dir_entries = 0
preview_head_kb = 0

[ssh]
control_persist = ""
server_alive_count_max = 0
brain_poll_interval_secs = 0
"#;
        let path = temp_config_path("sanitize");
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, raw).unwrap();

        let cfg = AppConfig::load_from(&path).expect("load sanitized");
        assert_eq!(cfg.ui.sidebar_sessions_width, 220.0);
        assert_eq!(cfg.ui.sidebar_files_width, 260.0);
        assert_eq!(cfg.terminal.font_family, "JetBrains Mono");
        assert_eq!(cfg.terminal.font_size, 16.0);
        assert_eq!(cfg.terminal.line_height, 1.35);
        assert_eq!(cfg.viewer.max_dir_entries, 2_000);
        assert_eq!(cfg.viewer.preview_head_kb, 200);
        assert_eq!(cfg.ssh.control_persist, "10m");
        assert_eq!(cfg.ssh.server_alive_count_max, 3);
        assert_eq!(cfg.ssh.brain_poll_interval_secs, 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_toml_returns_error() {
        let path = temp_config_path("bad");
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "[ui\ntheme = ???").unwrap();

        let err = AppConfig::load_from(&path).unwrap_err();
        assert!(matches!(err, ConfigError::TomlDe(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
