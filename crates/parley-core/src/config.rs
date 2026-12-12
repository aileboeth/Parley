//! Configuration, `PARLEY_HOME` layout, global `config.toml`, and per-repo `.parley.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::error::{ParleyError, Result};
use crate::models::{RoutingRule, SettingsSnapshot};

pub fn default_parley_home() -> PathBuf {
    if let Ok(val) = std::env::var("PARLEY_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"D:\agent\parley")
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".parley")
    }
}

/// Normalize a path without Windows `\\?\` verbatim prefixes so git, CLI runners,
/// and deterministic `repo_slug` hashes match standard Windows paths.
pub fn normalize_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    strip_verbatim_prefix(resolved)
}

pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{}", rest));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

pub fn to_posix_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Deterministic short, Windows-safe slug for a repository path (compatible with Python v0.1).
pub fn repo_slug(repo_path: &Path) -> String {
    let resolved = normalize_path(repo_path);
    let resolved_str = resolved.to_string_lossy();
    let raw_name = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo");

    let mut base = String::new();
    let mut prev_dash = false;
    for ch in raw_name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            base.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            base.push('-');
            prev_dash = true;
        }
    }
    let trimmed = base.trim_matches('-');
    let clean = if trimmed.is_empty() { "repo" } else { trimmed };
    let truncated: String = clean.chars().take(24).collect();

    let mut hasher = Sha1::new();
    hasher.update(resolved_str.to_lowercase().as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    format!("{}-{}", truncated, &digest[..8])
}

pub fn default_vendor_ports() -> BTreeMap<String, u16> {
    let mut map = BTreeMap::new();
    map.insert("claude".to_string(), 18100);
    map.insert("codex".to_string(), 18200);
    map.insert("agy".to_string(), 18300);
    map
}

pub fn default_lockfiles() -> Vec<String> {
    vec![
        "package-lock.json".to_string(),
        "pnpm-lock.yaml".to_string(),
        "yarn.lock".to_string(),
        "uv.lock".to_string(),
        "poetry.lock".to_string(),
        "Cargo.lock".to_string(),
    ]
}

pub fn default_bootstrap_files() -> Vec<String> {
    vec![".env.test".to_string()]
}

pub fn default_routing_table() -> Vec<RoutingRule> {
    vec![
        RoutingRule {
            task_type: "frontend_ui".to_string(),
            label: "Frontend / UI / Polish".to_string(),
            vendor: "claude".to_string(),
        },
        RoutingRule {
            task_type: "backend_cli_tests".to_string(),
            label: "Backend / CLI / Tests".to_string(),
            vendor: "codex".to_string(),
        },
        RoutingRule {
            task_type: "exploration_qa".to_string(),
            label: "Exploration / Browser QA".to_string(),
            vendor: "agy".to_string(),
        },
    ]
}

fn toml_str(val: &str) -> String {
    serde_json::to_string(val).unwrap_or_else(|_| "\"\"".to_string())
}

fn toml_str_list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|x| toml_str(x)).collect();
    format!("[{}]", inner.join(", "))
}

/// Per-repository configuration stored in `<repo>/.parley.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RepoConfig {
    pub test_cmd: String,
    pub bootstrap_files: Vec<String>,
    pub max_deleted_files: usize,
    pub max_file_size_mb: f64,
    pub lockfiles: Vec<String>,
    pub install_cmds: BTreeMap<String, String>,
    pub review_extra_allowed_cmds: Vec<String>,
    pub vendor_models: BTreeMap<String, BTreeMap<String, String>>,
    pub turn_timeout_sec: u64,
    pub readonly_timeout_sec: u64,
    pub codex_cold_reset_minutes: f64,
    pub codex_cold_reset_tokens: i64,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            test_cmd: String::new(),
            bootstrap_files: default_bootstrap_files(),
            max_deleted_files: 15,
            max_file_size_mb: 5.0,
            lockfiles: default_lockfiles(),
            install_cmds: BTreeMap::new(),
            review_extra_allowed_cmds: Vec::new(),
            vendor_models: BTreeMap::new(),
            turn_timeout_sec: 600,
            readonly_timeout_sec: 240,
            codex_cold_reset_minutes: 10.0,
            codex_cold_reset_tokens: 40_000,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RepoConfigWrapper {
    parley: Option<RepoConfig>,
}

impl RepoConfig {
    pub fn sanitized(mut self) -> Self {
        self.test_cmd = self.test_cmd.trim().to_string();
        self.bootstrap_files = self
            .bootstrap_files
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.max_deleted_files = self.max_deleted_files.clamp(1, 5000);
        self.max_file_size_mb = self.max_file_size_mb.clamp(0.1, 500.0);
        self.lockfiles = self
            .lockfiles
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.review_extra_allowed_cmds = self
            .review_extra_allowed_cmds
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.install_cmds = self
            .install_cmds
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_string();
                let v = v.trim().to_string();
                if k.is_empty() || v.is_empty() {
                    None
                } else {
                    Some((k, v))
                }
            })
            .collect();
        self.vendor_models = self
            .vendor_models
            .into_iter()
            .filter_map(|(vendor, opts)| {
                let clean: BTreeMap<String, String> = opts
                    .into_iter()
                    .filter_map(|(k, v)| {
                        let k = k.trim().to_string();
                        let v = v.trim().to_string();
                        if k.is_empty() || v.is_empty() {
                            None
                        } else {
                            Some((k, v))
                        }
                    })
                    .collect();
                if clean.is_empty() {
                    None
                } else {
                    Some((vendor.trim().to_string(), clean))
                }
            })
            .collect();
        self.turn_timeout_sec = self.turn_timeout_sec.clamp(30, 7200);
        self.readonly_timeout_sec = self.readonly_timeout_sec.clamp(30, 3600);
        self.codex_cold_reset_minutes = self.codex_cold_reset_minutes.clamp(1.0, 120.0);
        self.codex_cold_reset_tokens = self.codex_cold_reset_tokens.clamp(1000, 500_000);
        self
    }

    pub fn load(repo_path: &Path) -> Self {
        let cfg_file = repo_path.join(".parley.toml");
        let Ok(raw) = std::fs::read_to_string(&cfg_file) else {
            return Self::default();
        };
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        if let Ok(wrapper) = toml::from_str::<RepoConfigWrapper>(stripped) {
            if let Some(cfg) = wrapper.parley {
                return cfg.sanitized();
            }
        }
        toml::from_str::<RepoConfig>(stripped)
            .map(RepoConfig::sanitized)
            .unwrap_or_default()
    }

    pub fn to_toml_string(&self) -> String {
        let mut lines = vec![
            "[parley]".to_string(),
            format!("test_cmd = {}", toml_str(&self.test_cmd)),
            format!("bootstrap_files = {}", toml_str_list(&self.bootstrap_files)),
            format!("max_deleted_files = {}", self.max_deleted_files),
            format!("max_file_size_mb = {:.1}", self.max_file_size_mb),
            format!("lockfiles = {}", toml_str_list(&self.lockfiles)),
            format!(
                "review_extra_allowed_cmds = {}",
                toml_str_list(&self.review_extra_allowed_cmds)
            ),
            format!("turn_timeout_sec = {}", self.turn_timeout_sec),
            format!("readonly_timeout_sec = {}", self.readonly_timeout_sec),
            format!(
                "codex_cold_reset_minutes = {:.1}",
                self.codex_cold_reset_minutes
            ),
            format!("codex_cold_reset_tokens = {}", self.codex_cold_reset_tokens),
        ];

        if !self.install_cmds.is_empty() {
            lines.push(String::new());
            lines.push("[parley.install_cmds]".to_string());
            for (k, v) in &self.install_cmds {
                lines.push(format!("{} = {}", toml_str(k), toml_str(v)));
            }
        }

        for (vendor, opts) in &self.vendor_models {
            if opts.is_empty() {
                continue;
            }
            lines.push(String::new());
            lines.push(format!("[parley.vendor_models.{}]", vendor));
            for (k, v) in opts {
                lines.push(format!("{} = {}", k, toml_str(v)));
            }
        }

        lines.join("\n") + "\n"
    }

    pub fn save(&self, repo_path: &Path) -> Result<PathBuf> {
        let cfg_file = repo_path.join(".parley.toml");
        std::fs::write(&cfg_file, self.to_toml_string())?;
        Ok(cfg_file)
    }
}

/// Global Parley runtime configuration rooted at `PARLEY_HOME`.
#[derive(Debug, Clone)]
pub struct ParleyConfig {
    pub parley_home: PathBuf,
    pub vendor_ports: BTreeMap<String, u16>,
    pub default_vendor_models: BTreeMap<String, BTreeMap<String, String>>,
    pub routing_table: Vec<RoutingRule>,
    pub global_hotkey: String,
    pub minimize_to_tray: bool,
}

#[derive(Debug, Default, Deserialize)]
struct GlobalConfigFile {
    vendor_ports: Option<BTreeMap<String, u16>>,
    vendor_models: Option<BTreeMap<String, BTreeMap<String, String>>>,
    routing_table: Option<Vec<RoutingRule>>,
    desktop: Option<DesktopConfigSection>,
}

#[derive(Debug, Default, Deserialize)]
struct DesktopConfigSection {
    global_hotkey: Option<String>,
    minimize_to_tray: Option<bool>,
}

impl ParleyConfig {
    pub fn from_env() -> Self {
        Self::new(default_parley_home())
    }

    pub fn new(parley_home: PathBuf) -> Self {
        let mut cfg = Self {
            parley_home,
            vendor_ports: default_vendor_ports(),
            default_vendor_models: BTreeMap::new(),
            routing_table: default_routing_table(),
            // Unbound by default per user preference (configure in settings).
            global_hotkey: String::new(),
            minimize_to_tray: true,
        };
        cfg.load_global_overrides();
        cfg
    }

    pub fn data_dir(&self) -> PathBuf {
        self.parley_home.join("data")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir().join("parley.db")
    }

    pub fn jobs_dir(&self) -> PathBuf {
        self.data_dir().join("jobs")
    }

    pub fn rooms_dir(&self) -> PathBuf {
        self.parley_home.join("rooms")
    }

    pub fn room_data_dir(&self, room_id: &str) -> PathBuf {
        self.data_dir().join("rooms").join(room_id)
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.parley_home.join("worktrees")
    }

    pub fn hooks_dir(&self) -> PathBuf {
        self.parley_home.join("hooks")
    }

    pub fn claude_home(&self) -> PathBuf {
        self.parley_home.join("claude-home")
    }

    pub fn schemas_dir(&self) -> PathBuf {
        self.parley_home.join("schemas")
    }

    pub fn global_config_path(&self) -> PathBuf {
        self.parley_home.join("config.toml")
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for d in [
            self.parley_home.clone(),
            self.data_dir(),
            self.jobs_dir(),
            self.rooms_dir(),
            self.worktrees_dir(),
            self.hooks_dir(),
            self.claude_home(),
            self.schemas_dir(),
        ] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }

    pub fn load_global_overrides(&mut self) {
        let path = self.global_config_path();
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let Ok(parsed) = toml::from_str::<GlobalConfigFile>(stripped) else {
            return;
        };
        if let Some(vp) = parsed.vendor_ports {
            for (k, v) in vp {
                self.vendor_ports.insert(k, v);
            }
        }
        if let Some(vm) = parsed.vendor_models {
            self.default_vendor_models = vm
                .into_iter()
                .filter_map(|(vendor, opts)| {
                    let clean: BTreeMap<String, String> = opts
                        .into_iter()
                        .filter_map(|(k, v)| {
                            let v = v.trim().to_string();
                            if v.is_empty() {
                                None
                            } else {
                                Some((k, v))
                            }
                        })
                        .collect();
                    if clean.is_empty() {
                        None
                    } else {
                        Some((vendor, clean))
                    }
                })
                .collect();
        }
        if let Some(rt) = parsed.routing_table {
            let cleaned: Vec<RoutingRule> = rt
                .into_iter()
                .filter(|r| !r.task_type.trim().is_empty() && !r.vendor.trim().is_empty())
                .map(|r| RoutingRule {
                    task_type: r.task_type.trim().to_string(),
                    label: if r.label.trim().is_empty() {
                        r.task_type.trim().to_string()
                    } else {
                        r.label.trim().to_string()
                    },
                    vendor: r.vendor.trim().to_string(),
                })
                .collect();
            if !cleaned.is_empty() {
                self.routing_table = cleaned;
            }
        }
        if let Some(desktop) = parsed.desktop {
            if let Some(hk) = desktop.global_hotkey {
                self.global_hotkey = hk.trim().to_string();
            }
            if let Some(min_tray) = desktop.minimize_to_tray {
                self.minimize_to_tray = min_tray;
            }
        }
    }

    pub fn save_global_overrides(&self) -> Result<PathBuf> {
        self.ensure_dirs()?;
        let mut lines = vec!["# Parley global configuration".to_string(), String::new()];

        lines.push("[desktop]".to_string());
        lines.push(format!("global_hotkey = {}", toml_str(&self.global_hotkey)));
        lines.push(format!("minimize_to_tray = {}", self.minimize_to_tray));
        lines.push(String::new());

        lines.push("[vendor_ports]".to_string());
        for (v, port) in &self.vendor_ports {
            lines.push(format!("{} = {}", v, port));
        }

        for (v, opts) in &self.default_vendor_models {
            if opts.is_empty() {
                continue;
            }
            lines.push(String::new());
            lines.push(format!("[vendor_models.{}]", v));
            for (k, val) in opts {
                if !val.trim().is_empty() {
                    lines.push(format!("{} = {}", k, toml_str(val.trim())));
                }
            }
        }

        for item in &self.routing_table {
            lines.push(String::new());
            lines.push("[[routing_table]]".to_string());
            lines.push(format!("task_type = {}", toml_str(&item.task_type)));
            lines.push(format!("label = {}", toml_str(&item.label)));
            lines.push(format!("vendor = {}", toml_str(&item.vendor)));
        }

        let target = self.global_config_path();
        std::fs::write(&target, lines.join("\n") + "\n")
            .map_err(|e| ParleyError::Io(e))?;
        Ok(target)
    }

    pub fn settings_snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            parley_home: self.parley_home.to_string_lossy().to_string(),
            vendor_ports: self.vendor_ports.clone(),
            vendor_models: self.default_vendor_models.clone(),
            routing_table: self.routing_table.clone(),
            global_hotkey: self.global_hotkey.clone(),
            minimize_to_tray: self.minimize_to_tray,
        }
    }

    pub fn port_for_vendor(&self, vendor: &str) -> u16 {
        self.vendor_ports.get(vendor).copied().unwrap_or(18400)
    }
}
