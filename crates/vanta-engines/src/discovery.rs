use crate::engines::binary_names;
use crate::plan::invalid;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use vanta_proto::{EngineKind, ErrorCode, VantaError};

const ALL_ENGINES: [EngineKind; 5] = [
    EngineKind::Chrome,
    EngineKind::BloodBrowser,
    EngineKind::Firefox,
    EngineKind::Lightpanda,
    EngineKind::Obscura,
];

pub fn resolve_engine(
    explicit: Option<&str>,
    hb_engine: Option<&str>,
) -> Result<EngineKind, VantaError> {
    match explicit.or(hb_engine.filter(|name| !name.is_empty())) {
        None => Ok(EngineKind::default()),
        Some(name) => {
            EngineKind::parse(name).ok_or_else(|| invalid(format!("unknown engine '{name}'")))
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineLocator {
    overrides: HashMap<EngineKind, PathBuf>,
    search_dirs: Vec<PathBuf>,
}

impl EngineLocator {
    pub fn new(search_dirs: Vec<PathBuf>) -> Self {
        Self {
            overrides: HashMap::new(),
            search_dirs,
        }
    }

    pub fn from_env() -> Self {
        let mut locator = Self::new(
            std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
        );
        for engine in ALL_ENGINES {
            let name = env_name(engine);
            if let Some(path) = std::env::var_os(&name).filter(|value| !value.is_empty()) {
                locator.overrides.insert(engine, path.into());
            }
        }
        locator
    }

    pub fn with_override(mut self, engine: EngineKind, binary: impl Into<PathBuf>) -> Self {
        self.overrides.insert(engine, binary.into());
        self
    }

    pub fn locate(&self, engine: EngineKind) -> Result<PathBuf, VantaError> {
        if let Some(path) = self.overrides.get(&engine) {
            return if is_executable(path) {
                Ok(path.clone())
            } else {
                Err(VantaError::new(
                    ErrorCode::NotFound,
                    format!("{engine} binary '{}' is not executable", path.display()),
                ))
            };
        }
        let names = binary_names(engine);
        names
            .iter()
            .flat_map(|name| self.search_dirs.iter().map(move |dir| dir.join(name)))
            .find(|path| is_executable(path))
            .ok_or_else(|| {
                VantaError::with_detail(
                    ErrorCode::NotFound,
                    format!("no {engine} binary found; set {}", env_name(engine)),
                    format!("looked for: {}", names.join(", ")),
                )
            })
    }

    pub fn available(&self) -> Vec<EngineKind> {
        ALL_ENGINES
            .into_iter()
            .filter(|engine| self.locate(*engine).is_ok())
            .collect()
    }
}

fn env_name(engine: EngineKind) -> String {
    let name = engine.as_str().to_ascii_uppercase().replace('-', "_");
    format!("VANTA_{name}_BIN")
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}
