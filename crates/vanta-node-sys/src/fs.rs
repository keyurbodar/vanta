use notify::{Event as NotifyEvent, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use tokio::sync::mpsc;
use vanta_proto::{ErrorCode, VantaError};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const MAX_UNZIP_BYTES: u64 = 256 * 1024 * 1024;

const MAX_UNZIP_ENTRIES: usize = 10_000;

const MAX_COMPRESSION_RATIO: u64 = 100;

const RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntry {
    pub path: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub size_bytes: u64,
    pub modified_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsWatchEvent {
    pub kind: String,
    pub paths: Vec<String>,
}

pub struct FsWatcher {
    _watcher: RecommendedWatcher,
    rx: mpsc::Receiver<FsWatchEvent>,
}

impl FsWatcher {
    pub async fn recv(&mut self) -> Option<FsWatchEvent> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Option<FsWatchEvent> {
        self.rx.try_recv().ok()
    }
}

#[derive(Debug, Clone)]
pub struct JailedFs {
    jail_root: PathBuf,
}

impl JailedFs {
    pub fn new(jail_root: impl AsRef<Path>) -> Result<Self, VantaError> {
        let canonical = fs::canonicalize(jail_root.as_ref()).map_err(|err| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("failed to canonicalize jail root: {err}"),
            )
        })?;
        if !canonical.is_dir() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "jail root must be an existing directory",
            ));
        }
        Ok(Self {
            jail_root: canonical,
        })
    }

    pub fn root(&self) -> &Path {
        &self.jail_root
    }

    pub fn resolve_existing_dir(&self, rel_path: &str) -> Result<PathBuf, VantaError> {
        let resolved = self.resolve_existing(rel_path)?;
        if !resolved.is_dir() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("path '{rel_path}' is not a directory"),
            ));
        }
        Ok(resolved)
    }

    pub fn read(&self, rel_path: &str) -> Result<Vec<u8>, VantaError> {
        let target = self.resolve_existing(rel_path)?;
        if !target.is_file() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("path '{rel_path}' is not a regular file"),
            ));
        }
        let mut file =
            open_read_no_follow(&target).map_err(|err| map_io_err("read", rel_path, err))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|err| map_io_err("read", rel_path, err))?;
        Ok(buf)
    }

    pub fn write(&self, rel_path: &str, data: &[u8]) -> Result<FsEntry, VantaError> {
        let target = self.resolve_for_write(rel_path)?;
        let safe_target = if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| map_io_err("create parent dir", rel_path, err))?;

            let canon_parent = fs::canonicalize(parent)
                .map_err(|err| map_io_err("canonicalize parent", rel_path, err))?;
            if !canon_parent.starts_with(&self.jail_root) {
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "write target parent escapes jail root",
                ));
            }
            let file_name = target.file_name().ok_or_else(|| {
                VantaError::new(ErrorCode::InvalidArgument, "target path has no file name")
            })?;
            canon_parent.join(file_name)
        } else {
            target
        };
        let mut file =
            open_write_no_follow(&safe_target).map_err(|err| map_io_err("write", rel_path, err))?;
        file.write_all(data)
            .map_err(|err| map_io_err("write", rel_path, err))?;
        drop(file);
        let canonical = fs::canonicalize(&safe_target)
            .map_err(|err| map_io_err("canonicalize", rel_path, err))?;
        if !canonical.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "written path escapes jail root",
            ));
        }
        self.entry_from_canonical(&canonical)
    }

    pub fn list(&self, rel_path: &str) -> Result<Vec<FsEntry>, VantaError> {
        let dir = self.resolve_existing_dir(rel_path)?;
        let read_dir = fs::read_dir(&dir).map_err(|err| map_io_err("list", rel_path, err))?;
        let mut entries = Vec::new();
        for item in read_dir {
            let item = item.map_err(|err| map_io_err("list entry", rel_path, err))?;
            let path = item.path();
            if let Ok(canon) = fs::canonicalize(&path)
                && canon.starts_with(&self.jail_root)
                && let Ok(entry) = self.entry_from_canonical(&canon)
            {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    pub fn stat(&self, rel_path: &str) -> Result<FsEntry, VantaError> {
        let target = self.resolve_existing(rel_path)?;
        self.entry_from_canonical(&target)
    }

    pub fn mkdir(&self, rel_path: &str, recursive: bool) -> Result<FsEntry, VantaError> {
        let target = self.resolve_for_write(rel_path)?;
        if recursive {
            fs::create_dir_all(&target).map_err(|err| map_io_err("mkdir", rel_path, err))?;
        } else {
            fs::create_dir(&target).map_err(|err| map_io_err("mkdir", rel_path, err))?;
        }
        let canonical =
            fs::canonicalize(&target).map_err(|err| map_io_err("canonicalize", rel_path, err))?;
        if !canonical.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "created directory escapes jail root",
            ));
        }
        self.entry_from_canonical(&canonical)
    }

    pub fn delete(&self, rel_path: &str, recursive: bool) -> Result<(), VantaError> {
        let clean_rel = validate_relative_components(rel_path)?;
        if clean_rel.as_os_str().is_empty() {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "cannot delete jail root directory",
            ));
        }
        let candidate = self.jail_root.join(&clean_rel);
        if let Some(parent) = candidate.parent() {
            self.verify_ancestors_contained(parent)?;
        }

        let meta = fs::symlink_metadata(&candidate).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                VantaError::new(ErrorCode::NotFound, format!("path '{rel_path}' not found"))
            } else {
                map_io_err("delete", rel_path, err)
            }
        })?;
        if meta.file_type().is_symlink() {
            fs::remove_file(&candidate).map_err(|err| map_io_err("delete", rel_path, err))?;
            return Ok(());
        }

        let target = self.resolve_existing(rel_path)?;
        if target == self.jail_root {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "cannot delete jail root directory",
            ));
        }
        if target.is_dir() {
            if recursive {
                fs::remove_dir_all(&target).map_err(|err| map_io_err("delete", rel_path, err))?;
            } else {
                fs::remove_dir(&target).map_err(|err| map_io_err("delete", rel_path, err))?;
            }
        } else {
            fs::remove_file(&target).map_err(|err| map_io_err("delete", rel_path, err))?;
        }
        Ok(())
    }

    pub fn move_path(&self, from: &str, to: &str) -> Result<FsEntry, VantaError> {
        let src = self.resolve_existing(from)?;
        if src == self.jail_root {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "cannot move jail root directory",
            ));
        }
        let dst = self.resolve_for_write(to)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|err| map_io_err("create parent dir", to, err))?;
            let canon_parent = fs::canonicalize(parent)
                .map_err(|err| map_io_err("canonicalize parent", to, err))?;
            if !canon_parent.starts_with(&self.jail_root) {
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "move destination escapes jail root",
                ));
            }
        }
        fs::rename(&src, &dst).map_err(|err| map_io_err("move", from, err))?;
        let canonical =
            fs::canonicalize(&dst).map_err(|err| map_io_err("canonicalize", to, err))?;
        if !canonical.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "moved path escapes jail root",
            ));
        }
        self.entry_from_canonical(&canonical)
    }

    pub fn zip_dir(&self, src_dir: &str, dest_zip: &str) -> Result<FsEntry, VantaError> {
        let src = self.resolve_existing_dir(src_dir)?;
        let dst = self.resolve_for_write(dest_zip)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| map_io_err("create zip parent", dest_zip, err))?;
        }

        let src_handle =
            open_source_no_follow(&src).map_err(|err| map_io_err("zip open dir", src_dir, err))?;
        self.verify_open_dir_contained(&src_handle)?;

        let file =
            open_write_no_follow(&dst).map_err(|err| map_io_err("create zip", dest_zip, err))?;
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        self.zip_walk(&src_handle, &src, "", &mut writer, options)?;
        writer.finish().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to finalize zip: {err}"),
            )
        })?;

        let canonical =
            fs::canonicalize(&dst).map_err(|err| map_io_err("canonicalize zip", dest_zip, err))?;
        if !canonical.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "zip destination escapes jail root",
            ));
        }
        self.entry_from_canonical(&canonical)
    }

    pub fn unzip_archive(&self, src_zip: &str, dest_dir: &str) -> Result<Vec<String>, VantaError> {
        let src = self.resolve_existing(src_zip)?;
        let dst = self.resolve_for_write(dest_dir)?;
        fs::create_dir_all(&dst).map_err(|err| map_io_err("create unzip dir", dest_dir, err))?;
        let canon_dst = fs::canonicalize(&dst)
            .map_err(|err| map_io_err("canonicalize unzip dir", dest_dir, err))?;
        if !canon_dst.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "unzip destination escapes jail root",
            ));
        }

        let file = open_read_no_follow(&src).map_err(|err| map_io_err("open zip", src_zip, err))?;
        let mut archive = ZipArchive::new(file).map_err(|err| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("invalid zip archive '{src_zip}': {err}"),
            )
        })?;

        if archive.len() > MAX_UNZIP_ENTRIES {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "zip archive has {} entries, exceeding limit of {MAX_UNZIP_ENTRIES}",
                    archive.len()
                ),
            ));
        }

        let mut declared_total_bytes: u64 = 0;
        let mut validated_paths = Vec::with_capacity(archive.len());
        for idx in 0..archive.len() {
            let entry = archive.by_index_raw(idx).map_err(|err| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("failed reading zip entry {idx}: {err}"),
                )
            })?;
            let raw_name = entry.name().to_string();
            let clean_rel = validate_relative_components(&raw_name)?;
            if !clean_rel.as_os_str().is_empty() {
                let out_path = canon_dst.join(&clean_rel);
                self.verify_ancestors_contained(&out_path)?;
            }

            let uncomp = entry.size();
            let comp = entry.compressed_size();
            declared_total_bytes = declared_total_bytes.checked_add(uncomp).ok_or_else(|| {
                VantaError::new(
                    ErrorCode::LimitExceeded,
                    "zip archive uncompressed size overflows limit",
                )
            })?;
            if declared_total_bytes > MAX_UNZIP_BYTES {
                return Err(VantaError::new(
                    ErrorCode::LimitExceeded,
                    format!(
                        "zip archive uncompressed size exceeds limit of {MAX_UNZIP_BYTES} bytes"
                    ),
                ));
            }
            if uncomp > RATIO_CHECK_MIN_BYTES
                && (comp == 0 || uncomp / comp > MAX_COMPRESSION_RATIO)
            {
                return Err(VantaError::new(
                    ErrorCode::LimitExceeded,
                    format!(
                        "zip entry '{raw_name}' exceeds maximum compression ratio of {MAX_COMPRESSION_RATIO}:1"
                    ),
                ));
            }
            validated_paths.push((raw_name, clean_rel, comp));
        }

        let mut extracted = Vec::with_capacity(archive.len());
        let mut actual_total_bytes: u64 = 0;
        for (idx, (raw_name, clean_rel, compressed_size)) in validated_paths.into_iter().enumerate()
        {
            if clean_rel.as_os_str().is_empty() {
                continue;
            }
            let mut entry = archive.by_index(idx).map_err(|err| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("failed reading zip entry {idx}: {err}"),
                )
            })?;

            let out_path = canon_dst.join(&clean_rel);
            self.verify_ancestors_contained(&out_path)?;

            if entry.is_dir() {
                fs::create_dir_all(&out_path)
                    .map_err(|err| map_io_err("unzip mkdir", &raw_name, err))?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| map_io_err("unzip parent", &raw_name, err))?;
                }
                let remaining = MAX_UNZIP_BYTES.saturating_sub(actual_total_bytes);
                let mut out_file = open_write_no_follow(&out_path)
                    .map_err(|err| map_io_err("unzip create", &raw_name, err))?;
                let written = io::copy(&mut (&mut entry).take(remaining + 1), &mut out_file)
                    .map_err(|err| map_io_err("unzip copy", &raw_name, err))?;
                drop(out_file);
                if written > remaining {
                    let _ = fs::remove_file(&out_path);
                    return Err(VantaError::new(
                        ErrorCode::LimitExceeded,
                        format!(
                            "zip archive actual extracted size exceeds limit of {MAX_UNZIP_BYTES} bytes"
                        ),
                    ));
                }
                if written > RATIO_CHECK_MIN_BYTES
                    && (compressed_size == 0 || written / compressed_size > MAX_COMPRESSION_RATIO)
                {
                    let _ = fs::remove_file(&out_path);
                    return Err(VantaError::new(
                        ErrorCode::LimitExceeded,
                        format!(
                            "zip entry '{raw_name}' actual compression ratio exceeds {MAX_COMPRESSION_RATIO}:1"
                        ),
                    ));
                }
                actual_total_bytes = actual_total_bytes.saturating_add(written);
            }

            let canon_out = fs::canonicalize(&out_path)
                .map_err(|err| map_io_err("canonicalize extracted", &raw_name, err))?;
            if !canon_out.starts_with(&self.jail_root) {
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "extracted zip entry escapes jail root",
                ));
            }
            extracted.push(self.to_relative_string(&canon_out));
        }

        Ok(extracted)
    }

    pub fn watch(&self, rel_path: &str, max_events: usize) -> Result<FsWatcher, VantaError> {
        let target = self.resolve_existing(rel_path)?;
        let cap = max_events.max(1);
        let (tx, rx) = mpsc::channel(cap);
        let jail_root = self.jail_root.clone();

        let mut watcher =
            notify::recommended_watcher(move |res: Result<NotifyEvent, notify::Error>| {
                if let Ok(event) = res {
                    let paths: Vec<String> = event
                        .paths
                        .into_iter()
                        .filter_map(|p| {
                            let stripped = p.strip_prefix(&jail_root).ok()?;
                            Some(stripped.to_string_lossy().replace('\\', "/"))
                        })
                        .collect();
                    let _ = tx.try_send(FsWatchEvent {
                        kind: format!("{:?}", event.kind),
                        paths,
                    });
                }
            })
            .map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed to initialize fs watcher: {err}"),
                )
            })?;

        watcher
            .watch(&target, RecursiveMode::Recursive)
            .map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed to watch path '{rel_path}': {err}"),
                )
            })?;

        Ok(FsWatcher {
            _watcher: watcher,
            rx,
        })
    }

    fn resolve_existing(&self, rel_path: &str) -> Result<PathBuf, VantaError> {
        let clean_rel = validate_relative_components(rel_path)?;
        let candidate = if clean_rel.as_os_str().is_empty() {
            self.jail_root.clone()
        } else {
            self.jail_root.join(&clean_rel)
        };

        self.verify_ancestors_contained(&candidate)?;

        let canonical = fs::canonicalize(&candidate).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                VantaError::new(ErrorCode::NotFound, format!("path '{rel_path}' not found"))
            } else {
                map_io_err("canonicalize", rel_path, err)
            }
        })?;

        if !canonical.starts_with(&self.jail_root) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                format!("path '{rel_path}' escapes jail root"),
            ));
        }

        Ok(canonical)
    }

    fn resolve_for_write(&self, rel_path: &str) -> Result<PathBuf, VantaError> {
        let clean_rel = validate_relative_components(rel_path)?;
        if clean_rel.as_os_str().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "target path must not be empty",
            ));
        }
        let candidate = self.jail_root.join(&clean_rel);
        self.verify_ancestors_contained(&candidate)?;
        Ok(candidate)
    }

    fn verify_ancestors_contained(&self, candidate: &Path) -> Result<(), VantaError> {
        let rel = candidate.strip_prefix(&self.jail_root).map_err(|_| {
            VantaError::new(ErrorCode::PolicyDenied, "path is outside jail root prefix")
        })?;

        let mut cursor = self.jail_root.clone();
        for comp in rel.components() {
            cursor.push(comp);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        match fs::canonicalize(&cursor) {
                            Ok(resolved) => {
                                if !resolved.starts_with(&self.jail_root) {
                                    return Err(VantaError::new(
                                        ErrorCode::PolicyDenied,
                                        "symlink target escapes jail root",
                                    ));
                                }
                            }
                            Err(_) => {
                                return Err(VantaError::new(
                                    ErrorCode::PolicyDenied,
                                    "dangling symlink rejected inside jail",
                                ));
                            }
                        }
                    } else if let Ok(resolved) = fs::canonicalize(&cursor)
                        && !resolved.starts_with(&self.jail_root)
                    {
                        return Err(VantaError::new(
                            ErrorCode::PolicyDenied,
                            "path component escapes jail root",
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    break;
                }
                Err(err) => {
                    return Err(VantaError::new(
                        ErrorCode::Internal,
                        format!("failed to inspect path metadata: {err}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn verify_open_dir_contained(&self, dir: &File) -> Result<(), VantaError> {
        #[cfg(target_os = "linux")]
        {
            let actual = fs::read_link(handle_path(dir))
                .map_err(|err| map_io_err("zip resolve dir", ".", err))?;
            if !actual.starts_with(&self.jail_root) {
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "zip source directory escapes jail root",
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = dir;
        Ok(())
    }

    fn zip_walk(
        &self,
        dir: &File,
        dir_path: &Path,
        zip_prefix: &str,
        writer: &mut ZipWriter<File>,
        options: SimpleFileOptions,
    ) -> Result<(), VantaError> {
        #[cfg(target_os = "linux")]
        let base = handle_path(dir);
        #[cfg(not(target_os = "linux"))]
        let base = {
            let _ = dir;
            dir_path.to_path_buf()
        };

        let mut names = fs::read_dir(&base)
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|e| e.file_name()))
                    .collect::<io::Result<Vec<_>>>()
            })
            .map_err(|err| map_io_err("zip read_dir", &dir_path.to_string_lossy(), err))?;
        names.sort();

        for name in names {
            let source = base.join(&name);
            let path = dir_path.join(&name);
            let display = path.to_string_lossy();
            let zip_name = format!("{zip_prefix}{}", name.to_string_lossy().replace('\\', "/"));

            let file_type = fs::symlink_metadata(&source)
                .map_err(|err| map_io_err("zip stat", &display, err))?
                .file_type();
            if file_type.is_symlink() {
                let contained =
                    fs::canonicalize(&path).is_ok_and(|target| target.starts_with(&self.jail_root));
                if contained {
                    continue;
                }
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "zip source contains symlink escaping jail root",
                ));
            }
            if !file_type.is_dir() && !file_type.is_file() {
                continue;
            }

            let mut handle = open_source_no_follow(&source)
                .map_err(|err| map_io_err("zip open", &display, err))?;

            let meta = handle
                .metadata()
                .map_err(|err| map_io_err("zip stat", &display, err))?;
            if meta.is_dir() {
                let dir_name = format!("{zip_name}/");
                writer
                    .add_directory(dir_name.as_str(), options)
                    .map_err(|err| {
                        VantaError::new(
                            ErrorCode::Internal,
                            format!("zip add_directory failed: {err}"),
                        )
                    })?;
                self.zip_walk(&handle, &path, &dir_name, writer, options)?;
            } else if meta.is_file() {
                let mut buf = Vec::new();
                handle
                    .read_to_end(&mut buf)
                    .map_err(|err| map_io_err("zip read file", &display, err))?;
                writer.start_file(zip_name, options).map_err(|err| {
                    VantaError::new(ErrorCode::Internal, format!("zip start_file failed: {err}"))
                })?;
                writer.write_all(&buf).map_err(|err| {
                    VantaError::new(ErrorCode::Internal, format!("zip write_all failed: {err}"))
                })?;
            }
        }
        Ok(())
    }

    fn entry_from_canonical(&self, canonical: &Path) -> Result<FsEntry, VantaError> {
        let meta = fs::metadata(canonical)
            .map_err(|err| map_io_err("stat", &canonical.to_string_lossy(), err))?;
        Ok(FsEntry {
            path: self.to_relative_string(canonical),
            is_dir: meta.is_dir(),
            is_file: meta.is_file(),
            size_bytes: meta.len(),
            modified_ms: modified_ms(&meta),
        })
    }

    fn to_relative_string(&self, canonical: &Path) -> String {
        canonical
            .strip_prefix(&self.jail_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }
}

fn validate_relative_components(rel_path: &str) -> Result<PathBuf, VantaError> {
    if rel_path.starts_with('/') || rel_path.starts_with('\\') {
        return Err(VantaError::new(
            ErrorCode::PolicyDenied,
            format!("absolute path '{rel_path}' is denied inside jail"),
        ));
    }

    let path = Path::new(rel_path);
    if path.is_absolute() {
        return Err(VantaError::new(
            ErrorCode::PolicyDenied,
            format!("absolute path '{rel_path}' is denied inside jail"),
        ));
    }

    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    format!("path traversal '{rel_path}' is denied inside jail"),
                ));
            }
        }
    }
    Ok(clean)
}

fn modified_ms(meta: &Metadata) -> Option<u64> {
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_millis()).ok()
}

fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(nix::libc::O_NOFOLLOW);
    opts.open(path)
}

fn open_source_no_follow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    opts.open(path)
}

#[cfg(target_os = "linux")]
fn handle_path(handle: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()))
}

fn open_write_no_follow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.custom_flags(nix::libc::O_NOFOLLOW);
    opts.open(path)
}

fn map_io_err(op: &str, path: &str, err: io::Error) -> VantaError {
    #[cfg(unix)]
    if err.raw_os_error() == Some(nix::libc::ELOOP) {
        return VantaError::new(
            ErrorCode::PolicyDenied,
            format!("{op} '{path}' rejected symlink (O_NOFOLLOW): {err}"),
        );
    }
    let code = match err.kind() {
        io::ErrorKind::NotFound => ErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => ErrorCode::PolicyDenied,
        io::ErrorKind::AlreadyExists => ErrorCode::AlreadyExists,
        _ => ErrorCode::Internal,
    };
    VantaError::new(code, format!("{op} '{path}' failed: {err}"))
}
