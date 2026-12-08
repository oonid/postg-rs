use crate::error::{Error, Result};
use std::path::{Path, PathBuf};

/// PostgreSQL major versions that postg publishes binaries for.
pub const SUPPORTED_PG_MAJORS: &[u32] = &[17, 18, 19];

/// Major version used when neither the config, the environment, nor an
/// existing data directory asks for a specific one.
pub const DEFAULT_PG_MAJOR: u32 = 17;

/// Environment variable that selects the PostgreSQL major version
/// (used when [`Config::pg_major`] is `None`).
pub const PG_MAJOR_ENV: &str = "POSTG_PG_MAJOR";

#[derive(Debug, Clone, PartialEq)]
pub enum Engine {
    Postgresql,
    PostgresqlWithoutLlvm,
    PostgresqlSpock,
    PostgresqlPgvector,
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Engine::Postgresql => write!(f, "postgresql"),
            Engine::PostgresqlWithoutLlvm => write!(f, "postgresql-without-llvm"),
            Engine::PostgresqlSpock => write!(f, "postgresql-spock"),
            Engine::PostgresqlPgvector => write!(f, "postgresql-pgvector"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub engine: Engine,
    /// PostgreSQL major version (17, 18, 19, ...). `None` picks, in order:
    /// the `POSTG_PG_MAJOR` environment variable, the version of an existing
    /// data directory, then [`DEFAULT_PG_MAJOR`]. See [`Config::resolve_pg_major`].
    pub pg_major: Option<u32>,
    pub data_dir: PathBuf,
    pub port: u16,
    pub host: String,
    pub username: String,
    pub database: String,
    pub temporary: bool,
    pub cache_dir: PathBuf,
}

use std::sync::atomic::{AtomicUsize, Ordering};

impl Default for Config {
    fn default() -> Self {
        static INSTANCE_ID: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        Self {
            engine: Engine::Postgresql,
            pg_major: None,
            data_dir: std::env::temp_dir().join(format!("postg-{}-{}", std::process::id(), INSTANCE_ID.fetch_add(1, Ordering::Relaxed))),
            port: 0,
            host: "127.0.0.1".to_string(),
            username: "postgres".to_string(),
            database: "postgres".to_string(),
            temporary: true,
            cache_dir: home.join(".cache").join("postg"),
        }
    }
}

impl Config {
    pub fn connection_string(&self) -> String {
        format!(
            "postgresql://{}@{}:{}/{}",
            self.username, self.host, self.port, self.database
        )
    }

    /// Work out which PostgreSQL major version to run:
    ///
    /// 1. [`Config::pg_major`], if set;
    /// 2. the `POSTG_PG_MAJOR` environment variable, if set;
    /// 3. the version recorded in an existing data directory (`PG_VERSION`),
    ///    so a data directory keeps working when the default changes;
    /// 4. [`DEFAULT_PG_MAJOR`].
    ///
    /// Fails if the version is not supported, or if an explicitly requested
    /// version differs from the one the data directory was created with
    /// (PostgreSQL cannot open a data directory from another major version).
    pub fn resolve_pg_major(&self) -> Result<u32> {
        let requested = match self.pg_major {
            Some(major) => Some((major, "Config::pg_major")),
            None => match std::env::var(PG_MAJOR_ENV) {
                Ok(value) if !value.trim().is_empty() => {
                    let major = value.trim().parse::<u32>().map_err(|_| {
                        Error::Config(format!(
                            "{PG_MAJOR_ENV}={value:?} is not a PostgreSQL major version (expected e.g. 17)"
                        ))
                    })?;
                    Some((major, PG_MAJOR_ENV))
                }
                _ => None,
            },
        };

        let data_dir_major = read_data_dir_major(&self.data_dir)?;

        let major = match (requested, data_dir_major) {
            (Some((major, source)), Some(existing)) if major != existing => {
                return Err(Error::Config(format!(
                    "data directory {} was created by PostgreSQL {existing}, but PostgreSQL {major} \
                     was requested ({source}); PostgreSQL cannot open a data directory from another \
                     major version. Use PostgreSQL {existing}, or migrate the data with \
                     pg_dump/pg_upgrade",
                    self.data_dir.display()
                )));
            }
            (Some((major, _)), _) => major,
            (None, Some(existing)) => existing,
            (None, None) => DEFAULT_PG_MAJOR,
        };

        ensure_supported(major)?;
        Ok(major)
    }

    /// Directory the binaries for this engine and major version live in:
    /// `<cache_dir>/<engine>-<major>`, e.g. `~/.cache/postg/postgresql-18`.
    ///
    /// Uses [`Config::pg_major`] when set (as it is after [`crate::engine::Postg::start`]);
    /// otherwise resolves it, falling back to [`DEFAULT_PG_MAJOR`] if that fails.
    /// Call [`Config::resolve_pg_major`] first to surface resolution errors.
    pub fn install_dir(&self) -> PathBuf {
        let major = self
            .pg_major
            .unwrap_or_else(|| self.resolve_pg_major().unwrap_or(DEFAULT_PG_MAJOR));
        self.install_dir_for(major)
    }

    /// Like [`Config::install_dir`], for an already-resolved major version.
    pub fn install_dir_for(&self, pg_major: u32) -> PathBuf {
        self.cache_dir.join(format!("{}-{}", self.engine, pg_major))
    }

    pub fn pg_bin(&self, name: &str) -> PathBuf {
        self.install_dir().join("bin").join(name)
    }
}

/// Fail with a clear message for versions postg has no binaries for.
pub fn ensure_supported(pg_major: u32) -> Result<()> {
    if SUPPORTED_PG_MAJORS.contains(&pg_major) {
        Ok(())
    } else {
        let supported: Vec<String> = SUPPORTED_PG_MAJORS.iter().map(u32::to_string).collect();
        Err(Error::Config(format!(
            "PostgreSQL {pg_major} is not supported; supported major versions: {}",
            supported.join(", ")
        )))
    }
}

/// The major version an initialized data directory belongs to, if any.
fn read_data_dir_major(data_dir: &Path) -> Result<Option<u32>> {
    let path = data_dir.join("PG_VERSION");
    match std::fs::read_to_string(&path) {
        Ok(content) => content.trim().parse::<u32>().map(Some).map_err(|_| {
            Error::Config(format!(
                "{} does not contain a PostgreSQL major version: {:?}",
                path.display(),
                content.trim()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Config(format!("failed to read {}: {e}", path.display()))),
    }
}
