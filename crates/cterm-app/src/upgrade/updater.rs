//! Forgejo release update checker and downloader
//!
//! This module provides functionality to check for updates from the project's
//! Forgejo releases, download new versions, and verify their integrity.

use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Canonical repository ("owner/repo") used for cterm releases and updates.
pub const CTERM_REPOSITORY: &str = "corbet-fsl/cterm";

/// Forgejo host serving the project forge (release API and web pages).
pub const CTERM_FORGE_HOST: &str = "git.corbet.ch";

/// The name the forge itself puts into download URLs; `git.corbet.ch` points at it.
pub const CTERM_FORGE_DOWNLOAD_HOST: &str = "forge.corbet.ch";

/// Backwards-compatible alias for the repository constant.
pub use CTERM_REPOSITORY as CTERM_GITHUB_REPOSITORY;

/// Errors that can occur during update operations
#[derive(Error, Debug)]
pub enum UpdateError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] rsurl::Error),

    #[error("Failed to parse version: {0}")]
    Version(String),

    #[error("Failed to parse JSON: {0}")]
    Json(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Checksum verification failed")]
    ChecksumMismatch,

    #[error("No suitable release asset found for this platform")]
    NoAssetFound,

    #[error("Invalid release download URL: {0}")]
    InvalidDownloadUrl(String),

    #[error("Self-update is disabled because cterm is managed by a package manager")]
    SelfUpdateDisabled,

    #[error("Unsupported update platform: {os}/{arch}")]
    UnsupportedPlatform { os: String, arch: String },

    #[error("Release API rate limit exceeded")]
    RateLimited,

    #[error("Release not found")]
    NotFound,
}

/// Returns `true` if `path` resides under `/nix/store`.
fn is_nix_store_path(path: &Path) -> bool {
    path.starts_with("/nix/store")
}

/// Returns `true` if the current user can write to `dir`.
fn dir_is_writable_by_user(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if !dir.is_dir() {
            return false;
        }
        let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        if !dir.is_dir() {
            return false;
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let probe = dir.join(format!(".cterm-write-probe-{}-{nonce}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}

/// Returns `true` when the executable at `exe` appears to be owned by a package
/// manager: located under `/nix/store` (directly or after resolving symlinks),
/// or inside a directory the current user cannot write to.
pub fn is_package_managed_path(exe: &Path) -> bool {
    if is_nix_store_path(exe) {
        return true;
    }
    let resolved = match std::fs::canonicalize(exe) {
        Ok(path) => path,
        Err(_) => {
            if let Ok(target) = std::fs::read_link(exe) {
                let target = if target.is_absolute() {
                    target
                } else {
                    exe.parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or(target)
                };
                if is_nix_store_path(&target) {
                    return true;
                }
                target
            } else {
                exe.to_path_buf()
            }
        }
    };
    if is_nix_store_path(&resolved) {
        return true;
    }
    let Some(parent) = resolved.parent() else {
        return true;
    };
    if !dir_is_writable_by_user(parent) {
        return true;
    }
    if let Some(raw_parent) = exe.parent() {
        if raw_parent != parent && !dir_is_writable_by_user(raw_parent) {
            return true;
        }
    }
    false
}

/// Cached check for whether the currently running binary is owned by a package
/// manager. Fails closed (`true`) if the executable path cannot be determined.
pub fn is_package_managed() -> bool {
    static MANAGED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MANAGED.get_or_init(|| {
        std::env::current_exe()
            .map(|p| is_package_managed_path(&p))
            .unwrap_or(true)
    })
}

/// Returns `true` when the self-updater may run for the current executable.
pub fn self_update_enabled() -> bool {
    !is_package_managed()
}

/// Information about an available update
#[derive(Debug, Clone)]
pub struct UpdateInfo {
    /// Version string (e.g., "1.2.3")
    pub version: String,
    /// Parsed semantic version
    pub semver: Version,
    /// URL to download the binary
    pub download_url: String,
    /// Exact release asset selected for this platform
    pub asset_name: String,
    /// URL to download the SHA256 checksum file (if available)
    pub checksum_url: Option<String>,
    /// Size of the download in bytes
    pub size: u64,
    /// Release notes / changelog
    pub release_notes: String,
    /// Release name/title
    pub name: String,
    /// Whether this is a prerelease
    pub prerelease: bool,
}

/// Update checker for Forgejo releases
pub struct Updater {
    /// Repository in "owner/repo" format
    repo: String,
    /// Current version of the application
    current_version: Version,
    /// User-Agent string sent with every request
    user_agent: String,
}

impl Updater {
    /// Create a new updater
    ///
    /// # Arguments
    /// * `repo` - Repository in "owner/repo" format
    /// * `current_version` - Current version string
    pub fn new(repo: &str, current_version: &str) -> Result<Self, UpdateError> {
        let version =
            Version::parse(current_version).map_err(|e| UpdateError::Version(e.to_string()))?;

        Ok(Self {
            repo: repo.to_string(),
            current_version: version,
            user_agent: format!("cterm/{}", current_version),
        })
    }

    /// Build a GET request carrying our User-Agent header.
    fn get(&self, url: &str) -> Result<rsurl::Request, UpdateError> {
        Ok(rsurl::Request::get(url)?.header("User-Agent", &self.user_agent))
    }

    /// Forgejo releases list API URL for this repository. The response is a
    /// JSON array of release objects (`tag_name`, `draft`, `prerelease`,
    /// `assets[].browser_download_url`). We fetch the list instead of
    /// `/releases/latest` because patch releases may carry `linux-x86_64` only.
    pub fn releases_url(&self) -> String {
        format!(
            "https://{CTERM_FORGE_HOST}/api/v1/repos/{}/releases?draft=false&pre-release=false&limit=50",
            self.repo
        )
    }

    /// Web URL of the releases page for this repository.
    pub fn releases_page_url(&self) -> String {
        format!("https://{CTERM_FORGE_HOST}/{}/releases", self.repo)
    }

    /// Check for available updates.
    ///
    /// Returns `Some(UpdateInfo)` for the newest published release that carries
    /// an archive for the current platform, or `None` if already up to date (or
    /// no newer release provides an asset for this platform).
    pub fn check_for_update(&self) -> Result<Option<UpdateInfo>, UpdateError> {
        if is_package_managed() {
            return Err(UpdateError::SelfUpdateDisabled);
        }

        let url = self.releases_url();

        let response = self
            .get(&url)?
            .header("Accept", "application/json")
            .send()?;

        if response.status == 404 {
            return Err(UpdateError::NotFound);
        }

        if response.status == 403 {
            // Check if it's rate limiting
            if response
                .header("X-RateLimit-Remaining")
                .map(|v| v == "0")
                .unwrap_or(false)
            {
                return Err(UpdateError::RateLimited);
            }
        }

        if response.status >= 400 {
            return Err(UpdateError::Http(rsurl::Error::Status {
                code: response.status,
                reason: String::new(),
            }));
        }

        let releases: Vec<Value> =
            serde_json::from_slice(&response.body).map_err(|e| UpdateError::Json(e.to_string()))?;

        self.parse_releases(&releases)
    }

    /// Select the newest suitable release from a Forgejo releases list.
    fn parse_releases(&self, releases: &[Value]) -> Result<Option<UpdateInfo>, UpdateError> {
        self.parse_releases_for_target(releases, std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Select the newest release containing an asset for an explicit platform
    /// target. Patch releases may publish `linux-x86_64` only, so newer
    /// releases without an asset for `(target_os, target_arch)` are skipped.
    fn parse_releases_for_target(
        &self,
        releases: &[Value],
        target_os: &str,
        target_arch: &str,
    ) -> Result<Option<UpdateInfo>, UpdateError> {
        let supported = Self::client_asset_name_for("0.0.0", target_os, target_arch).is_some();
        let mut saw_newer_release = false;
        let mut best: Option<UpdateInfo> = None;

        for release in releases {
            if release["draft"].as_bool().unwrap_or(false)
                || release["prerelease"].as_bool().unwrap_or(false)
            {
                continue;
            }

            let Some(tag_name) = release["tag_name"].as_str() else {
                continue;
            };
            let Some(version_str) = tag_name.strip_prefix('v') else {
                continue;
            };
            let Ok(version) = Version::parse(version_str) else {
                continue;
            };
            if !version.pre.is_empty() || !version.build.is_empty() {
                continue;
            }

            if version <= self.current_version {
                continue;
            }

            saw_newer_release = true;

            if !supported {
                continue;
            }

            let asset_name =
                Self::client_asset_name_for(version_str, target_os, target_arch).unwrap();
            let Ok((download_url, size)) = Self::find_asset(release, &asset_name) else {
                continue;
            };

            let Some(checksum_url) = Self::find_checksum_asset(release) else {
                continue;
            };
            let release_notes = release["body"].as_str().unwrap_or("").to_string();
            let name = release["name"].as_str().unwrap_or(tag_name).to_string();
            let prerelease = release["prerelease"].as_bool().unwrap_or(false);

            let candidate = UpdateInfo {
                version: version_str.to_string(),
                semver: version,
                download_url,
                asset_name,
                checksum_url: Some(checksum_url),
                size,
                release_notes,
                name,
                prerelease,
            };

            if best
                .as_ref()
                .is_none_or(|current| candidate.semver > current.semver)
            {
                best = Some(candidate);
            }
        }

        if !supported {
            return if saw_newer_release {
                Err(UpdateError::UnsupportedPlatform {
                    os: target_os.to_string(),
                    arch: target_arch.to_string(),
                })
            } else {
                Ok(None)
            };
        }

        Ok(best)
    }

    /// Validate that a release download URL uses HTTPS on one of the two names of our forge.
    pub fn validate_download_url(url: &str) -> Result<(), UpdateError> {
        let invalid = || UpdateError::InvalidDownloadUrl(url.to_string());
        let rest = url.strip_prefix("https://").ok_or_else(invalid)?;
        let slash = rest.find('/').ok_or_else(invalid)?;
        let (host, path) = rest.split_at(slash);
        if ![CTERM_FORGE_HOST, CTERM_FORGE_DOWNLOAD_HOST]
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed))
        {
            return Err(invalid());
        }
        if !path.starts_with('/') || path.len() <= 1 || path.starts_with("//") {
            return Err(UpdateError::InvalidDownloadUrl(url.to_string()));
        }
        if url.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'\\') {
            return Err(UpdateError::InvalidDownloadUrl(url.to_string()));
        }
        Ok(())
    }

    /// Find the appropriate release asset for the current platform
    fn find_asset(release: &Value, expected_name: &str) -> Result<(String, u64), UpdateError> {
        let assets = release["assets"]
            .as_array()
            .ok_or(UpdateError::NoAssetFound)?;

        for asset in assets {
            let name = asset["name"].as_str().unwrap_or("");

            if name == expected_name {
                let url = asset["browser_download_url"]
                    .as_str()
                    .ok_or(UpdateError::NoAssetFound)?
                    .to_string();
                Self::validate_download_url(&url)?;

                let size = asset["size"].as_u64().unwrap_or(0);

                return Ok((url, size));
            }
        }

        Err(UpdateError::NoAssetFound)
    }

    /// Find the release's single `SHA256SUMS` asset if present.
    fn find_checksum_asset(release: &Value) -> Option<String> {
        let assets = release["assets"].as_array()?;

        for asset in assets {
            if asset["name"].as_str() == Some("SHA256SUMS") {
                return asset["browser_download_url"]
                    .as_str()
                    .filter(|url| Self::validate_download_url(url).is_ok())
                    .map(|s| s.to_string());
            }
        }

        None
    }

    /// Exact client archive name published for a release version and target.
    fn client_asset_name_for(version: &str, target_os: &str, target_arch: &str) -> Option<String> {
        match (target_os, target_arch) {
            ("linux", "x86_64") => Some(format!("cterm-v{version}-linux-x86_64.tar.gz")),
            ("linux", "aarch64") => Some(format!("cterm-v{version}-linux-arm64.tar.gz")),
            ("macos", "aarch64") => Some(format!("cterm-v{version}-macos-arm64.tar.gz")),
            ("macos", "x86_64") => Some(format!("cterm-v{version}-macos-x86_64.tar.gz")),
            ("windows", "x86_64") => Some(format!("cterm-v{version}-windows-x86_64.zip")),
            _ => None,
        }
    }

    fn client_asset_name(version: &str) -> Result<String, UpdateError> {
        Self::client_asset_name_for(version, std::env::consts::OS, std::env::consts::ARCH)
            .ok_or_else(|| UpdateError::UnsupportedPlatform {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
            })
    }

    /// Download the update to a temporary file
    ///
    /// # Arguments
    /// * `info` - Update information from `check_for_update`
    /// * `on_progress` - Callback for progress updates (bytes_downloaded, total_bytes)
    ///
    /// # Returns
    /// Path to the downloaded file
    pub fn download<F>(&self, info: &UpdateInfo, mut on_progress: F) -> Result<PathBuf, UpdateError>
    where
        F: FnMut(u64, u64),
    {
        if is_package_managed() {
            return Err(UpdateError::SelfUpdateDisabled);
        }

        let expected_asset = Self::client_asset_name(&info.version)?;
        if info.asset_name != expected_asset {
            return Err(UpdateError::NoAssetFound);
        }
        Self::validate_download_url(&info.download_url)?;

        // `send_reader` yields a `Read` over the raw (undecoded) body and exposes
        // the response head immediately, so we can read `content-length` before
        // streaming the bytes to disk.
        let mut reader = self.get(&info.download_url)?.send_reader()?;

        if reader.status() >= 400 {
            return Err(UpdateError::Http(rsurl::Error::Status {
                code: reader.status(),
                reason: String::new(),
            }));
        }

        let total_size = reader
            .header("content-length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(info.size);

        // Preserve the archive suffix so installers can select the correct
        // extraction path without trusting the download URL.
        let temp_dir = std::env::temp_dir();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let file_name = format!(
            "cterm-update-{}-{nonce}-{}",
            std::process::id(),
            info.asset_name
        );
        let file_path = temp_dir.join(&file_name);

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)?;
        let mut downloaded: u64 = 0;

        // Stream the download
        let mut buf = [0u8; 65536];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            downloaded += n as u64;
            on_progress(downloaded, total_size);
        }

        file.flush()?;

        Ok(file_path)
    }

    /// Extract a Linux client release and return the actual UI binary.
    ///
    /// The daemon and isolated plugin host remain next to the UI binary so the
    /// relaunched process can resolve matching release components before
    /// consulting `PATH`.
    #[cfg(target_os = "linux")]
    pub fn prepare_linux_update(
        archive_path: &Path,
        info: &UpdateInfo,
    ) -> Result<PathBuf, UpdateError> {
        let expected_asset = Self::client_asset_name(&info.version)?;
        if info.asset_name != expected_asset {
            return Err(UpdateError::NoAssetFound);
        }
        Self::prepare_linux_update_for_asset(archive_path, &info.asset_name)
    }

    #[cfg(any(target_os = "linux", test))]
    fn prepare_linux_update_for_asset(
        archive_path: &Path,
        asset_name: &str,
    ) -> Result<PathBuf, UpdateError> {
        let bundle_name = asset_name.strip_suffix(".tar.gz").ok_or_else(|| {
            UpdateError::Json(format!(
                "Linux update asset is not a tar.gz archive: {asset_name}"
            ))
        })?;
        let extracted_dir = Self::extract_archive(archive_path)?;
        let bundle_dir = extracted_dir.join(bundle_name);
        let cterm = bundle_dir.join("cterm");
        let ctermd = bundle_dir.join("ctermd");
        let plugin_host = bundle_dir.join("cterm-plugin-host");

        Self::require_regular_file(&cterm, "cterm")?;
        Self::require_regular_file(&ctermd, "ctermd")?;
        Self::require_regular_file(&plugin_host, "cterm-plugin-host")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for binary in [&cterm, &ctermd, &plugin_host] {
                let mut permissions = std::fs::metadata(binary)?.permissions();
                permissions.set_mode(permissions.mode() | 0o700);
                std::fs::set_permissions(binary, permissions)?;
            }
        }

        Ok(cterm)
    }

    #[cfg(any(target_os = "linux", test))]
    fn require_regular_file(path: &Path, name: &str) -> Result<(), UpdateError> {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| {
            UpdateError::Io(std::io::Error::new(
                error.kind(),
                format!(
                    "{name} missing from update archive at {}: {error}",
                    path.display()
                ),
            ))
        })?;
        if !metadata.file_type().is_file() {
            return Err(UpdateError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{name} in update archive is not a regular file"),
            )));
        }
        Ok(())
    }

    /// Extract a downloaded tar.gz archive
    ///
    /// # Arguments
    /// * `archive_path` - Path to the downloaded tar.gz file
    ///
    /// # Returns
    /// Path to the extracted directory
    pub fn extract_archive(archive_path: &Path) -> Result<PathBuf, UpdateError> {
        use flate2::read::GzDecoder;
        use std::fs::File;
        use tar::Archive;

        let file = File::open(archive_path)?;
        let decoder = GzDecoder::new(file);
        let mut archive = Archive::new(decoder);

        // Extract to a temp directory next to the archive
        let extract_dir = archive_path.with_extension("extracted");
        if extract_dir.exists() {
            std::fs::remove_dir_all(&extract_dir)?;
        }
        std::fs::create_dir_all(&extract_dir)?;

        archive.unpack(&extract_dir)?;

        Ok(extract_dir)
    }

    /// Install the update on macOS by replacing the app bundle
    ///
    /// # Arguments
    /// * `extracted_dir` - Path to the extracted update directory containing cterm.app
    ///
    /// # Returns
    /// Path to the installed app bundle's binary
    #[cfg(target_os = "macos")]
    pub fn install_macos_update(extracted_dir: &Path) -> Result<PathBuf, UpdateError> {
        let new_app = extracted_dir.join("cterm.app");
        if !new_app.exists() {
            return Err(UpdateError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cterm.app not found in extracted archive",
            )));
        }

        // Get the current app bundle location
        let current_exe = std::env::current_exe()?;

        // Check if we're running from an app bundle
        // The path would be like: /Applications/cterm.app/Contents/MacOS/cterm
        let current_app = if let Some(macos_dir) = current_exe.parent() {
            if macos_dir.ends_with("MacOS") {
                if let Some(contents_dir) = macos_dir.parent() {
                    if contents_dir.ends_with("Contents") {
                        contents_dir.parent().map(|p| p.to_path_buf())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let target_app = match current_app {
            Some(app) => app,
            None => {
                // Not running from an app bundle, install to /Applications
                PathBuf::from("/Applications/cterm.app")
            }
        };

        log::info!(
            "Installing update: {} -> {}",
            new_app.display(),
            target_app.display()
        );

        // Remove old app bundle if it exists
        if target_app.exists() {
            // Move to trash or backup instead of deleting
            let backup_path = target_app.with_extension("app.backup");
            if backup_path.exists() {
                // Check that backup path is not a symlink to prevent symlink attacks
                let meta = std::fs::symlink_metadata(&backup_path)?;
                if meta.is_symlink() {
                    std::fs::remove_file(&backup_path)?;
                } else {
                    std::fs::remove_dir_all(&backup_path)?;
                }
            }
            std::fs::rename(&target_app, &backup_path)?;
        }

        // Move new app bundle into place
        std::fs::rename(&new_app, &target_app)?;

        // Return path to the new binary
        let new_binary = target_app.join("Contents/MacOS/cterm");
        Ok(new_binary)
    }

    /// Extract the expected lowercase SHA-256 hex digest for `asset_name` from
    /// a release's `SHA256SUMS` file.
    pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Result<String, UpdateError> {
        let mut found: Option<String> = None;

        for raw_line in contents.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            let Some((hash, rest)) = line.split_once(|c: char| c.is_ascii_whitespace()) else {
                continue;
            };
            let filename = rest
                .trim_start()
                .strip_prefix('*')
                .unwrap_or(rest.trim_start());
            let filename = filename.strip_prefix("./").unwrap_or(filename);
            if filename != asset_name {
                continue;
            }
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(UpdateError::Json(format!(
                    "Invalid SHA-256 checksum for {asset_name} in SHA256SUMS"
                )));
            }
            let lower = hash.to_ascii_lowercase();
            if let Some(prev) = &found {
                if prev != &lower {
                    return Err(UpdateError::Json(format!(
                        "Conflicting SHA-256 entries for {asset_name} in SHA256SUMS"
                    )));
                }
            } else {
                found = Some(lower);
            }
        }

        found.ok_or_else(|| {
            UpdateError::Json(format!("Checksum for {asset_name} not found in SHA256SUMS"))
        })
    }

    /// Verify `file_path` against the entry for `asset_name` inside `sha256sums`.
    pub fn verify_with_sha256sums(
        file_path: &Path,
        asset_name: &str,
        sha256sums: &str,
    ) -> Result<bool, UpdateError> {
        let expected_hash = Self::parse_sha256sums(sha256sums, asset_name)?;
        if Self::verify_hash(file_path, &expected_hash)? {
            Ok(true)
        } else {
            Err(UpdateError::ChecksumMismatch)
        }
    }

    /// Verify the downloaded file against the release's `SHA256SUMS` file.
    ///
    /// # Arguments
    /// * `file_path` - Path to the downloaded file
    /// * `info` - Update information containing the `SHA256SUMS` URL
    ///
    /// # Returns
    /// `Ok(true)` if verification passed, `Err` if `SHA256SUMS` is missing,
    /// lacks an entry for the asset, or the digest does not match.
    pub fn verify(&self, file_path: &Path, info: &UpdateInfo) -> Result<bool, UpdateError> {
        let checksum_url = info
            .checksum_url
            .as_deref()
            .ok_or_else(|| UpdateError::Json("Release is missing SHA256SUMS".to_string()))?;
        Self::validate_download_url(checksum_url)?;

        let response = self.get(checksum_url)?.send()?;

        if response.status >= 400 {
            return Err(UpdateError::Http(rsurl::Error::Status {
                code: response.status,
                reason: String::new(),
            }));
        }

        let checksum_text = response.text()?;
        Self::verify_with_sha256sums(file_path, &info.asset_name, &checksum_text)
    }

    /// Verify a file against an expected SHA256 hash
    pub fn verify_hash(file_path: &Path, expected_hash: &str) -> Result<bool, UpdateError> {
        let file_data = std::fs::read(file_path)?;
        let mut hasher = Sha256::new();
        hasher.update(&file_data);
        let actual_hash = crate::transfer_bypass::hex_lower(&hasher.finalize());

        Ok(actual_hash.to_lowercase() == expected_hash.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RELEASE_VERSION: &str = "0.0.20";
    const RELEASE_TARGETS: [(&str, &str, &str); 5] = [
        ("linux", "x86_64", "cterm-v0.0.20-linux-x86_64.tar.gz"),
        ("linux", "aarch64", "cterm-v0.0.20-linux-arm64.tar.gz"),
        ("macos", "aarch64", "cterm-v0.0.20-macos-arm64.tar.gz"),
        ("macos", "x86_64", "cterm-v0.0.20-macos-x86_64.tar.gz"),
        ("windows", "x86_64", "cterm-v0.0.20-windows-x86_64.zip"),
    ];

    fn synthetic_release(version: &str, client_assets: &[&str], include_sums: bool) -> Value {
        let mut assets = Vec::new();
        for client_asset in client_assets {
            let daemon_asset = client_asset.replacen("cterm-", "ctermd-", 1);
            assets.push(json!({
                "name": daemon_asset,
                "browser_download_url": format!("https://{CTERM_FORGE_HOST}/v{version}/{daemon_asset}"),
                "size": 11
            }));
            assets.push(json!({
                "name": client_asset,
                "browser_download_url": format!("https://{CTERM_FORGE_HOST}/v{version}/{client_asset}"),
                "size": 42
            }));
        }
        if include_sums {
            assets.push(json!({
                "name": "SHA256SUMS",
                "browser_download_url": format!("https://{CTERM_FORGE_HOST}/v{version}/SHA256SUMS"),
                "size": 128
            }));
        }

        json!({
            "tag_name": format!("v{version}"),
            "name": format!("cterm {version}"),
            "body": "release notes",
            "draft": false,
            "prerelease": false,
            "assets": assets
        })
    }

    #[test]
    fn accepts_the_download_urls_the_forge_really_returns() {
        // As answered by the forge's release API, asked through git.corbet.ch.
        let url = "https://forge.corbet.ch/corbet-fsl/cterm/releases/download/v0.1.0/SHA256SUMS";
        assert!(Updater::validate_download_url(url).is_ok());
        assert!(Updater::validate_download_url("https://forge.corbet.ch.example/a").is_err());
    }

    #[test]
    fn exact_client_assets_are_selected_for_every_release_target() {
        let updater = Updater::new("example/cterm", "0.0.19").unwrap();

        for (target_os, target_arch, expected_asset) in RELEASE_TARGETS {
            assert_eq!(
                Updater::client_asset_name_for(RELEASE_VERSION, target_os, target_arch).as_deref(),
                Some(expected_asset)
            );
            let release = synthetic_release(RELEASE_VERSION, &[expected_asset], true);
            let info = updater
                .parse_releases_for_target(&[release], target_os, target_arch)
                .unwrap()
                .unwrap();
            assert_eq!(info.asset_name, expected_asset);
            assert!(!info.asset_name.contains("universal"));
            assert_eq!(
                info.download_url,
                format!("https://{CTERM_FORGE_HOST}/v{RELEASE_VERSION}/{expected_asset}")
            );
            assert_eq!(
                info.checksum_url.as_deref(),
                Some(format!("https://{CTERM_FORGE_HOST}/v0.0.20/SHA256SUMS").as_str())
            );
            assert_eq!(info.size, 42);
        }
    }

    #[test]
    fn patch_release_with_linux_x86_64_only_falls_back_to_newest_matching_release() {
        let patch = synthetic_release("0.1.1", &["cterm-v0.1.1-linux-x86_64.tar.gz"], true);
        let full = synthetic_release(
            "0.1.0",
            &[
                "cterm-v0.1.0-linux-x86_64.tar.gz",
                "cterm-v0.1.0-linux-arm64.tar.gz",
                "cterm-v0.1.0-macos-arm64.tar.gz",
                "cterm-v0.1.0-macos-x86_64.tar.gz",
                "cterm-v0.1.0-windows-x86_64.zip",
            ],
            true,
        );
        let mut draft = synthetic_release("9.9.9", &["cterm-v9.9.9-macos-arm64.tar.gz"], true);
        draft["draft"] = json!(true);
        let mut prerelease = synthetic_release("2.0.0", &["cterm-v2.0.0-macos-arm64.tar.gz"], true);
        prerelease["prerelease"] = json!(true);

        let releases = vec![draft, prerelease, patch, full];
        let updater = Updater::new("example/cterm", "0.0.20").unwrap();

        let linux = updater
            .parse_releases_for_target(&releases, "linux", "x86_64")
            .unwrap()
            .unwrap();
        assert_eq!(linux.version, "0.1.1");
        assert_eq!(linux.asset_name, "cterm-v0.1.1-linux-x86_64.tar.gz");

        for (os, arch, expected) in [
            ("linux", "aarch64", "cterm-v0.1.0-linux-arm64.tar.gz"),
            ("macos", "aarch64", "cterm-v0.1.0-macos-arm64.tar.gz"),
            ("macos", "x86_64", "cterm-v0.1.0-macos-x86_64.tar.gz"),
            ("windows", "x86_64", "cterm-v0.1.0-windows-x86_64.zip"),
        ] {
            let info = updater
                .parse_releases_for_target(&releases, os, arch)
                .unwrap()
                .unwrap();
            assert_eq!(info.version, "0.1.0");
            assert_eq!(info.asset_name, expected);
        }

        let already_current_macos = Updater::new("example/cterm", "0.1.0").unwrap();
        assert!(already_current_macos
            .parse_releases_for_target(&releases, "macos", "aarch64")
            .unwrap()
            .is_none());
    }

    #[test]
    fn releases_list_picks_highest_semver_regardless_of_api_order() {
        let older = synthetic_release("0.2.0", &["cterm-v0.2.0-linux-x86_64.tar.gz"], true);
        let newer = synthetic_release("0.10.0", &["cterm-v0.10.0-linux-x86_64.tar.gz"], true);
        let updater = Updater::new("example/cterm", "0.1.0").unwrap();

        let info = updater
            .parse_releases_for_target(&[older, newer], "linux", "x86_64")
            .unwrap()
            .unwrap();
        assert_eq!(info.version, "0.10.0");
        assert_eq!(info.asset_name, "cterm-v0.10.0-linux-x86_64.tar.gz");
    }

    #[test]
    fn daemon_assets_never_satisfy_the_client_update_contract() {
        let updater = Updater::new("example/cterm", "0.0.19").unwrap();

        for (target_os, target_arch, expected_asset) in RELEASE_TARGETS {
            let daemon_asset = expected_asset.replacen("cterm-", "ctermd-", 1);
            let release = json!({
                "tag_name": format!("v{RELEASE_VERSION}"),
                "name": format!("cterm {RELEASE_VERSION}"),
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": daemon_asset,
                        "browser_download_url": format!("https://{CTERM_FORGE_HOST}/daemon"),
                        "size": 11
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("https://{CTERM_FORGE_HOST}/SHA256SUMS"),
                        "size": 64
                    }
                ]
            });
            assert!(updater
                .parse_releases_for_target(&[release], target_os, target_arch)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn unsupported_release_targets_fail_explicitly() {
        let updater = Updater::new("example/cterm", "0.0.19").unwrap();
        let release = synthetic_release(
            RELEASE_VERSION,
            &["cterm-v0.0.20-freebsd-x86_64.tar.gz"],
            true,
        );
        assert!(matches!(
            updater.parse_releases_for_target(&[release], "freebsd", "x86_64"),
            Err(UpdateError::UnsupportedPlatform { .. })
        ));
    }

    #[test]
    fn unsupported_release_targets_can_still_report_the_current_version() {
        let updater = Updater::new("example/cterm", RELEASE_VERSION).unwrap();
        let release = synthetic_release(
            RELEASE_VERSION,
            &["cterm-v0.0.20-freebsd-x86_64.tar.gz"],
            true,
        );
        assert!(updater
            .parse_releases_for_target(&[release], "freebsd", "x86_64")
            .unwrap()
            .is_none());
    }

    #[test]
    fn forgejo_releases_shape_parses_and_uses_sha256sums() {
        let releases = vec![json!({
            "tag_name": "v0.0.21",
            "name": "cterm 0.0.21",
            "body": "notes",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "cterm-v0.0.21-linux-x86_64.tar.gz",
                    "browser_download_url": format!("https://{CTERM_FORGE_HOST}/corbet-fsl/cterm/releases/download/v0.0.21/cterm-v0.0.21-linux-x86_64.tar.gz"),
                    "size": 100
                },
                {
                    "name": "cterm-v0.0.21-linux-x86_64.tar.gz.sha256",
                    "browser_download_url": format!("https://{CTERM_FORGE_HOST}/corbet-fsl/cterm/releases/download/v0.0.21/cterm-v0.0.21-linux-x86_64.tar.gz.sha256"),
                    "size": 65
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": format!("https://{CTERM_FORGE_HOST}/corbet-fsl/cterm/releases/download/v0.0.21/SHA256SUMS"),
                    "size": 180
                }
            ]
        })];
        let updater = Updater::new(CTERM_REPOSITORY, "0.0.20").unwrap();
        let info = updater
            .parse_releases_for_target(&releases, "linux", "x86_64")
            .unwrap()
            .unwrap();
        assert_eq!(info.version, "0.0.21");
        assert_eq!(info.asset_name, "cterm-v0.0.21-linux-x86_64.tar.gz");
        assert_eq!(
            info.checksum_url.as_deref(),
            Some(
                format!(
                    "https://{CTERM_FORGE_HOST}/corbet-fsl/cterm/releases/download/v0.0.21/SHA256SUMS"
                )
                .as_str()
            )
        );
        assert_eq!(info.size, 100);
        assert_eq!(
            updater.releases_url(),
            "https://git.corbet.ch/api/v1/repos/corbet-fsl/cterm/releases?draft=false&pre-release=false&limit=50"
        );
        assert_eq!(
            updater.releases_page_url(),
            "https://git.corbet.ch/corbet-fsl/cterm/releases"
        );
    }

    #[test]
    fn sha256sums_parsing_and_verification() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("cterm-v0.1.0-linux-x86_64.tar.gz");
        std::fs::write(&file_path, b"test content").unwrap();
        let good = "6ae8a75555209fd6c44157c0aed8016e763ff435a19cf186f76863140143ff72";
        let other = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let sums = format!(
            "{other}  ctermd-v0.1.0-linux-x86_64.tar.gz\n\
             {}  cterm-v0.1.0-linux-x86_64.tar.gz\n",
            good.to_ascii_uppercase()
        );
        assert!(Updater::verify_with_sha256sums(
            &file_path,
            "cterm-v0.1.0-linux-x86_64.tar.gz",
            &sums
        )
        .unwrap());

        let binary_mode = format!("{good} *./cterm-v0.1.0-linux-x86_64.tar.gz\r\n");
        assert!(Updater::verify_with_sha256sums(
            &file_path,
            "cterm-v0.1.0-linux-x86_64.tar.gz",
            &binary_mode
        )
        .unwrap());

        let wrong_sums = format!("{other}  cterm-v0.1.0-linux-x86_64.tar.gz\n");
        assert!(matches!(
            Updater::verify_with_sha256sums(
                &file_path,
                "cterm-v0.1.0-linux-x86_64.tar.gz",
                &wrong_sums
            ),
            Err(UpdateError::ChecksumMismatch)
        ));

        assert!(Updater::parse_sha256sums(&sums, "cterm-v0.1.0-macos-arm64.tar.gz").is_err());
        assert!(Updater::parse_sha256sums(
            "notahash  cterm-v0.1.0-linux-x86_64.tar.gz\n",
            "cterm-v0.1.0-linux-x86_64.tar.gz"
        )
        .is_err());
    }

    #[test]
    fn package_managed_detection_handles_nix_store_and_dir_permissions() {
        assert!(is_package_managed_path(Path::new(
            "/nix/store/00000000000000000000000000000000-cterm-0.1.0/bin/cterm"
        )));

        let temp_dir = tempfile::tempdir().unwrap();
        let writable_exe = temp_dir.path().join("cterm");
        std::fs::write(&writable_exe, b"bin").unwrap();
        assert!(!is_package_managed_path(&writable_exe));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let link_in_writable = temp_dir.path().join("cterm-nix-link");
            symlink(
                "/nix/store/00000000000000000000000000000000-cterm-0.1.0/bin/cterm",
                &link_in_writable,
            )
            .unwrap();
            assert!(is_package_managed_path(&link_in_writable));

            // Only assert non-writable directory when not running as root.
            if unsafe { libc::geteuid() } != 0 {
                let ro_dir = temp_dir.path().join("ro-bin");
                std::fs::create_dir(&ro_dir).unwrap();
                let ro_exe = ro_dir.join("cterm");
                std::fs::write(&ro_exe, b"bin").unwrap();
                std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
                let managed = is_package_managed_path(&ro_exe);
                std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert!(managed);
            }
        }
    }

    #[test]
    fn test_version_comparison() {
        let v1 = Version::parse("1.0.0").unwrap();
        let v2 = Version::parse("1.0.1").unwrap();
        let v3 = Version::parse("2.0.0").unwrap();

        assert!(v2 > v1);
        assert!(v3 > v2);
        assert!(v3 > v1);
    }

    #[test]
    fn test_verify_hash() {
        use std::io::Write;

        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test_hash_file");
        let mut file = std::fs::File::create(&file_path).unwrap();
        file.write_all(b"test content").unwrap();
        file.flush().unwrap();

        // Known SHA256 of "test content"
        let expected_hash = "6ae8a75555209fd6c44157c0aed8016e763ff435a19cf186f76863140143ff72";

        let result = Updater::verify_hash(&file_path, expected_hash).unwrap();
        assert!(result);

        // Wrong hash should return false
        let result = Updater::verify_hash(&file_path, "wronghash").unwrap();
        assert!(!result);
    }

    #[derive(Clone, Copy)]
    enum PluginHostArchiveEntry {
        Regular,
        Missing,
        Directory,
    }

    const LINUX_BUNDLE: &str = "cterm-v0.0.20-linux-x86_64";
    const LINUX_ARCHIVE: &str = "cterm-v0.0.20-linux-x86_64.tar.gz";

    fn write_linux_update_archive(
        path: &Path,
        include_daemon: bool,
        plugin_host: PluginHostArchiveEntry,
    ) {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use tar::{Builder, EntryType, Header};

        fn append(builder: &mut Builder<GzEncoder<std::fs::File>>, path: &str, contents: &[u8]) {
            let mut header = Header::new_gnu();
            header.set_mode(0o600);
            header.set_size(contents.len() as u64);
            header.set_cksum();
            builder.append_data(&mut header, path, contents).unwrap();
        }

        fn append_directory(builder: &mut Builder<GzEncoder<std::fs::File>>, path: &str) {
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_data(&mut header, path, std::io::empty())
                .unwrap();
        }

        let file = std::fs::File::create(path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(encoder);
        append(
            &mut builder,
            &format!("{LINUX_BUNDLE}/cterm"),
            b"client binary",
        );
        if include_daemon {
            append(
                &mut builder,
                &format!("{LINUX_BUNDLE}/ctermd"),
                b"daemon binary",
            );
        }
        match plugin_host {
            PluginHostArchiveEntry::Regular => append(
                &mut builder,
                &format!("{LINUX_BUNDLE}/cterm-plugin-host"),
                b"plugin host binary",
            ),
            PluginHostArchiveEntry::Missing => {}
            PluginHostArchiveEntry::Directory => {
                append_directory(&mut builder, &format!("{LINUX_BUNDLE}/cterm-plugin-host"))
            }
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap();
    }

    #[test]
    fn linux_update_preparation_returns_all_release_binaries_with_executable_permissions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let archive = temp_dir.path().join(LINUX_ARCHIVE);
        write_linux_update_archive(&archive, true, PluginHostArchiveEntry::Regular);

        let binary = Updater::prepare_linux_update_for_asset(&archive, LINUX_ARCHIVE).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"client binary");
        assert_eq!(
            std::fs::read(binary.with_file_name("ctermd")).unwrap(),
            b"daemon binary"
        );
        assert_eq!(
            std::fs::read(binary.with_file_name("cterm-plugin-host")).unwrap(),
            b"plugin host binary"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                binary.clone(),
                binary.with_file_name("ctermd"),
                binary.with_file_name("cterm-plugin-host"),
            ] {
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o700,
                    0o700
                );
            }
        }
    }

    #[test]
    fn linux_update_preparation_rejects_archive_without_daemon() {
        let temp_dir = tempfile::tempdir().unwrap();
        let archive = temp_dir.path().join(LINUX_ARCHIVE);
        write_linux_update_archive(&archive, false, PluginHostArchiveEntry::Regular);

        let error = Updater::prepare_linux_update_for_asset(&archive, LINUX_ARCHIVE).unwrap_err();
        assert!(error.to_string().contains("ctermd missing"));
    }

    #[test]
    fn linux_update_preparation_rejects_archive_without_plugin_host() {
        let temp_dir = tempfile::tempdir().unwrap();
        let archive = temp_dir.path().join(LINUX_ARCHIVE);
        write_linux_update_archive(&archive, true, PluginHostArchiveEntry::Missing);

        let error = Updater::prepare_linux_update_for_asset(&archive, LINUX_ARCHIVE).unwrap_err();
        assert!(error.to_string().contains("cterm-plugin-host missing"));
    }

    #[test]
    fn rejects_insecure_and_off_host_download_urls() {
        let valid_archive = format!(
            "https://{CTERM_FORGE_HOST}/corbet-fsl/cterm/releases/download/v0.1.0/cterm-v0.1.0-linux-x86_64.tar.gz"
        );
        assert!(Updater::validate_download_url(&valid_archive).is_ok());
        assert!(Updater::validate_download_url(&format!(
            "https://{}/a",
            CTERM_FORGE_HOST.to_ascii_uppercase()
        ))
        .is_ok());

        for bad in [
            format!("http://{CTERM_FORGE_HOST}/a"),
            "https://example.invalid/a".to_string(),
            format!("https://{CTERM_FORGE_HOST}.example.invalid/a"),
            format!("https://{CTERM_FORGE_HOST}@example.invalid/a"),
            format!("https://user@{CTERM_FORGE_HOST}/a"),
            format!("https://{CTERM_FORGE_HOST}:8443/a"),
            format!("https://{CTERM_FORGE_HOST}\\@example.invalid/a"),
            format!("https://{CTERM_FORGE_HOST}"),
            format!("https://{CTERM_FORGE_HOST}/"),
            format!("https://{CTERM_FORGE_HOST}//example.invalid/a"),
            format!("https://{CTERM_FORGE_HOST}/a b"),
            format!("https://{CTERM_FORGE_HOST}/a\nb"),
        ] {
            assert!(
                matches!(
                    Updater::validate_download_url(&bad),
                    Err(UpdateError::InvalidDownloadUrl(_))
                ),
                "expected rejection for {bad:?}"
            );
        }

        let mut http_release =
            synthetic_release("0.3.0", &["cterm-v0.3.0-linux-x86_64.tar.gz"], true);
        http_release["assets"][1]["browser_download_url"] = json!(format!(
            "http://{CTERM_FORGE_HOST}/v0.3.0/cterm-v0.3.0-linux-x86_64.tar.gz"
        ));
        let mut off_host_release =
            synthetic_release("0.2.0", &["cterm-v0.2.0-linux-x86_64.tar.gz"], true);
        off_host_release["assets"][1]["browser_download_url"] =
            json!("https://example.invalid/v0.2.0/cterm-v0.2.0-linux-x86_64.tar.gz");
        let valid_release = synthetic_release("0.1.0", &["cterm-v0.1.0-linux-x86_64.tar.gz"], true);

        let updater = Updater::new(CTERM_REPOSITORY, "0.0.20").unwrap();
        let selected = updater
            .parse_releases_for_target(
                &[http_release, off_host_release, valid_release],
                "linux",
                "x86_64",
            )
            .unwrap()
            .unwrap();
        assert_eq!(selected.version, "0.1.0");

        let http_sum = json!({
            "assets": [{
                "name": "SHA256SUMS",
                "browser_download_url": format!("http://{CTERM_FORGE_HOST}/v0.1.0/SHA256SUMS")
            }]
        });
        assert!(Updater::find_checksum_asset(&http_sum).is_none());
        let off_host_sum = json!({
            "assets": [{
                "name": "SHA256SUMS",
                "browser_download_url": "https://example.invalid/v0.1.0/SHA256SUMS"
            }]
        });
        assert!(Updater::find_checksum_asset(&off_host_sum).is_none());

        let asset_name = Updater::client_asset_name("0.1.0").unwrap();
        for bad_url in [
            format!("http://{CTERM_FORGE_HOST}/v0.1.0/{asset_name}"),
            format!("https://example.invalid/v0.1.0/{asset_name}"),
        ] {
            let bad_info = UpdateInfo {
                version: "0.1.0".to_string(),
                semver: Version::parse("0.1.0").unwrap(),
                download_url: bad_url.clone(),
                asset_name: asset_name.clone(),
                checksum_url: Some(bad_url),
                size: 0,
                release_notes: String::new(),
                name: "bad".to_string(),
                prerelease: false,
            };
            assert!(matches!(
                updater.download(&bad_info, |_, _| {}),
                Err(UpdateError::InvalidDownloadUrl(_))
            ));
            assert!(matches!(
                updater.verify(Path::new("/nonexistent"), &bad_info),
                Err(UpdateError::InvalidDownloadUrl(_))
            ));
        }
    }

    #[test]
    fn skips_prerelease_build_unprefixed_and_unverifiable_releases() {
        let rc = synthetic_release(
            "0.3.0-rc.1",
            &["cterm-v0.3.0-rc.1-linux-x86_64.tar.gz"],
            true,
        );
        let build = synthetic_release(
            "0.3.0+build.1",
            &["cterm-v0.3.0+build.1-linux-x86_64.tar.gz"],
            true,
        );
        let mut unprefixed =
            synthetic_release("0.3.0", &["cterm-v0.3.0-linux-x86_64.tar.gz"], true);
        unprefixed["tag_name"] = json!("0.3.0");
        let missing_sums = synthetic_release("0.2.0", &["cterm-v0.2.0-linux-x86_64.tar.gz"], false);
        let mut bad_sums = synthetic_release("0.1.5", &["cterm-v0.1.5-linux-x86_64.tar.gz"], true);
        bad_sums["assets"][2]["browser_download_url"] =
            json!(format!("http://{CTERM_FORGE_HOST}/v0.1.5/SHA256SUMS"));
        let valid = synthetic_release("0.1.0", &["cterm-v0.1.0-linux-x86_64.tar.gz"], true);

        let updater = Updater::new(CTERM_REPOSITORY, "0.0.20").unwrap();
        let selected = updater
            .parse_releases_for_target(
                &[rc.clone(), build, unprefixed, missing_sums, bad_sums, valid],
                "linux",
                "x86_64",
            )
            .unwrap()
            .unwrap();
        assert_eq!(selected.version, "0.1.0");
        assert!(selected.checksum_url.is_some());

        // A prerelease tag with prerelease=false must not trigger UnsupportedPlatform either.
        assert!(updater
            .parse_releases_for_target(&[rc], "freebsd", "x86_64")
            .unwrap()
            .is_none());
    }

    #[test]
    fn linux_update_preparation_rejects_non_regular_plugin_host() {
        let temp_dir = tempfile::tempdir().unwrap();
        let archive = temp_dir.path().join(LINUX_ARCHIVE);
        write_linux_update_archive(&archive, true, PluginHostArchiveEntry::Directory);

        let error = Updater::prepare_linux_update_for_asset(&archive, LINUX_ARCHIVE).unwrap_err();
        assert!(error
            .to_string()
            .contains("cterm-plugin-host in update archive is not a regular file"));
    }
}
