use postg::config::{Config, Engine};

#[test]
fn default_config_uses_vanilla_engine() {
    let config = Config::default();
    assert_eq!(config.engine, Engine::Postgresql);
    assert_eq!(config.host, "127.0.0.1");
    assert!(config.temporary);
}

#[test]
fn connection_string_format() {
    let config = Config {
        port: 5432,
        ..Config::default()
    };
    assert_eq!(
        config.connection_string(),
        "postgresql://postgres@127.0.0.1:5432/postgres"
    );
}

// ---------------------------------------------------------------------------
// PostgreSQL major version resolution
// ---------------------------------------------------------------------------

use postg::config::{DEFAULT_PG_MAJOR, PG_MAJOR_ENV, SUPPORTED_PG_MAJORS};
use postg::error::Error;
use std::sync::Mutex;
use tempfile::TempDir;

static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// Run `f` with POSTG_PG_MAJOR set to `value` (or unset), restoring it after.
fn with_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
    let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let saved = std::env::var(PG_MAJOR_ENV).ok();
    match value {
        Some(v) => std::env::set_var(PG_MAJOR_ENV, v),
        None => std::env::remove_var(PG_MAJOR_ENV),
    }
    let result = f();
    match saved {
        Some(v) => std::env::set_var(PG_MAJOR_ENV, v),
        None => std::env::remove_var(PG_MAJOR_ENV),
    }
    result
}

/// A data dir that looks initialized by PostgreSQL `major`.
fn data_dir_of(major: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("PG_VERSION"), format!("{major}\n")).unwrap();
    dir
}

#[test]
fn default_major_is_supported() {
    assert!(SUPPORTED_PG_MAJORS.contains(&DEFAULT_PG_MAJOR));
    assert_eq!(DEFAULT_PG_MAJOR, 17, "changing the default is a user-visible change");
}

#[test]
fn resolves_to_default_without_any_hint() {
    with_env(None, || {
        assert_eq!(Config::default().resolve_pg_major().unwrap(), DEFAULT_PG_MAJOR);
    });
}

#[test]
fn explicit_major_wins_over_env() {
    with_env(Some("19"), || {
        let config = Config { pg_major: Some(18), ..Config::default() };
        assert_eq!(config.resolve_pg_major().unwrap(), 18);
    });
}

#[test]
fn env_selects_major() {
    with_env(Some(" 19 "), || {
        assert_eq!(Config::default().resolve_pg_major().unwrap(), 19);
    });
}

#[test]
fn invalid_env_is_an_error() {
    with_env(Some("eighteen"), || {
        let err = Config::default().resolve_pg_major().unwrap_err();
        assert!(matches!(&err, Error::Config(m) if m.contains("POSTG_PG_MAJOR")), "{err}");
    });
}

#[test]
fn unsupported_major_is_an_error() {
    with_env(None, || {
        let err = Config { pg_major: Some(16), ..Config::default() }
            .resolve_pg_major()
            .unwrap_err();
        assert!(matches!(&err, Error::Config(m) if m.contains("17, 18, 19")), "{err}");
    });
}

#[test]
fn existing_data_dir_decides_when_nothing_requested() {
    let dir = data_dir_of("18");
    with_env(None, || {
        let config = Config { data_dir: dir.path().to_path_buf(), ..Config::default() };
        assert_eq!(config.resolve_pg_major().unwrap(), 18);
        assert!(config.install_dir().ends_with("postgresql-18"));
    });
}

#[test]
fn matching_request_and_data_dir_is_fine() {
    let dir = data_dir_of("19");
    with_env(Some("19"), || {
        let config = Config { data_dir: dir.path().to_path_buf(), ..Config::default() };
        assert_eq!(config.resolve_pg_major().unwrap(), 19);
    });
}

#[test]
fn request_conflicting_with_data_dir_is_an_error() {
    let dir = data_dir_of("17");
    with_env(None, || {
        let config = Config {
            pg_major: Some(18),
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let err = config.resolve_pg_major().unwrap_err();
        assert!(
            matches!(&err, Error::Config(m) if m.contains("created by PostgreSQL 17") && m.contains("PostgreSQL 18")),
            "{err}"
        );
    });
}

#[test]
fn data_dir_of_unsupported_version_is_an_error() {
    let dir = data_dir_of("16");
    with_env(None, || {
        let config = Config { data_dir: dir.path().to_path_buf(), ..Config::default() };
        assert!(matches!(config.resolve_pg_major(), Err(Error::Config(_))));
    });
}

#[test]
fn install_dir_is_per_engine_and_major() {
    with_env(None, || {
        let config = Config {
            engine: Engine::PostgresqlSpock,
            pg_major: Some(19),
            cache_dir: "/cache".into(),
            ..Config::default()
        };
        assert_eq!(config.install_dir(), std::path::PathBuf::from("/cache/postgresql-spock-19"));
        assert_eq!(config.pg_bin("initdb"), std::path::PathBuf::from("/cache/postgresql-spock-19/bin/initdb"));
        assert_eq!(config.install_dir_for(17), std::path::PathBuf::from("/cache/postgresql-spock-17"));
    });
}
