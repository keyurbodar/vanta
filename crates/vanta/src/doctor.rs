use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use vanta_engines::EngineLocator;
use vanta_proto::EngineKind;

pub const ALL_ENGINES: [EngineKind; 5] = [
    EngineKind::Chrome,
    EngineKind::BloodBrowser,
    EngineKind::Firefox,
    EngineKind::Lightpanda,
    EngineKind::Obscura,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    pub engine: EngineKind,
    pub is_default: bool,
    pub available: bool,
    pub path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub default_engine: EngineKind,
    pub selected_engine: EngineKind,
    pub engines: Vec<EngineStatus>,
    pub display: Option<String>,
    pub x11_available: bool,
    pub ffmpeg_available: bool,
    pub ffmpeg_path: Option<String>,
    pub ready: bool,
}

pub fn run_doctor(selected_engine: EngineKind) -> DoctorReport {
    let locator = EngineLocator::from_env();
    let display = std::env::var("DISPLAY").ok().filter(|v| !v.is_empty());
    let ffmpeg_path = find_in_path("ffmpeg");
    build_doctor_report(selected_engine, &locator, display, ffmpeg_path)
}

pub fn build_doctor_report(
    selected_engine: EngineKind,
    locator: &EngineLocator,
    display: Option<String>,
    ffmpeg_path: Option<PathBuf>,
) -> DoctorReport {
    let mut engines = Vec::with_capacity(ALL_ENGINES.len());
    for engine in ALL_ENGINES {
        let status = match locator.locate(engine) {
            Ok(path) => EngineStatus {
                engine,
                is_default: engine == EngineKind::Chrome,
                available: true,
                path: Some(path.display().to_string()),
                error: None,
            },
            Err(err) => EngineStatus {
                engine,
                is_default: engine == EngineKind::Chrome,
                available: false,
                path: None,
                error: Some(err.message),
            },
        };
        engines.push(status);
    }

    let ready = engines.iter().any(|e| e.available);
    let x11_available = display.is_some();
    let ffmpeg_available = ffmpeg_path.is_some();

    DoctorReport {
        default_engine: EngineKind::default(),
        selected_engine,
        engines,
        display,
        x11_available,
        ffmpeg_available,
        ffmpeg_path: ffmpeg_path.map(|p| p.display().to_string()),
        ready,
    }
}

pub fn format_doctor_table(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Vanta Doctor (default: {}, selected: {})",
        report.default_engine, report.selected_engine
    );
    let _ = writeln!(out, "{:<15} {:<10} DETAIL", "ENGINE", "STATUS");
    let _ = writeln!(out, "{}", "-".repeat(64));

    for eng in &report.engines {
        let label = if eng.is_default {
            format!("{}*", eng.engine)
        } else {
            eng.engine.to_string()
        };
        let status = if eng.available { "ok" } else { "missing" };
        let detail = eng
            .path
            .as_deref()
            .or(eng.error.as_deref())
            .unwrap_or("unavailable");
        let _ = writeln!(out, "{label:<15} {status:<10} {detail}");
    }

    let _ = writeln!(out, "{}", "-".repeat(64));
    let display_val = report.display.as_deref().unwrap_or("unset");
    let x11_status = if report.x11_available { "ok" } else { "unset" };
    let _ = writeln!(
        out,
        "{:<15} {:<10} DISPLAY={display_val}",
        "x11", x11_status
    );

    let ffmpeg_status = if report.ffmpeg_available {
        "ok"
    } else {
        "missing"
    };
    let ffmpeg_detail = report.ffmpeg_path.as_deref().unwrap_or("not found in PATH");
    let _ = writeln!(
        out,
        "{:<15} {:<10} {ffmpeg_detail}",
        "ffmpeg", ffmpeg_status
    );
    out
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable(candidate))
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
