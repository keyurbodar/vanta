use crate::records::{
    NodeRecord, i64_to_u32, i64_to_u64, node_health_from_str, node_health_to_str, u64_to_i64,
};
use crate::{HbStore, db_err, json_err, validate_non_empty};
use rusqlite::{OptionalExtension, Row, params};
use vanta_proto::{EngineKind, ErrorCode, NodeHealth, VantaError};

impl HbStore {
    pub fn upsert_node(&self, node: &NodeRecord) -> Result<(), VantaError> {
        validate_non_empty(&node.id, "node id")?;
        validate_non_empty(&node.zone, "node zone")?;
        validate_non_empty(&node.endpoint, "node endpoint")?;

        let tags_json = serde_json::to_string(&node.tags)
            .map_err(|e| json_err("failed to serialize node tags", e))?;
        let engines_json = serde_json::to_string(&node.engines)
            .map_err(|e| json_err("failed to serialize node engines", e))?;
        let ram_total_mb = u64_to_i64(node.ram_total_mb, "ram_total_mb")?;
        let ram_used_mb = u64_to_i64(node.ram_used_mb, "ram_used_mb")?;

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO nodes (
                 id, zone, endpoint, health, tags_json, engines_json,
                 ram_total_mb, ram_used_mb, active_sessions, last_heartbeat_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                 zone = excluded.zone,
                 endpoint = excluded.endpoint,
                 health = excluded.health,
                 tags_json = excluded.tags_json,
                 engines_json = excluded.engines_json,
                 ram_total_mb = excluded.ram_total_mb,
                 ram_used_mb = excluded.ram_used_mb,
                 active_sessions = excluded.active_sessions,
                 last_heartbeat_ms = excluded.last_heartbeat_ms",
            params![
                node.id,
                node.zone,
                node.endpoint,
                node_health_to_str(node.health),
                tags_json,
                engines_json,
                ram_total_mb,
                ram_used_mb,
                i64::from(node.active_sessions),
                node.last_heartbeat_ms,
            ],
        )
        .map_err(|e| db_err("failed to upsert node", e))?;

        Ok(())
    }

    pub fn get_node(&self, id: &str) -> Result<Option<NodeRecord>, VantaError> {
        let conn = self.conn.lock();
        let row_data = conn
            .query_row(
                "SELECT id, zone, endpoint, health, tags_json, engines_json,
                        ram_total_mb, ram_used_mb, active_sessions, last_heartbeat_ms
                 FROM nodes
                 WHERE id = ?1",
                params![id],
                read_raw_node_row,
            )
            .optional()
            .map_err(|e| db_err("failed to query node", e))?;

        row_data.map(decode_node_row).transpose()
    }

    pub fn list_nodes(&self) -> Result<Vec<NodeRecord>, VantaError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, zone, endpoint, health, tags_json, engines_json,
                        ram_total_mb, ram_used_mb, active_sessions, last_heartbeat_ms
                 FROM nodes
                 ORDER BY zone ASC, id ASC",
            )
            .map_err(|e| db_err("failed to prepare list_nodes query", e))?;

        let rows = stmt
            .query_map([], read_raw_node_row)
            .map_err(|e| db_err("failed to execute list_nodes query", e))?;

        let mut nodes = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| db_err("failed to read node row", e))?;
            nodes.push(decode_node_row(raw)?);
        }
        Ok(nodes)
    }

    pub fn update_node_heartbeat(
        &self,
        id: &str,
        health: NodeHealth,
        ram_used_mb: u64,
        active_sessions: u32,
        last_heartbeat_ms: i64,
    ) -> Result<(), VantaError> {
        validate_non_empty(id, "node id")?;
        let ram_used_mb = u64_to_i64(ram_used_mb, "ram_used_mb")?;

        let conn = self.conn.lock();
        let updated = conn
            .execute(
                "UPDATE nodes
                 SET health = ?1,
                     ram_used_mb = ?2,
                     active_sessions = ?3,
                     last_heartbeat_ms = ?4
                 WHERE id = ?5",
                params![
                    node_health_to_str(health),
                    ram_used_mb,
                    i64::from(active_sessions),
                    last_heartbeat_ms,
                    id,
                ],
            )
            .map_err(|e| db_err("failed to update node heartbeat", e))?;

        if updated == 0 {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("node '{id}' not found"),
            ));
        }

        Ok(())
    }

    pub fn delete_node(&self, id: &str) -> Result<bool, VantaError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute("DELETE FROM nodes WHERE id = ?1", params![id])
            .map_err(|e| db_err("failed to delete node", e))?;
        Ok(deleted > 0)
    }
}

struct RawNodeRow {
    id: String,
    zone: String,
    endpoint: String,
    health: String,
    tags_json: String,
    engines_json: String,
    ram_total_mb: i64,
    ram_used_mb: i64,
    active_sessions: i64,
    last_heartbeat_ms: i64,
}

fn read_raw_node_row(row: &Row<'_>) -> rusqlite::Result<RawNodeRow> {
    Ok(RawNodeRow {
        id: row.get(0)?,
        zone: row.get(1)?,
        endpoint: row.get(2)?,
        health: row.get(3)?,
        tags_json: row.get(4)?,
        engines_json: row.get(5)?,
        ram_total_mb: row.get(6)?,
        ram_used_mb: row.get(7)?,
        active_sessions: row.get(8)?,
        last_heartbeat_ms: row.get(9)?,
    })
}

fn decode_node_row(raw: RawNodeRow) -> Result<NodeRecord, VantaError> {
    let tags: Vec<String> = serde_json::from_str(&raw.tags_json)
        .map_err(|e| json_err("failed to deserialize node tags", e))?;
    let engines: Vec<EngineKind> = serde_json::from_str(&raw.engines_json)
        .map_err(|e| json_err("failed to deserialize node engines", e))?;

    Ok(NodeRecord {
        id: raw.id,
        zone: raw.zone,
        endpoint: raw.endpoint,
        health: node_health_from_str(&raw.health)?,
        tags,
        engines,
        ram_total_mb: i64_to_u64(raw.ram_total_mb, "ram_total_mb")?,
        ram_used_mb: i64_to_u64(raw.ram_used_mb, "ram_used_mb")?,
        active_sessions: i64_to_u32(raw.active_sessions, "active_sessions")?,
        last_heartbeat_ms: raw.last_heartbeat_ms,
    })
}
