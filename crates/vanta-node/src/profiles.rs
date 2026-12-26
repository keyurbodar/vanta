use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vanta_mesh::ProfileDeltaChunk;
use vanta_proto::{ErrorCode, ProfileMode, VantaError};

pub const MAX_PROFILE_DELTA_BYTES: usize = 256 * 1024 * 1024;

const CHUNK_OVERHEAD: usize = 1024;

const MAX_DIR_NAME: usize = 200;

const SNAPSHOTS: &str = ".snapshots";

fn conflict(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::LeaseConflict, message)
}

fn io_failed(what: &str, error: &io::Error) -> VantaError {
    VantaError::with_detail(ErrorCode::Internal, what, error.to_string())
}

#[derive(Default)]
struct Leases {
    writing: HashSet<String>,

    fencing: HashMap<String, u64>,
}

pub struct ProfileDirs {
    root: PathBuf,
    leases: Mutex<Leases>,
}

pub struct ProfileClaim {
    dirs: Arc<ProfileDirs>,
    dir: PathBuf,

    writing: Option<String>,
}

impl ProfileClaim {
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for ProfileClaim {
    fn drop(&mut self) {
        match &self.writing {
            Some(name) => {
                self.dirs.leases.lock().writing.remove(name);
            }
            None => {
                if let Err(error) = fs::remove_dir_all(&self.dir) {
                    tracing::warn!(%error, dir = %self.dir.display(), "profile copy left behind");
                }
            }
        }
    }
}

fn dir_name(profile: &str) -> Result<String, VantaError> {
    let mut name = String::with_capacity(profile.len());
    for byte in profile.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    if name.is_empty() || name.len() > MAX_DIR_NAME {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "profile name is empty or too long",
        ));
    }
    Ok(name)
}

fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn copy_profile(from: &Path, to: &Path) -> io::Result<()> {
    const DISPOSABLE: [&str; 6] = [
        "Cache",
        "Code Cache",
        "GPUCache",
        "GrShaderCache",
        "ShaderCache",
        "DevToolsActivePort",
    ];
    create_private(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if DISPOSABLE.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_profile(&entry.path(), &target)?;
        } else if kind.is_file() {
            match fs::copy(entry.path(), target) {
                Ok(_) => {}

                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

impl ProfileDirs {
    pub fn new(root: PathBuf, jail_root: &Path) -> Result<Self, VantaError> {
        if root.starts_with(jail_root) {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "the profile root must not be inside the jail root",
            ));
        }
        Ok(Self {
            root,
            leases: Mutex::default(),
        })
    }

    pub fn dir_of(&self, profile: &str) -> Result<PathBuf, VantaError> {
        Ok(self.root.join(dir_name(profile)?))
    }

    pub fn claim(
        self: &Arc<Self>,
        profile: &str,
        mode: ProfileMode,
        fencing_token: u64,
    ) -> Result<ProfileClaim, VantaError> {
        let home = self.dir_of(profile)?;
        if mode != ProfileMode::ReadWrite {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let copy = self.root.join(SNAPSHOTS).join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));

            let _ = fs::remove_dir_all(&copy);
            let claim = ProfileClaim {
                dirs: Arc::clone(self),
                dir: copy,
                writing: None,
            };
            let copied = if home.is_dir() {
                copy_profile(&home, &claim.dir)
            } else {
                create_private(&claim.dir)
            };
            return copied
                .map(|()| claim)
                .map_err(|error| io_failed("cannot copy the profile", &error));
        }

        {
            let mut leases = self.leases.lock();
            let newest = leases.fencing.get(profile).copied().unwrap_or(0);
            if fencing_token != 0 && fencing_token < newest {
                return Err(conflict(format!(
                    "stale fencing token {fencing_token} < {newest} for profile '{profile}'"
                )));
            }
            if !leases.writing.insert(profile.to_owned()) {
                return Err(conflict(format!(
                    "profile '{profile}' is open in another session"
                )));
            }
            let newest = newest.max(fencing_token);
            leases.fencing.insert(profile.to_owned(), newest);
        }
        let claim = ProfileClaim {
            dirs: Arc::clone(self),
            dir: home,
            writing: Some(profile.to_owned()),
        };
        create_private(&claim.dir)
            .map_err(|error| io_failed("cannot create the profile directory", &error))?;

        for lock in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let _ = fs::remove_file(claim.dir.join(lock));
        }
        Ok(claim)
    }
}

struct Delta {
    version: u64,
    base_version: u64,
    chunk_count: u32,
    chunks: BTreeMap<u32, ProfileDeltaChunk>,
}

impl Delta {
    fn is_complete(&self) -> bool {
        usize::try_from(self.chunk_count).is_ok_and(|count| self.chunks.len() == count)
    }

    fn bytes(&self) -> usize {
        self.chunks.values().map(cost).sum()
    }
}

fn cost(chunk: &ProfileDeltaChunk) -> usize {
    chunk.blob.len() + CHUNK_OVERHEAD
}

#[derive(Default)]
struct History {
    fencing_token: u64,

    complete: Option<Delta>,
    arriving: Option<Delta>,
}

impl History {
    fn latest_version(&self) -> u64 {
        let deltas = [&self.arriving, &self.complete];
        deltas
            .into_iter()
            .flatten()
            .map(|delta| delta.version)
            .max()
            .unwrap_or(0)
    }
}

pub struct ProfileDeltas {
    limit: usize,
    state: Mutex<(HashMap<String, History>, usize)>,
}

impl ProfileDeltas {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::default(),
        }
    }

    pub fn store(&self, chunk: ProfileDeltaChunk) -> Result<(), VantaError> {
        let mut state = self.state.lock();
        let (profiles, held) = &mut *state;
        let meta = &chunk.meta;
        let known = profiles.get(&meta.profile_id);
        let latest = known.map_or(0, History::latest_version);
        let fencing = known.map_or(0, |known| known.fencing_token);
        if meta.fencing_token < fencing {
            return Err(conflict(format!(
                "stale fencing token {} < {fencing} for profile '{}'",
                meta.fencing_token, meta.profile_id
            )));
        }
        let continues = known
            .and_then(|known| known.arriving.as_ref())
            .is_some_and(|delta| {
                delta.version == meta.version
                    && delta.base_version == meta.base_version
                    && delta.chunk_count == meta.chunk_count
                    && !delta.chunks.contains_key(&meta.chunk_index)
            });
        if meta.version <= latest && !continues {
            return Err(conflict(format!(
                "stale or replayed version {} of profile '{}': already at {latest}",
                meta.version, meta.profile_id
            )));
        }

        let freed = known
            .and_then(|known| known.arriving.as_ref())
            .filter(|_| !continues)
            .map_or(0, Delta::bytes);
        let total = *held - freed + cost(&chunk);
        if total > self.limit {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                format!("profile deltas would exceed {} bytes", self.limit),
            ));
        }
        *held = total;

        let history = profiles.entry(meta.profile_id.clone()).or_default();
        history.fencing_token = meta.fencing_token;
        if !continues {
            history.arriving = None;
        }
        let delta = history.arriving.get_or_insert_with(|| Delta {
            version: meta.version,
            base_version: meta.base_version,
            chunk_count: meta.chunk_count,
            chunks: BTreeMap::new(),
        });
        delta.chunks.insert(meta.chunk_index, chunk);
        if delta.is_complete()
            && let Some(old) = std::mem::replace(&mut history.complete, history.arriving.take())
        {
            *held -= old.bytes();
        }
        Ok(())
    }

    pub fn find(
        &self,
        profile_id: &str,
        since_version: u64,
        chunk_index: u32,
    ) -> Result<ProfileDeltaChunk, VantaError> {
        let state = self.state.lock();
        state
            .0
            .get(profile_id)
            .and_then(|history| history.complete.as_ref())
            .filter(|delta| delta.version > since_version)
            .and_then(|delta| delta.chunks.get(&chunk_index))
            .cloned()
            .ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotFound,
                    format!(
                        "no profile delta for '{profile_id}' past version {since_version} chunk {chunk_index}"
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta_mesh::ProfileDeltaMeta;
    use vanta_vault::VaultKey;

    fn chunk(version: u64, fencing_token: u64, index: u32, count: u32) -> ProfileDeltaChunk {
        let meta = ProfileDeltaMeta {
            profile_id: "p".to_owned(),
            base_version: version - 1,
            version,
            fencing_token,
            chunk_index: index,
            chunk_count: count,
        };
        ProfileDeltaChunk::seal(&VaultKey::from_bytes([1; 32]), meta, &[0; 100]).unwrap()
    }

    fn code(result: Result<(), VantaError>) -> Option<ErrorCode> {
        result.err().map(|error| error.code)
    }

    #[test]
    fn versions_only_move_forward() {
        let deltas = ProfileDeltas::new(1 << 20);
        deltas.store(chunk(2, 5, 0, 1)).unwrap();
        for (version, token) in [(1, 5), (2, 5), (3, 4)] {
            let refused = deltas.store(chunk(version, token, 0, 1));
            assert_eq!(code(refused), Some(ErrorCode::LeaseConflict), "{version}");
        }

        deltas.store(chunk(3, 5, 1, 2)).unwrap();
        assert!(deltas.store(chunk(3, 5, 1, 2)).is_err(), "replayed chunk");
        assert!(deltas.store(chunk(3, 5, 0, 3)).is_err(), "other shape");
        assert_eq!(deltas.find("p", 0, 0).unwrap().meta.version, 2);
        assert!(deltas.find("p", 2, 1).is_err());
        deltas.store(chunk(3, 5, 0, 2)).unwrap();
        assert_eq!(deltas.find("p", 2, 1).unwrap().meta.version, 3);
        assert!(deltas.find("p", 3, 0).is_err());
    }

    #[test]
    fn deltas_are_bounded_and_superseded_ones_freed() {
        let one = cost(&chunk(1, 1, 0, 1));
        let deltas = ProfileDeltas::new(one * 2);
        for version in 1..10 {
            deltas.store(chunk(version, 1, 0, 1)).unwrap();
        }
        deltas.store(chunk(10, 1, 0, 3)).unwrap();
        let refused = deltas.store(chunk(10, 1, 1, 3));
        assert_eq!(code(refused), Some(ErrorCode::LimitExceeded));

        deltas.store(chunk(11, 1, 0, 1)).unwrap();
        assert_eq!(deltas.state.lock().1, one);
    }

    #[test]
    fn writers_are_exclusive_and_readers_get_copies() {
        let root = tempfile::TempDir::new().unwrap();
        let jail = root.path().join("jail");
        assert!(ProfileDirs::new(jail.join("profiles"), &jail).is_err());
        let dirs = Arc::new(ProfileDirs::new(root.path().join("profiles"), &jail).unwrap());

        let writer = dirs.claim("../a", ProfileMode::ReadWrite, 7).unwrap();
        assert_eq!(writer.dir(), dirs.root.join("%2E%2E%2Fa"));
        fs::write(writer.dir().join("Cookies"), "c").unwrap();
        std::os::unix::fs::symlink("host-1", writer.dir().join("SingletonLock")).unwrap();
        let second = dirs.claim("../a", ProfileMode::ReadWrite, 8);
        assert_eq!(code(second.map(drop)), Some(ErrorCode::LeaseConflict));

        let reader = dirs.claim("../a", ProfileMode::ReadOnly, 0).unwrap();
        let copy = reader.dir().to_path_buf();
        assert_eq!(fs::read_to_string(copy.join("Cookies")).unwrap(), "c");
        assert!(!copy.join("SingletonLock").is_symlink());
        drop(reader);
        assert!(!copy.exists());

        drop(writer);
        let stale = dirs.claim("../a", ProfileMode::ReadWrite, 6);
        assert_eq!(code(stale.map(drop)), Some(ErrorCode::LeaseConflict));
        let again = dirs.claim("../a", ProfileMode::ReadWrite, 7).unwrap();
        assert!(again.dir().join("Cookies").exists());
        assert!(!again.dir().join("SingletonLock").is_symlink());
    }
}
