use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LeaseHolder {
    pub node_id: String,
    pub session_id: String,
}

impl LeaseHolder {
    pub fn new(node_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            session_id: session_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeaseKind {
    Write { fencing_token: u64 },
    Read,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lease {
    pub profile: String,
    pub holder: LeaseHolder,
    pub kind: LeaseKind,

    pub base_version: u64,

    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ForkOrigin {
    pub profile: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExpiredLease {
    pub profile: String,
    pub holder: LeaseHolder,
    pub kind: LeaseKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileStatus {
    pub version: u64,
    pub last_fencing_token: u64,
    pub writer: Option<LeaseHolder>,
    pub readers: usize,
    pub forked_from: Option<ForkOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Writer {
    holder: LeaseHolder,
    fencing_token: u64,
    expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Reader {
    base_version: u64,
    expires_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Profile {
    version: u64,
    last_fencing_token: u64,
    writer: Option<Writer>,

    readers: BTreeMap<String, BTreeMap<String, Reader>>,
    forked_from: Option<ForkOrigin>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LeaseManager {
    profiles: BTreeMap<String, Profile>,

    clock_ms: i64,
}

impl LeaseManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn acquire_write(
        &mut self,
        profile: &str,
        holder: &LeaseHolder,
        ttl_ms: NonZeroU32,
        now_ms: i64,
    ) -> Result<Lease, VantaError> {
        let now = self.tick(now_ms);
        let expires_at_ms = expiry(now, ttl_ms);
        if !self.profiles.contains_key(profile) {
            self.profiles.insert(profile.to_owned(), Profile::default());
        }
        let entry = self.profile_mut(profile)?;

        let fencing_token = match &entry.writer {
            Some(writer) if writer.expires_at_ms > now => {
                if writer.holder != *holder {
                    return Err(VantaError::with_detail(
                        ErrorCode::LeaseConflict,
                        format!("profile '{profile}' already has a writer"),
                        format!(
                            "node {} session {}",
                            writer.holder.node_id, writer.holder.session_id
                        ),
                    ));
                }
                writer.fencing_token
            }
            _ => entry.last_fencing_token.checked_add(1).ok_or_else(|| {
                VantaError::new(ErrorCode::LimitExceeded, "fencing tokens are exhausted")
            })?,
        };
        entry.last_fencing_token = fencing_token;
        entry.writer = Some(Writer {
            holder: holder.clone(),
            fencing_token,
            expires_at_ms,
        });
        Ok(Lease {
            profile: profile.to_owned(),
            holder: holder.clone(),
            kind: LeaseKind::Write { fencing_token },
            base_version: entry.version,
            expires_at_ms,
        })
    }

    pub fn acquire_read(
        &mut self,
        profile: &str,
        holder: &LeaseHolder,
        ttl_ms: NonZeroU32,
        now_ms: i64,
    ) -> Result<Lease, VantaError> {
        let now = self.tick(now_ms);
        let expires_at_ms = expiry(now, ttl_ms);
        let entry = self.profile_mut(profile)?;
        let base_version = entry.version;
        entry
            .readers
            .entry(holder.node_id.clone())
            .or_default()
            .insert(
                holder.session_id.clone(),
                Reader {
                    base_version,
                    expires_at_ms,
                },
            );
        Ok(Lease {
            profile: profile.to_owned(),
            holder: holder.clone(),
            kind: LeaseKind::Read,
            base_version,
            expires_at_ms,
        })
    }

    pub fn fork(
        &mut self,
        source: &str,
        fork: &str,
        holder: &LeaseHolder,
        ttl_ms: NonZeroU32,
        now_ms: i64,
    ) -> Result<Lease, VantaError> {
        let version = self.profile_mut(source)?.version;
        if self.profiles.contains_key(fork) {
            return Err(VantaError::new(
                ErrorCode::AlreadyExists,
                format!("profile '{fork}' already exists"),
            ));
        }
        self.profiles.insert(
            fork.to_owned(),
            Profile {
                version,
                forked_from: Some(ForkOrigin {
                    profile: source.to_owned(),
                    version,
                }),
                ..Profile::default()
            },
        );
        self.acquire_write(fork, holder, ttl_ms, now_ms)
    }

    pub fn renew(
        &mut self,
        lease: &Lease,
        ttl_ms: NonZeroU32,
        now_ms: i64,
    ) -> Result<Lease, VantaError> {
        let now = self.tick(now_ms);
        let expires_at_ms = expiry(now, ttl_ms);
        let entry = self.profile_mut(&lease.profile)?;
        match lease.kind {
            LeaseKind::Write { fencing_token } => {
                entry
                    .live_writer(&lease.holder, fencing_token, now)?
                    .expires_at_ms = expires_at_ms;
            }
            LeaseKind::Read => {
                entry
                    .readers
                    .get_mut(&lease.holder.node_id)
                    .and_then(|sessions| sessions.get_mut(&lease.holder.session_id))
                    .filter(|reader| {
                        reader.expires_at_ms > now && reader.base_version == lease.base_version
                    })
                    .ok_or_else(lost_lease)?
                    .expires_at_ms = expires_at_ms;
            }
        }
        Ok(Lease {
            expires_at_ms,
            ..lease.clone()
        })
    }

    pub fn commit(&mut self, lease: &Lease, now_ms: i64) -> Result<u64, VantaError> {
        let now = self.tick(now_ms);
        let LeaseKind::Write { fencing_token } = lease.kind else {
            return Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "a read lease cannot commit",
            ));
        };
        let entry = self.profile_mut(&lease.profile)?;
        entry.live_writer(&lease.holder, fencing_token, now)?;
        entry.version = entry.version.checked_add(1).ok_or_else(|| {
            VantaError::new(ErrorCode::LimitExceeded, "profile versions are exhausted")
        })?;
        Ok(entry.version)
    }

    pub fn release(&mut self, lease: &Lease, now_ms: i64) -> Result<(), VantaError> {
        let now = self.tick(now_ms);
        let entry = self.profile_mut(&lease.profile)?;
        match lease.kind {
            LeaseKind::Write { fencing_token } => {
                entry.live_writer(&lease.holder, fencing_token, now)?;
                entry.writer = None;
            }
            LeaseKind::Read => {
                let sessions = entry
                    .readers
                    .get_mut(&lease.holder.node_id)
                    .ok_or_else(lost_lease)?;
                sessions
                    .remove(&lease.holder.session_id)
                    .ok_or_else(lost_lease)?;
                if sessions.is_empty() {
                    entry.readers.remove(&lease.holder.node_id);
                }
            }
        }
        Ok(())
    }

    pub fn expire(&mut self, now_ms: i64) -> Vec<ExpiredLease> {
        let now = self.tick(now_ms);
        let mut expired = Vec::new();
        for (name, entry) in &mut self.profiles {
            if let Some(writer) = entry.writer.take_if(|writer| writer.expires_at_ms <= now) {
                expired.push(ExpiredLease {
                    profile: name.clone(),
                    holder: writer.holder,
                    kind: LeaseKind::Write {
                        fencing_token: writer.fencing_token,
                    },
                });
            }
            entry.readers.retain(|node_id, sessions| {
                sessions.retain(|session_id, reader| {
                    let live = reader.expires_at_ms > now;
                    if !live {
                        expired.push(ExpiredLease {
                            profile: name.clone(),
                            holder: LeaseHolder::new(node_id, session_id),
                            kind: LeaseKind::Read,
                        });
                    }
                    live
                });
                !sessions.is_empty()
            });
        }
        expired
    }

    pub fn status(&self, profile: &str, now_ms: i64) -> Option<ProfileStatus> {
        let now = now_ms.max(self.clock_ms);
        let entry = self.profiles.get(profile)?;
        Some(ProfileStatus {
            version: entry.version,
            last_fencing_token: entry.last_fencing_token,
            writer: entry
                .writer
                .as_ref()
                .filter(|writer| writer.expires_at_ms > now)
                .map(|writer| writer.holder.clone()),
            readers: entry
                .readers
                .values()
                .flat_map(BTreeMap::values)
                .filter(|reader| reader.expires_at_ms > now)
                .count(),
            forked_from: entry.forked_from.clone(),
        })
    }

    fn tick(&mut self, now_ms: i64) -> i64 {
        self.clock_ms = self.clock_ms.max(now_ms);
        self.clock_ms
    }

    fn profile_mut(&mut self, profile: &str) -> Result<&mut Profile, VantaError> {
        self.profiles.get_mut(profile).ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                format!("profile '{profile}' does not exist"),
            )
        })
    }
}

impl Profile {
    fn live_writer(
        &mut self,
        holder: &LeaseHolder,
        fencing_token: u64,
        now: i64,
    ) -> Result<&mut Writer, VantaError> {
        self.writer
            .as_mut()
            .filter(|writer| {
                writer.fencing_token == fencing_token
                    && writer.holder == *holder
                    && writer.expires_at_ms > now
            })
            .ok_or_else(lost_lease)
    }
}

fn expiry(now: i64, ttl_ms: NonZeroU32) -> i64 {
    now.saturating_add(i64::from(ttl_ms.get()))
}

fn lost_lease() -> VantaError {
    VantaError::new(
        ErrorCode::LeaseConflict,
        "lease has expired, was released, or was superseded",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: NonZeroU32 = NonZeroU32::new(100).unwrap();

    fn holder(n: u32) -> LeaseHolder {
        LeaseHolder::new(format!("vps-{n}"), format!("session-{n}"))
    }

    fn token(lease: &Lease) -> u64 {
        match lease.kind {
            LeaseKind::Write { fencing_token } => fencing_token,
            LeaseKind::Read => panic!("expected a write lease"),
        }
    }

    fn code<T: std::fmt::Debug>(result: Result<T, VantaError>) -> ErrorCode {
        result.unwrap_err().code
    }

    #[test]
    fn crashed_writer_is_replaced_at_expiry_and_stays_fenced() {
        let mut leases = LeaseManager::new();
        let old = leases.acquire_write("p", &holder(1), TTL, 0).unwrap();
        assert_eq!(
            code(leases.acquire_write("p", &holder(2), TTL, 99)),
            ErrorCode::LeaseConflict
        );
        let new = leases.acquire_write("p", &holder(2), TTL, 100).unwrap();
        assert!(token(&new) > token(&old));

        assert_eq!(code(leases.commit(&old, 101)), ErrorCode::LeaseConflict);
        assert_eq!(code(leases.renew(&old, TTL, 101)), ErrorCode::LeaseConflict);
        assert_eq!(code(leases.release(&old, 101)), ErrorCode::LeaseConflict);
        assert_eq!(leases.commit(&new, 101).unwrap(), 1);
    }

    #[test]
    fn repeated_acquire_keeps_the_token_and_extends_it() {
        let mut leases = LeaseManager::new();
        let first = leases.acquire_write("p", &holder(1), TTL, 0).unwrap();
        let retry = leases.acquire_write("p", &holder(1), TTL, 50).unwrap();
        assert_eq!(token(&first), token(&retry));
        assert_eq!(retry.expires_at_ms, 150);
    }

    #[test]
    fn backwards_clock_does_not_revive_an_expired_lease() {
        let mut leases = LeaseManager::new();
        let lease = leases.acquire_write("p", &holder(1), TTL, 0).unwrap();
        leases.expire(200);
        assert_eq!(code(leases.commit(&lease, 10)), ErrorCode::LeaseConflict);

        let lease = leases.acquire_write("p", &holder(1), TTL, 200).unwrap();
        assert!(leases.acquire_write("p", &holder(2), TTL, 300).is_ok());
        assert_eq!(code(leases.commit(&lease, 250)), ErrorCode::LeaseConflict);
    }

    #[test]
    fn many_readers_share_a_profile_with_its_writer() {
        let mut leases = LeaseManager::new();
        let writer = leases.acquire_write("p", &holder(0), TTL, 0).unwrap();
        for n in 1..=1000 {
            let reader = leases.acquire_read("p", &holder(n), TTL, 0).unwrap();
            assert_eq!(
                code(leases.commit(&reader, 0)),
                ErrorCode::ReadOnlyViolation
            );
        }
        assert_eq!(leases.status("p", 0).unwrap().readers, 1000);
        assert_eq!(leases.commit(&writer, 0).unwrap(), 1);
        assert_eq!(leases.expire(100).len(), 1001);
    }

    #[test]
    fn fork_snapshots_the_committed_version_and_then_diverges() {
        let mut leases = LeaseManager::new();
        let source = leases.acquire_write("p", &holder(1), TTL, 0).unwrap();
        leases.commit(&source, 0).unwrap();
        let fork = leases.fork("p", "p-fork", &holder(2), TTL, 0).unwrap();
        assert_eq!(fork.base_version, 1);

        leases.commit(&source, 0).unwrap();
        leases.commit(&source, 0).unwrap();
        leases.commit(&fork, 0).unwrap();
        assert_eq!(leases.status("p", 0).unwrap().version, 3);
        let status = leases.status("p-fork", 0).unwrap();
        assert_eq!(status.version, 2);
        assert_eq!(
            status.forked_from,
            Some(ForkOrigin {
                profile: "p".to_owned(),
                version: 1
            })
        );
        assert_eq!(
            code(leases.fork("p", "p-fork", &holder(3), TTL, 0)),
            ErrorCode::AlreadyExists
        );
    }

    #[test]
    fn missing_profiles_cannot_be_read_or_forked() {
        let mut leases = LeaseManager::new();
        assert_eq!(
            code(leases.acquire_read("p", &holder(1), TTL, 0)),
            ErrorCode::NotFound
        );
        assert_eq!(
            code(leases.fork("p", "q", &holder(1), TTL, 0)),
            ErrorCode::NotFound
        );
    }

    #[test]
    fn tokens_keep_rising_across_a_control_plane_restart() {
        let mut leases = LeaseManager::new();
        let before = leases.acquire_write("p", &holder(1), TTL, 0).unwrap();
        leases.acquire_read("p", &holder(3), TTL, 0).unwrap();
        leases.release(&before, 1).unwrap();

        let json = serde_json::to_string(&leases).unwrap();
        let mut restored: LeaseManager = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, leases);
        let after = restored.acquire_write("p", &holder(2), TTL, 2).unwrap();
        assert!(token(&after) > token(&before));
    }
}
