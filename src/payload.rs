use crate::config::{Config, Engine};
use crate::error::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MARKER_FILE: &str = ".extracted";
const VERSION_FILE: &str = ".pg_version";
const CHECKSUMS_FILE: &str = "SHA256SUMS";
const RELEASES_URL: &str = "https://github.com/oonid/postg-rs/releases";

/// Environment variable overriding where archives are downloaded from.
/// Archives are fetched from `<url>/<archive name>`.
pub const DOWNLOAD_URL_ENV: &str = "POSTG_DOWNLOAD_URL";

pub fn is_extracted(config: &Config) -> bool {
    config.install_dir().join(MARKER_FILE).exists()
}

/// Rust-style target triple of this machine, as used in archive names.
pub fn target_triple() -> Result<&'static str> {
    let triple = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") if cfg!(target_env = "gnu") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") if cfg!(target_env = "gnu") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    };
    triple.ok_or_else(|| {
        Error::Extract(format!(
            "no prebuilt PostgreSQL binaries for this platform ({}-{}); supported: \
             x86_64/aarch64 Linux (glibc) and macOS. Pass an archive to extract_payload instead",
            std::env::consts::ARCH,
            std::env::consts::OS
        ))
    })
}

/// File name of the release archive for an engine, major version and target,
/// e.g. `postgresql-18-x86_64-unknown-linux-gnu.tar.gz`.
pub fn archive_name(engine: &Engine, pg_major: u32, target: &str) -> String {
    format!("{engine}-{pg_major}-{target}.tar.gz")
}

/// Base URLs to try, in order. `POSTG_DOWNLOAD_URL` replaces them all;
/// otherwise the GitHub release matching this crate's version is tried
/// first, then the latest release (e.g. for unreleased development builds).
pub fn download_base_urls() -> Vec<String> {
    match std::env::var(DOWNLOAD_URL_ENV) {
        Ok(url) if !url.trim().is_empty() => vec![url.trim().trim_end_matches('/').to_string()],
        _ => vec![
            format!("{RELEASES_URL}/download/v{}", env!("CARGO_PKG_VERSION")),
            format!("{RELEASES_URL}/latest/download"),
        ],
    }
}

pub async fn extract_payload(config: &Config, archive_path: Option<&Path>) -> Result<()> {
    let pg_major = config.resolve_pg_major()?;
    let install_dir = config.install_dir_for(pg_major);

    if install_dir.join(MARKER_FILE).exists() {
        tracing::debug!("payload already extracted to {}", install_dir.display());
        return Ok(());
    }

    let cache_dir = config.cache_dir.clone();
    fs::create_dir_all(&cache_dir).map_err(|e| {
        Error::Extract(format!(
            "failed to create cache dir {}: {e}",
            cache_dir.display()
        ))
    })?;

    let archive_path_opt = archive_path.map(|p| p.to_path_buf());
    let engine = config.engine.clone();

    tokio::task::spawn_blocking(move || {
        if install_dir.join(MARKER_FILE).exists() {
            return Ok(());
        }

        let (archive_path, downloaded) = match archive_path_opt {
            Some(path) => (path, false),
            None => {
                let file_name = archive_name(&engine, pg_major, target_triple()?);
                let local = cache_dir.join(&file_name);
                if local.exists() {
                    tracing::info!("Using cached postgres binary: {}", local.display());
                } else {
                    download_archive(&file_name, &local)?;
                }
                (local, true)
            }
        };

        let result = unpack_into(&archive_path, &cache_dir, &install_dir, pg_major);
        if result.is_err() && downloaded {
            // Don't keep reusing a cached archive that cannot be extracted
            let _ = fs::remove_file(&archive_path);
        }
        result
    })
    .await
    .map_err(|e| Error::Extract(format!("extraction task panicked: {e}")))?
}

/// Download `file_name` into `dest`, trying each base URL in turn. The file
/// is written to `<dest>.part` and only renamed once complete (and verified
/// against the release's SHA256SUMS when it has one), so an interrupted
/// download is never mistaken for a cached archive.
fn download_archive(file_name: &str, dest: &Path) -> Result<()> {
    let bases = download_base_urls();
    let mut not_found = Vec::new();

    for base in &bases {
        let url = format!("{base}/{file_name}");
        tracing::info!("Downloading postgres binary from {}", url);
        let mut response = reqwest::blocking::get(&url)
            .map_err(|e| Error::Extract(format!("failed to download {url}: {e}")))?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::warn!("{url} not found");
            not_found.push(url);
            continue;
        }
        if !response.status().is_success() {
            return Err(Error::Extract(format!(
                "failed to download {url}: HTTP {}",
                response.status()
            )));
        }

        let part = PathBuf::from(format!("{}.part", dest.display()));
        let digest = match write_response(&mut response, &part) {
            Ok(digest) => digest,
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
        };

        if let Some(expected) = expected_checksum(base, file_name) {
            if !digest.eq_ignore_ascii_case(&expected) {
                let _ = fs::remove_file(&part);
                return Err(Error::Extract(format!(
                    "checksum mismatch for {url}: expected {expected}, got {digest}"
                )));
            }
            tracing::info!("checksum verified for {file_name}");
        }

        fs::rename(&part, dest).map_err(|e| {
            Error::Extract(format!("failed to move {} to {}: {e}", part.display(), dest.display()))
        })?;
        tracing::info!("Download complete: {}", dest.display());
        return Ok(());
    }

    Err(Error::Extract(format!(
        "no prebuilt archive {file_name} found (tried: {}). This engine, PostgreSQL version \
         and platform combination may not be published; set {DOWNLOAD_URL_ENV} to use another source",
        not_found.join(", ")
    )))
}

/// Stream a response body to `path`, returning its SHA-256 as lowercase hex.
fn write_response(response: &mut reqwest::blocking::Response, path: &Path) -> Result<String> {
    let mut dest = fs::File::create(path)
        .map_err(|e| Error::Extract(format!("failed to create {}: {e}", path.display())))?;

    let pb = indicatif::ProgressBar::new(response.content_length().unwrap_or(0));
    pb.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})")
            .unwrap()
            .progress_chars("#>-"),
    );

    let mut hasher = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let n = response
            .read(&mut buf)
            .map_err(|e| Error::Extract(format!("failed to read from response: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dest.write_all(&buf[..n])
            .map_err(|e| Error::Extract(format!("failed to write {}: {e}", path.display())))?;
        pb.inc(n as u64);
    }
    dest.sync_all()
        .map_err(|e| Error::Extract(format!("failed to write {}: {e}", path.display())))?;
    pb.finish_with_message("Download complete");

    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The SHA-256 the release lists for `file_name`, if the release publishes
/// a SHA256SUMS file that mentions it. Releases without one are not verified.
fn expected_checksum(base: &str, file_name: &str) -> Option<String> {
    let url = format!("{base}/{CHECKSUMS_FILE}");
    let response = reqwest::blocking::get(&url).ok()?;
    if !response.status().is_success() {
        tracing::debug!("no {CHECKSUMS_FILE} at {url} (HTTP {}); skipping verification", response.status());
        return None;
    }
    let body = response.text().ok()?;
    parse_checksums(&body, file_name)
}

/// Find `file_name` in `sha256sum` output (`<hex>  <name>` or `<hex> *<name>`).
pub fn parse_checksums(sums: &str, file_name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file_name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Unpack `archive_path` into `install_dir` atomically: extract into a temp
/// dir inside `cache_dir`, check it, then rename it into place.
fn unpack_into(archive_path: &Path, cache_dir: &Path, install_dir: &Path, pg_major: u32) -> Result<()> {
    tracing::info!("extracting payload to {}", install_dir.display());

    let tmp_dir = tempfile::Builder::new()
        .prefix(".extract-")
        .tempdir_in(cache_dir)
        .map_err(|e| Error::Extract(format!("failed to create temp extraction dir: {e}")))?;

    let tmp_path = tmp_dir.path();

    let file = fs::File::open(archive_path).map_err(|e| {
        Error::Extract(format!("failed to open {}: {e}", archive_path.display()))
    })?;

    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(tmp_path)
        .map_err(|e| Error::Extract(format!("failed to unpack archive: {e}")))?;

    check_archive_version(tmp_path, pg_major, archive_path)?;

    // Write marker file inside temporary directory so it gets renamed atomically
    fs::write(tmp_path.join(MARKER_FILE), b"")
        .map_err(|e| Error::Extract(format!("failed to write marker: {e}")))?;

    if install_dir.exists() {
        let _ = fs::remove_dir_all(install_dir);
    }

    fs::rename(tmp_path, install_dir).map_err(|e| {
        Error::Extract(format!(
            "failed to move extracted payload from {} to {}: {e}",
            tmp_path.display(),
            install_dir.display()
        ))
    })?;

    // Prevent tempdir destructor from deleting the renamed directory
    let _ = tmp_dir.keep();

    tracing::info!("payload extracted successfully");
    Ok(())
}

/// Release archives record their version in `.pg_version` (e.g. `18.1`).
/// Refuse an archive built for a different major version than requested.
fn check_archive_version(dir: &Path, pg_major: u32, archive_path: &Path) -> Result<()> {
    let Ok(content) = fs::read_to_string(dir.join(VERSION_FILE)) else {
        return Ok(()); // older or hand-made archives have no version file
    };
    let version = content.lines().next().unwrap_or("").trim();
    let archive_major = version.split('.').next().and_then(|m| m.parse::<u32>().ok());
    match archive_major {
        Some(major) if major != pg_major => Err(Error::Extract(format!(
            "{} contains PostgreSQL {version}, but PostgreSQL {pg_major} was requested",
            archive_path.display()
        ))),
        _ => Ok(()),
    }
}
