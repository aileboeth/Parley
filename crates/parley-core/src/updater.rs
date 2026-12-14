//! GitHub Releases auto-update engine, repository metadata constants, strict SemVer
//! comparison, WinHTTP + proxy-aware downloads, mandatory `SHA256SUMS.txt` verification,
//! and safe self-update staging for both NSIS-installed and portable Windows builds.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::engine::ENGINE_VERSION;
use crate::error::{ParleyError, Result};
use crate::storage::utc_now_iso;

pub const REPO_OWNER: &str = "aileboeth";
pub const REPO_NAME: &str = "Parley";
pub const REPO_URL: &str = "https://github.com/aileboeth/Parley";
pub const RELEASES_URL: &str = "https://github.com/aileboeth/Parley/releases";
pub const ISSUES_URL: &str = "https://github.com/aileboeth/Parley/issues";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/aileboeth/Parley/releases/latest";

const MAX_API_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: u64 = 512 * 1024;
const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    Installed,
    Portable,
    Dev,
}

impl InstallKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallKind::Installed => "installed",
            InstallKind::Portable => "portable",
            InstallKind::Dev => "dev",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    #[serde(default)]
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub install_kind: InstallKind,
    pub repo_url: String,
    pub release_url: String,
    pub release_name: String,
    pub release_notes: String,
    pub published_at: String,
    #[serde(default)]
    pub asset: Option<UpdateAsset>,
    #[serde(default)]
    pub sha256sums_url: Option<String>,
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateDownloadProgress {
    pub version: String,
    pub asset_name: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub phase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedUpdate {
    pub version: String,
    pub install_kind: InstallKind,
    pub asset_name: String,
    pub file_path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyUpdateResult {
    pub launched: bool,
    pub should_quit: bool,
    pub install_kind: InstallKind,
    pub message: String,
    pub file_path: String,
}

// --- SemVer 2.0 parsing & ordering ---

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (PreIdent::Numeric(a), PreIdent::Numeric(b)) => a.cmp(b),
            (PreIdent::Numeric(_), PreIdent::AlphaNum(_)) => std::cmp::Ordering::Less,
            (PreIdent::AlphaNum(_), PreIdent::Numeric(_)) => std::cmp::Ordering::Greater,
            (PreIdent::AlphaNum(a), PreIdent::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdent>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub fn normalize_version_str(raw: &str) -> String {
    raw.trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim())
        .to_string()
}

pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = normalize_version_str(raw);
    let without_build = trimmed.split('+').next()?.trim();
    if without_build.is_empty() {
        return None;
    }
    let (core, pre_part) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    if nums.len() < 2 || nums.len() > 3 {
        return None;
    }
    let major = nums[0].parse::<u64>().ok()?;
    let minor = nums[1].parse::<u64>().ok()?;
    let patch = if nums.len() == 3 {
        nums[2].parse::<u64>().ok()?
    } else {
        0
    };
    let mut pre = Vec::new();
    if let Some(p) = pre_part {
        if p.is_empty() {
            return None;
        }
        for seg in p.split('.') {
            if seg.is_empty() {
                return None;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) {
                pre.push(PreIdent::Numeric(seg.parse::<u64>().ok()?));
            } else {
                pre.push(PreIdent::AlphaNum(seg.to_string()));
            }
        }
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

// --- SHA256SUMS.txt parsing & verification ---

pub fn parse_sha256sums(content: &str) -> BTreeMap<String, String> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut map = BTreeMap::new();
    for line in stripped.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let hash = hash_raw.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = name_raw.trim().trim_start_matches('*').trim();
        let leaf = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        if !leaf.is_empty() {
            map.insert(leaf.to_string(), hash);
        }
    }
    map
}

pub fn lookup_asset_sha256(sums_text: &str, asset_name: &str) -> Option<String> {
    let parsed = parse_sha256sums(sums_text);
    if let Some(exact) = parsed.get(asset_name) {
        return Some(exact.clone());
    }
    parsed
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(asset_name))
        .map(|(_, v)| v)
}

pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

// --- Install kind detection ---

pub fn detect_install_kind() -> InstallKind {
    match std::env::current_exe() {
        Ok(exe) => detect_install_kind_for_exe(&exe),
        Err(_) => InstallKind::Portable,
    }
}

pub fn detect_install_kind_for_exe(exe_path: &Path) -> InstallKind {
    let norm = crate::config::strip_verbatim_prefix(exe_path.to_path_buf());
    if let Some(dir) = norm.parent() {
        if dir.join("Uninstall.exe").is_file() {
            return InstallKind::Installed;
        }
        if let Some(reg_dir) = read_registered_install_dir() {
            if paths_equal_windows(&reg_dir, dir) {
                return InstallKind::Installed;
            }
        }
    }
    let lowered = norm.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if lowered.contains("/target/debug/") || lowered.contains("/target/release/") {
        return InstallKind::Dev;
    }
    InstallKind::Portable
}

fn paths_equal_windows(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        crate::config::strip_verbatim_prefix(p.to_path_buf())
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    };
    let na = norm(a);
    let nb = norm(b);
    !na.is_empty() && na == nb
}

#[cfg(windows)]
pub fn read_registered_install_dir() -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        REG_VALUE_TYPE,
    };

    let subkey = to_wide("Software\\Parley");
    let value_name = to_wide("InstallDir");
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    struct RegGuard(HKEY);
    impl Drop for RegGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let _guard = RegGuard(hkey);

    let mut kind = REG_VALUE_TYPE::default();
    let mut bytes_len: u32 = 0;
    let query_size = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes_len),
        )
    };
    if query_size != ERROR_SUCCESS || bytes_len < 2 || bytes_len > 65_536 {
        return None;
    }

    let mut raw = vec![0u8; bytes_len as usize];
    let query_data = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut kind),
            Some(raw.as_mut_ptr()),
            Some(&mut bytes_len),
        )
    };
    if query_data != ERROR_SUCCESS {
        return None;
    }

    let u16s: Vec<u16> = raw[..bytes_len as usize]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
    let text = String::from_utf16_lossy(&u16s[..end]).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

#[cfg(not(windows))]
pub fn read_registered_install_dir() -> Option<PathBuf> {
    None
}

/// Remove any leftover `<Parley>.exe.old` backup created during a prior portable self-update.
pub fn cleanup_old_portable_backups() {
    if let Ok(exe) = std::env::current_exe() {
        let mut old = exe.as_os_str().to_os_string();
        old.push(".old");
        let old_path = PathBuf::from(old);
        if old_path.is_file() {
            let _ = std::fs::remove_file(old_path);
        }
    }
}

/// Open a verified `https://` URL in the user's default browser.
pub fn open_external_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://")
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"')
    {
        return Err(ParleyError::InvalidInput(
            "Only valid https:// URLs can be opened externally".to_string(),
        ));
    }

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let op = to_wide("open");
        let target = to_wide(trimmed);
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            return Err(ParleyError::Update(format!(
                "Failed to open browser URL (code {})",
                res.0 as isize
            )));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Err(ParleyError::Update(
            "External URL opening is only implemented on Windows".to_string(),
        ))
    }
}

// --- URL validation & GitHub Release JSON parsing ---

#[derive(Debug, Clone)]
struct ParsedUrl {
    scheme: String,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn is_https(&self) -> bool {
        self.scheme == "https"
    }
}

fn is_allowed_github_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "api.github.com" || h == "github.com" {
        return true;
    }
    if let Some(prefix) = h.strip_suffix(".githubusercontent.com") {
        return !prefix.is_empty()
            && !prefix.starts_with('.')
            && !prefix.ends_with('.')
            && !prefix.contains("..")
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    }
    false
}

fn parse_and_validate_url(raw: &str, allow_local_http: bool) -> Result<ParsedUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ParleyError::Update("Invalid update URL".to_string()));
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| ParleyError::Update(format!("Update URL missing scheme: {trimmed}")))?;
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (a, p) = rest.split_at(idx);
            let pq = if p.starts_with('/') {
                p.to_string()
            } else {
                format!("/{p}")
            };
            (a, pq)
        }
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') {
        return Err(ParleyError::Update(
            "Userinfo in update URL is not allowed".to_string(),
        ));
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port_num) = p.parse::<u16>() {
            (h.to_ascii_lowercase(), port_num)
        } else {
            return Err(ParleyError::Update(format!(
                "Invalid port in update URL: {trimmed}"
            )));
        }
    } else {
        let default_port = if scheme == "https" { 443 } else { 80 };
        (authority.to_ascii_lowercase(), default_port)
    };

    if host.is_empty() {
        return Err(ParleyError::Update("Update URL has empty host".to_string()));
    }

    let is_local = host == "127.0.0.1" || host == "localhost";
    if scheme == "https" {
        if !(is_allowed_github_host(&host) || (allow_local_http && is_local)) {
            return Err(ParleyError::Update(format!(
                "Blocked untrusted update host: {host}"
            )));
        }
    } else if scheme == "http" && allow_local_http && is_local {
        // Permitted exclusively for local unit/integration tests.
    } else {
        return Err(ParleyError::Update(format!(
            "Update downloads require HTTPS (got {scheme}://{host})"
        )));
    }

    Ok(ParsedUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

fn resolve_redirect_url(base: &ParsedUrl, location: &str) -> String {
    let loc = location.trim();
    if (loc.len() >= 7 && loc[..7].eq_ignore_ascii_case("http://"))
        || (loc.len() >= 8 && loc[..8].eq_ignore_ascii_case("https://"))
    {
        loc.to_string()
    } else if let Some(rest) = loc.strip_prefix("//") {
        format!("{}://{}", base.scheme, rest)
    } else if loc.starts_with('/') {
        let default_port = if base.scheme == "https" { 443 } else { 80 };
        if base.port == default_port {
            format!("{}://{}{}", base.scheme, base.host, loc)
        } else {
            format!("{}://{}:{}{}", base.scheme, base.host, base.port, loc)
        }
    } else {
        let default_port = if base.scheme == "https" { 443 } else { 80 };
        if base.port == default_port {
            format!(
                "{}://{}/{}",
                base.scheme,
                base.host,
                loc.trim_start_matches('/')
            )
        } else {
            format!(
                "{}://{}:{}/{}",
                base.scheme,
                base.host,
                base.port,
                loc.trim_start_matches('/')
            )
        }
    }
}

#[derive(Debug, Deserialize)]
struct GitHubReleasePayload {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAssetPayload>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetPayload {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn select_release_asset(
    assets: &[GitHubAssetPayload],
    version: &str,
    install_kind: InstallKind,
) -> (Option<UpdateAsset>, Option<String>) {
    let sha_url = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone());

    let (exact_name, suffix_primary, suffix_fallback) = match install_kind {
        InstallKind::Portable => (
            format!("Parley-{version}-x64-portable.exe"),
            "-x64-portable.exe",
            "portable.exe",
        ),
        InstallKind::Installed | InstallKind::Dev => (
            format!("Parley-{version}-x64-setup.exe"),
            "-x64-setup.exe",
            "setup.exe",
        ),
    };

    let matched = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&exact_name))
        .or_else(|| {
            assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(suffix_primary))
        })
        .or_else(|| {
            assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(suffix_fallback))
        })
        .map(|a| UpdateAsset {
            name: a.name.clone(),
            download_url: a.browser_download_url.clone(),
            size: a.size,
            expected_sha256: None,
        });

    (matched, sha_url)
}

pub fn parse_github_release_response(
    json_bytes: &[u8],
    current_version: &str,
    install_kind: InstallKind,
) -> Result<UpdateCheckResult> {
    let payload: GitHubReleasePayload = serde_json::from_slice(json_bytes)
        .map_err(|e| ParleyError::Update(format!("Invalid GitHub release JSON: {e}")))?;

    let latest_version = normalize_version_str(&payload.tag_name);
    if parse_semver(&latest_version).is_none() {
        return Err(ParleyError::Update(format!(
            "Latest release tag `{}` is not a valid SemVer version",
            payload.tag_name
        )));
    }

    let update_available =
        !payload.draft && !payload.prerelease && is_newer_version(current_version, &latest_version);
    let (asset, sha256sums_url) =
        select_release_asset(&payload.assets, &latest_version, install_kind);

    Ok(UpdateCheckResult {
        current_version: normalize_version_str(current_version),
        latest_version,
        tag_name: payload.tag_name,
        update_available,
        install_kind,
        repo_url: REPO_URL.to_string(),
        release_url: payload
            .html_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| RELEASES_URL.to_string()),
        release_name: payload.name.unwrap_or_default().trim().to_string(),
        release_notes: payload.body.unwrap_or_default().trim().to_string(),
        published_at: payload.published_at.unwrap_or_default(),
        asset,
        sha256sums_url,
        checked_at: utc_now_iso(),
    })
}

// --- Public high-level updater API ---

pub fn check_for_updates_blocking() -> Result<UpdateCheckResult> {
    check_for_updates_with_options(
        LATEST_RELEASE_API_URL,
        ENGINE_VERSION,
        detect_install_kind(),
        false,
    )
}

pub fn check_for_updates_with_options(
    api_url: &str,
    current_version: &str,
    install_kind: InstallKind,
    allow_local_http: bool,
) -> Result<UpdateCheckResult> {
    let mut body = Vec::new();
    http_get_to_writer(
        api_url,
        "application/vnd.github+json",
        MAX_API_BYTES,
        allow_local_http,
        &mut |_, _| {},
        &mut body,
    )?;
    parse_github_release_response(&body, current_version, install_kind)
}

pub fn download_and_verify_update<F>(
    check: &UpdateCheckResult,
    updates_root: &Path,
    allow_local_http: bool,
    mut on_progress: F,
) -> Result<StagedUpdate>
where
    F: FnMut(UpdateDownloadProgress),
{
    let asset = check.asset.as_ref().ok_or_else(|| {
        ParleyError::Update(format!(
            "Release {} does not include a matching Windows asset for {} mode",
            check.tag_name,
            check.install_kind.as_str()
        ))
    })?;
    let sha_url = check.sha256sums_url.as_deref().ok_or_else(|| {
        ParleyError::Update(format!(
            "Release {} is missing SHA256SUMS.txt; refusing unverified download",
            check.tag_name
        ))
    })?;

    // Sanitize version & asset leaf name to guarantee path confinement under updates_root.
    let safe_ver = sanitize_path_segment(&check.latest_version)?;
    let safe_asset = sanitize_path_segment(&asset.name)?;
    let ver_dir = updates_root.join(&safe_ver);
    std::fs::create_dir_all(&ver_dir)?;
    let final_path = ver_dir.join(&safe_asset);

    on_progress(UpdateDownloadProgress {
        version: check.latest_version.clone(),
        asset_name: asset.name.clone(),
        downloaded_bytes: 0,
        total_bytes: (asset.size > 0).then_some(asset.size),
        phase: "fetching_checksum".to_string(),
    });

    let mut sums_bytes = Vec::new();
    http_get_to_writer(
        sha_url,
        "application/octet-stream",
        MAX_CHECKSUMS_BYTES,
        allow_local_http,
        &mut |_, _| {},
        &mut sums_bytes,
    )?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha256 = lookup_asset_sha256(&sums_text, &asset.name).ok_or_else(|| {
        ParleyError::Update(format!(
            "SHA256SUMS.txt does not contain an entry for `{}`; refusing unverified download",
            asset.name
        ))
    })?;

    // Reuse an already-downloaded verified artifact if present.
    if final_path.is_file() {
        if let Ok(existing_sha) = compute_file_sha256(&final_path) {
            if existing_sha.eq_ignore_ascii_case(&expected_sha256) {
                let meta_size = std::fs::metadata(&final_path)?.len();
                on_progress(UpdateDownloadProgress {
                    version: check.latest_version.clone(),
                    asset_name: asset.name.clone(),
                    downloaded_bytes: meta_size,
                    total_bytes: Some(meta_size),
                    phase: "ready".to_string(),
                });
                return Ok(StagedUpdate {
                    version: check.latest_version.clone(),
                    install_kind: check.install_kind,
                    asset_name: asset.name.clone(),
                    file_path: final_path.to_string_lossy().to_string(),
                    sha256: expected_sha256,
                    size_bytes: meta_size,
                });
            }
        }
        let _ = std::fs::remove_file(&final_path);
    }

    let part_path = ver_dir.join(format!("{safe_asset}.part"));
    let _ = std::fs::remove_file(&part_path);

    struct HashingFileWriter {
        file: std::fs::File,
        hasher: Sha256,
        written: u64,
    }

    impl Write for HashingFileWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.file.write(buf)?;
            self.hasher.update(&buf[..n]);
            self.written += n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    let file = std::fs::File::create(&part_path)?;
    let mut writer = HashingFileWriter {
        file,
        hasher: Sha256::new(),
        written: 0,
    };

    let version_cl = check.latest_version.clone();
    let asset_cl = asset.name.clone();
    let fallback_total = (asset.size > 0).then_some(asset.size);
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let download_res = http_get_to_writer(
        &asset.download_url,
        "application/octet-stream",
        MAX_ASSET_BYTES,
        allow_local_http,
        &mut |downloaded, total| {
            let now = Instant::now();
            let eff_total = total.or(fallback_total);
            if now.duration_since(last_emit) >= Duration::from_millis(120)
                || eff_total.map(|t| downloaded >= t).unwrap_or(false)
            {
                last_emit = now;
                on_progress(UpdateDownloadProgress {
                    version: version_cl.clone(),
                    asset_name: asset_cl.clone(),
                    downloaded_bytes: downloaded,
                    total_bytes: eff_total,
                    phase: "downloading".to_string(),
                });
            }
        },
        &mut writer,
    );

    if let Err(e) = download_res {
        drop(writer);
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }

    writer.flush()?;
    let actual_size = writer.written;
    let actual_sha256 = hex_lower(&writer.hasher.finalize());
    drop(writer.file);

    on_progress(UpdateDownloadProgress {
        version: check.latest_version.clone(),
        asset_name: asset.name.clone(),
        downloaded_bytes: actual_size,
        total_bytes: Some(actual_size),
        phase: "verifying".to_string(),
    });

    if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
        let _ = std::fs::remove_file(&part_path);
        return Err(ParleyError::Update(format!(
            "SHA-256 verification failed for {} (expected {}, got {})",
            asset.name, expected_sha256, actual_sha256
        )));
    }

    if final_path.exists() {
        let _ = std::fs::remove_file(&final_path);
    }
    std::fs::rename(&part_path, &final_path)?;

    // Prune older version staging folders to keep PARLEY_HOME clean.
    if let Ok(entries) = std::fs::read_dir(updates_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.file_name().and_then(|s| s.to_str()) != Some(safe_ver.as_str()) {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }

    on_progress(UpdateDownloadProgress {
        version: check.latest_version.clone(),
        asset_name: asset.name.clone(),
        downloaded_bytes: actual_size,
        total_bytes: Some(actual_size),
        phase: "ready".to_string(),
    });

    Ok(StagedUpdate {
        version: check.latest_version.clone(),
        install_kind: check.install_kind,
        asset_name: asset.name.clone(),
        file_path: final_path.to_string_lossy().to_string(),
        sha256: actual_sha256,
        size_bytes: actual_size,
    })
}

fn sanitize_path_segment(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(ParleyError::Update(format!(
            "Unsafe update filename segment: `{raw}`"
        )));
    }
    Ok(trimmed.to_string())
}

fn is_symlink_or_reparse_update(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn path_is_strictly_under(child: &Path, root: &Path) -> bool {
    let child_norm = crate::config::normalize_path(child);
    let root_norm = crate::config::normalize_path(root);
    if cfg!(windows) {
        let c = child_norm.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let r = root_norm
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        !r.is_empty() && c.starts_with(&format!("{r}/"))
    } else {
        child_norm.starts_with(&root_norm) && child_norm != root_norm
    }
}

/// Win32 creation flags for the hidden PowerShell self-update helper.
///
/// CRITICAL: NEVER combine `DETACHED_PROCESS` (`0x0000_0008`) with `CREATE_NO_WINDOW`
/// (`0x0800_0000`) when spawning Windows PowerShell 5.1 — that Win32 flag conflict causes
/// `powershell.exe` to exit immediately with code 0 without executing `-File`.
#[cfg(windows)]
const UPDATER_HELPER_CREATION_FLAGS: u32 = 0x0800_0000 | 0x0000_0200;

/// Re-verify the staged binary's SHA-256 and spawn a detached updater helper that waits for
/// `parent_pid` to exit cleanly before applying the update and relaunching Parley.
pub fn apply_staged_update(
    staged: &StagedUpdate,
    updates_root: &Path,
    parent_pid: u32,
) -> Result<ApplyUpdateResult> {
    let file_path = PathBuf::from(&staged.file_path);
    if !file_path.is_file() || is_symlink_or_reparse_update(&file_path) {
        return Err(ParleyError::Update(
            "Staged update file no longer exists; please download again.".to_string(),
        ));
    }
    if !updates_root.is_dir() || !path_is_strictly_under(&file_path, updates_root) {
        return Err(ParleyError::Update(
            "Refusing to apply staged update outside the Parley updates directory.".to_string(),
        ));
    }

    // Second integrity check right before execution.
    let verified_sha = compute_file_sha256(&file_path)?;
    if !verified_sha.eq_ignore_ascii_case(&staged.sha256) {
        return Err(ParleyError::Update(
            "Staged update file failed integrity re-check; refusing to execute.".to_string(),
        ));
    }

    if staged.install_kind == InstallKind::Dev {
        return Ok(ApplyUpdateResult {
            launched: false,
            should_quit: false,
            install_kind: InstallKind::Dev,
            message: format!(
                "Development build will not overwrite itself. Verified installer saved at {}",
                file_path.display()
            ),
            file_path: staged.file_path.clone(),
        });
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;

        let current_exe = crate::config::strip_verbatim_prefix(std::env::current_exe()?);
        std::fs::create_dir_all(updates_root)?;
        let helper_log = updates_root.join("update-helper.log");

        let powershell = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");

        let (script_path, script_body, env_pairs): (PathBuf, &'static str, Vec<(&'static str, String)>) =
            match staged.install_kind {
                InstallKind::Installed => {
                    let sp = updates_root.join("apply-installed-update.ps1");
                    // Pure ASCII script; all paths arrive via environment variables so non-ASCII
                    // usernames/paths and spaces never suffer PowerShell 5.1 quoting or encoding bugs.
                    let body = r#"
$ErrorActionPreference = 'SilentlyContinue'
$pidTarget = 0
[int]::TryParse($env:PARLEY_UPD_PID, [ref]$pidTarget) | Out-Null
$installer = $env:PARLEY_UPD_INSTALLER
$fallbackExe = $env:PARLEY_UPD_LAUNCH_EXE
$selfScript = $env:PARLEY_UPD_SCRIPT
$logPath = $env:PARLEY_UPD_LOG

function Write-UpdLog([string]$msg) {
    if ($logPath) {
        $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
        Add-Content -LiteralPath $logPath -Value "[$ts] $msg" -ErrorAction SilentlyContinue
    }
}

if ($logPath) { Set-Content -LiteralPath $logPath -Value "" -ErrorAction SilentlyContinue }
Write-UpdLog "installed helper started (target_pid=$pidTarget)"

if ($pidTarget -gt 0) {
    for ($i = 0; $i -lt 60; $i++) {
        if (-not (Get-Process -Id $pidTarget -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Milliseconds 500
    }
    $stillRunning = [bool](Get-Process -Id $pidTarget -ErrorAction SilentlyContinue)
    Write-UpdLog "parent wait finished (still_running=$stillRunning)"
}
Start-Sleep -Milliseconds 400

if ($installer -and (Test-Path -LiteralPath $installer)) {
    Write-UpdLog "running silent installer"
    $proc = Start-Process -FilePath $installer -ArgumentList '/S' -Wait -PassThru
    $exitCode = if ($proc) { $proc.ExitCode } else { -1 }
    Write-UpdLog "silent installer exited (code=$exitCode)"
    if ($proc -and $proc.ExitCode -eq 0) {
        $launchExe = $fallbackExe
        try {
            $reg = Get-ItemProperty -Path 'HKCU:\Software\Parley' -Name 'InstallDir' -ErrorAction Stop
            if ($reg.InstallDir) {
                $cand = Join-Path $reg.InstallDir 'Parley.exe'
                if (Test-Path -LiteralPath $cand) { $launchExe = $cand }
            }
        } catch {}
        if ($launchExe -and (Test-Path -LiteralPath $launchExe)) {
            Write-UpdLog "relaunching Parley"
            Start-Process -FilePath $launchExe
        } else {
            Write-UpdLog "relaunch target not found"
        }
    } else {
        # Fallback to interactive setup so the user can see and resolve any blocker.
        Write-UpdLog "silent installer failed; launching interactive installer"
        Start-Process -FilePath $installer
    }
} else {
    Write-UpdLog "installer missing"
}

if ($selfScript -and (Test-Path -LiteralPath $selfScript)) {
    Remove-Item -LiteralPath $selfScript -Force -ErrorAction SilentlyContinue
}
"#;
                    let envs = vec![
                        ("PARLEY_UPD_PID", parent_pid.to_string()),
                        ("PARLEY_UPD_INSTALLER", file_path.to_string_lossy().to_string()),
                        ("PARLEY_UPD_LAUNCH_EXE", current_exe.to_string_lossy().to_string()),
                        ("PARLEY_UPD_SCRIPT", sp.to_string_lossy().to_string()),
                        ("PARLEY_UPD_LOG", helper_log.to_string_lossy().to_string()),
                    ];
                    (sp, body, envs)
                }
                InstallKind::Portable => {
                    let sp = updates_root.join("apply-portable-update.ps1");
                    let body = r#"
$ErrorActionPreference = 'Stop'
$pidTarget = 0
[int]::TryParse($env:PARLEY_UPD_PID, [ref]$pidTarget) | Out-Null
$src = $env:PARLEY_UPD_SRC
$dst = $env:PARLEY_UPD_DST
$selfScript = $env:PARLEY_UPD_SCRIPT
$logPath = $env:PARLEY_UPD_LOG

function Write-UpdLog([string]$msg) {
    if ($logPath) {
        $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
        Add-Content -LiteralPath $logPath -Value "[$ts] $msg" -ErrorAction SilentlyContinue
    }
}

if ($logPath) { Set-Content -LiteralPath $logPath -Value "" -ErrorAction SilentlyContinue }
Write-UpdLog "portable helper started (target_pid=$pidTarget)"

if ($pidTarget -gt 0) {
    for ($i = 0; $i -lt 60; $i++) {
        if (-not (Get-Process -Id $pidTarget -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Milliseconds 500
    }
}
Start-Sleep -Milliseconds 400

if ($src -and $dst -and (Test-Path -LiteralPath $src)) {
    $bak = "$dst.old"
    if (Test-Path -LiteralPath $bak) {
        Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
    }
    $moved = $false
    for ($i = 0; $i -lt 15; $i++) {
        try {
            if (Test-Path -LiteralPath $dst) {
                Move-Item -LiteralPath $dst -Destination $bak -Force
            }
            $moved = $true
            break
        } catch {
            Start-Sleep -Milliseconds 400
        }
    }
    if ($moved) {
        try {
            Copy-Item -LiteralPath $src -Destination $dst -Force
            Write-UpdLog "replaced portable binary; relaunching"
            Start-Process -FilePath $dst
            Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
        } catch {
            Write-UpdLog "copy failed; restoring backup"
            if (Test-Path -LiteralPath $bak) {
                Move-Item -LiteralPath $bak -Destination $dst -Force -ErrorAction SilentlyContinue
            }
        }
    } else {
        Write-UpdLog "could not move target binary (locked)"
    }
}

if ($selfScript -and (Test-Path -LiteralPath $selfScript)) {
    Remove-Item -LiteralPath $selfScript -Force -ErrorAction SilentlyContinue
}
"#;
                    let envs = vec![
                        ("PARLEY_UPD_PID", parent_pid.to_string()),
                        ("PARLEY_UPD_SRC", file_path.to_string_lossy().to_string()),
                        ("PARLEY_UPD_DST", current_exe.to_string_lossy().to_string()),
                        ("PARLEY_UPD_SCRIPT", sp.to_string_lossy().to_string()),
                        ("PARLEY_UPD_LOG", helper_log.to_string_lossy().to_string()),
                    ];
                    (sp, body, envs)
                }
                InstallKind::Dev => unreachable!(),
            };

        std::fs::write(&script_path, script_body.trim_start())?;

        let mut cmd = std::process::Command::new(&powershell);
        cmd.arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(UPDATER_HELPER_CREATION_FLAGS);
        for (k, v) in env_pairs {
            cmd.env(k, v);
        }
        cmd.spawn().map_err(|e| {
            ParleyError::Update(format!("Failed to launch detached update helper: {e}"))
        })?;

        let msg = match staged.install_kind {
            InstallKind::Installed => format!(
                "Update v{} ready. Parley will close, run the installer silently, and relaunch.",
                staged.version
            ),
            InstallKind::Portable => format!(
                "Update v{} ready. Parley will close, replace the executable, and relaunch.",
                staged.version
            ),
            InstallKind::Dev => String::new(),
        };

        Ok(ApplyUpdateResult {
            launched: true,
            should_quit: true,
            install_kind: staged.install_kind,
            message: msg,
            file_path: staged.file_path.clone(),
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (updates_root, parent_pid);
        Err(ParleyError::Update(
            "Self-update installation is only supported on Windows".to_string(),
        ))
    }
}

// --- Proxy resolution & HTTP transport (WinHTTP + SOCKS5 curl fallback) ---

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProxyStrategy {
    Direct,
    AutomaticWindowsProxy,
    NamedHttpProxy {
        server: String,
        username: Option<String>,
        password: Option<String>,
    },
    CurlFallback {
        proxy_url: String,
    },
}

fn host_matches_no_proxy(host: &str, no_proxy: &str) -> bool {
    let h = host.to_ascii_lowercase();
    for item in no_proxy.split([',', ';']) {
        let pat = item.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        let pat_host = pat.split(':').next().unwrap_or(&pat);
        if let Some(suffix) = pat_host.strip_prefix('.') {
            if h == suffix || h.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if h == pat_host || h.ends_with(&format!(".{pat_host}")) {
            return true;
        }
    }
    false
}

fn resolve_proxy_strategy(url: &ParsedUrl) -> ProxyStrategy {
    if url.host == "127.0.0.1" || url.host == "localhost" {
        return ProxyStrategy::Direct;
    }
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if !no_proxy.is_empty() && host_matches_no_proxy(&url.host, &no_proxy) {
        return ProxyStrategy::Direct;
    }

    let raw_proxy = if url.is_https() {
        env_non_empty(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])
    } else {
        env_non_empty(&["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"])
    };

    let Some(proxy) = raw_proxy else {
        return ProxyStrategy::AutomaticWindowsProxy;
    };

    parse_proxy_url(&proxy)
}

fn env_non_empty(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_proxy_url(raw: &str) -> ProxyStrategy {
    let trimmed = raw.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks4://")
        || lower.starts_with("socks4a://")
        || lower.starts_with("socks5://")
        || lower.starts_with("socks5h://")
    {
        return ProxyStrategy::CurlFallback {
            proxy_url: trimmed.to_string(),
        };
    }

    let after_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .unwrap_or(trimmed);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let (username, password, host_port) = match authority.rsplit_once('@') {
        Some((creds, hp)) => match creds.split_once(':') {
            Some((u, p)) => (Some(u.to_string()), Some(p.to_string()), hp),
            None => (Some(creds.to_string()), None, hp),
        },
        None => (None, None, authority),
    };

    if host_port.is_empty() {
        ProxyStrategy::AutomaticWindowsProxy
    } else {
        ProxyStrategy::NamedHttpProxy {
            server: host_port.to_string(),
            username,
            password,
        }
    }
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Set a string-valued WinHTTP option (`WINHTTP_OPTION_PROXY_USERNAME` / `PASSWORD`).
///
/// Microsoft WinHTTP specifies `dwBufferLength` in **UTF-16 characters** (not bytes) for string
/// options, whereas `windows::Win32::Networking::WinHttp::WinHttpSetOption` passes a `&[u8]`
/// byte length. Calling the raw Win32 ABI with the UTF-16 code-unit count avoids a 2x heap
/// over-read and corrupted proxy credentials.
#[cfg(windows)]
unsafe fn winhttp_set_wide_string_option(
    handle: *mut std::ffi::c_void,
    option: u32,
    value: &str,
) -> bool {
    #[link(name = "winhttp")]
    extern "system" {
        #[link_name = "WinHttpSetOption"]
        fn winhttp_set_option_raw(
            h_internet: *mut std::ffi::c_void,
            dw_option: u32,
            lp_buffer: *const std::ffi::c_void,
            dw_buffer_length: u32,
        ) -> i32;
    }
    let wide = to_wide(value);
    let char_len = wide.len().saturating_sub(1) as u32;
    winhttp_set_option_raw(
        handle,
        option,
        wide.as_ptr() as *const std::ffi::c_void,
        char_len,
    ) != 0
}

fn http_get_to_writer<W, F>(
    initial_url: &str,
    accept: &str,
    max_bytes: u64,
    allow_local_http: bool,
    on_progress: &mut F,
    writer: &mut W,
) -> Result<()>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let initial = parse_and_validate_url(initial_url, allow_local_http)?;
    if let ProxyStrategy::CurlFallback { proxy_url } = resolve_proxy_strategy(&initial) {
        return curl_get_to_writer(
            initial_url,
            accept,
            &proxy_url,
            max_bytes,
            allow_local_http,
            on_progress,
            writer,
        );
    }

    #[cfg(windows)]
    {
        winhttp_get_to_writer(
            initial_url,
            accept,
            max_bytes,
            allow_local_http,
            on_progress,
            writer,
        )
    }

    #[cfg(not(windows))]
    {
        let _ = (accept, max_bytes, on_progress, writer);
        Err(ParleyError::Update(
            "HTTP updater transport is only implemented on Windows".to_string(),
        ))
    }
}

#[cfg(windows)]
fn winhttp_get_to_writer<W, F>(
    initial_url: &str,
    accept: &str,
    max_bytes: u64,
    allow_local_http: bool,
    on_progress: &mut F,
    writer: &mut W,
) -> Result<()>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_PROXY_PASSWORD, WINHTTP_OPTION_PROXY_USERNAME,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
        WINHTTP_QUERY_FLAG_NUMBER64, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
    };

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let user_agent = to_wide(&format!("Parley/{ENGINE_VERSION}"));
    let mut current_url = initial_url.to_string();

    for redirect_idx in 0..=MAX_REDIRECTS {
        let parsed = parse_and_validate_url(&current_url, allow_local_http)?;
        let strategy = resolve_proxy_strategy(&parsed);
        if let ProxyStrategy::CurlFallback { proxy_url } = strategy {
            return curl_get_to_writer(
                &current_url,
                accept,
                &proxy_url,
                max_bytes,
                allow_local_http,
                on_progress,
                writer,
            );
        }

        let (access_type, proxy_wide, proxy_user, proxy_pass) = match strategy {
            ProxyStrategy::Direct => (WINHTTP_ACCESS_TYPE_NO_PROXY, None, None, None),
            ProxyStrategy::AutomaticWindowsProxy => {
                (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, None)
            }
            ProxyStrategy::NamedHttpProxy {
                server,
                username,
                password,
            } => (
                WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                Some(to_wide(&server)),
                username,
                password,
            ),
            ProxyStrategy::CurlFallback { .. } => unreachable!(),
        };

        let proxy_pcwstr = proxy_wide
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or_else(PCWSTR::null);
        let bypass_wide = to_wide("<local>");
        let bypass_pcwstr = if proxy_wide.is_some() {
            PCWSTR(bypass_wide.as_ptr())
        } else {
            PCWSTR::null()
        };

        let h_session_raw = unsafe {
            WinHttpOpen(
                PCWSTR(user_agent.as_ptr()),
                access_type,
                proxy_pcwstr,
                bypass_pcwstr,
                0,
            )
        };
        if h_session_raw.is_null() {
            return Err(ParleyError::Update(format!(
                "WinHttpOpen failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let h_session = WinHttpHandle(h_session_raw);

        unsafe {
            let _ = WinHttpSetTimeouts(h_session.0, 10_000, 15_000, 30_000, 60_000);
            let tls_flags =
                WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
            let _ = WinHttpSetOption(
                Some(h_session.0 as *const c_void),
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                Some(&tls_flags.to_ne_bytes()),
            );
        }

        let host_wide = to_wide(&parsed.host);
        let h_connect_raw =
            unsafe { WinHttpConnect(h_session.0, PCWSTR(host_wide.as_ptr()), parsed.port, 0) };
        if h_connect_raw.is_null() {
            return Err(ParleyError::Update(format!(
                "WinHttpConnect failed for {}: {}",
                parsed.host,
                std::io::Error::last_os_error()
            )));
        }
        let h_connect = WinHttpHandle(h_connect_raw);

        let verb_wide = to_wide("GET");
        let path_wide = to_wide(&parsed.path_and_query);
        let req_flags = if parsed.is_https() {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let h_request_raw = unsafe {
            WinHttpOpenRequest(
                h_connect.0,
                PCWSTR(verb_wide.as_ptr()),
                PCWSTR(path_wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                req_flags,
            )
        };
        if h_request_raw.is_null() {
            return Err(ParleyError::Update(format!(
                "WinHttpOpenRequest failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let h_request = WinHttpHandle(h_request_raw);

        // Enforce manual redirect validation so every redirect target passes the HTTPS + host allowlist.
        unsafe {
            let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            let _ = WinHttpSetOption(
                Some(h_request.0 as *const c_void),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            );
            if let Some(u) = proxy_user.as_deref() {
                let _ = winhttp_set_wide_string_option(
                    h_request.0,
                    WINHTTP_OPTION_PROXY_USERNAME,
                    u,
                );
            }
            if let Some(p) = proxy_pass.as_deref() {
                let _ = winhttp_set_wide_string_option(
                    h_request.0,
                    WINHTTP_OPTION_PROXY_PASSWORD,
                    p,
                );
            }
        }

        let headers_str = format!(
            "Accept: {accept}\r\nX-GitHub-Api-Version: 2022-11-28\r\n"
        );
        let headers_u16: Vec<u16> = headers_str.encode_utf16().collect();

        unsafe {
            WinHttpSendRequest(
                h_request.0,
                Some(&headers_u16),
                None,
                0,
                0,
                0,
            )
            .map_err(|e| ParleyError::Update(format!("Network request failed: {e}")))?;

            WinHttpReceiveResponse(h_request.0, std::ptr::null_mut())
                .map_err(|e| ParleyError::Update(format!("Failed receiving HTTP response: {e}")))?;
        }

        let mut status: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        unsafe {
            WinHttpQueryHeaders(
                h_request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| ParleyError::Update(format!("Failed reading HTTP status: {e}")))?;
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if redirect_idx == MAX_REDIRECTS {
                return Err(ParleyError::Update(
                    "Too many HTTP redirects while fetching update".to_string(),
                ));
            }
            let mut loc_len: u32 = 0;
            unsafe {
                let _ = WinHttpQueryHeaders(
                    h_request.0,
                    WINHTTP_QUERY_LOCATION,
                    PCWSTR::null(),
                    None,
                    &mut loc_len,
                    std::ptr::null_mut(),
                );
            }
            if loc_len == 0 || loc_len > 32_768 {
                return Err(ParleyError::Update(format!(
                    "HTTP {status} redirect missing Location header"
                )));
            }
            let mut loc_buf = vec![0u16; (loc_len as usize / 2) + 1];
            let mut actual_len = (loc_buf.len() * 2) as u32;
            unsafe {
                WinHttpQueryHeaders(
                    h_request.0,
                    WINHTTP_QUERY_LOCATION,
                    PCWSTR::null(),
                    Some(loc_buf.as_mut_ptr() as *mut c_void),
                    &mut actual_len,
                    std::ptr::null_mut(),
                )
                .map_err(|e| ParleyError::Update(format!("Failed reading Location header: {e}")))?;
            }
            let end = loc_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or((actual_len as usize) / 2);
            let loc_str = String::from_utf16_lossy(&loc_buf[..end]);
            current_url = resolve_redirect_url(&parsed, &loc_str);
            continue;
        }

        if status == 404 {
            return Err(ParleyError::Update(
                "No published GitHub Release found yet (HTTP 404)".to_string(),
            ));
        }
        if status == 403 || status == 429 {
            return Err(ParleyError::Update(format!(
                "GitHub API rate limit reached (HTTP {status}); please try again later"
            )));
        }
        if status != 200 {
            return Err(ParleyError::Update(format!(
                "Unexpected HTTP {status} from {}",
                parsed.host
            )));
        }

        let mut content_length: u64 = 0;
        let mut cl_len = size_of::<u64>() as u32;
        let total_bytes = unsafe {
            WinHttpQueryHeaders(
                h_request.0,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
                PCWSTR::null(),
                Some(&mut content_length as *mut u64 as *mut c_void),
                &mut cl_len,
                std::ptr::null_mut(),
            )
            .ok()
            .and_then(|_| (content_length > 0).then_some(content_length))
        };
        if let Some(total) = total_bytes {
            if total > max_bytes {
                return Err(ParleyError::Update(format!(
                    "Remote payload too large ({total} bytes > limit {max_bytes})"
                )));
            }
        }

        let mut buf = vec![0u8; 64 * 1024];
        let mut downloaded: u64 = 0;
        loop {
            let mut bytes_read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    h_request.0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut bytes_read,
                )
                .map_err(|e| ParleyError::Update(format!("Download interrupted: {e}")))?;
            }
            if bytes_read == 0 {
                break;
            }
            downloaded += bytes_read as u64;
            if downloaded > max_bytes {
                return Err(ParleyError::Update(format!(
                    "Download exceeded maximum allowed size ({max_bytes} bytes)"
                )));
            }
            writer.write_all(&buf[..bytes_read as usize])?;
            on_progress(downloaded, total_bytes);
        }
        return Ok(());
    }

    Err(ParleyError::Update("Redirect loop exceeded limit".to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CurlHttpHeaders {
    status: u16,
    location: Option<String>,
    content_length: Option<u64>,
    is_proxy_connect: bool,
}

fn find_header_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if i + 4 <= buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, 4));
        }
        if i + 2 <= buf.len() && &buf[i..i + 2] == b"\n\n" {
            return Some((i, 2));
        }
    }
    None
}

fn parse_curl_header_block(block: &[u8]) -> Result<CurlHttpHeaders> {
    let text = String::from_utf8_lossy(block);
    let mut lines = text.lines();
    let status_line = lines
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| ParleyError::Update("Empty HTTP response header from curl".to_string()))?;
    if !status_line.to_ascii_uppercase().starts_with("HTTP/") {
        return Err(ParleyError::Update(format!(
            "Malformed HTTP status line from curl: {status_line}"
        )));
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            ParleyError::Update(format!("Invalid HTTP status code from curl: {status_line}"))
        })?;
    let is_proxy_connect =
        status == 200 && status_line.to_ascii_lowercase().contains("connection established");

    let mut location: Option<String> = None;
    let mut content_length: Option<u64> = None;
    for raw_line in lines {
        let line = raw_line.trim();
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("location") {
                let v = val.trim();
                if !v.is_empty() {
                    location = Some(v.to_string());
                }
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(n) = val.trim().parse::<u64>() {
                    content_length = (n > 0).then_some(n);
                }
            }
        }
    }
    Ok(CurlHttpHeaders {
        status,
        location,
        content_length,
        is_proxy_connect,
    })
}

fn curl_get_to_writer<W, F>(
    initial_url: &str,
    accept: &str,
    proxy_url: &str,
    max_bytes: u64,
    allow_local_http: bool,
    on_progress: &mut F,
    writer: &mut W,
) -> Result<()>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    use std::io::Read;
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Option<Child>);
    impl ChildGuard {
        fn wait_exit(&mut self) -> std::io::Result<std::process::ExitStatus> {
            self.0
                .take()
                .expect("curl child already waited")
                .wait()
        }
        fn kill_and_wait(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let curl_bin = if cfg!(windows) {
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\curl.exe")
    } else {
        PathBuf::from("curl")
    };

    let mut current_url = initial_url.to_string();

    for redirect_idx in 0..=MAX_REDIRECTS {
        let parsed = parse_and_validate_url(&current_url, allow_local_http)?;

        let mut cmd = Command::new(&curl_bin);
        // Never pass `--location`: every redirect hop MUST be validated by `parse_and_validate_url`
        // (matching WinHTTP's manual redirect policy and host allowlist).
        cmd.args([
            "--silent",
            "--show-error",
            "--include",
            "--connect-timeout",
            "15",
            "--max-time",
            "600",
            "--user-agent",
            &format!("Parley/{ENGINE_VERSION}"),
            "--header",
            &format!("Accept: {accept}"),
            "--header",
            "X-GitHub-Api-Version: 2022-11-28",
        ]);
        if !proxy_url.is_empty() {
            cmd.args(["--proxy", proxy_url]);
        } else if allow_local_http {
            cmd.args(["--noproxy", "*"]);
        }
        if !allow_local_http {
            cmd.args(["--proto", "=https"]);
        }
        cmd.arg("--")
            .arg(&current_url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let mut child = cmd.spawn().map_err(|e| {
            ParleyError::Update(format!("Failed spawning curl.exe for SOCKS proxy: {e}"))
        })?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ParleyError::Update("Failed capturing curl stdout".to_string()))?;
        let stderr = child.stderr.take();
        // Drain stderr concurrently on a background thread so a noisy stderr never deadlocks the pipe.
        let stderr_thread = std::thread::spawn(move || {
            let mut err_buf = Vec::new();
            if let Some(mut s) = stderr {
                let mut limited = s.by_ref().take(64 * 1024);
                let _ = limited.read_to_end(&mut err_buf);
                let mut sink = [0u8; 4096];
                while let Ok(n) = s.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&err_buf).into_owned()
        });
        let mut guard = ChildGuard(Some(child));

        // Read HTTP header blocks before streaming any body bytes to `writer`.
        let mut hdr_buf: Vec<u8> = Vec::with_capacity(4096);
        let mut chunk = [0u8; 64 * 1024];
        let (headers, initial_body): (CurlHttpHeaders, Vec<u8>) = loop {
            if let Some((end_idx, sep_len)) = find_header_delimiter(&hdr_buf) {
                let parsed_hdr = parse_curl_header_block(&hdr_buf[..end_idx])?;
                let remainder = hdr_buf[end_idx + sep_len..].to_vec();
                if (100..200).contains(&parsed_hdr.status) || parsed_hdr.is_proxy_connect {
                    hdr_buf = remainder;
                    continue;
                }
                break (parsed_hdr, remainder);
            }
            if hdr_buf.len() >= MAX_HEADER_BYTES {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(ParleyError::Update(
                    "HTTP response headers exceeded maximum allowed size".to_string(),
                ));
            }
            let n = stdout.read(&mut chunk)?;
            if n == 0 {
                let status = guard.wait_exit()?;
                let err_text = stderr_thread.join().unwrap_or_default();
                return Err(ParleyError::Update(format!(
                    "curl download failed ({}): {}",
                    status,
                    err_text.trim()
                )));
            }
            hdr_buf.extend_from_slice(&chunk[..n]);
        };

        if matches!(headers.status, 301 | 302 | 303 | 307 | 308) {
            guard.kill_and_wait();
            let _ = stderr_thread.join();
            if redirect_idx == MAX_REDIRECTS {
                return Err(ParleyError::Update(
                    "Too many HTTP redirects while fetching update".to_string(),
                ));
            }
            let Some(loc) = headers.location else {
                return Err(ParleyError::Update(format!(
                    "HTTP {} redirect missing Location header",
                    headers.status
                )));
            };
            current_url = resolve_redirect_url(&parsed, &loc);
            continue;
        }

        if headers.status == 404 {
            guard.kill_and_wait();
            let _ = stderr_thread.join();
            return Err(ParleyError::Update(
                "No published GitHub Release found yet (HTTP 404)".to_string(),
            ));
        }
        if headers.status == 403 || headers.status == 429 {
            guard.kill_and_wait();
            let _ = stderr_thread.join();
            return Err(ParleyError::Update(format!(
                "GitHub API rate limit reached (HTTP {}); please try again later",
                headers.status
            )));
        }
        if headers.status != 200 {
            guard.kill_and_wait();
            let _ = stderr_thread.join();
            return Err(ParleyError::Update(format!(
                "Unexpected HTTP {} from {}",
                headers.status, parsed.host
            )));
        }

        if let Some(total) = headers.content_length {
            if total > max_bytes {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(ParleyError::Update(format!(
                    "Remote payload too large ({total} bytes > limit {max_bytes})"
                )));
            }
        }

        let mut downloaded: u64 = 0;
        if !initial_body.is_empty() {
            downloaded += initial_body.len() as u64;
            if downloaded > max_bytes {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(ParleyError::Update(format!(
                    "Download exceeded maximum allowed size ({max_bytes} bytes)"
                )));
            }
            if let Err(e) = writer.write_all(&initial_body) {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(e.into());
            }
            on_progress(downloaded, headers.content_length);
        }

        loop {
            let n = stdout.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            downloaded += n as u64;
            if downloaded > max_bytes {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(ParleyError::Update(format!(
                    "Download exceeded maximum allowed size ({max_bytes} bytes)"
                )));
            }
            if let Err(e) = writer.write_all(&chunk[..n]) {
                guard.kill_and_wait();
                let _ = stderr_thread.join();
                return Err(e.into());
            }
            on_progress(downloaded, headers.content_length);
        }

        let status = guard.wait_exit()?;
        let err_text = stderr_thread.join().unwrap_or_default();
        if !status.success() {
            return Err(ParleyError::Update(format!(
                "curl download failed ({}): {}",
                status,
                err_text.trim()
            )));
        }
        return Ok(());
    }

    Err(ParleyError::Update("Redirect loop exceeded limit".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_and_prefixes() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.9", "0.1.10"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(is_newer_version("0.2.0-beta.2", "0.2.0-beta.10"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("0.1.0", "not-a-version"));
    }

    #[test]
    fn parse_sha256sums_handles_standard_and_bom_formats() {
        let h1 = "a".repeat(64);
        let h2 = "B".repeat(64);
        let raw = format!(
            "\u{feff}# comment\n{h1}  Parley-0.2.0-x64-setup.exe\r\n{h2} *Parley-0.2.0-x64-portable.exe\nnot-a-hash  foo.exe\n"
        );
        let parsed = parse_sha256sums(&raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            lookup_asset_sha256(&raw, "Parley-0.2.0-x64-setup.exe").as_deref(),
            Some(h1.as_str())
        );
        assert_eq!(
            lookup_asset_sha256(&raw, "parley-0.2.0-x64-portable.exe").as_deref(),
            Some("b".repeat(64).as_str())
        );
        assert!(lookup_asset_sha256(&raw, "missing.exe").is_none());
    }

    #[test]
    fn url_allowlist_blocks_http_and_untrusted_hosts() {
        assert!(parse_and_validate_url(LATEST_RELEASE_API_URL, false).is_ok());
        assert!(parse_and_validate_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123",
            false
        )
        .is_ok());
        assert!(parse_and_validate_url("http://github.com/aileboeth/Parley", false).is_err());
        assert!(parse_and_validate_url("https://evil.example.com/Parley.exe", false).is_err());
        assert!(parse_and_validate_url("https://githubusercontent.com.evil.com/x", false).is_err());
        assert!(parse_and_validate_url("http://127.0.0.1:9999/latest", false).is_err());
        assert!(parse_and_validate_url("http://127.0.0.1:9999/latest", true).is_ok());
    }

    #[test]
    fn proxy_parser_distinguishes_http_and_socks() {
        assert_eq!(
            parse_proxy_url("http://127.0.0.1:7890"),
            ProxyStrategy::NamedHttpProxy {
                server: "127.0.0.1:7890".to_string(),
                username: None,
                password: None,
            }
        );
        assert_eq!(
            parse_proxy_url("http://user:pass@127.0.0.1:7890/"),
            ProxyStrategy::NamedHttpProxy {
                server: "127.0.0.1:7890".to_string(),
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
            }
        );
        assert_eq!(
            parse_proxy_url("socks5h://127.0.0.1:7891"),
            ProxyStrategy::CurlFallback {
                proxy_url: "socks5h://127.0.0.1:7891".to_string(),
            }
        );
    }

    #[test]
    fn release_json_selects_matching_asset_by_install_kind() {
        let json = serde_json::json!({
            "tag_name": "v0.2.0",
            "name": "Parley v0.2.0",
            "body": "Added auto-update.",
            "html_url": "https://github.com/aileboeth/Parley/releases/tag/v0.2.0",
            "published_at": "2026-12-13T00:00:00Z",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "Parley-0.2.0-x64-setup.exe",
                    "browser_download_url": "https://github.com/aileboeth/Parley/releases/download/v0.2.0/Parley-0.2.0-x64-setup.exe",
                    "size": 12345
                },
                {
                    "name": "Parley-0.2.0-x64-portable.exe",
                    "browser_download_url": "https://github.com/aileboeth/Parley/releases/download/v0.2.0/Parley-0.2.0-x64-portable.exe",
                    "size": 11111
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/aileboeth/Parley/releases/download/v0.2.0/SHA256SUMS.txt",
                    "size": 256
                }
            ]
        });
        let bytes = serde_json::to_vec(&json).unwrap();

        let installed =
            parse_github_release_response(&bytes, "0.1.0", InstallKind::Installed).unwrap();
        assert!(installed.update_available);
        assert_eq!(installed.latest_version, "0.2.0");
        assert_eq!(
            installed.asset.as_ref().unwrap().name,
            "Parley-0.2.0-x64-setup.exe"
        );
        assert!(installed.sha256sums_url.is_some());

        let portable =
            parse_github_release_response(&bytes, "0.1.0", InstallKind::Portable).unwrap();
        assert_eq!(
            portable.asset.as_ref().unwrap().name,
            "Parley-0.2.0-x64-portable.exe"
        );

        let same_ver =
            parse_github_release_response(&bytes, "0.2.0", InstallKind::Installed).unwrap();
        assert!(!same_ver.update_available);
    }

    #[test]
    fn install_kind_detects_installed_dev_and_portable() {
        let tmp = tempfile::tempdir().unwrap();
        let installed_dir = tmp.path().join("app");
        std::fs::create_dir_all(&installed_dir).unwrap();
        std::fs::write(installed_dir.join("Uninstall.exe"), b"").unwrap();
        assert_eq!(
            detect_install_kind_for_exe(&installed_dir.join("Parley.exe")),
            InstallKind::Installed
        );

        let dev_path = tmp
            .path()
            .join("target")
            .join("debug")
            .join("Parley.exe");
        assert_eq!(detect_install_kind_for_exe(&dev_path), InstallKind::Dev);

        let portable_path = tmp.path().join("portable").join("Parley.exe");
        assert_eq!(
            detect_install_kind_for_exe(&portable_path),
            InstallKind::Portable
        );
    }

    #[test]
    fn end_to_end_local_http_check_download_verify_and_tamper_rejection() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let payload = b"MZ-fake-parley-portable-binary-v0.2.0".to_vec();
        let good_sha = hex_lower(&Sha256::digest(&payload));
        let bad_sha = "0".repeat(64);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());

        let release_json = serde_json::json!({
            "tag_name": "v0.2.0",
            "name": "Parley 0.2.0",
            "body": "- Auto updater\n- Repo links",
            "html_url": "https://github.com/aileboeth/Parley/releases/tag/v0.2.0",
            "published_at": "2026-12-13T00:00:00Z",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "Parley-0.2.0-x64-portable.exe",
                    "browser_download_url": format!("{base}/download/redirect"),
                    "size": payload.len()
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base}/sums/good"),
                    "size": 120
                }
            ]
        });
        let release_bytes = serde_json::to_vec(&release_json).unwrap();
        let good_sums = format!("{good_sha}  Parley-0.2.0-x64-portable.exe\n").into_bytes();
        let bad_sums = format!("{bad_sha}  Parley-0.2.0-x64-portable.exe\n").into_bytes();
        let base_srv = base.clone();
        let payload_srv = payload.clone();

        let server = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                match path {
                    "/latest" => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            release_bytes.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&release_bytes);
                    }
                    "/sums/good" => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            good_sums.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&good_sums);
                    }
                    "/sums/bad" => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bad_sums.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&bad_sums);
                    }
                    "/download/redirect" => {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_srv}/download/bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    "/download/bin" => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_srv.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&payload_srv);
                    }
                    _ => {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let updates_root = tmp.path().join("updates");

        // 1. Check latest release via local mock server.
        let check = check_for_updates_with_options(
            &format!("{base}/latest"),
            "0.1.0",
            InstallKind::Portable,
            true,
        )
        .unwrap();
        assert!(check.update_available);
        assert_eq!(check.latest_version, "0.2.0");

        // 2. Download via 302 redirect + verify SHA256SUMS.txt.
        let mut phases = Vec::new();
        let staged = download_and_verify_update(&check, &updates_root, true, |p| {
            phases.push(p.phase);
        })
        .unwrap();
        assert_eq!(staged.sha256, good_sha);
        assert_eq!(staged.size_bytes, payload.len() as u64);
        assert!(Path::new(&staged.file_path).is_file());
        assert!(phases.contains(&"fetching_checksum".to_string()));
        assert!(phases.contains(&"ready".to_string()));

        // 3. Cached verified file reuses without re-downloading.
        let staged_cached =
            download_and_verify_update(&check, &updates_root, true, |_| {}).unwrap();
        assert_eq!(staged_cached.file_path, staged.file_path);

        // 4. Tampered checksum MUST be rejected and leave no staged artifact.
        let bad_dir = tmp.path().join("updates-bad");
        let mut bad_check = check.clone();
        bad_check.sha256sums_url = Some(format!("{base}/sums/bad"));
        let err = download_and_verify_update(&bad_check, &bad_dir, true, |_| {}).unwrap_err();
        assert!(err.to_string().contains("SHA-256 verification failed"));
        assert!(!bad_dir
            .join("0.2.0")
            .join("Parley-0.2.0-x64-portable.exe")
            .exists());

        drop(server);
    }

    #[test]
    fn redirect_resolution_handles_case_protocol_relative_and_default_ports() {
        let base = parse_and_validate_url("https://github.com/aileboeth/Parley/releases/latest", false).unwrap();
        assert_eq!(
            resolve_redirect_url(&base, "HTTPS://objects.githubusercontent.com/pkg.exe"),
            "HTTPS://objects.githubusercontent.com/pkg.exe"
        );
        assert_eq!(
            resolve_redirect_url(&base, "//objects.githubusercontent.com/pkg.exe"),
            "https://objects.githubusercontent.com/pkg.exe"
        );
        assert_eq!(
            resolve_redirect_url(&base, "/aileboeth/Parley/releases/tag/v0.2.0"),
            "https://github.com/aileboeth/Parley/releases/tag/v0.2.0"
        );
        // Verify resolved protocol-relative URL validates against trusted host allowlist
        let resolved = resolve_redirect_url(&base, "//evil.example.com/pwn.exe");
        assert!(parse_and_validate_url(&resolved, false).is_err());
    }

    #[test]
    fn parse_curl_header_block_handles_redirects_and_tunnel_preamble() {
        let proxy_hdr = b"HTTP/1.1 200 Connection established\r\n\r\n";
        let h = parse_curl_header_block(proxy_hdr).unwrap();
        assert_eq!(h.status, 200);
        assert!(h.is_proxy_connect);
        assert!(h.location.is_none());
        assert!(h.content_length.is_none());

        let redir_hdr = b"HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/a.exe\r\nContent-Length: 0\r\n\r\n";
        let h2 = parse_curl_header_block(redir_hdr).unwrap();
        assert_eq!(h2.status, 302);
        assert!(!h2.is_proxy_connect);
        assert_eq!(h2.location.as_deref(), Some("https://evil.example.com/a.exe"));
        assert!(h2.content_length.is_none());
    }

    #[test]
    fn curl_transport_blocks_untrusted_redirect_host() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        if !std::path::Path::new(r"C:\Windows\System32\curl.exe").is_file()
            && which::which("curl").is_err()
        {
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://127.0.0.1:{}/evil-redirect", addr.port());

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/pwn.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let mut sink = Vec::new();
        let err = curl_get_to_writer(
            &url,
            "application/octet-stream",
            "",
            1024 * 1024,
            true,
            &mut |_, _| {},
            &mut sink,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Blocked untrusted update host") || msg.contains("evil.example.com"),
            "Expected untrusted redirect host error, got: {msg}"
        );
        let _ = server.join();
    }

    #[test]
    fn apply_staged_update_rejects_file_outside_updates_root() {
        let tmp = tempfile::tempdir().unwrap();
        let updates_root = tmp.path().join("updates");
        std::fs::create_dir_all(&updates_root).unwrap();
        let outside = tmp.path().join("outside-installer.exe");
        std::fs::write(&outside, b"MZfake").unwrap();
        let sha = compute_file_sha256(&outside).unwrap();

        let staged = StagedUpdate {
            version: "0.2.0".to_string(),
            install_kind: InstallKind::Installed,
            asset_name: "Parley-0.2.0-x64-setup.exe".to_string(),
            file_path: outside.to_string_lossy().to_string(),
            sha256: sha,
            size_bytes: 6,
        };
        let err = apply_staged_update(&staged, &updates_root, std::process::id()).unwrap_err();
        assert!(
            err.to_string().contains("outside the Parley updates directory"),
            "unexpected error: {err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn updater_helper_creation_flags_actually_execute_powershell_file() {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;

        // Regression test: combining DETACHED_PROCESS with CREATE_NO_WINDOW causes Windows
        // PowerShell 5.1 to exit 0 immediately without executing `-File`.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        assert_eq!(
            UPDATER_HELPER_CREATION_FLAGS & DETACHED_PROCESS,
            0,
            "DETACHED_PROCESS must never be combined with CREATE_NO_WINDOW for PowerShell"
        );

        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("probe.ps1");
        let marker = tmp.path().join("ran.txt");
        std::fs::write(
            &script,
            "Set-Content -LiteralPath $env:PARLEY_UPD_PROBE_OUT -Value 'executed'\n",
        )
        .unwrap();

        let powershell = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");

        let mut child = std::process::Command::new(&powershell)
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script)
            .env("PARLEY_UPD_PROBE_OUT", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(UPDATER_HELPER_CREATION_FLAGS)
            .spawn()
            .expect("spawn powershell helper");

        let status = child.wait().expect("wait powershell helper");
        assert!(status.success(), "powershell exited with {status}");
        let body = std::fs::read_to_string(&marker)
            .expect("PowerShell helper script MUST actually execute and create marker file");
        assert_eq!(body.trim(), "executed");
    }
}
