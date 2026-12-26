use crate::{db_err, unix_now_ms};
use rusqlite::{Connection, TransactionBehavior};
use vanta_proto::VantaError;

pub const LATEST_SCHEMA_VERSION: u32 = 1;

const MIGRATION_V1: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    engine TEXT NOT NULL,
    render_mode TEXT NOT NULL,
    state TEXT NOT NULL,
    node_id TEXT NOT NULL,
    profile_name TEXT,
    profile_mode TEXT NOT NULL,
    fencing_token INTEGER NOT NULL DEFAULT 0,
    read_only INTEGER NOT NULL DEFAULT 0,
    control_mode TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    config_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_node_id ON sessions(node_id);
CREATE INDEX IF NOT EXISTS idx_sessions_state ON sessions(state);

CREATE TABLE IF NOT EXISTS nodes (
    id TEXT PRIMARY KEY,
    zone TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    health TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    engines_json TEXT NOT NULL,
    ram_total_mb INTEGER NOT NULL,
    ram_used_mb INTEGER NOT NULL,
    active_sessions INTEGER NOT NULL,
    last_heartbeat_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_nodes_zone ON nodes(zone);

CREATE TABLE IF NOT EXISTS profiles (
    name TEXT PRIMARY KEY,
    version INTEGER NOT NULL DEFAULT 1,
    fencing_token INTEGER NOT NULL DEFAULT 0,
    lease_holder_sid TEXT,
    lease_mode TEXT,
    lease_expires_at_ms INTEGER,
    encrypted_blob BLOB NOT NULL,
    aad TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS flows (
    name TEXT PRIMARY KEY,
    spec_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS vault_entries (
    name TEXT PRIMARY KEY,
    encrypted_blob BLOB NOT NULL,
    aad TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
";

const TOKEN_WATERMARKS: &str = "
CREATE TABLE IF NOT EXISTS profile_token_watermarks (
    name TEXT PRIMARY KEY,
    max_fencing_token INTEGER NOT NULL
);

INSERT INTO profile_token_watermarks (name, max_fencing_token)
SELECT name, fencing_token FROM profiles WHERE true
ON CONFLICT(name) DO UPDATE SET max_fencing_token = excluded.max_fencing_token
WHERE excluded.max_fencing_token > max_fencing_token;
";

struct Migration {
    version: u32,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: MIGRATION_V1,
}];

pub(crate) fn run_migrations(conn: &mut Connection) -> Result<(), VantaError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| db_err("failed to start migration transaction", e))?;

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at_ms INTEGER NOT NULL
         );",
    )
    .map_err(|e| db_err("failed to create schema_migrations table", e))?;

    let current_version: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(|e| db_err("failed to read current schema version", e))?;

    let now_ms = unix_now_ms();
    for migration in MIGRATIONS {
        if i64::from(migration.version) > current_version {
            tx.execute_batch(migration.sql).map_err(|e| {
                db_err(
                    &format!("failed to apply schema migration v{}", migration.version),
                    e,
                )
            })?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at_ms) VALUES (?1, ?2)",
                rusqlite::params![migration.version, now_ms],
            )
            .map_err(|e| {
                db_err(
                    &format!("failed to record schema migration v{}", migration.version),
                    e,
                )
            })?;
        }
    }

    tx.execute_batch(TOKEN_WATERMARKS)
        .map_err(|e| db_err("failed to prepare fencing token watermarks", e))?;

    tx.commit()
        .map_err(|e| db_err("failed to commit migration transaction", e))?;

    Ok(())
}
