use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EngineKind {
    #[default]
    Chrome,
    BloodBrowser,
    Firefox,
    Lightpanda,
    Obscura,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::BloodBrowser => "blood-browser",
            Self::Firefox => "firefox",
            Self::Lightpanda => "lightpanda",
            Self::Obscura => "obscura",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "chrome" | "chromium" => Some(Self::Chrome),
            "blood-browser" | "blood" => Some(Self::BloodBrowser),
            "firefox" => Some(Self::Firefox),
            "lightpanda" => Some(Self::Lightpanda),
            "obscura" => Some(Self::Obscura),
            _ => None,
        }
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RenderMode {
    #[default]
    Headless,
    Headful,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ControlMode {
    #[default]
    AgentActive,
    HumanControl,
    ReadOnlyLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileMode {
    #[default]
    ReadWrite,
    ReadOnly,
    Fork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionState {
    WarmIdle,
    Allocating,
    Booting,
    Ready,
    Active,
    Escalating,
    Hibernating,
    Hibernated,
    Draining,
    Closed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            device_scale_factor: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub viewport: Viewport,
    pub profile: Option<String>,
    pub profile_mode: ProfileMode,
    pub vps_target: Option<String>,
    pub zone: Option<String>,
    pub proxy_url: Option<String>,
    pub user_agent: Option<String>,
    pub idle_timeout_secs: u64,
    pub read_only_default: bool,
    pub stealth: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            engine: EngineKind::Chrome,
            render_mode: RenderMode::Headless,
            viewport: Viewport::default(),
            profile: None,
            profile_mode: ProfileMode::ReadWrite,
            vps_target: None,
            zone: None,
            proxy_url: None,
            user_agent: None,
            idle_timeout_secs: 3600,
            read_only_default: false,
            stealth: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: Option<String>,
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub state: SessionState,
    pub control_mode: ControlMode,
    pub node_id: String,
    pub profile: Option<String>,
    pub current_url: String,
    pub live_view_url: Option<String>,
    pub readonly_url: Option<String>,
    pub cdp_ws_url: Option<String>,
    pub created_at_ms: i64,
    pub last_active_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CookieEntry {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: f64,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageEntry {
    pub origin: String,
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortableSessionState {
    pub url: String,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub viewport: Viewport,
    pub cookies: Vec<CookieEntry>,
    pub local_storage: Vec<StorageEntry>,
    pub session_storage: Vec<StorageEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeHealth {
    Healthy,
    Degraded,
    Draining,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: String,
    pub name: String,
    pub zone: String,
    pub endpoint: String,
    pub health: NodeHealth,
    pub engines: Vec<EngineKind>,
    pub supports_headful: bool,
    pub warm_chrome_slots: u32,
    pub total_ram_mb: u64,
    pub free_ram_mb: u64,
    pub cpu_cores: u32,
    pub active_sessions: u32,
    pub tags: Vec<String>,
    pub last_heartbeat_ms: i64,
}
