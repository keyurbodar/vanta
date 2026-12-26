#![forbid(unsafe_code)]

mod flows;
mod migrations;
mod nodes;
mod profiles;
mod records;
mod sessions;
mod vault;

use parking_lot::Mutex;
use rusqlite::Connection;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use vanta_proto::{ErrorCode, VantaError};

pub use migrations::LATEST_SCHEMA_VERSION;
pub use records::{DecryptedProfile, NodeRecord, ProfileMeta, SessionRecord};

#[derive(Debug)]
pub struct HbStore {
    conn: Mutex<Connection>,
}

impl HbStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VantaError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    format!(
                        "failed to create store parent directory '{}'",
                        parent.display()
                    ),
                    e.to_string(),
                )
            })?;
        }

        #[cfg(unix)]
        restrict_db_permissions(path).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                format!(
                    "failed to restrict permissions of sqlite store '{}'",
                    path.display()
                ),
                e.to_string(),
            )
        })?;

        let conn = Connection::open(path).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                format!("failed to open sqlite store at '{}'", path.display()),
                e.to_string(),
            )
        })?;

        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, VantaError> {
        let conn = Connection::open_in_memory().map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to open in-memory sqlite store",
                e.to_string(),
            )
        })?;

        Self::init(conn)
    }

    pub fn schema_version(&self) -> Result<u32, VantaError> {
        let conn = self.conn.lock();
        let version: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .map_err(|e| db_err("failed to query schema version", e))?;
        u32::try_from(version).map_err(|_| {
            VantaError::new(
                ErrorCode::Internal,
                format!("invalid schema version in database: {version}"),
            )
        })
    }

    pub fn journal_mode(&self) -> Result<String, VantaError> {
        let conn = self.conn.lock();
        conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|e| db_err("failed to query journal_mode", e))
    }

    fn init(mut conn: Connection) -> Result<Self, VantaError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .map_err(|e| db_err("failed to configure sqlite pragmas", e))?;

        migrations::run_migrations(&mut conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

#[cfg(unix)]
fn restrict_db_permissions(path: &Path) -> std::io::Result<()> {
    use std::fs::{OpenOptions, Permissions, set_permissions};
    use std::io::ErrorKind;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let text = path.to_string_lossy();
    if text.is_empty() || text == ":memory:" || text.starts_with("file:") {
        return Ok(());
    }

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    set_permissions(path, Permissions::from_mode(0o600))?;

    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match set_permissions(&sidecar, Permissions::from_mode(0o600)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn db_err(context: &str, err: rusqlite::Error) -> VantaError {
    VantaError::with_detail(ErrorCode::Internal, context, err.to_string())
}

pub(crate) fn json_err(context: &str, err: serde_json::Error) -> VantaError {
    VantaError::with_detail(ErrorCode::Internal, context, err.to_string())
}

pub(crate) fn validate_non_empty(value: &str, field: &str) -> Result<(), VantaError> {
    if value.trim().is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("{field} must not be empty"),
        ));
    }
    Ok(())
}

pub(crate) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
