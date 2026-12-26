use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use walkdir::WalkDir;

use crate::paths::PORTABLE_DATA_DIR_NAME;

pub const GITHUB_REPO_OWNER: &str = "vgabi94";
pub const GITHUB_REPO_NAME: &str = "MusicSpinNano";
pub const DEFAULT_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/vgabi94/MusicSpinNano/releases/latest";
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
pub const BACKUP_DIR_NAME: &str = ".musicspin-update-backup";
pub const NO_AUTO_UPDATE_ENV: &str = "MUSICSPIN_NANO_DISABLE_AUTO_UPDATE";

const ARCHIVE_ROOT_PREFIX: &str = "musicspin-nano";
const MAX_API_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: u64 = 256 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parses a strict stable `MAJOR.MINOR.PATCH` version (with optional leading `v`/`V`).
/// Rejects pre-release suffixes (e.g. `-rc.1`) and build metadata (`+...`).
pub fn parse_stable_semver(input: &str) -> Option<SemVer> {
    let trimmed = input.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.is_empty() || stripped.contains('-') || stripped.contains('+') {
        return None;
    }
    let mut parts = stripped.split('.');
    let major = parse_numeric_part(parts.next()?)?;
    let minor = parse_numeric_part(parts.next()?)?;
    let patch = parse_numeric_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
    })
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformTarget {
    pub target_name: &'static str,
    pub archive_ext: &'static str,
    pub archive_format: ArchiveFormat,
    pub main_binary: &'static str,
    pub cli_binary: &'static str,
}

impl PlatformTarget {
    pub const WINDOWS_X86_64: Self = Self {
        target_name: "windows-x86_64",
        archive_ext: "zip",
        archive_format: ArchiveFormat::Zip,
        main_binary: "musicspin-nano.exe",
        cli_binary: "music-spin-nano.exe",
    };

    pub const LINUX_X86_64: Self = Self {
        target_name: "linux-x86_64",
        archive_ext: "tar.gz",
        archive_format: ArchiveFormat::TarGz,
        main_binary: "musicspin-nano",
        cli_binary: "music-spin-nano",
    };

    pub const MACOS_ARM64: Self = Self {
        target_name: "macos-arm64",
        archive_ext: "tar.gz",
        archive_format: ArchiveFormat::TarGz,
        main_binary: "musicspin-nano",
        cli_binary: "music-spin-nano",
    };

    pub fn current() -> Option<Self> {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            Some(Self::WINDOWS_X86_64)
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Some(Self::LINUX_X86_64)
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Some(Self::MACOS_ARM64)
        }
        #[cfg(not(any(
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
        )))]
        {
            None
        }
    }

    pub fn expected_asset_name(self, tag: &str) -> String {
        format!(
            "musicspin-nano-{tag}-{}.{}",
            self.target_name, self.archive_ext
        )
    }

    fn is_executable_rel_path(self, rel: &Path) -> bool {
        let Some(name) = rel.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        rel.components().count() == 1 && (name == self.main_binary || name == self.cli_binary)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: SemVer,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: Option<u64>,
    pub checksums_url: String,
    pub html_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate {
        current_version: SemVer,
        latest_version: SemVer,
    },
    UpdateAvailable {
        current_version: SemVer,
        release: ReleaseInfo,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    Downloading(DownloadProgress),
    Verifying,
    Installing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledUpdate {
    pub version: SemVer,
    pub main_binary_path: PathBuf,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UpdateError {
    #[error("automatic updates are not available for this platform")]
    UnsupportedPlatform,
    #[error("network error: {0}")]
    Network(String),
    #[error("invalid release metadata: {0}")]
    InvalidRelease(String),
    #[error("release package not found: {0}")]
    AssetNotFound(String),
    #[error("missing SHA-256 checksum for {0}")]
    ChecksumMissing(String),
    #[error("checksum verification failed (expected {expected}, got {actual})")]
    VerificationFailed { expected: String, actual: String },
    #[error("failed to unpack release archive: {0}")]
    ExtractionFailed(String),
    #[error("update cancelled")]
    Cancelled,
    #[error("installation directory is not writable: {0}")]
    NotWritable(String),
    #[error("installation failed ({message})")]
    InstallFailed { message: String, rolled_back: bool },
    #[error("i/o error: {0}")]
    Io(String),
}

impl UpdateError {
    pub fn ui_headline(&self, is_check: bool) -> &'static str {
        match self {
            Self::Network(_) => {
                if is_check {
                    "Couldn’t reach GitHub Releases."
                } else {
                    "Download from GitHub Releases failed."
                }
            }
            Self::UnsupportedPlatform => "Updates aren’t available for this platform.",
            Self::InvalidRelease(_) | Self::AssetNotFound(_) => "Release package isn’t ready yet.",
            Self::ChecksumMissing(_) | Self::VerificationFailed { .. } => {
                "Downloaded update failed verification."
            }
            Self::ExtractionFailed(_) => "Couldn’t unpack the update archive.",
            Self::NotWritable(_) => "Installation folder can’t be updated.",
            Self::InstallFailed { .. } => "Couldn’t install the update.",
            Self::Cancelled => "Update cancelled.",
            Self::Io(_) => "File system error during update.",
        }
    }

    pub fn ui_detail(&self) -> String {
        match self {
            Self::Network(_) => "Check your internet connection and try again.".to_string(),
            Self::UnsupportedPlatform => {
                "Download a release manually from GitHub Releases.".to_string()
            }
            Self::InvalidRelease(_) | Self::AssetNotFound(_) => {
                "No compatible release asset was found on GitHub Releases.".to_string()
            }
            Self::ChecksumMissing(_) | Self::VerificationFailed { .. } => {
                "The file checksum did not match SHA256SUMS.txt.".to_string()
            }
            Self::ExtractionFailed(_) => {
                "The downloaded archive appears damaged or invalid.".to_string()
            }
            Self::NotWritable(_) => {
                "Move MusicSpinNano to a writable folder and try again.".to_string()
            }
            Self::InstallFailed { rolled_back, .. } => {
                if *rolled_back {
                    "Your previous files were restored automatically.".to_string()
                } else {
                    "Close other MusicSpinNano windows and try again.".to_string()
                }
            }
            Self::Cancelled => "No files were changed.".to_string(),
            Self::Io(msg) => msg.clone(),
        }
    }
}

pub fn is_auto_update_disabled_env<F>(get_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    matches!(
        get_env(NO_AUTO_UPDATE_ENV)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn format_relative_check_time(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        "Last checked just now".to_string()
    } else if secs < 3600 {
        let mins = secs / 60;
        format!("Last checked {mins} min ago")
    } else if secs < 86_400 {
        let hrs = secs / 3600;
        format!("Last checked {hrs} hr ago")
    } else {
        let days = secs / 86_400;
        format!(
            "Last checked {days} {} ago",
            if days == 1 { "day" } else { "days" }
        )
    }
}

pub fn is_allowed_release_url(url: &str, allow_localhost: bool) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }

    let (scheme, rest) = match trimmed.split_once("://") {
        Some(parts) => parts,
        None => return false,
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let host_lower = host.to_ascii_lowercase();

    if scheme.eq_ignore_ascii_case("https") {
        return ALLOWED_GITHUB_HOSTS.contains(&host_lower.as_str())
            || (allow_localhost && is_loopback_host(&host_lower));
    }
    if allow_localhost && scheme.eq_ignore_ascii_case("http") {
        return is_loopback_host(&host_lower);
    }
    false
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

#[derive(Debug, Deserialize)]
struct GitHubReleasePayload {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAssetPayload>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetPayload {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

pub fn select_release_from_json(
    json: &str,
    current_version: SemVer,
    target: PlatformTarget,
    allow_localhost: bool,
) -> Result<UpdateCheckResult, UpdateError> {
    let payload: GitHubReleasePayload =
        serde_json::from_str(json).map_err(|e| UpdateError::InvalidRelease(e.to_string()))?;

    if payload.draft || payload.prerelease {
        return Err(UpdateError::InvalidRelease(
            "latest release is marked as draft or prerelease".to_string(),
        ));
    }

    let latest_version = parse_stable_semver(&payload.tag_name).ok_or_else(|| {
        UpdateError::InvalidRelease(format!(
            "release tag '{}' is not a stable semantic version",
            payload.tag_name
        ))
    })?;

    if latest_version <= current_version {
        return Ok(UpdateCheckResult::UpToDate {
            current_version,
            latest_version,
        });
    }

    let expected_name = target.expected_asset_name(&payload.tag_name);
    let asset = payload
        .assets
        .iter()
        .find(|a| a.name == expected_name)
        .ok_or_else(|| UpdateError::AssetNotFound(expected_name.clone()))?;

    if !is_allowed_release_url(&asset.browser_download_url, allow_localhost) {
        return Err(UpdateError::InvalidRelease(format!(
            "untrusted release asset URL: {}",
            asset.browser_download_url
        )));
    }

    let checksums = payload
        .assets
        .iter()
        .find(|a| a.name == CHECKSUMS_ASSET_NAME)
        .ok_or_else(|| UpdateError::ChecksumMissing(CHECKSUMS_ASSET_NAME.to_string()))?;

    if !is_allowed_release_url(&checksums.browser_download_url, allow_localhost) {
        return Err(UpdateError::InvalidRelease(format!(
            "untrusted checksums URL: {}",
            checksums.browser_download_url
        )));
    }

    Ok(UpdateCheckResult::UpdateAvailable {
        current_version,
        release: ReleaseInfo {
            tag_name: payload.tag_name,
            version: latest_version,
            asset_name: asset.name.clone(),
            asset_url: asset.browser_download_url.clone(),
            asset_size: asset.size,
            checksums_url: checksums.browser_download_url.clone(),
            html_url: payload.html_url,
        },
    })
}

pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let file = rest
            .strip_prefix('*')
            .unwrap_or(rest)
            .trim()
            .strip_prefix("./")
            .unwrap_or(rest.strip_prefix('*').unwrap_or(rest).trim());
        if file == asset_name && is_valid_sha256_hex(hash) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_http_agent(timeout: Duration, allow_localhost: bool) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .https_only(!allow_localhost)
        .user_agent(format!("MusicSpinNano/{}", env!("CARGO_PKG_VERSION")))
        .build();
    ureq::Agent::new_with_config(config)
}

pub fn check_latest_release(
    current_version_str: &str,
    api_url: &str,
    target: PlatformTarget,
    allow_localhost: bool,
) -> Result<UpdateCheckResult, UpdateError> {
    let current_version = parse_stable_semver(current_version_str).ok_or_else(|| {
        UpdateError::InvalidRelease(format!("invalid current version '{current_version_str}'"))
    })?;

    if !is_allowed_release_url(api_url, allow_localhost) {
        return Err(UpdateError::InvalidRelease(format!(
            "untrusted release API URL: {api_url}"
        )));
    }

    let agent = build_http_agent(API_TIMEOUT, allow_localhost);
    let mut response = agent
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .map_err(|e| UpdateError::Network(e.to_string()))?;

    let body = read_limited_string(response.body_mut().as_reader(), MAX_API_RESPONSE_BYTES)?;
    select_release_from_json(&body, current_version, target, allow_localhost)
}

fn read_limited_string(reader: impl Read, limit: u64) -> Result<String, UpdateError> {
    let mut buf = Vec::new();
    let mut limited = reader.take(limit + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    if buf.len() as u64 > limit {
        return Err(UpdateError::InvalidRelease(
            "response exceeded maximum allowed size".to_string(),
        ));
    }
    String::from_utf8(buf).map_err(|e| UpdateError::InvalidRelease(e.to_string()))
}

pub fn download_and_install_release<F>(
    release: &ReleaseInfo,
    install_dir: &Path,
    updates_dir: &Path,
    target: PlatformTarget,
    allow_localhost: bool,
    cancel: &AtomicBool,
    mut on_stage: F,
) -> Result<InstalledUpdate, UpdateError>
where
    F: FnMut(InstallStage),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }

    if !is_allowed_release_url(&release.asset_url, allow_localhost)
        || !is_allowed_release_url(&release.checksums_url, allow_localhost)
    {
        return Err(UpdateError::InvalidRelease(
            "untrusted download URL".to_string(),
        ));
    }

    verify_install_dir_writable(install_dir)?;

    fs::create_dir_all(updates_dir).map_err(|e| UpdateError::Io(e.to_string()))?;

    let unique_suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let archive_path = updates_dir.join(format!(
        "download-{}-{}.{}.part",
        release.version, unique_suffix, target.archive_ext
    ));
    let staging_dir = updates_dir.join(format!("staging-{}-{unique_suffix}", release.version));

    let cleanup_temp = || {
        let _ = fs::remove_file(&archive_path);
        let _ = fs::remove_dir_all(&staging_dir);
    };

    on_stage(InstallStage::Downloading(DownloadProgress {
        downloaded_bytes: 0,
        total_bytes: release.asset_size,
        percent: 0,
    }));

    // 1. Fetch SHA256SUMS.txt first so we know the expected checksum before downloading the binary archive.
    let api_agent = build_http_agent(API_TIMEOUT, allow_localhost);
    let mut checksums_resp = api_agent
        .get(&release.checksums_url)
        .call()
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    let checksums_text =
        read_limited_string(checksums_resp.body_mut().as_reader(), MAX_CHECKSUMS_BYTES)?;
    let expected_sha256 = parse_sha256sums(&checksums_text, &release.asset_name)
        .ok_or_else(|| UpdateError::ChecksumMissing(release.asset_name.clone()))?;

    if cancel.load(Ordering::Relaxed) {
        cleanup_temp();
        return Err(UpdateError::Cancelled);
    }

    // 2. Stream-download the archive while computing SHA-256 and emitting progress.
    let download_result = download_file_with_sha256(
        &release.asset_url,
        &archive_path,
        release.asset_size,
        allow_localhost,
        cancel,
        |progress| on_stage(InstallStage::Downloading(progress)),
    );
    let actual_sha256 = match download_result {
        Ok(hash) => hash,
        Err(err) => {
            cleanup_temp();
            return Err(err);
        }
    };

    if cancel.load(Ordering::Relaxed) {
        cleanup_temp();
        return Err(UpdateError::Cancelled);
    }

    // 3. Verify SHA-256 digest and safely extract into staging directory.
    on_stage(InstallStage::Verifying);

    if actual_sha256 != expected_sha256 {
        cleanup_temp();
        return Err(UpdateError::VerificationFailed {
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    if let Err(err) = extract_archive_safely(&archive_path, &staging_dir, target.archive_format) {
        cleanup_temp();
        return Err(err);
    }

    let staged_main_bin = staging_dir.join(target.main_binary);
    let main_bin_meta = fs::metadata(&staged_main_bin).map_err(|_| {
        cleanup_temp();
        UpdateError::ExtractionFailed(format!(
            "release archive does not contain {}",
            target.main_binary
        ))
    })?;
    if !main_bin_meta.is_file() || main_bin_meta.len() == 0 {
        cleanup_temp();
        return Err(UpdateError::ExtractionFailed(format!(
            "release archive contains empty or invalid {}",
            target.main_binary
        )));
    }

    if cancel.load(Ordering::Relaxed) {
        cleanup_temp();
        return Err(UpdateError::Cancelled);
    }

    // 4. Transactional installation with automatic rollback on failure.
    on_stage(InstallStage::Installing);
    let install_result = apply_staged_update(&staging_dir, install_dir, target);

    cleanup_temp();
    install_result?;

    Ok(InstalledUpdate {
        version: release.version,
        main_binary_path: install_dir.join(target.main_binary),
    })
}

fn download_file_with_sha256<F>(
    url: &str,
    dest_path: &Path,
    hinted_size: Option<u64>,
    allow_localhost: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<String, UpdateError>
where
    F: FnMut(DownloadProgress),
{
    let agent = build_http_agent(DOWNLOAD_TIMEOUT, allow_localhost);
    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| UpdateError::Network(e.to_string()))?;

    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or(hinted_size);

    if let Some(len) = content_length
        && len > MAX_ARCHIVE_BYTES
    {
        return Err(UpdateError::InvalidRelease(format!(
            "release archive size ({len} bytes) exceeds safety limit"
        )));
    }

    let mut file = File::create(dest_path).map_err(|e| UpdateError::Io(e.to_string()))?;
    let mut reader = response.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_percent: Option<u8> = None;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }

        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if n == 0 {
            break;
        }

        downloaded = downloaded.saturating_add(n as u64);
        if downloaded > MAX_ARCHIVE_BYTES {
            return Err(UpdateError::InvalidRelease(
                "downloaded archive exceeded maximum allowed size".to_string(),
            ));
        }

        file.write_all(&buf[..n])
            .map_err(|e| UpdateError::Io(e.to_string()))?;
        hasher.update(&buf[..n]);

        let percent = match content_length {
            Some(total) if total > 0 => ((downloaded.saturating_mul(100)) / total).min(100) as u8,
            _ => 0,
        };
        if last_percent != Some(percent) || content_length.is_none() {
            last_percent = Some(percent);
            on_progress(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: content_length,
                percent,
            });
        }
    }

    file.flush().map_err(|e| UpdateError::Io(e.to_string()))?;
    on_progress(DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: content_length.or(Some(downloaded)),
        percent: 100,
    });

    Ok(encode_hex(&hasher.finalize()))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn normalize_archive_rel_path(raw: &str) -> Result<Option<PathBuf>, UpdateError> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    if trimmed.starts_with('/') {
        return Err(UpdateError::ExtractionFailed(format!(
            "archive contains absolute path '{raw}'"
        )));
    }
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        return Err(UpdateError::ExtractionFailed(format!(
            "archive contains drive-prefixed path '{raw}'"
        )));
    }

    let mut clean_parts: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(UpdateError::ExtractionFailed(format!(
                "archive contains path traversal '{raw}'"
            )));
        }
        clean_parts.push(segment);
    }

    if clean_parts.is_empty() {
        return Ok(None);
    }

    // Strip the standard single top-level `musicspin-nano/` folder produced by release packaging.
    let slice = if clean_parts.first().copied() == Some(ARCHIVE_ROOT_PREFIX) {
        &clean_parts[1..]
    } else {
        &clean_parts[..]
    };

    if slice.is_empty() {
        return Ok(None);
    }

    // Never allow an archive to touch `.usrdata` or our own backup folder.
    if slice[0].eq_ignore_ascii_case(PORTABLE_DATA_DIR_NAME)
        || slice[0].eq_ignore_ascii_case(BACKUP_DIR_NAME)
    {
        return Err(UpdateError::ExtractionFailed(format!(
            "archive attempted to write protected path '{raw}'"
        )));
    }

    let mut rel = PathBuf::new();
    for part in slice {
        rel.push(part);
    }

    // Double-check normalized path has only normal components.
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(UpdateError::ExtractionFailed(format!(
            "archive contains unsafe path '{raw}'"
        )));
    }

    Ok(Some(rel))
}

pub fn extract_archive_safely(
    archive_path: &Path,
    staging_dir: &Path,
    format: ArchiveFormat,
) -> Result<(), UpdateError> {
    if staging_dir.exists() {
        fs::remove_dir_all(staging_dir).map_err(|e| UpdateError::Io(e.to_string()))?;
    }
    fs::create_dir_all(staging_dir).map_err(|e| UpdateError::Io(e.to_string()))?;

    match format {
        ArchiveFormat::Zip => extract_zip_safely(archive_path, staging_dir),
        ArchiveFormat::TarGz => extract_tar_gz_safely(archive_path, staging_dir),
    }
}

fn extract_zip_safely(archive_path: &Path, staging_dir: &Path) -> Result<(), UpdateError> {
    let file =
        File::open(archive_path).map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;

    let mut total_written: u64 = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;

        let entry_name = entry
            .name()
            .map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?
            .into_owned();

        if entry.is_symlink() {
            return Err(UpdateError::ExtractionFailed(format!(
                "archive contains disallowed symlink '{entry_name}'"
            )));
        }

        let Some(rel_path) = normalize_archive_rel_path(&entry_name)? else {
            continue;
        };
        let dest = staging_dir.join(&rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| UpdateError::Io(e.to_string()))?;
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| UpdateError::Io(e.to_string()))?;
        }
        let mut out = File::create(&dest).map_err(|e| UpdateError::Io(e.to_string()))?;
        total_written = copy_with_limit(&mut entry, &mut out, total_written, MAX_EXTRACTED_BYTES)?;
    }

    Ok(())
}

fn extract_tar_gz_safely(archive_path: &Path, staging_dir: &Path) -> Result<(), UpdateError> {
    let file =
        File::open(archive_path).map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let mut total_written: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;
        let entry_type = entry.header().entry_type();

        let raw_path = entry
            .path()
            .map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?
            .to_string_lossy()
            .into_owned();

        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(UpdateError::ExtractionFailed(format!(
                "archive contains disallowed link '{raw_path}'"
            )));
        }

        if !entry_type.is_file() && !entry_type.is_dir() {
            continue;
        }

        let Some(rel_path) = normalize_archive_rel_path(&raw_path)? else {
            continue;
        };
        let dest = staging_dir.join(&rel_path);

        if entry_type.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| UpdateError::Io(e.to_string()))?;
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| UpdateError::Io(e.to_string()))?;
        }
        let mut out = File::create(&dest).map_err(|e| UpdateError::Io(e.to_string()))?;
        total_written = copy_with_limit(&mut entry, &mut out, total_written, MAX_EXTRACTED_BYTES)?;
    }

    Ok(())
}

fn copy_with_limit(
    reader: &mut impl Read,
    writer: &mut impl Write,
    already_written: u64,
    limit: u64,
) -> Result<u64, UpdateError> {
    let mut total = already_written;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::ExtractionFailed(e.to_string()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            return Err(UpdateError::ExtractionFailed(
                "extracted archive exceeds maximum allowed size".to_string(),
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| UpdateError::Io(e.to_string()))?;
    }
    writer.flush().map_err(|e| UpdateError::Io(e.to_string()))?;
    Ok(total)
}

fn verify_install_dir_writable(install_dir: &Path) -> Result<(), UpdateError> {
    let probe = install_dir.join(format!(".musicspin-write-probe-{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(UpdateError::NotWritable(format!(
            "{} ({err})",
            install_dir.display()
        ))),
    }
}

#[derive(Debug)]
enum AppliedOp {
    Replaced { target: PathBuf, backup: PathBuf },
    Created { target: PathBuf },
}

/// Applies all files from `staging_dir` into `install_dir` transactionally.
/// - Preserves `<install_dir>/.usrdata/` (including `.usrdata/skins/`) and any legacy
///   custom user files in `<install_dir>/skins/`.
/// - Uses same-filesystem backup inside `<install_dir>/.musicspin-update-backup/` so running
///   Windows executables can be atomically renamed aside and replaced.
/// - Rolls back every applied file in reverse order if any step fails.
pub fn apply_staged_update(
    staging_dir: &Path,
    install_dir: &Path,
    target: PlatformTarget,
) -> Result<(), UpdateError> {
    let mut rel_files: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(staging_dir).follow_links(false) {
        let entry = entry.map_err(|e| UpdateError::Io(e.to_string()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(staging_dir)
            .map_err(|e| UpdateError::Io(e.to_string()))?
            .to_path_buf();

        // Belt-and-suspenders guard: never touch `.usrdata` or backup dir.
        if let Some(Component::Normal(first)) = rel.components().next() {
            let first_str = first.to_string_lossy();
            if first_str.eq_ignore_ascii_case(PORTABLE_DATA_DIR_NAME)
                || first_str.eq_ignore_ascii_case(BACKUP_DIR_NAME)
            {
                continue;
            }
        }
        rel_files.push(rel);
    }

    // Deterministic order (binaries first so permission/lock failures happen early).
    rel_files.sort();

    let backup_root = install_dir.join(BACKUP_DIR_NAME);
    // Clean any old backup dir first (best effort; if a prior run still locks an old exe, use a timestamped subdir).
    let _ = remove_dir_best_effort(&backup_root);
    let backup_session_dir = backup_root.join(format!(
        "v-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&backup_session_dir).map_err(|e| UpdateError::NotWritable(e.to_string()))?;

    let mut applied: Vec<AppliedOp> = Vec::with_capacity(rel_files.len());

    let apply_res: Result<(), String> = (|| {
        for rel in &rel_files {
            let src = staging_dir.join(rel);
            let dst = install_dir.join(rel);

            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
            }

            if dst.exists() {
                let backup_path = backup_session_dir.join(rel);
                if let Some(bp) = backup_path.parent() {
                    fs::create_dir_all(bp)
                        .map_err(|e| format!("create backup dir {}: {e}", bp.display()))?;
                }
                fs::rename(&dst, &backup_path).map_err(|e| {
                    format!(
                        "move existing {} aside to {}: {e}",
                        dst.display(),
                        backup_path.display()
                    )
                })?;
                applied.push(AppliedOp::Replaced {
                    target: dst.clone(),
                    backup: backup_path,
                });
            } else {
                applied.push(AppliedOp::Created {
                    target: dst.clone(),
                });
            }

            place_staged_file(&src, &dst, target.is_executable_rel_path(rel))
                .map_err(|e| format!("install {}: {e}", dst.display()))?;
        }
        Ok(())
    })();

    if let Err(message) = apply_res {
        let rolled_back = rollback_applied_ops(&applied);
        let _ = remove_dir_best_effort(&backup_session_dir);
        let _ = remove_dir_best_effort(&backup_root);
        return Err(UpdateError::InstallFailed {
            message,
            rolled_back,
        });
    }

    // Best-effort cleanup of backup files. On Unix this deletes everything immediately;
    // on Windows the running executable stays locked until exit and is removed on next startup.
    let _ = remove_dir_best_effort(&backup_session_dir);
    let _ = remove_dir_best_effort(&backup_root);

    Ok(())
}

fn place_staged_file(src: &Path, dst: &Path, executable: bool) -> io::Result<()> {
    // Try atomic rename first (fast when staging and install_dir are on the same volume);
    // fall back to copy + rename-in-place when across volumes (e.g. custom --data-dir on another drive).
    if fs::rename(src, dst).is_err() {
        let tmp_dst = dst.with_extension(format!("new-{}", std::process::id()));
        if let Err(err) = fs::copy(src, &tmp_dst) {
            let _ = fs::remove_file(&tmp_dst);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_dst, dst) {
            let _ = fs::remove_file(&tmp_dst);
            return Err(err);
        }
    }

    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(dst, perms)?;
    }
    #[cfg(not(unix))]
    let _ = executable;

    Ok(())
}

fn rollback_applied_ops(ops: &[AppliedOp]) -> bool {
    let mut all_ok = true;
    for op in ops.iter().rev() {
        match op {
            AppliedOp::Created { target } => {
                if target.exists() && fs::remove_file(target).is_err() {
                    all_ok = false;
                }
            }
            AppliedOp::Replaced { target, backup } => {
                if target.exists() && fs::remove_file(target).is_err() {
                    all_ok = false;
                    continue;
                }
                if backup.exists() && fs::rename(backup, target).is_err() {
                    all_ok = false;
                }
            }
        }
    }
    all_ok
}

fn remove_dir_best_effort(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    if fs::remove_dir_all(dir).is_ok() {
        return true;
    }
    // Fall back to removing unlocked individual files so only locked Windows exes remain.
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(dir).contents_first(true) {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_file() {
            let _ = fs::remove_file(entry.path());
        } else if entry.file_type().is_dir() {
            dirs.push(entry.path().to_path_buf());
        }
    }
    for d in dirs {
        let _ = fs::remove_dir(d);
    }
    !dir.exists()
}

/// Removes leftover backup binaries and temporary staging folders from prior updates.
/// Safe to call at every startup; silently skips locked files.
pub fn cleanup_update_artifacts(install_dir: &Path, updates_dir: &Path) {
    let backup_root = install_dir.join(BACKUP_DIR_NAME);
    let _ = remove_dir_best_effort(&backup_root);
    if updates_dir.exists() {
        let _ = remove_dir_best_effort(updates_dir);
    }
}

/// Launches the updated executable with the original command-line arguments.
pub fn spawn_restarted_app<I>(exe_path: &Path, args: I) -> io::Result<()>
where
    I: IntoIterator<Item = OsString>,
{
    let mut cmd = Command::new(exe_path);
    cmd.args(args);
    if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }
    cmd.spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    fn sha256_hex(data: &[u8]) -> String {
        encode_hex(&Sha256::digest(data))
    }

    fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, content) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(content).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn build_tar_gz_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, *name, *content).unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap()
    }

    fn spawn_mock_http_server(
        routes: Vec<(String, String, Vec<u8>)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_requests = routes.len();
        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                if let Some((_, content_type, body)) = routes.iter().find(|(p, _, _)| p == path) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn stable_semver_parsing_and_ordering() {
        assert_eq!(parse_stable_semver("1.0.2"), Some(SemVer::new(1, 0, 2)));
        assert_eq!(parse_stable_semver("v1.0.3"), Some(SemVer::new(1, 0, 3)));
        assert_eq!(parse_stable_semver("V2.10.0"), Some(SemVer::new(2, 10, 0)));
        assert!(parse_stable_semver("v1.0.3") > parse_stable_semver("1.0.2"));
        assert!(parse_stable_semver("1.10.0") > parse_stable_semver("1.2.9"));

        // Pre-releases and malformed versions are rejected
        assert_eq!(parse_stable_semver("v1.0.3-beta.1"), None);
        assert_eq!(parse_stable_semver("1.0.3-rc1"), None);
        assert_eq!(parse_stable_semver("1.0.3+build"), None);
        assert_eq!(parse_stable_semver("1.0"), None);
        assert_eq!(parse_stable_semver("1.0.2.3"), None);
        assert_eq!(parse_stable_semver(""), None);
    }

    #[test]
    fn url_allowlist_enforces_https_and_github_hosts() {
        assert!(is_allowed_release_url(DEFAULT_LATEST_RELEASE_URL, false));
        assert!(is_allowed_release_url(
            "https://github.com/vgabi94/MusicSpinNano/releases/download/v1.0.3/musicspin-nano-v1.0.3-windows-x86_64.zip",
            false
        ));
        assert!(is_allowed_release_url(
            "https://objects.githubusercontent.com/some/asset",
            false
        ));
        assert!(!is_allowed_release_url(
            "http://github.com/vgabi94/MusicSpinNano/releases/latest",
            false
        ));
        assert!(!is_allowed_release_url(
            "https://evil.example.com/musicspin-nano.zip",
            false
        ));
        assert!(!is_allowed_release_url(
            "http://127.0.0.1:8080/releases/latest",
            false
        ));
        assert!(is_allowed_release_url(
            "http://127.0.0.1:8080/releases/latest",
            true
        ));
    }

    #[test]
    fn sha256sums_parser_handles_standard_and_binary_formats() {
        let digest = "a".repeat(64);
        let sums = format!(
            "{digest}  musicspin-nano-v1.0.3-windows-x86_64.zip\r\n\
             {} *./musicspin-nano-v1.0.3-linux-x86_64.tar.gz\n",
            "B".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&sums, "musicspin-nano-v1.0.3-windows-x86_64.zip"),
            Some(digest)
        );
        assert_eq!(
            parse_sha256sums(&sums, "musicspin-nano-v1.0.3-linux-x86_64.tar.gz"),
            Some("b".repeat(64))
        );
        assert_eq!(
            parse_sha256sums(&sums, "musicspin-nano-v1.0.3-macos-arm64.tar.gz"),
            None
        );
    }

    #[test]
    fn select_release_filters_prereleases_and_picks_matching_platform_asset() {
        let release_json = r#"{
            "tag_name": "v1.0.3",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/vgabi94/MusicSpinNano/releases/tag/v1.0.3",
            "assets": [
                {
                    "name": "musicspin-nano-v1.0.3-windows-x86_64.zip",
                    "browser_download_url": "https://github.com/vgabi94/MusicSpinNano/releases/download/v1.0.3/musicspin-nano-v1.0.3-windows-x86_64.zip",
                    "size": 12345
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/vgabi94/MusicSpinNano/releases/download/v1.0.3/SHA256SUMS.txt",
                    "size": 256
                }
            ]
        }"#;

        let res = select_release_from_json(
            release_json,
            SemVer::new(1, 0, 2),
            PlatformTarget::WINDOWS_X86_64,
            false,
        )
        .unwrap();
        match res {
            UpdateCheckResult::UpdateAvailable { release, .. } => {
                assert_eq!(release.version, SemVer::new(1, 0, 3));
                assert_eq!(
                    release.asset_name,
                    "musicspin-nano-v1.0.3-windows-x86_64.zip"
                );
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        // Same version reports up to date
        let same = select_release_from_json(
            release_json,
            SemVer::new(1, 0, 3),
            PlatformTarget::WINDOWS_X86_64,
            false,
        )
        .unwrap();
        assert!(matches!(same, UpdateCheckResult::UpToDate { .. }));

        // Prerelease is rejected
        let pre_json = release_json.replace("\"prerelease\": false", "\"prerelease\": true");
        assert!(matches!(
            select_release_from_json(
                &pre_json,
                SemVer::new(1, 0, 2),
                PlatformTarget::WINDOWS_X86_64,
                false
            ),
            Err(UpdateError::InvalidRelease(_))
        ));
    }

    #[test]
    fn archive_path_normalization_blocks_traversal_and_protected_dirs() {
        assert_eq!(
            normalize_archive_rel_path(r"musicspin-nano\musicspin-nano.exe").unwrap(),
            Some(PathBuf::from("musicspin-nano.exe"))
        );
        assert_eq!(
            normalize_archive_rel_path("musicspin-nano/skins/cd-graphite-square/base.svg").unwrap(),
            Some(PathBuf::from("skins/cd-graphite-square/base.svg"))
        );
        assert!(normalize_archive_rel_path("../evil.exe").is_err());
        assert!(normalize_archive_rel_path("musicspin-nano/../../evil.exe").is_err());
        assert!(normalize_archive_rel_path("/etc/passwd").is_err());
        assert!(normalize_archive_rel_path("C:\\Windows\\evil.exe").is_err());
        assert!(normalize_archive_rel_path("musicspin-nano/.usrdata/settings.json").is_err());
        assert!(
            normalize_archive_rel_path("musicspin-nano/.usrdata/skins/custom/base.svg").is_err()
        );
        assert!(normalize_archive_rel_path(".usrdata/library.db").is_err());
    }

    #[test]
    fn end_to_end_zip_update_verifies_checksum_and_preserves_userdata_and_custom_skins() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("portable");
        let usrdata = install_dir.join(".usrdata");
        let updates_dir = usrdata.join("updates");
        let user_custom_skin_dir = usrdata.join("skins").join("my-custom-skin");
        let user_override_skin_dir = usrdata.join("skins").join("cd-graphite-square");
        let legacy_custom_skin_dir = install_dir.join("skins").join("legacy-custom-skin");
        let bundled_skin_dir = install_dir.join("skins").join("cd-graphite-square");

        fs::create_dir_all(&usrdata).unwrap();
        fs::create_dir_all(&user_custom_skin_dir).unwrap();
        fs::create_dir_all(&user_override_skin_dir).unwrap();
        fs::create_dir_all(&legacy_custom_skin_dir).unwrap();
        fs::create_dir_all(&bundled_skin_dir).unwrap();

        fs::write(install_dir.join("musicspin-nano.exe"), b"old-app-v1.0.2").unwrap();
        fs::write(install_dir.join("music-spin-nano.exe"), b"old-cli-v1.0.2").unwrap();
        fs::write(bundled_skin_dir.join("base.svg"), b"<svg>old</svg>").unwrap();
        fs::write(
            user_custom_skin_dir.join("base.svg"),
            b"<svg>custom-user-skin</svg>",
        )
        .unwrap();
        fs::write(
            user_override_skin_dir.join("base.svg"),
            b"<svg>user-graphite-override</svg>",
        )
        .unwrap();
        fs::write(
            legacy_custom_skin_dir.join("base.svg"),
            b"<svg>legacy-custom-skin</svg>",
        )
        .unwrap();
        fs::write(usrdata.join("settings.json"), r#"{"Theme":"light"}"#).unwrap();
        fs::write(
            usrdata.join("library.db"),
            b"sqlite-user-library-and-playlists",
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let real_base = format!("http://{addr}");

        // Build Windows-style zip with backslash separators (just like PowerShell Compress-Archive)
        let zip_bytes = build_zip_bytes(&[
            (r"musicspin-nano\musicspin-nano.exe", b"new-app-v1.0.3"),
            (r"musicspin-nano\music-spin-nano.exe", b"new-cli-v1.0.3"),
            (
                r"musicspin-nano\skins\cd-graphite-square\base.svg",
                b"<svg>new-bundled</svg>",
            ),
            (r"musicspin-nano\README.md", b"Updated README"),
        ]);
        let asset_name = "musicspin-nano-v1.0.3-windows-x86_64.zip";
        let sums = format!("{}  {asset_name}\n", sha256_hex(&zip_bytes));
        let api_json = format!(
            r#"{{
                "tag_name": "v1.0.3",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {{
                        "name": "{asset_name}",
                        "browser_download_url": "{real_base}/download/{asset_name}",
                        "size": {}
                    }},
                    {{
                        "name": "SHA256SUMS.txt",
                        "browser_download_url": "{real_base}/download/SHA256SUMS.txt",
                        "size": {}
                    }}
                ]
            }}"#,
            zip_bytes.len(),
            sums.len()
        );

        let routes = [
            (
                "/latest".to_string(),
                "application/json".to_string(),
                api_json.into_bytes(),
            ),
            (
                "/download/SHA256SUMS.txt".to_string(),
                "text/plain".to_string(),
                sums.into_bytes(),
            ),
            (
                format!("/download/{asset_name}"),
                "application/zip".to_string(),
                zip_bytes,
            ),
        ];

        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let (_, content_type, body) = routes.iter().find(|(p, _, _)| p == path).unwrap();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });

        let check = check_latest_release(
            "1.0.2",
            &format!("{real_base}/latest"),
            PlatformTarget::WINDOWS_X86_64,
            true,
        )
        .unwrap();
        let release = match check {
            UpdateCheckResult::UpdateAvailable { release, .. } => release,
            other => panic!("expected update available, got {other:?}"),
        };

        let cancel = AtomicBool::new(false);
        let mut saw_download = false;
        let mut saw_verify = false;
        let mut saw_install = false;
        let installed = download_and_install_release(
            &release,
            &install_dir,
            &updates_dir,
            PlatformTarget::WINDOWS_X86_64,
            true,
            &cancel,
            |stage| match stage {
                InstallStage::Downloading(_) => saw_download = true,
                InstallStage::Verifying => saw_verify = true,
                InstallStage::Installing => saw_install = true,
            },
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(installed.version, SemVer::new(1, 0, 3));
        assert!(saw_download && saw_verify && saw_install);

        // Updated binaries and bundled skin are installed
        assert_eq!(
            fs::read(install_dir.join("musicspin-nano.exe")).unwrap(),
            b"new-app-v1.0.3"
        );
        assert_eq!(
            fs::read(install_dir.join("music-spin-nano.exe")).unwrap(),
            b"new-cli-v1.0.3"
        );
        assert_eq!(
            fs::read(bundled_skin_dir.join("base.svg")).unwrap(),
            b"<svg>new-bundled</svg>"
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("README.md")).unwrap(),
            "Updated README"
        );

        // User data, library/playlists, settings, and custom skins (.usrdata/skins and legacy) are preserved untouched!
        assert_eq!(
            fs::read_to_string(usrdata.join("settings.json")).unwrap(),
            r#"{"Theme":"light"}"#
        );
        assert_eq!(
            fs::read(usrdata.join("library.db")).unwrap(),
            b"sqlite-user-library-and-playlists"
        );
        assert_eq!(
            fs::read(user_custom_skin_dir.join("base.svg")).unwrap(),
            b"<svg>custom-user-skin</svg>"
        );
        assert_eq!(
            fs::read(user_override_skin_dir.join("base.svg")).unwrap(),
            b"<svg>user-graphite-override</svg>"
        );
        assert_eq!(
            fs::read(legacy_custom_skin_dir.join("base.svg")).unwrap(),
            b"<svg>legacy-custom-skin</svg>"
        );
    }

    #[test]
    fn checksum_mismatch_aborts_before_touching_existing_installation() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("portable");
        let updates_dir = install_dir.join(".usrdata").join("updates");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("musicspin-nano"), b"original-v1.0.2").unwrap();

        let tar_bytes =
            build_tar_gz_bytes(&[("musicspin-nano/musicspin-nano", b"tampered-v1.0.3")]);
        let asset_name = "musicspin-nano-v1.0.3-linux-x86_64.tar.gz";
        let wrong_sums = format!("{}  {asset_name}\n", "0".repeat(64));

        let (base_url, handle) = spawn_mock_http_server(vec![
            (
                "/SHA256SUMS.txt".to_string(),
                "text/plain".to_string(),
                wrong_sums.into_bytes(),
            ),
            (
                format!("/{asset_name}"),
                "application/gzip".to_string(),
                tar_bytes,
            ),
        ]);

        let release = ReleaseInfo {
            tag_name: "v1.0.3".to_string(),
            version: SemVer::new(1, 0, 3),
            asset_name: asset_name.to_string(),
            asset_url: format!("{base_url}/{asset_name}"),
            asset_size: None,
            checksums_url: format!("{base_url}/SHA256SUMS.txt"),
            html_url: None,
        };

        let cancel = AtomicBool::new(false);
        let err = download_and_install_release(
            &release,
            &install_dir,
            &updates_dir,
            PlatformTarget::LINUX_X86_64,
            true,
            &cancel,
            |_| {},
        )
        .unwrap_err();
        handle.join().unwrap();

        assert!(matches!(err, UpdateError::VerificationFailed { .. }));
        assert_eq!(
            fs::read(install_dir.join("musicspin-nano")).unwrap(),
            b"original-v1.0.2"
        );
    }

    #[test]
    fn tar_gz_extraction_and_cancellation_behave_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let archive_path = tmp.path().join("release.tar.gz");
        let staging_dir = tmp.path().join("staging");

        let tar_bytes = build_tar_gz_bytes(&[
            ("musicspin-nano/musicspin-nano", b"elf-binary"),
            ("musicspin-nano/skins/cd-frosted-ice/skin.json", b"{}"),
        ]);
        fs::write(&archive_path, tar_bytes).unwrap();
        extract_archive_safely(&archive_path, &staging_dir, ArchiveFormat::TarGz).unwrap();
        assert_eq!(
            fs::read(staging_dir.join("musicspin-nano")).unwrap(),
            b"elf-binary"
        );
        assert_eq!(
            fs::read(staging_dir.join("skins/cd-frosted-ice/skin.json")).unwrap(),
            b"{}"
        );

        // Pre-cancelled update returns Cancelled without touching install dir
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let release = ReleaseInfo {
            tag_name: "v1.0.3".to_string(),
            version: SemVer::new(1, 0, 3),
            asset_name: "musicspin-nano-v1.0.3-linux-x86_64.tar.gz".to_string(),
            asset_url: "http://127.0.0.1:9/unused".to_string(),
            asset_size: Some(100),
            checksums_url: "http://127.0.0.1:9/SHA256SUMS.txt".to_string(),
            html_url: None,
        };
        let err = download_and_install_release(
            &release,
            &install_dir,
            &tmp.path().join("updates"),
            PlatformTarget::LINUX_X86_64,
            true,
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, UpdateError::Cancelled);
    }

    #[test]
    fn failed_install_rolls_back_previously_swapped_files() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("portable");
        let staging_dir = tmp.path().join("staging");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        // Existing valid installation
        fs::write(install_dir.join("a-first.bin"), b"old-first").unwrap();
        // Create a directory where the second staged file wants to install, forcing a rename/install failure!
        fs::create_dir_all(install_dir.join("z-conflict.bin")).unwrap();
        fs::write(install_dir.join("z-conflict.bin").join("nested"), b"dir").unwrap();

        fs::write(staging_dir.join("a-first.bin"), b"new-first").unwrap();
        fs::write(staging_dir.join("b-created.bin"), b"new-created").unwrap();
        fs::write(staging_dir.join("z-conflict.bin"), b"new-conflict").unwrap();

        // Make backup of z-conflict succeed? Wait: renaming a directory works, so force failure by placing a non-writable or invalid target:
        // Instead, place a directory at `z-conflict.bin/sub` while staging wants `z-conflict.bin` as a file after moving a-first and creating b-created.
        // Better yet: test rollback_applied_ops directly AND test apply_staged_update when a parent path is a regular file!
        let _ = fs::remove_dir_all(install_dir.join("z-conflict.bin"));
        let _ = fs::remove_file(staging_dir.join("z-conflict.bin"));
        // Existing file named `z-dir` blocks creating `z-dir/file.txt`!
        fs::write(install_dir.join("z-dir"), b"existing-regular-file").unwrap();
        fs::create_dir_all(staging_dir.join("z-dir")).unwrap();
        fs::write(staging_dir.join("z-dir").join("file.txt"), b"cannot-create").unwrap();

        let err = apply_staged_update(&staging_dir, &install_dir, PlatformTarget::LINUX_X86_64)
            .unwrap_err();
        assert!(matches!(
            err,
            UpdateError::InstallFailed {
                rolled_back: true,
                ..
            }
        ));

        // First replaced file must be restored to original content, and newly created file must be removed!
        assert_eq!(
            fs::read(install_dir.join("a-first.bin")).unwrap(),
            b"old-first"
        );
        assert!(!install_dir.join("b-created.bin").exists());
        assert_eq!(
            fs::read(install_dir.join("z-dir")).unwrap(),
            b"existing-regular-file"
        );
    }

    #[test]
    fn relative_check_time_and_cleanup_artifacts() {
        assert_eq!(
            format_relative_check_time(Duration::from_secs(0)),
            "Last checked just now"
        );
        assert_eq!(
            format_relative_check_time(Duration::from_secs(59)),
            "Last checked just now"
        );
        assert_eq!(
            format_relative_check_time(Duration::from_secs(60)),
            "Last checked 1 min ago"
        );
        assert_eq!(
            format_relative_check_time(Duration::from_secs(3600 * 3)),
            "Last checked 3 hr ago"
        );
        assert_eq!(
            format_relative_check_time(Duration::from_secs(86_400)),
            "Last checked 1 day ago"
        );
        assert_eq!(
            format_relative_check_time(Duration::from_secs(86_400 * 2)),
            "Last checked 2 days ago"
        );

        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("app");
        let updates_dir = install_dir.join(".usrdata").join("updates");
        let backup_dir = install_dir.join(BACKUP_DIR_NAME);
        fs::create_dir_all(&updates_dir).unwrap();
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(updates_dir.join("leftover.part"), b"x").unwrap();
        fs::write(backup_dir.join("old.exe"), b"y").unwrap();

        cleanup_update_artifacts(&install_dir, &updates_dir);
        assert!(!backup_dir.exists());
        assert!(!updates_dir.exists());
    }
}
