use crate::{HbStore, db_err, json_err, unix_now_ms, validate_non_empty};
use rusqlite::{OptionalExtension, params};
use vanta_flow_core::FlowSpec;
use vanta_proto::VantaError;

impl HbStore {
    pub fn save_flow(&self, spec: &FlowSpec) -> Result<(), VantaError> {
        self.save_flow_at(spec, unix_now_ms())
    }

    pub fn save_flow_at(&self, spec: &FlowSpec, now_ms: i64) -> Result<(), VantaError> {
        validate_non_empty(&spec.name, "flow name")?;

        let spec_json = serde_json::to_string(spec)
            .map_err(|e| json_err("failed to serialize flow spec", e))?;

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO flows (name, spec_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(name) DO UPDATE SET
                 spec_json = excluded.spec_json,
                 updated_at_ms = excluded.updated_at_ms",
            params![spec.name, spec_json, now_ms],
        )
        .map_err(|e| db_err("failed to save flow", e))?;

        Ok(())
    }

    pub fn get_flow(&self, name: &str) -> Result<Option<FlowSpec>, VantaError> {
        let conn = self.conn.lock();
        let spec_json: Option<String> = conn
            .query_row(
                "SELECT spec_json FROM flows WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| db_err("failed to query flow", e))?;

        spec_json
            .map(|json| {
                serde_json::from_str(&json)
                    .map_err(|e| json_err("failed to deserialize flow spec", e))
            })
            .transpose()
    }

    pub fn list_flows(&self) -> Result<Vec<FlowSpec>, VantaError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT spec_json FROM flows ORDER BY name ASC")
            .map_err(|e| db_err("failed to prepare list_flows query", e))?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| db_err("failed to execute list_flows query", e))?;

        let mut flows = Vec::new();
        for row in rows {
            let json = row.map_err(|e| db_err("failed to read flow row", e))?;
            let spec: FlowSpec = serde_json::from_str(&json)
                .map_err(|e| json_err("failed to deserialize flow spec", e))?;
            flows.push(spec);
        }
        Ok(flows)
    }

    pub fn delete_flow(&self, name: &str) -> Result<bool, VantaError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute("DELETE FROM flows WHERE name = ?1", params![name])
            .map_err(|e| db_err("failed to delete flow", e))?;
        Ok(deleted > 0)
    }
}
