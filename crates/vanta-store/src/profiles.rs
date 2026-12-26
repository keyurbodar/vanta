use crate::records::{
    DecryptedProfile, ProfileMeta, i64_to_u64, profile_mode_from_str, profile_mode_to_str,
    u64_to_i64,
};
use crate::{HbStore, db_err, unix_now_ms, validate_non_empty};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use vanta_proto::{ErrorCode, ProfileMode, VantaError};
use vanta_vault::{VaultKey, decrypt_blob, encrypt_blob};

fn profile_aad(name: &str, version: u64) -> String {
    format!("vanta-store:profile:{name}:v{version}")
}

#[derive(Clone, Copy)]
struct LeaseClaim<'a> {
    sid: &'a str,
    fencing_token: u64,
}

fn token_watermark(conn: &Connection, name: &str) -> Result<Option<u64>, VantaError> {
    conn.query_row(
        "SELECT max_fencing_token FROM profile_token_watermarks WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| db_err("failed to query fencing token watermark", e))?
    .map(|token| i64_to_u64(token, "max_fencing_token"))
    .transpose()
}

impl HbStore {
    pub fn put_profile_encrypted(
        &self,
        name: &str,
        plaintext: &[u8],
        key: &VaultKey,
    ) -> Result<ProfileMeta, VantaError> {
        self.write_profile(name, None, plaintext, key, unix_now_ms)
    }

    pub fn put_profile_encrypted_at(
        &self,
        name: &str,
        plaintext: &[u8],
        key: &VaultKey,
        now_ms: i64,
    ) -> Result<ProfileMeta, VantaError> {
        self.write_profile(name, None, plaintext, key, || now_ms)
    }

    pub fn put_profile_encrypted_fenced(
        &self,
        name: &str,
        sid: &str,
        fencing_token: u64,
        plaintext: &[u8],
        key: &VaultKey,
    ) -> Result<ProfileMeta, VantaError> {
        let claim = LeaseClaim { sid, fencing_token };
        self.write_profile(name, Some(claim), plaintext, key, unix_now_ms)
    }

    pub fn put_profile_encrypted_fenced_at(
        &self,
        name: &str,
        sid: &str,
        fencing_token: u64,
        plaintext: &[u8],
        key: &VaultKey,
        now_ms: i64,
    ) -> Result<ProfileMeta, VantaError> {
        let claim = LeaseClaim { sid, fencing_token };
        self.write_profile(name, Some(claim), plaintext, key, || now_ms)
    }

    fn write_profile(
        &self,
        name: &str,
        claim: Option<LeaseClaim<'_>>,
        plaintext: &[u8],
        key: &VaultKey,
        clock: impl FnOnce() -> i64,
    ) -> Result<ProfileMeta, VantaError> {
        validate_non_empty(name, "profile name")?;
        if let Some(claim) = claim {
            validate_non_empty(claim.sid, "session id")?;
        }

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err("failed to start profile upsert transaction", e))?;
        let now_ms = clock();

        struct ExistingProfileRow {
            version: i64,
            fencing_token: i64,
            lease_holder_sid: Option<String>,
            lease_mode: Option<String>,
            lease_expires_at_ms: Option<i64>,
        }

        let existing: Option<ExistingProfileRow> = tx
            .query_row(
                "SELECT version, fencing_token, lease_holder_sid, lease_mode, lease_expires_at_ms
                 FROM profiles
                 WHERE name = ?1",
                params![name],
                |row| {
                    Ok(ExistingProfileRow {
                        version: row.get(0)?,
                        fencing_token: row.get(1)?,
                        lease_holder_sid: row.get(2)?,
                        lease_mode: row.get(3)?,
                        lease_expires_at_ms: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|e| db_err("failed to query existing profile", e))?;

        if let Some(claim) = claim {
            let holds_lease = match &existing {
                Some(row) => {
                    row.lease_holder_sid.as_deref() == Some(claim.sid)
                        && i64_to_u64(row.fencing_token, "fencing_token")? == claim.fencing_token
                        && row.lease_expires_at_ms.is_some_and(|exp| exp > now_ms)
                }
                None if token_watermark(&tx, name)?.is_none() => {
                    return Err(VantaError::new(
                        ErrorCode::NotFound,
                        format!("profile '{name}' not found"),
                    ));
                }
                None => false,
            };
            if !holds_lease {
                return Err(VantaError::new(
                    ErrorCode::LeaseConflict,
                    format!(
                        "cannot write profile '{name}': session '{}' does not hold its current lease",
                        claim.sid
                    ),
                ));
            }
        }

        let (version, fencing_token, lease_holder_sid, lease_mode, lease_expires_at_ms) =
            match existing {
                Some(row) => {
                    let next_ver = i64_to_u64(row.version, "profile version")?
                        .checked_add(1)
                        .ok_or_else(|| {
                            VantaError::new(ErrorCode::Internal, "profile version overflow")
                        })?;
                    let tok_u64 = i64_to_u64(row.fencing_token, "fencing_token")?;
                    let parsed_mode = row
                        .lease_mode
                        .as_deref()
                        .map(profile_mode_from_str)
                        .transpose()?;
                    (
                        next_ver,
                        tok_u64,
                        row.lease_holder_sid,
                        parsed_mode,
                        row.lease_expires_at_ms,
                    )
                }
                None => (
                    1,
                    token_watermark(&tx, name)?.unwrap_or(0),
                    None,
                    None,
                    None,
                ),
            };

        let aad = profile_aad(name, version);
        let encrypted_blob = encrypt_blob(key, plaintext, aad.as_bytes())?;
        let version_i64 = u64_to_i64(version, "profile version")?;

        let fencing_token_i64 = u64_to_i64(fencing_token, "fencing_token")?;

        tx.execute(
            "INSERT INTO profiles (
                 name, version, fencing_token, lease_holder_sid, lease_mode,
                 lease_expires_at_ms, encrypted_blob, aad, updated_at_ms
             ) VALUES (?1, ?2, ?6, NULL, NULL, NULL, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
                 version = excluded.version,
                 encrypted_blob = excluded.encrypted_blob,
                 aad = excluded.aad,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                name,
                version_i64,
                encrypted_blob,
                aad,
                now_ms,
                fencing_token_i64
            ],
        )
        .map_err(|e| db_err("failed to upsert encrypted profile", e))?;

        tx.commit()
            .map_err(|e| db_err("failed to commit profile upsert transaction", e))?;

        Ok(ProfileMeta {
            name: name.to_string(),
            version,
            fencing_token,
            lease_holder_sid,
            lease_mode,
            lease_expires_at_ms,
            updated_at_ms: now_ms,
        })
    }

    pub fn get_profile_decrypted(
        &self,
        name: &str,
        key: &VaultKey,
    ) -> Result<Option<DecryptedProfile>, VantaError> {
        let row_data: Option<(RawProfileMetaRow, Vec<u8>, String)> = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT name, version, fencing_token, lease_holder_sid, lease_mode,
                        lease_expires_at_ms, updated_at_ms, encrypted_blob, aad
                 FROM profiles
                 WHERE name = ?1",
                params![name],
                |row| {
                    let meta = read_raw_profile_meta_row(row)?;
                    let blob: Vec<u8> = row.get(7)?;
                    let aad: String = row.get(8)?;
                    Ok((meta, blob, aad))
                },
            )
            .optional()
            .map_err(|e| db_err("failed to query encrypted profile", e))?
        };

        let Some((raw_meta, encrypted_blob, stored_aad)) = row_data else {
            return Ok(None);
        };

        let meta = decode_profile_meta(raw_meta)?;
        let expected_aad = profile_aad(&meta.name, meta.version);
        if stored_aad != expected_aad {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "profile AAD mismatch: stored metadata does not match authenticated context",
            ));
        }

        let plaintext = decrypt_blob(key, &encrypted_blob, expected_aad.as_bytes())?;
        Ok(Some(DecryptedProfile { meta, plaintext }))
    }

    pub fn get_profile_meta(&self, name: &str) -> Result<Option<ProfileMeta>, VantaError> {
        let conn = self.conn.lock();
        let row_data = conn
            .query_row(
                "SELECT name, version, fencing_token, lease_holder_sid, lease_mode,
                        lease_expires_at_ms, updated_at_ms
                 FROM profiles
                 WHERE name = ?1",
                params![name],
                read_raw_profile_meta_row,
            )
            .optional()
            .map_err(|e| db_err("failed to query profile metadata", e))?;

        row_data.map(decode_profile_meta).transpose()
    }

    pub fn list_profiles(&self) -> Result<Vec<ProfileMeta>, VantaError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT name, version, fencing_token, lease_holder_sid, lease_mode,
                        lease_expires_at_ms, updated_at_ms
                 FROM profiles
                 ORDER BY name ASC",
            )
            .map_err(|e| db_err("failed to prepare list_profiles query", e))?;

        let rows = stmt
            .query_map([], read_raw_profile_meta_row)
            .map_err(|e| db_err("failed to execute list_profiles query", e))?;

        let mut profiles = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| db_err("failed to read profile row", e))?;
            profiles.push(decode_profile_meta(raw)?);
        }
        Ok(profiles)
    }

    pub fn delete_profile(&self, name: &str) -> Result<bool, VantaError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute("DELETE FROM profiles WHERE name = ?1", params![name])
            .map_err(|e| db_err("failed to delete profile", e))?;
        Ok(deleted > 0)
    }

    pub fn acquire_profile_rw_lease(
        &self,
        name: &str,
        sid: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<u64, VantaError> {
        validate_non_empty(name, "profile name")?;
        validate_non_empty(sid, "session id")?;
        if ttl_ms <= 0 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "lease ttl_ms must be positive",
            ));
        }
        let expires_at_ms = now_ms.checked_add(ttl_ms).ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                "lease expiry timestamp overflow",
            )
        })?;

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err("failed to start lease acquire transaction", e))?;

        let current: Option<(i64, Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT fencing_token, lease_holder_sid, lease_expires_at_ms
                 FROM profiles
                 WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| db_err("failed to query profile lease state", e))?;

        let Some((token_i64, holder, current_expires)) = current else {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("profile '{name}' not found"),
            ));
        };

        if let (Some(holder_sid), Some(exp_ms)) = (holder, current_expires)
            && exp_ms > now_ms
            && holder_sid != sid
        {
            return Err(VantaError::with_detail(
                ErrorCode::LeaseConflict,
                format!("profile '{name}' is already leased by session '{holder_sid}'"),
                holder_sid,
            ));
        }

        let current_token =
            i64_to_u64(token_i64, "fencing_token")?.max(token_watermark(&tx, name)?.unwrap_or(0));
        let next_token = current_token
            .checked_add(1)
            .ok_or_else(|| VantaError::new(ErrorCode::Internal, "fencing_token overflow"))?;
        let next_token_i64 = u64_to_i64(next_token, "fencing_token")?;

        tx.execute(
            "UPDATE profiles
             SET fencing_token = ?1,
                 lease_holder_sid = ?2,
                 lease_mode = ?3,
                 lease_expires_at_ms = ?4,
                 updated_at_ms = ?5
             WHERE name = ?6",
            params![
                next_token_i64,
                sid,
                profile_mode_to_str(ProfileMode::ReadWrite),
                expires_at_ms,
                now_ms,
                name,
            ],
        )
        .map_err(|e| db_err("failed to update profile lease", e))?;

        tx.execute(
            "INSERT INTO profile_token_watermarks (name, max_fencing_token) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET max_fencing_token = excluded.max_fencing_token",
            params![name, next_token_i64],
        )
        .map_err(|e| db_err("failed to update fencing token watermark", e))?;

        tx.commit()
            .map_err(|e| db_err("failed to commit lease acquire transaction", e))?;

        Ok(next_token)
    }

    pub fn release_profile_lease(
        &self,
        name: &str,
        sid: &str,
        fencing_token: u64,
    ) -> Result<(), VantaError> {
        validate_non_empty(name, "profile name")?;
        validate_non_empty(sid, "session id")?;

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err("failed to start lease release transaction", e))?;

        let current: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT fencing_token, lease_holder_sid
                 FROM profiles
                 WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| db_err("failed to query profile lease for release", e))?;

        let Some((stored_token_i64, holder)) = current else {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("profile '{name}' not found"),
            ));
        };

        let stored_token = i64_to_u64(stored_token_i64, "fencing_token")?;
        if holder.as_deref() != Some(sid) || stored_token != fencing_token {
            return Err(VantaError::new(
                ErrorCode::LeaseConflict,
                format!(
                    "cannot release lease on profile '{name}': holder or fencing token mismatch"
                ),
            ));
        }

        tx.execute(
            "UPDATE profiles
             SET lease_holder_sid = NULL,
                 lease_mode = NULL,
                 lease_expires_at_ms = NULL,
                 updated_at_ms = ?1
             WHERE name = ?2",
            params![unix_now_ms(), name],
        )
        .map_err(|e| db_err("failed to clear profile lease", e))?;

        tx.commit()
            .map_err(|e| db_err("failed to commit lease release transaction", e))?;

        Ok(())
    }
}

struct RawProfileMetaRow {
    name: String,
    version: i64,
    fencing_token: i64,
    lease_holder_sid: Option<String>,
    lease_mode: Option<String>,
    lease_expires_at_ms: Option<i64>,
    updated_at_ms: i64,
}

fn read_raw_profile_meta_row(row: &Row<'_>) -> rusqlite::Result<RawProfileMetaRow> {
    Ok(RawProfileMetaRow {
        name: row.get(0)?,
        version: row.get(1)?,
        fencing_token: row.get(2)?,
        lease_holder_sid: row.get(3)?,
        lease_mode: row.get(4)?,
        lease_expires_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

fn decode_profile_meta(raw: RawProfileMetaRow) -> Result<ProfileMeta, VantaError> {
    let lease_mode = raw
        .lease_mode
        .as_deref()
        .map(profile_mode_from_str)
        .transpose()?;

    Ok(ProfileMeta {
        name: raw.name,
        version: i64_to_u64(raw.version, "profile version")?,
        fencing_token: i64_to_u64(raw.fencing_token, "fencing_token")?,
        lease_holder_sid: raw.lease_holder_sid,
        lease_mode,
        lease_expires_at_ms: raw.lease_expires_at_ms,
        updated_at_ms: raw.updated_at_ms,
    })
}
