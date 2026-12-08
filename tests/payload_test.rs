/// Serializes tests that set process-wide environment variables.
static ENV_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
use postg::config::{Config, Engine};
use postg::error::Error;
use postg::payload;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn create_test_archive(archive_path: &Path) {
    let file = fs::File::create(archive_path).unwrap();
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    let content = b"#!/bin/sh\necho hello\n";
    let mut header = tar::Header::new_gnu();
    header.set_path("bin/postgres").unwrap();
    header.set_size(content.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append(&header, &content[..]).unwrap();
    tar.into_inner().unwrap().finish().unwrap();
}

#[tokio::test]
async fn extract_creates_bin_directory() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("test.tar.gz");
    create_test_archive(&archive_path);

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    assert!(!payload::is_extracted(&config));
    payload::extract_payload(&config, Some(&archive_path))
        .await
        .unwrap();
    assert!(payload::is_extracted(&config));
    assert!(config.pg_bin("postgres").exists());
}

#[tokio::test]
async fn extract_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("test.tar.gz");
    create_test_archive(&archive_path);

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    payload::extract_payload(&config, Some(&archive_path))
        .await
        .unwrap();
    // Second call should succeed without error (idempotent)
    payload::extract_payload(&config, Some(&archive_path))
        .await
        .unwrap();
    assert!(payload::is_extracted(&config));
}

#[tokio::test]
async fn extract_returns_error_on_missing_file() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("nonexistent.tar.gz");

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, Some(&archive_path)).await;
    assert!(matches!(result, Err(Error::Extract(_))));
}

#[tokio::test]
async fn extract_returns_error_on_corrupt_archive() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("corrupt.tar.gz");
    fs::write(&archive_path, b"not a real gzip file").unwrap();

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, Some(&archive_path)).await;
    assert!(matches!(result, Err(Error::Extract(_))));
    assert!(!config.install_dir().exists());
}

#[tokio::test]
async fn extract_partial_unpack_failure_leaves_no_install_dir() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("partial.tar.gz");

    // Create an archive header claiming 1000 bytes but write fewer bytes to cause unpack failure
    let file = fs::File::create(&archive_path).unwrap();
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    let content = b"short content";
    let mut header = tar::Header::new_gnu();
    header.set_path("bin/postgres").unwrap();
    header.set_size(1000);
    header.set_cksum();
    let _ = tar.append(&header, &content[..]);

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, Some(&archive_path)).await;
    assert!(matches!(result, Err(Error::Extract(_))));
    assert!(!config.install_dir().exists());
}

// ---------------------------------------------------------------------------
// Downloads (POSTG_DOWNLOAD_URL points at a local mock server)
// ---------------------------------------------------------------------------

/// A tiny release-style archive, optionally with a `.pg_version` file.
fn archive_bytes(pg_version: Option<&str>) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::default());
        let mut tar = tar::Builder::new(enc);
        let mut add = |path: &str, content: &[u8], mode: u32| {
            let mut header = tar::Header::new_gnu();
            header.set_path(path).unwrap();
            header.set_size(content.len() as u64);
            header.set_mode(mode);
            header.set_cksum();
            tar.append(&header, content).unwrap();
        };
        add("bin/postgres", b"#!/bin/sh\necho hello\n", 0o755);
        if let Some(v) = pg_version {
            add(".pg_version", format!("{v}\n").as_bytes(), 0o644);
        }
        tar.into_inner().unwrap().finish().unwrap();
    }
    bytes
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn name_for(engine: &Engine, major: u32) -> String {
    payload::archive_name(engine, major, payload::target_triple().unwrap())
}

/// Point downloads at `url` and clear any version override from the environment.
fn set_download_env(url: &str) {
    std::env::set_var("POSTG_DOWNLOAD_URL", url);
    std::env::remove_var("POSTG_PG_MAJOR");
}

fn no_part_files(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|it| it.flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".part")))
        .unwrap_or(true)
}

#[tokio::test]
async fn extract_downloads_from_url_success() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::Postgresql, 17);

    let archive = server.mock("GET", format!("/{name}").as_str())
        .with_status(200)
        .with_body(archive_bytes(Some("17.12")))
        .create_async().await;
    let sums = server.mock("GET", "/SHA256SUMS").with_status(404).create_async().await;
    set_download_env(&server.url());

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    payload::extract_payload(&config, None).await.unwrap();

    archive.assert_async().await;
    sums.assert_async().await;
    assert!(payload::is_extracted(&config));
    assert_eq!(config.install_dir(), tmp.path().join("cache").join("postgresql-17"));
    assert!(config.pg_bin("postgres").exists());
    assert!(tmp.path().join("cache").join(&name).exists(), "archive should be cached");
    assert!(no_part_files(&tmp.path().join("cache")));
}

#[tokio::test]
async fn extract_downloads_requested_major_version() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::PostgresqlPgvector, 18);

    let archive = server.mock("GET", format!("/{name}").as_str())
        .with_status(200)
        .with_body(archive_bytes(Some("18.1")))
        .create_async().await;
    server.mock("GET", "/SHA256SUMS").with_status(404).create_async().await;
    set_download_env(&server.url());

    let config = Config {
        engine: Engine::PostgresqlPgvector,
        pg_major: Some(18),
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    payload::extract_payload(&config, None).await.unwrap();

    archive.assert_async().await;
    assert_eq!(config.install_dir(), tmp.path().join("cache").join("postgresql-pgvector-18"));
    assert!(config.pg_bin("postgres").exists());
}

#[tokio::test]
async fn extract_verifies_checksum_when_published() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::Postgresql, 17);
    let body = archive_bytes(Some("17.12"));

    server.mock("GET", format!("/{name}").as_str())
        .with_status(200)
        .with_body(body.clone())
        .create_async().await;
    let sums = server.mock("GET", "/SHA256SUMS")
        .with_status(200)
        .with_body(format!("{}  other.tar.gz\n{}  {name}\n", "0".repeat(64), sha256_hex(&body)))
        .create_async().await;
    set_download_env(&server.url());

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    payload::extract_payload(&config, None).await.unwrap();
    sums.assert_async().await;
    assert!(payload::is_extracted(&config));
}

#[tokio::test]
async fn extract_rejects_checksum_mismatch() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::Postgresql, 17);

    server.mock("GET", format!("/{name}").as_str())
        .with_status(200)
        .with_body(archive_bytes(Some("17.12")))
        .create_async().await;
    server.mock("GET", "/SHA256SUMS")
        .with_status(200)
        .with_body(format!("{}  {name}\n", "a".repeat(64)))
        .create_async().await;
    set_download_env(&server.url());

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(&result, Err(Error::Extract(m)) if m.contains("checksum mismatch")), "{result:?}");
    assert!(!tmp.path().join("cache").join(&name).exists(), "bad archive must not be cached");
    assert!(no_part_files(&tmp.path().join("cache")));
    assert!(!payload::is_extracted(&config));
}

#[tokio::test]
async fn extract_rejects_archive_of_other_major_version() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::Postgresql, 18);

    // Server hands out a PostgreSQL 17 build under the 18 name
    server.mock("GET", format!("/{name}").as_str())
        .with_status(200)
        .with_body(archive_bytes(Some("17.12")))
        .create_async().await;
    server.mock("GET", "/SHA256SUMS").with_status(404).create_async().await;
    set_download_env(&server.url());

    let config = Config {
        pg_major: Some(18),
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(&result, Err(Error::Extract(m)) if m.contains("PostgreSQL 17.12")), "{result:?}");
    assert!(!config.install_dir().exists());
    assert!(!tmp.path().join("cache").join(&name).exists(), "bad archive must not be cached");
}

#[tokio::test]
async fn extract_downloads_http_error() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let name = name_for(&Engine::Postgresql, 17);

    let mock = server.mock("GET", mockito::Matcher::Any)
        .with_status(404)
        .create_async().await;
    set_download_env(&server.url());

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(&result, Err(Error::Extract(m)) if m.contains(&name)), "{result:?}");
    mock.assert_async().await;
}

#[tokio::test]
async fn extract_downloads_server_error() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;

    server.mock("GET", mockito::Matcher::Any).with_status(500).create_async().await;
    set_download_env(&server.url());

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(&result, Err(Error::Extract(m)) if m.contains("500")), "{result:?}");
}

#[tokio::test]
async fn extract_downloads_network_drop() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();

    // We point to a URL that refuses connection
    set_download_env("http://127.0.0.1:1");

    let config = Config {
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(result, Err(Error::Extract(_))));
}

#[tokio::test]
async fn extract_rejects_unsupported_version_before_downloading() {
    let _lock = ENV_MUTEX.lock().await;
    let tmp = TempDir::new().unwrap();
    let mut server = mockito::Server::new_async().await;
    let mock = server.mock("GET", mockito::Matcher::Any).expect(0).create_async().await;
    set_download_env(&server.url());

    let config = Config {
        pg_major: Some(16),
        cache_dir: tmp.path().join("cache"),
        ..Config::default()
    };

    let result = payload::extract_payload(&config, None).await;
    assert!(matches!(result, Err(Error::Config(_))), "{result:?}");
    mock.assert_async().await;
}

// ---------------------------------------------------------------------------
// Naming helpers
// ---------------------------------------------------------------------------

#[test]
fn archive_name_matches_release_assets() {
    assert_eq!(
        payload::archive_name(&Engine::PostgresqlSpock, 19, "aarch64-unknown-linux-gnu"),
        "postgresql-spock-19-aarch64-unknown-linux-gnu.tar.gz"
    );
    assert_eq!(
        payload::archive_name(&Engine::Postgresql, 17, "aarch64-apple-darwin"),
        "postgresql-17-aarch64-apple-darwin.tar.gz"
    );
}

#[test]
fn target_triple_uses_release_naming() {
    let triple = payload::target_triple().unwrap();
    if cfg!(target_os = "macos") {
        assert!(triple.ends_with("-apple-darwin"), "{triple}");
    } else {
        assert!(triple.ends_with("-unknown-linux-gnu"), "{triple}");
    }
    assert!(triple.starts_with(std::env::consts::ARCH), "{triple}");
}

#[test]
fn default_download_urls_follow_crate_version() {
    let _lock = ENV_MUTEX.blocking_lock();
    std::env::remove_var("POSTG_DOWNLOAD_URL");
    let urls = payload::download_base_urls();
    assert_eq!(
        urls,
        vec![
            format!("https://github.com/oonid/postg-rs/releases/download/v{}", env!("CARGO_PKG_VERSION")),
            "https://github.com/oonid/postg-rs/releases/latest/download".to_string(),
        ]
    );

    std::env::set_var("POSTG_DOWNLOAD_URL", "https://mirror.example/pg/");
    assert_eq!(payload::download_base_urls(), vec!["https://mirror.example/pg".to_string()]);
    std::env::remove_var("POSTG_DOWNLOAD_URL");
}

#[test]
fn parse_checksums_finds_entry() {
    let hash = "AB".repeat(32);
    let sums = format!("{}  a.tar.gz\n{hash} *b.tar.gz\nbogus line\n", "0".repeat(64));
    assert_eq!(payload::parse_checksums(&sums, "b.tar.gz"), Some(hash.to_lowercase()));
    assert_eq!(payload::parse_checksums(&sums, "c.tar.gz"), None);
    assert_eq!(payload::parse_checksums("xyz  b.tar.gz", "b.tar.gz"), None);
}
