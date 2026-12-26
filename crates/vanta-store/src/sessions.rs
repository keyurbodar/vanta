use crate::records::{
    SessionRecord, control_mode_from_str, control_mode_to_str, engine_from_str, engine_to_str,
    i64_to_u64, profile_mode_from_str, profile_mode_to_str, render_mode_from_str,
    render_mode_to_str, session_state_from_str, session_state_to_str, u64_to_i64,
};
use crate::{HbStore, db_err, json_err, validate_non_empty};
use rusqlite::{OptionalExtension, Row, params};
use vanta_proto::{ErrorCode, SessionConfig, SessionState, VantaError};

impl HbStore {
    pub fn upsert_session(&self, session: &SessionRecord) -> Result<(), VantaError> {
        validate_non_empty(&session.id, "session id")?;
        validate_non_empty(&session.node_id, "node_id")?;

        let fencing_token = u64_to_i64(session.fencing_token, "fencing_token")?;
        let config_json = serde_json::to_string(&session.config)
            .map_err(|e| json_err("failed to serialize session config", e))?;

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sessions (
                 id, engine, render_mode, state, node_id, profile_name, profile_mode,
                 fencing_token, read_only, control_mode, created_at_ms, updated_at_ms, config_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                 engine = excluded.engine,
                 render_mode = excluded.render_mode,
                 state = excluded.state,
                 node_id = excluded.node_id,
                 profile_name = excluded.profile_name,
                 profile_mode = excluded.profile_mode,
                 fencing_token = excluded.fencing_token,
                 read_only = excluded.read_only,
                 control_mode = excluded.control_mode,
                 created_at_ms = excluded.created_at_ms,
                 updated_at_ms = excluded.updated_at_ms,
                 config_json = excluded.config_json",
            params![
                session.id,
                engine_to_str(session.engine),
                render_mode_to_str(session.render_mode),
                session_state_to_str(session.state),
                session.node_id,
                session.profile_name,
                profile_mode_to_str(session.profile_mode),
                fencing_token,
                i64::from(session.read_only),
                control_mode_to_str(session.control_mode),
                session.created_at_ms,
                session.updated_at_ms,
                config_json,
            ],
        )
        .map_err(|e| db_err("failed to upsert session", e))?;

        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, VantaError> {
        let conn = self.conn.lock();
        let row_data = conn
            .query_row(
                "SELECT id, engine, render_mode, state, node_id, profile_name, profile_mode,
                        fencing_token, read_only, control_mode, created_at_ms, updated_at_ms,
                        config_json
                 FROM sessions
                 WHERE id = ?1",
                params![id],
                read_raw_session_row,
            )
            .optional()
            .map_err(|e| db_err("failed to query session", e))?;

        row_data.map(decode_session_row).transpose()
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, VantaError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, engine, render_mode, state, node_id, profile_name, profile_mode,
                        fencing_token, read_only, control_mode, created_at_ms, updated_at_ms,
                        config_json
                 FROM sessions
                 ORDER BY created_at_ms ASC, id ASC",
            )
            .map_err(|e| db_err("failed to prepare list_sessions query", e))?;

        let rows = stmt
            .query_map([], read_raw_session_row)
            .map_err(|e| db_err("failed to execute list_sessions query", e))?;

        let mut sessions = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| db_err("failed to read session row", e))?;
            sessions.push(decode_session_row(raw)?);
        }
        Ok(sessions)
    }

    pub fn update_session_state(
        &self,
        id: &str,
        state: SessionState,
        updated_at_ms: i64,
    ) -> Result<(), VantaError> {
        validate_non_empty(id, "session id")?;

        let conn = self.conn.lock();
        let updated = conn
            .execute(
                "UPDATE sessions SET state = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![session_state_to_str(state), updated_at_ms, id],
            )
            .map_err(|e| db_err("failed to update session state", e))?;

        if updated == 0 {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("session '{id}' not found"),
            ));
        }

        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> Result<bool, VantaError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(|e| db_err("failed to delete session", e))?;
        Ok(deleted > 0)
    }
}

struct RawSessionRow {
    id: String,
    engine: String,
    render_mode: String,
    state: String,
    node_id: String,
    profile_name: Option<String>,
    profile_mode: String,
    fencing_token: i64,
    read_only: i64,
    control_mode: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    config_json: String,
}

fn read_raw_session_row(row: &Row<'_>) -> rusqlite::Result<RawSessionRow> {
    Ok(RawSessionRow {
        id: row.get(0)?,
        engine: row.get(1)?,
        render_mode: row.get(2)?,
        state: row.get(3)?,
        node_id: row.get(4)?,
        profile_name: row.get(5)?,
        profile_mode: row.get(6)?,
        fencing_token: row.get(7)?,
        read_only: row.get(8)?,
        control_mode: row.get(9)?,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
        config_json: row.get(12)?,
    })
}

fn decode_session_row(raw: RawSessionRow) -> Result<SessionRecord, VantaError> {
    let config: SessionConfig = serde_json::from_str(&raw.config_json)
        .map_err(|e| json_err("failed to deserialize session config", e))?;

    Ok(SessionRecord {
        id: raw.id,
        engine: engine_from_str(&raw.engine)?,
        render_mode: render_mode_from_str(&raw.render_mode)?,
        state: session_state_from_str(&raw.state)?,
        node_id: raw.node_id,
        profile_name: raw.profile_name,
        profile_mode: profile_mode_from_str(&raw.profile_mode)?,
        fencing_token: i64_to_u64(raw.fencing_token, "fencing_token")?,
        read_only: raw.read_only != 0,
        control_mode: control_mode_from_str(&raw.control_mode)?,
        created_at_ms: raw.created_at_ms,
        updated_at_ms: raw.updated_at_ms,
        config,
    })
}
