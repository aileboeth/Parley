//! Configuration, `PARLEY_HOME` layout, global `config.toml`, and per-repo `.parley.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::acceptance::AcceptanceConfig;
use crate::claude_sync::atomic_write_file;
use crate::error::{ParleyError, Result};
use crate::models::{ClaudeWritePermission, RoutingRule, SettingsSnapshot, Vendor};

pub fn system_default_parley_home() -> PathBuf {
    #[cfg(windows)]
    {
        dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Parley")
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".parley")
    }
}

/// Directory containing the currently running Parley executable.
pub fn parley_install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Path to the optional `parley-home.txt` marker sitting next to the executable.
pub fn parley_home_marker_path() -> Option<PathBuf> {
    parley_install_dir().map(|dir| dir.join("parley-home.txt"))
}

/// Read the custom data-folder path configured in `<exe_dir>/parley-home.txt`, if any.
pub fn read_parley_home_marker() -> Option<PathBuf> {
    let dir = parley_install_dir()?;
    let marker = dir.join("parley-home.txt");
    let raw = std::fs::read_to_string(&marker).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    Some(if p.is_absolute() { p } else { dir.join(p) })
}

/// Persist (or clear when `None`) the `<exe_dir>/parley-home.txt` data-folder override.
/// Takes effect on the next Parley restart (unless `PARLEY_HOME` env var overrides it).
pub fn write_parley_home_marker(custom_home: Option<&Path>) -> Result<PathBuf> {
    let marker = parley_home_marker_path().ok_or_else(|| {
        ParleyError::InvalidInput("Cannot locate executable directory for parley-home.txt".into())
    })?;
    match custom_home {
        Some(dir) => {
            let trimmed = dir.to_string_lossy().trim().to_string();
            if trimmed.is_empty() {
                let _ = std::fs::remove_file(&marker);
                return Ok(system_default_parley_home());
            }
            let target = PathBuf::from(&trimmed);
            std::fs::create_dir_all(&target)?;
            let norm = normalize_path(&target);
            atomic_write_file(&marker, format!("{}\n", norm.display()).as_bytes())?;
            Ok(norm)
        }
        None => {
            if marker.exists() {
                std::fs::remove_file(&marker)?;
            }
            Ok(system_default_parley_home())
        }
    }
}

pub fn default_parley_home() -> PathBuf {
    if let Ok(val) = std::env::var("PARLEY_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    // Optional custom/portable data-dir pointer placed next to the executable (`parley-home.txt`).
    if let Some(custom) = read_parley_home_marker() {
        return custom;
    }
    system_default_parley_home()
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
    /// How long `test_cmd` may run.
    pub test_timeout_sec: u64,
    /// Files and folders (or globs) agents must leave alone; Parley undoes changes to them.
    /// Applies from an untrusted file too, like `exclusive_resources` and `acceptance`: they
    /// only ever add caution.
    pub readonly_paths: Vec<String>,
    /// Programs outside the agent's process tree whose CPU use counts as "still working"
    /// (e.g. `OpticStudio.exe` started through COM).
    pub activity_processes: Vec<String>,
    /// Files (relative to the workspace) whose updates count as "still working".
    pub heartbeat_files: Vec<String>,
    /// Pre-turn backup limits for folders without Git.
    pub backup_max_file_mb: u64,
    pub backup_max_total_mb: u64,
    /// Software only one agent may use at a time on this machine (e.g. `zemax`): write turns
    /// and background tasks of projects that name it queue up for it.
    pub exclusive_resources: Vec<String>,
    pub acceptance: AcceptanceConfig,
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
            test_timeout_sec: 300,
            readonly_paths: Vec::new(),
            activity_processes: Vec::new(),
            heartbeat_files: Vec::new(),
            backup_max_file_mb: 50,
            backup_max_total_mb: 200,
            exclusive_resources: Vec::new(),
            acceptance: AcceptanceConfig::default(),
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
        self.test_timeout_sec = self.test_timeout_sec.clamp(10, 14_400);
        self.backup_max_file_mb = self.backup_max_file_mb.clamp(1, 4_096);
        self.backup_max_total_mb = self.backup_max_total_mb.clamp(1, 20_480);
        for list in [
            &mut self.readonly_paths,
            &mut self.activity_processes,
            &mut self.heartbeat_files,
            &mut self.exclusive_resources,
            &mut self.acceptance.rules,
        ] {
            // Shown to the agents and in Settings: one line each, no more than a screenful.
            *list = std::mem::take(list)
                .into_iter()
                .map(|s| s.replace(['\r', '\n'], " ").trim().to_string())
                .filter(|s| !s.is_empty())
                .take(50)
                .collect();
        }
        self.acceptance.result_file = self.acceptance.result_file.trim().replace('\\', "/");
        self
    }

    /// Parse and strictly validate `.parley.toml` bytes (UTF-8, valid TOML, valid field types).
    pub fn parse_and_validate_bytes(bytes: &[u8]) -> std::result::Result<Self, String> {
        let raw = std::str::from_utf8(bytes)
            .map_err(|e| format!("invalid UTF-8: {e}"))?;
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let value = toml::from_str::<toml::Value>(stripped)
            .map_err(|e| format!("TOML syntax error: {e}"))?;
        let has_parley_table = value
            .as_table()
            .map(|t| t.contains_key("parley"))
            .unwrap_or(false);
        if has_parley_table {
            let wrapper = toml::from_str::<RepoConfigWrapper>(stripped)
                .map_err(|e| format!("invalid [parley] section: {e}"))?;
            let cfg = wrapper
                .parley
                .ok_or_else(|| "missing [parley] table".to_string())?;
            Ok(cfg.sanitized())
        } else {
            toml::from_str::<RepoConfig>(stripped)
                .map(RepoConfig::sanitized)
                .map_err(|e| format!("invalid config fields: {e}"))
        }
    }

    pub fn load(repo_path: &Path) -> Self {
        let cfg_file = repo_path.join(".parley.toml");
        let Ok(bytes) = std::fs::read(&cfg_file) else {
            return Self::default();
        };
        Self::parse_and_validate_bytes(&bytes).unwrap_or_default()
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
            format!("test_timeout_sec = {}", self.test_timeout_sec),
            format!("readonly_paths = {}", toml_str_list(&self.readonly_paths)),
            format!(
                "activity_processes = {}",
                toml_str_list(&self.activity_processes)
            ),
            format!("heartbeat_files = {}", toml_str_list(&self.heartbeat_files)),
            format!("backup_max_file_mb = {}", self.backup_max_file_mb),
            format!("backup_max_total_mb = {}", self.backup_max_total_mb),
            format!(
                "exclusive_resources = {}",
                toml_str_list(&self.exclusive_resources)
            ),
        ];

        if !self.acceptance.is_empty() {
            lines.push(String::new());
            lines.push("[parley.acceptance]".to_string());
            lines.push(format!("result_file = {}", toml_str(&self.acceptance.result_file)));
            lines.push(format!("rules = {}", toml_str_list(&self.acceptance.rules)));
        }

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
            lines.push(format!("[parley.vendor_models.{}]", toml_str(vendor)));
            for (k, v) in opts {
                lines.push(format!("{} = {}", toml_str(k), toml_str(v)));
            }
        }

        lines.join("\n") + "\n"
    }

    pub fn save(&self, repo_path: &Path) -> Result<PathBuf> {
        let cfg_file = repo_path.join(".parley.toml");
        atomic_write_file(&cfg_file, self.to_toml_string().as_bytes())?;
        Ok(cfg_file)
    }

    /// Deterministic off-repo local override path: `<parley_home>/data/repos/<repo_slug>.toml`.
    /// Uses `repo_slug` (which canonicalizes `repo_path`) so settings never dirty the repository.
    pub fn local_override_path(parley_home: &Path, repo_path: &Path) -> PathBuf {
        parley_home
            .join("data")
            .join("repos")
            .join(format!("{}.toml", repo_slug(repo_path)))
    }

    /// Atomically persist a user-owned off-repo config override under `<parley_home>/data/repos/`.
    /// Never creates or modifies `<repo>/.parley.toml`.
    pub fn save_local_override(&self, parley_home: &Path, repo_path: &Path) -> Result<PathBuf> {
        let target = Self::local_override_path(parley_home, repo_path);
        let clean = self.clone().sanitized();
        atomic_write_file(&target, clean.to_toml_string().as_bytes())?;
        Ok(target)
    }

    /// Read and strictly parse the off-repo local override if present (`Ok(None)` when absent).
    pub fn load_local_override(parley_home: &Path, repo_path: &Path) -> Result<Option<Self>> {
        let path = Self::local_override_path(parley_home, repo_path);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let cfg = Self::parse_and_validate_bytes(&bytes).map_err(|e| {
            ParleyError::InvalidInput(format!(
                "Invalid local repo config override {}: {e}",
                path.display()
            ))
        })?;
        Ok(Some(cfg))
    }

    /// Remove the off-repo local override file if present. Returns `Ok(true)` if removed,
    /// `Ok(false)` if no override existed.
    pub fn clear_local_override(parley_home: &Path, repo_path: &Path) -> Result<bool> {
        let path = Self::local_override_path(parley_home, repo_path);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// The file asks Parley to run commands outside any agent sandbox (`test_cmd`,
    /// `install_cmds`) or to allow extra commands in read-only turns.
    pub fn has_commands(&self) -> bool {
        !self.test_cmd.trim().is_empty()
            || !self.install_cmds.is_empty()
            || !self.review_extra_allowed_cmds.is_empty()
    }

    /// Settings besides commands that an untrusted file does not get to change, as `key = value`
    /// lines for the user to look at. Without this they were dropped without a word.
    pub fn gated_settings(&self) -> Vec<String> {
        let d = Self::default();
        let mut out = Vec::new();
        let mut add = |differs: bool, line: String| {
            if differs {
                out.push(line);
            }
        };
        add(
            self.bootstrap_files != d.bootstrap_files,
            format!("bootstrap_files = {}", toml_str_list(&self.bootstrap_files)),
        );
        add(
            self.lockfiles != d.lockfiles,
            format!("lockfiles = {}", toml_str_list(&self.lockfiles)),
        );
        add(
            self.max_deleted_files != d.max_deleted_files,
            format!("max_deleted_files = {}", self.max_deleted_files),
        );
        add(
            self.max_file_size_mb != d.max_file_size_mb,
            format!("max_file_size_mb = {:.1}", self.max_file_size_mb),
        );
        add(
            self.turn_timeout_sec != d.turn_timeout_sec,
            format!("turn_timeout_sec = {}", self.turn_timeout_sec),
        );
        add(
            self.readonly_timeout_sec != d.readonly_timeout_sec,
            format!("readonly_timeout_sec = {}", self.readonly_timeout_sec),
        );
        add(
            self.test_timeout_sec != d.test_timeout_sec,
            format!("test_timeout_sec = {}", self.test_timeout_sec),
        );
        add(
            self.activity_processes != d.activity_processes,
            format!(
                "activity_processes = {}",
                toml_str_list(&self.activity_processes)
            ),
        );
        add(
            self.heartbeat_files != d.heartbeat_files,
            format!("heartbeat_files = {}", toml_str_list(&self.heartbeat_files)),
        );
        add(
            self.backup_max_file_mb != d.backup_max_file_mb,
            format!("backup_max_file_mb = {}", self.backup_max_file_mb),
        );
        add(
            self.backup_max_total_mb != d.backup_max_total_mb,
            format!("backup_max_total_mb = {}", self.backup_max_total_mb),
        );
        out
    }

    /// Strip all commands and reset sensitive safety/worktree knobs (`bootstrap_files`,
    /// `lockfiles`, `max_deleted_files`, `max_file_size_mb`) to safe defaults for untrusted repos.
    pub fn without_commands(mut self) -> Self {
        let defaults = Self::default();
        self.test_cmd = String::new();
        self.install_cmds = BTreeMap::new();
        self.review_extra_allowed_cmds = Vec::new();
        self.bootstrap_files = default_bootstrap_files();
        self.lockfiles = Vec::new();
        self.max_deleted_files = defaults.max_deleted_files;
        self.max_file_size_mb = defaults.max_file_size_mb;
        self.test_timeout_sec = defaults.test_timeout_sec;
        self.activity_processes = Vec::new();
        self.heartbeat_files = Vec::new();
        self.backup_max_file_mb = defaults.backup_max_file_mb;
        self.backup_max_total_mb = defaults.backup_max_total_mb;
        self
    }

    /// The repository's config for running turns and jobs.
    ///
    /// Precedence:
    /// 1. User-owned off-repo local override at `<parley_home>/data/repos/<repo_slug>.toml`
    ///    (implicitly trusted; never dirties the repository).
    /// 2. Checked-in `<repo>/.parley.toml`, gated by SHA-256 trust store (commands and
    ///    safety-sensitive fields are stripped unless the user trusted that exact content).
    ///
    /// Reads `.parley.toml` once and both hashes and parses that exact buffer (TOCTOU-free).
    pub fn load_for_run(parley: &ParleyConfig, repo_path: &Path) -> (Self, Option<String>) {
        match Self::load_local_override(&parley.parley_home, repo_path) {
            Ok(Some(override_cfg)) => return (override_cfg, None),
            Ok(None) => {}
            Err(e) => {
                return (
                    Self::default().without_commands(),
                    Some(format!(
                        "本地仓库配置覆盖文件无效（{e}），已改用默认安全配置并跳过其中的命令。"
                    )),
                );
            }
        }

        let cfg_file = repo_path.join(".parley.toml");
        let bytes = match std::fs::read(&cfg_file) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Self::default(), None);
            }
            Err(e) => {
                return (
                    Self::default().without_commands(),
                    Some(format!(
                        "无法读取仓库的 .parley.toml（{e}），已改用默认安全配置并跳过其中的命令。"
                    )),
                );
            }
        };

        let fingerprint = repo_config_sha256(&bytes);
        let cfg = match Self::parse_and_validate_bytes(&bytes) {
            Ok(c) => c,
            Err(e) => {
                return (
                    Self::default().without_commands(),
                    Some(format!(
                        "仓库的 .parley.toml 格式无效（{e}），已改用默认安全配置并跳过其中的命令。"
                    )),
                );
            }
        };

        let trusted = is_fingerprint_trusted(parley, repo_path, &fingerprint);
        if trusted {
            return (cfg, None);
        }

        let had_commands = cfg.has_commands();
        let gated = cfg.gated_settings();
        let safe = cfg.without_commands();
        if had_commands {
            (
                safe,
                Some(
                    "仓库的 .parley.toml 要求 Parley 运行命令（test_cmd / install_cmds / 额外放行的命令），这份配置你还没信任过（或信任后被改过），所以这次没有用它们。到群设置里看过内容再点「信任」。"
                        .to_string(),
                ),
            )
        } else if !gated.is_empty() {
            (
                safe,
                Some(format!(
                    "仓库的 .parley.toml 里有还没信任的设置，这次用的是默认值：{}。到群设置里看过内容再点「信任」。",
                    gated.join("；")
                )),
            )
        } else {
            (safe, None)
        }
    }
}

/// Trust state of a repository's `.parley.toml` commands.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RepoConfigTrust {
    pub repo_path: String,
    /// `.parley.toml` exists.
    pub exists: bool,
    /// SHA-256 of the file's bytes (empty when it does not exist).
    pub fingerprint: String,
    /// The file asks for commands (see [`RepoConfig::has_commands`]).
    pub has_commands: bool,
    /// Other settings that only apply once trusted (see [`RepoConfig::gated_settings`]).
    #[serde(default)]
    pub gated_settings: Vec<String>,
    /// The user trusted this exact content.
    pub trusted: bool,
    pub test_cmd: String,
    pub install_cmds: BTreeMap<String, String>,
    pub review_extra_allowed_cmds: Vec<String>,
    /// Present when `.parley.toml` exists on disk but could not be read or parsed as valid TOML.
    #[serde(default)]
    pub parse_error: Option<String>,
    /// True when an off-repo local override exists under `<parley_home>/data/repos/<repo_slug>.toml`.
    #[serde(default)]
    pub has_local_override: bool,
    /// Deterministic path of the off-repo local override file.
    #[serde(default)]
    pub local_override_path: String,
}

fn trust_store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn trust_store_path(parley: &ParleyConfig) -> PathBuf {
    parley.data_dir().join("trusted-repo-configs.json")
}

fn trust_key(repo_path: &Path) -> String {
    let p = normalize_path(repo_path).to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        p.to_lowercase()
    } else {
        p
    }
}

fn load_trust_store_strict(parley: &ParleyConfig) -> Result<BTreeMap<String, String>> {
    let path = trust_store_path(parley);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.into()),
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
    if clean.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str::<BTreeMap<String, String>>(clean).map_err(|e| {
        ParleyError::InvalidInput(format!(
            "Refusing to overwrite corrupted trust store {}: {e}",
            path.display()
        ))
    })
}

fn is_fingerprint_trusted(parley: &ParleyConfig, repo_path: &Path, fingerprint: &str) -> bool {
    if fingerprint.is_empty() {
        return false;
    }
    let _guard = trust_store_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    load_trust_store_strict(parley)
        .ok()
        .and_then(|store| store.get(&trust_key(repo_path)).cloned())
        .map(|stored| stored == fingerprint)
        .unwrap_or(false)
}

/// Compute lowercase hex SHA-256 of raw `.parley.toml` bytes.
pub fn repo_config_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn build_trust_snapshot(
    parley: &ParleyConfig,
    repo_path: &Path,
    cfg: RepoConfig,
    fingerprint: String,
    trusted: bool,
    parse_error: Option<String>,
) -> RepoConfigTrust {
    let override_path = RepoConfig::local_override_path(&parley.parley_home, repo_path);
    let has_local_override = override_path.is_file();
    let local_override_path = override_path.to_string_lossy().to_string();
    RepoConfigTrust {
        repo_path: repo_path.to_string_lossy().to_string(),
        exists: true,
        has_commands: parse_error.is_none() && cfg.has_commands(),
        gated_settings: if parse_error.is_none() {
            cfg.gated_settings()
        } else {
            Vec::new()
        },
        trusted: parse_error.is_none() && trusted,
        fingerprint,
        test_cmd: if parse_error.is_none() {
            cfg.test_cmd
        } else {
            String::new()
        },
        install_cmds: if parse_error.is_none() {
            cfg.install_cmds
        } else {
            BTreeMap::new()
        },
        review_extra_allowed_cmds: if parse_error.is_none() {
            cfg.review_extra_allowed_cmds
        } else {
            Vec::new()
        },
        parse_error,
        has_local_override,
        local_override_path,
    }
}

/// Whether the commands in `<repo>/.parley.toml` may run, and what they are.
///
/// Reads `.parley.toml` once so the returned commands and `fingerprint` always describe the exact
/// same bytes (TOCTOU-free). Also reports off-repo local override presence and path.
pub fn repo_config_trust(parley: &ParleyConfig, repo_path: &Path) -> RepoConfigTrust {
    let override_path = RepoConfig::local_override_path(&parley.parley_home, repo_path);
    let has_local_override = override_path.is_file();
    let local_override_path = override_path.to_string_lossy().to_string();

    let cfg_file = repo_path.join(".parley.toml");
    let bytes = match std::fs::read(&cfg_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return RepoConfigTrust {
                repo_path: repo_path.to_string_lossy().to_string(),
                exists: false,
                has_local_override,
                local_override_path,
                ..Default::default()
            };
        }
        Err(e) => {
            return RepoConfigTrust {
                repo_path: repo_path.to_string_lossy().to_string(),
                exists: cfg_file.exists(),
                parse_error: Some(format!("Failed to read .parley.toml: {e}")),
                has_local_override,
                local_override_path,
                ..Default::default()
            };
        }
    };

    let fingerprint = repo_config_sha256(&bytes);
    let (cfg, parse_error) = match RepoConfig::parse_and_validate_bytes(&bytes) {
        Ok(c) => (c, None),
        Err(err) => (RepoConfig::default(), Some(err)),
    };
    let trusted = parse_error.is_none() && is_fingerprint_trusted(parley, repo_path, &fingerprint);
    build_trust_snapshot(parley, repo_path, cfg, fingerprint, trusted, parse_error)
}

/// Trust the exact validated bytes written for `<repo>/.parley.toml` (e.g. from `update_repo_config`),
/// avoiding any disk re-read TOCTOU window.
pub fn trust_repo_config_bytes(
    parley: &ParleyConfig,
    repo_path: &Path,
    bytes: &[u8],
) -> Result<RepoConfigTrust> {
    let cfg = RepoConfig::parse_and_validate_bytes(bytes).map_err(|e| {
        ParleyError::InvalidInput(format!("Cannot trust invalid .parley.toml: {e}"))
    })?;
    let current = repo_config_sha256(bytes);

    let _guard = trust_store_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut store = load_trust_store_strict(parley)?;
    store.insert(trust_key(repo_path), current.clone());
    let path = trust_store_path(parley);
    let serialized = serde_json::to_vec_pretty(&store)?;
    atomic_write_file(&path, &serialized)?;
    Ok(build_trust_snapshot(parley, repo_path, cfg, current, true, None))
}

/// Trust the current content of `<repo>/.parley.toml`. With `expected_fingerprint`, refuse
/// whenever the file does not match that exact SHA-256 (including an empty string).
pub fn trust_repo_config(
    parley: &ParleyConfig,
    repo_path: &Path,
    expected_fingerprint: Option<&str>,
) -> Result<RepoConfigTrust> {
    let cfg_file = repo_path.join(".parley.toml");
    let bytes = match std::fs::read(&cfg_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ParleyError::NotFound(format!(
                "{} has no .parley.toml",
                repo_path.display()
            )));
        }
        Err(e) => return Err(e.into()),
    };

    let cfg = RepoConfig::parse_and_validate_bytes(&bytes).map_err(|e| {
        ParleyError::InvalidInput(format!("Cannot trust invalid .parley.toml: {e}"))
    })?;
    let current = repo_config_sha256(&bytes);

    if let Some(expected) = expected_fingerprint {
        if expected != current {
            return Err(ParleyError::Conflict(
                ".parley.toml changed after you reviewed it; look at it again before trusting"
                    .to_string(),
            ));
        }
    }

    let _guard = trust_store_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut store = load_trust_store_strict(parley)?;
    store.insert(trust_key(repo_path), current.clone());
    let path = trust_store_path(parley);
    let serialized = serde_json::to_vec_pretty(&store)?;
    atomic_write_file(&path, &serialized)?;
    Ok(build_trust_snapshot(parley, repo_path, cfg, current, true, None))
}

pub fn default_isolate_codex_home() -> bool {
    true
}

pub fn default_isolate_claude_home() -> bool {
    false
}

pub fn default_agy_context_window_tokens() -> u64 {
    512_000
}

/// Current global `config.toml` schema version persisted under `[runtime]`.
///
/// - `< 2` (unversioned legacy): defaulted `agy_auto_rollover_ratio` to `0.85`; on load,
///   legacy `0.85` (within `1e-3`) is migrated to `0.0` (native context management).
/// - `2`: `agy_auto_rollover_ratio = 0.0` is the default; explicit values (including `0.85`)
///   in version `>= 2` files are preserved verbatim. Defaulted `arbiter.timeout_sec` to `15`
///   (previously uneditable in Settings UI).
/// - `3`: `arbiter.timeout_sec` defaults to `30` (configurable in Settings UI); pre-v3
///   `timeout_sec = 15` is migrated to `30` on load, while explicit v3 `15` or any non-15
///   value is preserved verbatim.
pub const CURRENT_GLOBAL_CONFIG_VERSION: u32 = 3;

pub fn default_agy_auto_rollover_ratio() -> f32 {
    0.0
}

/// Default Claude Code auto-compact window in tokens (`0` = native `auto` full window;
/// optional power-saver presets `150k..=500k` can be chosen in Settings).
pub fn default_claude_autocompact_tokens() -> u64 {
    0
}

pub fn default_claude_inherit_user_mcp_and_skills() -> bool {
    true
}

/// Execution mode for Claude Code turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeExecutionMode {
    InteractivePty,
    HeadlessPrint,
}

impl Default for ClaudeExecutionMode {
    fn default() -> Self {
        default_claude_execution_mode()
    }
}

impl ClaudeExecutionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClaudeExecutionMode::InteractivePty => "interactive_pty",
            ClaudeExecutionMode::HeadlessPrint => "headless_print",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "interactive_pty" | "interactive-pty" | "interactive" | "pty" => {
                ClaudeExecutionMode::InteractivePty
            }
            "headless_print" | "headless-print" | "headless" | "print" => {
                ClaudeExecutionMode::HeadlessPrint
            }
            _ => default_claude_execution_mode(),
        }
    }
}

impl std::fmt::Display for ClaudeExecutionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default Claude execution mode: native interactive `claude.exe` inside Windows ConPTY.
pub fn default_claude_execution_mode() -> ClaudeExecutionMode {
    ClaudeExecutionMode::InteractivePty
}

/// Maximum unattended auto-relay turns handed to Claude within a single relay chain
/// (`0` = unlimited, clamped `0..=20`, default `0`; the 90% five-hour quota brake still applies).
pub fn default_claude_auto_relay_max_rounds() -> u32 {
    0
}

pub fn default_events_max_rows() -> usize {
    20_000
}

pub fn default_spill_ttl_days() -> u64 {
    14
}

pub fn default_notify_on_complete() -> bool {
    true
}

pub fn default_auto_check_updates() -> bool {
    true
}

/// Default arbiter decision timeout in seconds (clamped `3..=60`, default `30`).
pub fn default_arbiter_timeout_sec() -> u64 {
    30
}

/// Backend mode for the room collaboration arbiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterMode {
    /// Manual collaboration mode (no automatic arbiter calls).
    #[default]
    Off,
    /// Local official CLI backend (dedicated 1-permit arbiter gate).
    Cli,
    /// External HTTP API backend (OpenAI-compatible, Gemini, or Anthropic).
    Api,
}

impl ArbiterMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArbiterMode::Off => "off",
            ArbiterMode::Cli => "cli",
            ArbiterMode::Api => "api",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "cli" | "local" | "local_cli" => ArbiterMode::Cli,
            "api" | "external" | "external_api" | "http" => ArbiterMode::Api,
            _ => ArbiterMode::Off,
        }
    }
}

impl std::fmt::Display for ArbiterMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ArbiterMode {
    type Err = ParleyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "manual" | "none" => Ok(ArbiterMode::Off),
            "cli" | "local" | "local_cli" => Ok(ArbiterMode::Cli),
            "api" | "external" | "external_api" | "http" => Ok(ArbiterMode::Api),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown arbiter mode `{other}` (expected: off, cli, api)"
            ))),
        }
    }
}

/// Local official CLI configuration for `ArbiterMode::Cli`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterCliConfig {
    pub vendor: Vendor,
    pub model: String,
    pub effort: String,
}

impl ArbiterCliConfig {
    /// Fast, low-latency default model & effort preset for a given CLI vendor.
    pub fn default_for_vendor(vendor: Vendor) -> Self {
        match vendor {
            Vendor::Claude => Self {
                vendor,
                model: "haiku".to_string(),
                effort: "low".to_string(),
            },
            Vendor::Codex => Self {
                vendor,
                model: "gpt-6-luna".to_string(),
                effort: "low".to_string(),
            },
            Vendor::Agy => Self {
                vendor,
                model: "gemini-4-carbon-low".to_string(),
                effort: String::new(),
            },
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.model = self.model.trim().to_string();
        self.effort = self.effort.trim().to_string();
        self
    }
}

impl Default for ArbiterCliConfig {
    fn default() -> Self {
        Self::default_for_vendor(Vendor::Agy)
    }
}

/// Supported external HTTP API providers for `ArbiterMode::Api`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterApiProvider {
    #[default]
    #[serde(rename = "openai_compat")]
    OpenAiCompat,
    Gemini,
    Anthropic,
}

impl ArbiterApiProvider {
    pub const ALL: [ArbiterApiProvider; 3] = [
        ArbiterApiProvider::OpenAiCompat,
        ArbiterApiProvider::Gemini,
        ArbiterApiProvider::Anthropic,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ArbiterApiProvider::OpenAiCompat => "openai_compat",
            ArbiterApiProvider::Gemini => "gemini",
            ArbiterApiProvider::Anthropic => "anthropic",
        }
    }

    pub fn default_base_url(&self) -> &'static str {
        match self {
            ArbiterApiProvider::OpenAiCompat => "https://api.openai.com/v1",
            ArbiterApiProvider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            ArbiterApiProvider::Anthropic => "https://api.anthropic.com/v1",
        }
    }

    pub fn default_model(&self) -> &'static str {
        match self {
            ArbiterApiProvider::OpenAiCompat => "gpt-4o-mini",
            ArbiterApiProvider::Gemini => "gemini-2.5-flash",
            ArbiterApiProvider::Anthropic => "claude-haiku-4-5",
        }
    }

    fn matches_other_default_base_url(url: &str, provider: ArbiterApiProvider) -> bool {
        let clean = url.trim().trim_end_matches('/');
        Self::ALL.iter().any(|&other| {
            other != provider && other.default_base_url().eq_ignore_ascii_case(clean)
        })
    }

    fn matches_other_default_model(model: &str, provider: ArbiterApiProvider) -> bool {
        let clean = model.trim();
        Self::ALL
            .iter()
            .any(|&other| other != provider && other.default_model().eq_ignore_ascii_case(clean))
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "gemini" | "google" => ArbiterApiProvider::Gemini,
            "anthropic" | "claude" => ArbiterApiProvider::Anthropic,
            _ => ArbiterApiProvider::OpenAiCompat,
        }
    }
}

impl std::fmt::Display for ArbiterApiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ArbiterApiProvider {
    type Err = ParleyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openai_compat" | "openai-compat" | "open_ai_compat" | "openai" => {
                Ok(ArbiterApiProvider::OpenAiCompat)
            }
            "gemini" | "google" => Ok(ArbiterApiProvider::Gemini),
            "anthropic" | "claude" => Ok(ArbiterApiProvider::Anthropic),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown arbiter API provider `{other}` (expected: openai_compat, gemini, anthropic)"
            ))),
        }
    }
}

/// Non-secret external API configuration persisted in `config.toml`.
///
/// The API key is NEVER stored here — it lives exclusively in Windows DPAPI-encrypted
/// `<PARLEY_HOME>/data/arbiter-secret.dpapi`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterApiConfig {
    pub provider: ArbiterApiProvider,
    pub base_url: String,
    pub model: String,
}

impl ArbiterApiConfig {
    pub fn default_for_provider(provider: ArbiterApiProvider) -> Self {
        Self {
            provider,
            base_url: provider.default_base_url().to_string(),
            model: provider.default_model().to_string(),
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.base_url = self
            .base_url
            .trim()
            .trim_end_matches('/')
            .to_string();
        self.model = self.model.trim().to_string();
        self
    }
}

impl Default for ArbiterApiConfig {
    fn default() -> Self {
        Self::default_for_provider(ArbiterApiProvider::OpenAiCompat)
    }
}

/// Full non-secret arbiter configuration persisted in `<PARLEY_HOME>/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterConfig {
    pub mode: ArbiterMode,
    pub cli: ArbiterCliConfig,
    pub api: ArbiterApiConfig,
    /// Per-decision timeout in seconds (clamped `3..=60`, default `30`).
    #[serde(default = "default_arbiter_timeout_sec")]
    pub timeout_sec: u64,
}

impl Default for ArbiterConfig {
    fn default() -> Self {
        Self {
            mode: ArbiterMode::Off,
            cli: ArbiterCliConfig::default(),
            api: ArbiterApiConfig::default(),
            timeout_sec: default_arbiter_timeout_sec(),
        }
    }
}

impl ArbiterConfig {
    pub fn is_enabled(&self) -> bool {
        self.mode != ArbiterMode::Off
    }

    pub fn sanitized(mut self) -> Self {
        self.cli = self.cli.sanitized();
        self.api = self.api.sanitized();
        self.timeout_sec = self.timeout_sec.clamp(3, 60);
        self
    }

    /// Apply partial CLI fields, resetting to `ArbiterCliConfig::default_for_vendor(v)`
    /// whenever `vendor` changes before applying any explicit `model`/`effort` overrides.
    pub(crate) fn apply_cli_fields(
        &mut self,
        vendor: Option<Vendor>,
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        if let Some(v) = vendor {
            if v != self.cli.vendor {
                self.cli = ArbiterCliConfig::default_for_vendor(v);
            }
        }
        if let Some(m) = model {
            self.cli.model = m.trim().to_string();
        }
        if let Some(e) = effort {
            self.cli.effort = e.trim().to_string();
        }
    }

    /// Apply partial API fields, resetting to `ArbiterApiConfig::default_for_provider(p)`
    /// whenever `provider` changes and `base_url`/`model` are omitted or match a built-in
    /// default of another provider.
    pub(crate) fn apply_api_fields(
        &mut self,
        provider: Option<ArbiterApiProvider>,
        base_url: Option<&str>,
        model: Option<&str>,
    ) {
        let mut provider_changed = false;
        if let Some(p) = provider {
            if p != self.api.provider {
                provider_changed = true;
                self.api = ArbiterApiConfig::default_for_provider(p);
            }
        }
        if let Some(url) = base_url {
            let clean = url.trim().trim_end_matches('/');
            if provider_changed {
                if !clean.is_empty()
                    && !ArbiterApiProvider::matches_other_default_base_url(clean, self.api.provider)
                {
                    self.api.base_url = clean.to_string();
                }
            } else {
                self.api.base_url = clean.to_string();
            }
        }
        if let Some(m) = model {
            let clean = m.trim();
            if provider_changed {
                if !clean.is_empty()
                    && !ArbiterApiProvider::matches_other_default_model(clean, self.api.provider)
                {
                    self.api.model = clean.to_string();
                }
            } else {
                self.api.model = clean.to_string();
            }
        }
    }

    pub fn to_view(&self, parley_home: &Path) -> ArbiterConfigView {
        let clean = self.clone().sanitized();
        ArbiterConfigView {
            mode: clean.mode,
            cli: clean.cli,
            api: clean.api,
            timeout_sec: clean.timeout_sec,
            has_api_key: crate::arbiter::has_arbiter_api_key(parley_home),
        }
    }
}

/// Safe read-only arbiter configuration snapshot exposed via `SettingsSnapshot` and IPC.
/// Never carries a plaintext API key — exposes `has_api_key` only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterConfigView {
    pub mode: ArbiterMode,
    pub cli: ArbiterCliConfig,
    pub api: ArbiterApiConfig,
    #[serde(default = "default_arbiter_timeout_sec")]
    pub timeout_sec: u64,
    #[serde(default)]
    pub has_api_key: bool,
}

impl Default for ArbiterConfigView {
    fn default() -> Self {
        Self {
            mode: ArbiterMode::Off,
            cli: ArbiterCliConfig::default(),
            api: ArbiterApiConfig::default(),
            timeout_sec: default_arbiter_timeout_sec(),
            has_api_key: false,
        }
    }
}

/// Partial update for `ArbiterCliConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterCliConfigUpdate {
    pub vendor: Option<Vendor>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Partial update for `ArbiterApiConfig`.
///
/// `api_key` handling:
/// - `None`: leave stored DPAPI secret untouched.
/// - `Some("")` (or whitespace-only): clear/delete stored DPAPI secret.
/// - `Some(nonempty)`: encrypt with Windows DPAPI and save atomically.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterApiConfigUpdate {
    pub provider: Option<ArbiterApiProvider>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

impl std::fmt::Debug for ArbiterApiConfigUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArbiterApiConfigUpdate")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|k| {
                    if k.trim().is_empty() {
                        "<clear>"
                    } else {
                        "<redacted>"
                    }
                }),
            )
            .finish()
    }
}

/// Partial update for `ArbiterConfig` inside `GlobalSettingsUpdate`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArbiterConfigUpdate {
    pub mode: Option<ArbiterMode>,
    pub cli: Option<ArbiterCliConfigUpdate>,
    pub api: Option<ArbiterApiConfigUpdate>,
    pub timeout_sec: Option<u64>,
}

/// Global Parley runtime configuration rooted at `PARLEY_HOME`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ParleyConfig {
    pub parley_home: PathBuf,
    pub vendor_ports: BTreeMap<String, u16>,
    pub default_vendor_models: BTreeMap<String, BTreeMap<String, String>>,
    pub routing_table: Vec<RoutingRule>,
    pub global_hotkey: String,
    pub minimize_to_tray: bool,
    #[serde(default = "default_notify_on_complete")]
    pub notify_on_complete: bool,
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// Fixed HTTP proxy (`http://host:port`), see [`crate::network`]; empty follows the system.
    #[serde(default)]
    pub network_proxy: String,
    #[serde(default = "default_isolate_codex_home")]
    pub isolate_codex_home: bool,
    #[serde(default = "default_isolate_claude_home")]
    pub isolate_claude_home: bool,
    #[serde(default = "default_agy_context_window_tokens")]
    pub agy_context_window_tokens: u64,
    #[serde(default = "default_agy_auto_rollover_ratio")]
    pub agy_auto_rollover_ratio: f32,
    #[serde(default = "default_events_max_rows")]
    pub events_max_rows: usize,
    #[serde(default = "default_spill_ttl_days")]
    pub spill_ttl_days: u64,
    /// Direct-edit write turns: when the branch moved forward during the turn, undo those
    /// commits so they are scanned and revertable (true), or leave them in place and only
    /// report them, because they may be the user's own (false).
    #[serde(default = "default_direct_auto_undo_commits")]
    pub direct_auto_undo_commits: bool,
    /// Write-turn permission policy for Claude Code (`safe_write`, `edits_only`, `full_access`).
    #[serde(default = "default_claude_write_permission")]
    pub claude_write_permission: ClaudeWritePermission,
    /// Whether Claude turns load user/repo `CLAUDE.md` and `.claude/rules/*.md` into system prompt.
    #[serde(default = "default_claude_load_project_instructions")]
    pub claude_load_project_instructions: bool,
    /// Idle (no-output) timeout in seconds (`0` = disabled, clamped `0..=3600`).
    #[serde(default = "default_idle_timeout_sec")]
    pub idle_timeout_sec: u64,
    /// Optional total wall-clock cap per turn in seconds (`0` = unlimited while outputting, clamped `0..=14400`).
    #[serde(default = "default_max_turn_timeout_sec")]
    pub max_turn_timeout_sec: u64,
    /// Claude Code `--autocompact` window and between-turn rollover threshold (`0` = native auto,
    /// otherwise clamped `100_000..=1_000_000`; default `0`).
    #[serde(default = "default_claude_autocompact_tokens")]
    pub claude_autocompact_tokens: u64,
    /// Whether System Default Claude turns inherit user MCP servers, skills, and plugins
    /// (while keeping repository-level `.claude/settings.json` hooks blocked; default `true`).
    #[serde(default = "default_claude_inherit_user_mcp_and_skills")]
    pub claude_inherit_user_mcp_and_skills: bool,
    /// Execution mode for Claude Code (`interactive_pty` or `headless_print`).
    #[serde(default = "default_claude_execution_mode")]
    pub claude_execution_mode: ClaudeExecutionMode,
    /// Maximum unattended auto-relay turns handed to Claude per chain (`0` = unlimited, clamped `0..=20`, default `0`).
    #[serde(default = "default_claude_auto_relay_max_rounds")]
    pub claude_auto_relay_max_rounds: u32,
    /// Room collaboration arbiter configuration (no plaintext secrets).
    #[serde(default)]
    pub arbiter: ArbiterConfig,
}

pub fn default_direct_auto_undo_commits() -> bool {
    true
}

pub fn default_claude_write_permission() -> ClaudeWritePermission {
    ClaudeWritePermission::FullAccess
}

pub fn default_claude_load_project_instructions() -> bool {
    true
}

pub fn default_idle_timeout_sec() -> u64 {
    600
}

pub fn default_max_turn_timeout_sec() -> u64 {
    0
}

impl Default for ParleyConfig {
    fn default() -> Self {
        Self {
            parley_home: default_parley_home(),
            vendor_ports: default_vendor_ports(),
            default_vendor_models: BTreeMap::new(),
            routing_table: default_routing_table(),
            global_hotkey: String::new(),
            minimize_to_tray: true,
            notify_on_complete: default_notify_on_complete(),
            auto_check_updates: default_auto_check_updates(),
            network_proxy: String::new(),
            isolate_codex_home: default_isolate_codex_home(),
            isolate_claude_home: default_isolate_claude_home(),
            agy_context_window_tokens: default_agy_context_window_tokens(),
            agy_auto_rollover_ratio: default_agy_auto_rollover_ratio(),
            events_max_rows: default_events_max_rows(),
            spill_ttl_days: default_spill_ttl_days(),
            direct_auto_undo_commits: default_direct_auto_undo_commits(),
            claude_write_permission: default_claude_write_permission(),
            claude_load_project_instructions: default_claude_load_project_instructions(),
            idle_timeout_sec: default_idle_timeout_sec(),
            max_turn_timeout_sec: default_max_turn_timeout_sec(),
            claude_autocompact_tokens: default_claude_autocompact_tokens(),
            claude_inherit_user_mcp_and_skills: default_claude_inherit_user_mcp_and_skills(),
            claude_execution_mode: default_claude_execution_mode(),
            claude_auto_relay_max_rounds: default_claude_auto_relay_max_rounds(),
            arbiter: ArbiterConfig::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct GlobalConfigFile {
    vendor_ports: Option<BTreeMap<String, u16>>,
    vendor_models: Option<BTreeMap<String, BTreeMap<String, String>>>,
    routing_table: Option<Vec<RoutingRule>>,
    desktop: Option<DesktopConfigSection>,
    network: Option<NetworkConfigSection>,
    runtime: Option<RuntimeConfigSection>,
    rooms: Option<RoomsConfigSection>,
    arbiter: Option<ArbiterConfigFileSection>,
    config_version: Option<u32>,
    isolate_codex_home: Option<bool>,
    isolate_claude_home: Option<bool>,
    agy_context_window_tokens: Option<u64>,
    agy_auto_rollover_ratio: Option<f32>,
    events_max_rows: Option<usize>,
    spill_ttl_days: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct RoomsConfigSection {
    direct_auto_undo_commits: Option<bool>,
    claude_write_permission: Option<String>,
    claude_load_project_instructions: Option<bool>,
    idle_timeout_sec: Option<u64>,
    max_turn_timeout_sec: Option<u64>,
    claude_autocompact_tokens: Option<u64>,
    claude_inherit_user_mcp_and_skills: Option<bool>,
    claude_execution_mode: Option<String>,
    claude_auto_relay_max_rounds: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct DesktopConfigSection {
    global_hotkey: Option<String>,
    minimize_to_tray: Option<bool>,
    notify_on_complete: Option<bool>,
    auto_check_updates: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct NetworkConfigSection {
    proxy: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeConfigSection {
    config_version: Option<u32>,
    isolate_codex_home: Option<bool>,
    isolate_claude_home: Option<bool>,
    agy_context_window_tokens: Option<u64>,
    agy_auto_rollover_ratio: Option<f32>,
    events_max_rows: Option<usize>,
    spill_ttl_days: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct ArbiterConfigFileSection {
    mode: Option<String>,
    timeout_sec: Option<u64>,
    cli: Option<ArbiterCliConfigFileSection>,
    api: Option<ArbiterApiConfigFileSection>,
}

#[derive(Debug, Default, Deserialize)]
struct ArbiterCliConfigFileSection {
    vendor: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ArbiterApiConfigFileSection {
    provider: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
}

impl ParleyConfig {
    pub fn from_env() -> Self {
        Self::new(default_parley_home())
    }

    pub fn new(parley_home: PathBuf) -> Self {
        let mut cfg = Self {
            parley_home,
            ..Self::default()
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

    pub fn room_attachments_dir(&self, room_id: &str) -> PathBuf {
        self.room_data_dir(room_id).join("attachments")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.data_dir().join("staging")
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

    pub fn codex_home(&self) -> PathBuf {
        self.parley_home.join("codex-home")
    }

    pub fn spills_dir(&self) -> PathBuf {
        self.data_dir().join("spills")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.data_dir().join("updates")
    }

    pub fn arbiter_cwd(&self) -> PathBuf {
        self.data_dir().join("arbiter-cwd")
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
            self.codex_home(),
            self.spills_dir(),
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
            if let Some(notify) = desktop.notify_on_complete {
                self.notify_on_complete = notify;
            }
            if let Some(auto_upd) = desktop.auto_check_updates {
                self.auto_check_updates = auto_upd;
            }
        }
        if let Some(proxy) = parsed.network.and_then(|n| n.proxy) {
            // A value that does not parse shows up as "follow the system" in Settings.
            if let Ok(proxy) = crate::network::normalize_proxy(&proxy) {
                self.network_proxy = proxy;
            }
        }
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.isolate_codex_home)
            .or(parsed.isolate_codex_home)
        {
            self.isolate_codex_home = v;
        }
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.isolate_claude_home)
            .or(parsed.isolate_claude_home)
        {
            self.isolate_claude_home = v;
        }
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.agy_context_window_tokens)
            .or(parsed.agy_context_window_tokens)
        {
            self.agy_context_window_tokens = v.clamp(16_000, 2_000_000);
        }
        let config_version = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.config_version)
            .or(parsed.config_version)
            .unwrap_or(1);
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.agy_auto_rollover_ratio)
            .or(parsed.agy_auto_rollover_ratio)
        {
            if v.is_finite() {
                if config_version < 2 && (v - 0.85).abs() <= 1e-3 {
                    // Migrate legacy pre-v2 default (0.85) to native context management (0.0).
                    self.agy_auto_rollover_ratio = 0.0;
                } else {
                    self.agy_auto_rollover_ratio = if v <= 0.0 { 0.0 } else { v.clamp(0.30, 0.95) };
                }
            }
        }
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.events_max_rows)
            .or(parsed.events_max_rows)
        {
            self.events_max_rows = v.clamp(1_000, 500_000);
        }
        if let Some(v) = parsed
            .runtime
            .as_ref()
            .and_then(|r| r.spill_ttl_days)
            .or(parsed.spill_ttl_days)
        {
            self.spill_ttl_days = v.clamp(1, 365);
        }
        if let Some(rooms) = parsed.rooms.as_ref() {
            if let Some(v) = rooms.direct_auto_undo_commits {
                self.direct_auto_undo_commits = v;
            }
            if let Some(ref s) = rooms.claude_write_permission {
                self.claude_write_permission = ClaudeWritePermission::from_str_lossy(s);
            }
            if let Some(v) = rooms.claude_load_project_instructions {
                self.claude_load_project_instructions = v;
            }
            if let Some(v) = rooms.idle_timeout_sec {
                self.idle_timeout_sec = v.min(3_600);
            }
            if let Some(v) = rooms.max_turn_timeout_sec {
                self.max_turn_timeout_sec = v.min(14_400);
            }
            if let Some(v) = rooms.claude_autocompact_tokens {
                self.claude_autocompact_tokens = if v == 0 { 0 } else { v.clamp(100_000, 1_000_000) };
            }
            if let Some(v) = rooms.claude_inherit_user_mcp_and_skills {
                self.claude_inherit_user_mcp_and_skills = v;
            }
            if let Some(ref s) = rooms.claude_execution_mode {
                self.claude_execution_mode = ClaudeExecutionMode::from_str_lossy(s);
            }
            if let Some(v) = rooms.claude_auto_relay_max_rounds {
                self.claude_auto_relay_max_rounds = v.min(20);
            }
        }
        if let Some(arb) = parsed.arbiter.as_ref() {
            if let Some(ref mode_s) = arb.mode {
                self.arbiter.mode = ArbiterMode::from_str_lossy(mode_s);
            }
            if let Some(t) = arb.timeout_sec {
                if config_version < 3 && t == 15 {
                    // Migrate legacy pre-v3 default (15s, previously uneditable in Settings UI) to 30s.
                    self.arbiter.timeout_sec = default_arbiter_timeout_sec();
                } else {
                    self.arbiter.timeout_sec = t.clamp(3, 60);
                }
            }
            if let Some(ref cli) = arb.cli {
                let parsed_vendor = cli
                    .vendor
                    .as_deref()
                    .and_then(|s| s.parse::<Vendor>().ok());
                self.arbiter.apply_cli_fields(
                    parsed_vendor,
                    cli.model.as_deref(),
                    cli.effort.as_deref(),
                );
            }
            if let Some(ref api) = arb.api {
                let parsed_provider = api
                    .provider
                    .as_deref()
                    .map(ArbiterApiProvider::from_str_lossy);
                self.arbiter.apply_api_fields(
                    parsed_provider,
                    api.base_url.as_deref(),
                    api.model.as_deref(),
                );
            }
            self.arbiter = self.arbiter.clone().sanitized();
        }
    }

    /// Apply a partial [`ArbiterConfigUpdate`] to `self.arbiter` and persist or clear the
    /// DPAPI-encrypted API key under `<parley_home>/data/arbiter-secret.dpapi` when provided.
    pub fn apply_arbiter_update(&mut self, upd: ArbiterConfigUpdate) -> Result<()> {
        if let Some(mode) = upd.mode {
            self.arbiter.mode = mode;
        }
        if let Some(t) = upd.timeout_sec {
            self.arbiter.timeout_sec = t.clamp(3, 60);
        }
        if let Some(cli) = upd.cli {
            self.arbiter.apply_cli_fields(
                cli.vendor,
                cli.model.as_deref(),
                cli.effort.as_deref(),
            );
        }
        let mut pending_api_key: Option<String> = None;
        if let Some(api) = upd.api {
            self.arbiter.apply_api_fields(
                api.provider,
                api.base_url.as_deref(),
                api.model.as_deref(),
            );
            pending_api_key = api.api_key;
        }
        self.arbiter = self.arbiter.clone().sanitized();
        if let Some(raw_key) = pending_api_key {
            if raw_key.trim().is_empty() {
                let _ = crate::arbiter::clear_arbiter_api_key(&self.parley_home)?;
            } else {
                crate::arbiter::save_arbiter_api_key(&self.parley_home, &raw_key)?;
            }
        }
        Ok(())
    }

    pub fn save_global_overrides(&self) -> Result<PathBuf> {
        self.ensure_dirs()?;
        let mut lines = vec!["# Parley global configuration".to_string(), String::new()];

        lines.push("[desktop]".to_string());
        lines.push(format!("global_hotkey = {}", toml_str(&self.global_hotkey)));
        lines.push(format!("minimize_to_tray = {}", self.minimize_to_tray));
        lines.push(format!("notify_on_complete = {}", self.notify_on_complete));
        lines.push(format!("auto_check_updates = {}", self.auto_check_updates));
        lines.push(String::new());

        lines.push("[network]".to_string());
        lines.push(format!("proxy = {}", toml_str(&self.network_proxy)));
        lines.push(String::new());

        lines.push("[runtime]".to_string());
        lines.push(format!(
            "config_version = {CURRENT_GLOBAL_CONFIG_VERSION}"
        ));
        lines.push(format!("isolate_codex_home = {}", self.isolate_codex_home));
        lines.push(format!("isolate_claude_home = {}", self.isolate_claude_home));
        lines.push(format!(
            "agy_context_window_tokens = {}",
            self.agy_context_window_tokens
        ));
        lines.push(format!(
            "agy_auto_rollover_ratio = {:.2}",
            self.agy_auto_rollover_ratio
        ));
        lines.push(format!("events_max_rows = {}", self.events_max_rows));
        lines.push(format!("spill_ttl_days = {}", self.spill_ttl_days));
        lines.push(String::new());

        lines.push("[rooms]".to_string());
        lines.push(format!(
            "direct_auto_undo_commits = {}",
            self.direct_auto_undo_commits
        ));
        lines.push(format!(
            "claude_write_permission = {}",
            toml_str(self.claude_write_permission.as_str())
        ));
        lines.push(format!(
            "claude_load_project_instructions = {}",
            self.claude_load_project_instructions
        ));
        lines.push(format!(
            "idle_timeout_sec = {}",
            self.idle_timeout_sec.min(3_600)
        ));
        lines.push(format!(
            "max_turn_timeout_sec = {}",
            self.max_turn_timeout_sec.min(14_400)
        ));
        lines.push(format!(
            "claude_autocompact_tokens = {}",
            if self.claude_autocompact_tokens == 0 {
                0
            } else {
                self.claude_autocompact_tokens.clamp(100_000, 1_000_000)
            }
        ));
        lines.push(format!(
            "claude_inherit_user_mcp_and_skills = {}",
            self.claude_inherit_user_mcp_and_skills
        ));
        lines.push(format!(
            "claude_execution_mode = {}",
            toml_str(self.claude_execution_mode.as_str())
        ));
        lines.push(format!(
            "claude_auto_relay_max_rounds = {}",
            self.claude_auto_relay_max_rounds.min(20)
        ));
        lines.push(String::new());

        let arb = self.arbiter.clone().sanitized();
        lines.push("[arbiter]".to_string());
        lines.push(format!("mode = {}", toml_str(arb.mode.as_str())));
        lines.push(format!("timeout_sec = {}", arb.timeout_sec));
        lines.push(String::new());

        lines.push("[arbiter.cli]".to_string());
        lines.push(format!("vendor = {}", toml_str(arb.cli.vendor.as_str())));
        lines.push(format!("model = {}", toml_str(&arb.cli.model)));
        lines.push(format!("effort = {}", toml_str(&arb.cli.effort)));
        lines.push(String::new());

        lines.push("[arbiter.api]".to_string());
        lines.push(format!(
            "provider = {}",
            toml_str(arb.api.provider.as_str())
        ));
        lines.push(format!("base_url = {}", toml_str(&arb.api.base_url)));
        lines.push(format!("model = {}", toml_str(&arb.api.model)));
        lines.push(String::new());

        lines.push("[vendor_ports]".to_string());
        for (v, port) in &self.vendor_ports {
            lines.push(format!("{} = {}", toml_str(v), port));
        }

        for (v, opts) in &self.default_vendor_models {
            if opts.is_empty() {
                continue;
            }
            lines.push(String::new());
            lines.push(format!("[vendor_models.{}]", toml_str(v)));
            for (k, val) in opts {
                if !val.trim().is_empty() {
                    lines.push(format!("{} = {}", toml_str(k), toml_str(val.trim())));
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
        atomic_write_file(&target, (lines.join("\n") + "\n").as_bytes())?;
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
            notify_on_complete: self.notify_on_complete,
            auto_check_updates: self.auto_check_updates,
            network_proxy: self.network_proxy.clone(),
            isolate_codex_home: self.isolate_codex_home,
            isolate_claude_home: self.isolate_claude_home,
            agy_context_window_tokens: self.agy_context_window_tokens,
            agy_auto_rollover_ratio: self.agy_auto_rollover_ratio,
            events_max_rows: self.events_max_rows,
            spill_ttl_days: self.spill_ttl_days,
            direct_auto_undo_commits: self.direct_auto_undo_commits,
            claude_write_permission: self.claude_write_permission,
            claude_load_project_instructions: self.claude_load_project_instructions,
            idle_timeout_sec: self.idle_timeout_sec,
            max_turn_timeout_sec: self.max_turn_timeout_sec,
            claude_autocompact_tokens: self.claude_autocompact_tokens,
            claude_inherit_user_mcp_and_skills: self.claude_inherit_user_mcp_and_skills,
            claude_execution_mode: self.claude_execution_mode,
            claude_auto_relay_max_rounds: self.claude_auto_relay_max_rounds,
            arbiter: self.arbiter.to_view(&self.parley_home),
        }
    }

    pub fn port_for_vendor(&self, vendor: &str) -> u16 {
        self.vendor_ports.get(vendor).copied().unwrap_or(18400)
    }
}
