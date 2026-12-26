use crate::{HbStore, db_err, unix_now_ms, validate_non_empty};
use rusqlite::{OptionalExtension, params};
use vanta_proto::{ErrorCode, VantaError};
use vanta_vault::{VaultKey, decrypt_blob, encrypt_blob};

fn vault_aad(name: &str) -> String {
    format!("vanta-store:vault:{name}")
}

impl HbStore {
    pub fn put_vault_secret(
        &self,
        name: &str,
        plaintext: &[u8],
        key: &VaultKey,
    ) -> Result<(), VantaError> {
        validate_non_empty(name, "vault entry name")?;

        let aad = vault_aad(name);
        let encrypted_blob = encrypt_blob(key, plaintext, aad.as_bytes())?;
        let now_ms = unix_now_ms();

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO vault_entries (name, encrypted_blob, aad, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(name) DO UPDATE SET
                 encrypted_blob = excluded.encrypted_blob,
                 aad = excluded.aad,
                 updated_at_ms = excluded.updated_at_ms",
            params![name, encrypted_blob, aad, now_ms],
        )
        .map_err(|e| db_err("failed to upsert vault secret", e))?;

        Ok(())
    }

    pub fn get_vault_secret(&self, name: &str, key: &VaultKey) -> Result<Vec<u8>, VantaError> {
        let row_data: Option<(Vec<u8>, String)> = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT encrypted_blob, aad FROM vault_entries WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| db_err("failed to query vault secret", e))?
        };

        let Some((encrypted_blob, stored_aad)) = row_data else {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("vault entry '{name}' not found"),
            ));
        };

        let expected_aad = vault_aad(name);
        if stored_aad != expected_aad {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "vault entry AAD mismatch",
            ));
        }

        decrypt_blob(key, &encrypted_blob, expected_aad.as_bytes())
    }

    pub fn list_vault_names(&self) -> Result<Vec<String>, VantaError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT name FROM vault_entries ORDER BY name ASC")
            .map_err(|e| db_err("failed to prepare list_vault_names query", e))?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| db_err("failed to execute list_vault_names query", e))?;

        let mut names = Vec::new();
        for row in rows {
            names.push(row.map_err(|e| db_err("failed to read vault entry name", e))?);
        }
        Ok(names)
    }

    pub fn delete_vault_secret(&self, name: &str) -> Result<bool, VantaError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute("DELETE FROM vault_entries WHERE name = ?1", params![name])
            .map_err(|e| db_err("failed to delete vault secret", e))?;
        Ok(deleted > 0)
    }
}
