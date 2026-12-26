use crate::errors::VantaError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandGroup {
    NavigateRead,
    Interact,
    Wait,
    CaptureDiff,
    PageNetwork,
    TabsFramesDialogs,
    DebugPerf,
    ComputerOs,
    SessionsAuthProfile,
    VpsFleet,
    WorkflowsFlows,
    IntegrationsSetup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: &'static str,
    pub group: CommandGroup,
    pub summary: &'static str,
    pub mutates_page: bool,
    pub requires_session: bool,
    pub expose_mcp: bool,
    pub expose_lua: bool,
    pub input_schema_json: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRequest {
    pub session_id: Option<String>,
    pub command: String,
    pub args_json: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResponse {
    pub ok: bool,
    pub data_json: String,
    pub error: Option<VantaError>,
    pub duration_ms: u64,
}

impl CommandResponse {
    pub fn ok(data_json: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            ok: true,
            data_json: data_json.into(),
            error: None,
            duration_ms,
        }
    }

    pub fn err(error: VantaError, duration_ms: u64) -> Self {
        Self {
            ok: false,
            data_json: "null".to_string(),
            error: Some(error),
            duration_ms,
        }
    }
}

const EMPTY_OBJ: &str = r#"{"type":"object","properties":{}}"#;
const URL_SCHEMA: &str =
    r#"{"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}"#;
const TARGET_SCHEMA: &str =
    r#"{"type":"object","properties":{"target":{"type":"string"}},"required":["target"]}"#;
const FILL_SCHEMA: &str = r#"{"type":"object","properties":{"target":{"type":"string"},"value":{"type":"string"}},"required":["target","value"]}"#;
const SCRIPT_SCHEMA: &str =
    r#"{"type":"object","properties":{"script":{"type":"string"}},"required":["script"]}"#;
const FETCH_SCHEMA: &str = r#"{"type":"object","properties":{"url":{"type":"string"},"method":{"type":"string","description":"Defaults to GET"},"headers":{"type":"object","additionalProperties":{"type":"string"}},"body":{"type":"string"},"max_redirects":{"type":"integer","minimum":0}},"required":["url"]}"#;
const LUA_SCHEMA: &str = r#"{"type":"object","properties":{"script":{"type":"string"},"max_steps":{"type":"integer"},"tools":{"type":"array","items":{"type":"string"}}},"required":["script"]}"#;

#[allow(clippy::too_many_arguments)]
const fn cmd(
    name: &'static str,
    group: CommandGroup,
    summary: &'static str,
    mutates_page: bool,
    requires_session: bool,
    expose_mcp: bool,
    expose_lua: bool,
    input_schema_json: &'static str,
) -> CommandSpec {
    CommandSpec {
        name,
        group,
        summary,
        mutates_page,
        requires_session,
        expose_mcp,
        expose_lua,
        input_schema_json,
    }
}

pub static CANONICAL_COMMANDS: &[CommandSpec] = &[
    cmd(
        "open",
        CommandGroup::NavigateRead,
        "Navigate to URL (opens or claims warm session)",
        true,
        false,
        true,
        true,
        URL_SCHEMA,
    ),
    cmd(
        "back",
        CommandGroup::NavigateRead,
        "Navigate back in history",
        true,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "forward",
        CommandGroup::NavigateRead,
        "Navigate forward in history",
        true,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "reload",
        CommandGroup::NavigateRead,
        "Reload current page",
        true,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "read",
        CommandGroup::NavigateRead,
        "Extract clean readable Markdown/text",
        false,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "fetch",
        CommandGroup::NavigateRead,
        "Tier-0 stealth HTTP/2/3 fetch without booting a browser",
        false,
        false,
        true,
        true,
        FETCH_SCHEMA,
    ),
    cmd(
        "snapshot",
        CommandGroup::NavigateRead,
        "Capture compact AXTree snapshot or delta diff with @eN refs",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"interactive":{"type":"boolean"},"compact":{"type":"boolean"},"diff":{"type":"boolean"},"depth":{"type":"integer"},"selector":{"type":"string"}}}"#,
    ),
    cmd(
        "get",
        CommandGroup::NavigateRead,
        "Read text, html, value, attr, title, url, count, box, or styles",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"kind":{"type":"string"},"target":{"type":"string"},"attr":{"type":"string"}},"required":["kind"]}"#,
    ),
    cmd(
        "is",
        CommandGroup::NavigateRead,
        "Check visible, enabled, or checked state",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"kind":{"type":"string"},"target":{"type":"string"}},"required":["kind","target"]}"#,
    ),
    cmd(
        "click",
        CommandGroup::Interact,
        "Click @eN ref or selector with actionability checks",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "dblclick",
        CommandGroup::Interact,
        "Double-click element",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "fill",
        CommandGroup::Interact,
        "Clear and fill input element",
        true,
        true,
        true,
        true,
        FILL_SCHEMA,
    ),
    cmd(
        "type",
        CommandGroup::Interact,
        "Type text with keystroke events",
        true,
        true,
        true,
        true,
        FILL_SCHEMA,
    ),
    cmd(
        "press",
        CommandGroup::Interact,
        "Press keyboard key or chord",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}"#,
    ),
    cmd(
        "hover",
        CommandGroup::Interact,
        "Hover over element",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "focus",
        CommandGroup::Interact,
        "Focus element",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "select",
        CommandGroup::Interact,
        "Select option in dropdown",
        true,
        true,
        true,
        true,
        FILL_SCHEMA,
    ),
    cmd(
        "check",
        CommandGroup::Interact,
        "Check checkbox/radio",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "uncheck",
        CommandGroup::Interact,
        "Uncheck checkbox",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "scroll",
        CommandGroup::Interact,
        "Scroll page or element",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"direction":{"type":"string"},"amount":{"type":"integer"},"target":{"type":"string"}}}"#,
    ),
    cmd(
        "scrollintoview",
        CommandGroup::Interact,
        "Scroll an element into view",
        true,
        true,
        true,
        true,
        TARGET_SCHEMA,
    ),
    cmd(
        "drag",
        CommandGroup::Interact,
        "Drag from source to target",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"source":{"type":"string"},"target":{"type":"string"}},"required":["source","target"]}"#,
    ),
    cmd(
        "upload",
        CommandGroup::Interact,
        "Upload file(s) to file input",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"target":{"type":"string"},"files":{"type":"array","items":{"type":"string"}}},"required":["target","files"]}"#,
    ),
    cmd(
        "mouse",
        CommandGroup::Interact,
        "Low-level mouse move/down/up/wheel",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"}},"required":["action"]}"#,
    ),
    cmd(
        "keyboard",
        CommandGroup::Interact,
        "Low-level keyboard down/up/insert",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"key":{"type":"string"},"text":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "find",
        CommandGroup::Interact,
        "Semantic locator (role, text, label, placeholder, testid)",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"by":{"type":"string"},"value":{"type":"string"},"action":{"type":"string"}},"required":["by","value"]}"#,
    ),
    cmd(
        "wait",
        CommandGroup::Wait,
        "Wait for selector, text, url, load, networkidle, fn, or ms",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"selector":{"type":"string"},"text":{"type":"string"},"url":{"type":"string"},"load":{"type":"string"},"ms":{"type":"integer"}}}"#,
    ),
    cmd(
        "screenshot",
        CommandGroup::CaptureDiff,
        "Capture viewport or full-page screenshot",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"path":{"type":"string"},"full_page":{"type":"boolean"}}}"#,
    ),
    cmd(
        "pdf",
        CommandGroup::CaptureDiff,
        "Export current page as PDF",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
    ),
    cmd(
        "record",
        CommandGroup::CaptureDiff,
        "Start, stop, mark, list, download, or delete H.264/WebM recording",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"recorder_id":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "download",
        CommandGroup::CaptureDiff,
        "Trigger or wait for file download",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"target":{"type":"string"},"path":{"type":"string"}}}"#,
    ),
    cmd(
        "diff",
        CommandGroup::CaptureDiff,
        "Diff snapshots, screenshots, or two URLs",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"kind":{"type":"string"},"baseline":{"type":"string"}},"required":["kind"]}"#,
    ),
    cmd(
        "cookies",
        CommandGroup::PageNetwork,
        "Get, set, or clear cookies",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "storage",
        CommandGroup::PageNetwork,
        "Read or mutate localStorage/sessionStorage",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"kind":{"type":"string"},"action":{"type":"string"}},"required":["kind","action"]}"#,
    ),
    cmd(
        "network",
        CommandGroup::PageNetwork,
        "Route, intercept, list requests, or export HAR",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"pattern":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "headers",
        CommandGroup::PageNetwork,
        "Set or clear extra HTTP headers sent with every request",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string","enum":["set","clear"]},"headers":{"type":"object","additionalProperties":{"type":"string"}}}}"#,
    ),
    cmd(
        "set",
        CommandGroup::PageNetwork,
        "Configure viewport, device, geo, tz, ua, media, offline, headers, egress",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"setting":{"type":"string"},"value":{"type":"string"}},"required":["setting"]}"#,
    ),
    cmd(
        "state",
        CommandGroup::PageNetwork,
        "Save or load cookies, web storage, and URL as portable session state",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string","enum":["save","load"]},"path":{"type":"string"},"state":{"type":"object"}},"required":["action"]}"#,
    ),
    cmd(
        "clipboard",
        CommandGroup::PageNetwork,
        "Read or write session clipboard",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"text":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "eval",
        CommandGroup::PageNetwork,
        "Evaluate JavaScript expression in page",
        true,
        true,
        true,
        true,
        SCRIPT_SCHEMA,
    ),
    cmd(
        "tab",
        CommandGroup::TabsFramesDialogs,
        "List, open, switch, or close browser tabs",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"index":{"type":"integer"},"url":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "frame",
        CommandGroup::TabsFramesDialogs,
        "Switch active frame or return to main frame",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"selector":{"type":"string"}}}"#,
    ),
    cmd(
        "dialog",
        CommandGroup::TabsFramesDialogs,
        "Accept or dismiss alert/confirm/prompt dialog",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"text":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "console",
        CommandGroup::DebugPerf,
        "Read console messages",
        false,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "errors",
        CommandGroup::DebugPerf,
        "Read uncaught page errors",
        false,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "trace",
        CommandGroup::DebugPerf,
        "Start or stop CDP execution trace",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "profiler",
        CommandGroup::DebugPerf,
        "Start or stop the JavaScript CPU profiler",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string","enum":["start","stop"]},"path":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "highlight",
        CommandGroup::DebugPerf,
        "Outline an element on the page, or clear the outline without a target",
        false,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"target":{"type":"string"}}}"#,
    ),
    cmd(
        "vitals",
        CommandGroup::DebugPerf,
        "Measure Web Vitals (LCP, CLS, INP, TTFB)",
        false,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "a11y",
        CommandGroup::DebugPerf,
        "Run accessibility audit on current page",
        false,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
    cmd(
        "computer",
        CommandGroup::ComputerOs,
        "OS-level mouse, keyboard, screenshot, cursor, and batch input",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "fs",
        CommandGroup::ComputerOs,
        "Node filesystem read, write, list, zip/zstd transfer, and watch",
        false,
        true,
        true,
        false,
        r#"{"type":"object","properties":{"action":{"type":"string"},"path":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "proc",
        CommandGroup::ComputerOs,
        "Node process exec, PTY spawn, stdin/stdout stream, resize, kill",
        false,
        true,
        true,
        false,
        r#"{"type":"object","properties":{"action":{"type":"string"},"command":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "session",
        CommandGroup::SessionsAuthProfile,
        "List, inspect, mint URL, toggle read-only, takeover, escalate, hibernate, resume, or close session",
        false,
        false,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"id":{"type":"string"},"engine":{"type":"string"},"read_only":{"type":"boolean"}},"required":["action"]}"#,
    ),
    cmd(
        "profile",
        CommandGroup::SessionsAuthProfile,
        "Create, list, clone, sync, push, pull, or delete encrypted profiles",
        false,
        false,
        true,
        false,
        r#"{"type":"object","properties":{"action":{"type":"string"},"name":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "auth",
        CommandGroup::SessionsAuthProfile,
        "Manage encrypted auth vault entries and login helpers",
        true,
        false,
        false,
        false,
        r#"{"type":"object","properties":{"action":{"type":"string","enum":["save","get","list","delete"]},"name":{"type":"string"},"url":{"type":"string"},"username":{"type":"string"},"password":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "vps",
        CommandGroup::VpsFleet,
        "Init, add, list, inspect, drain, or remove VPS nodes",
        false,
        false,
        true,
        false,
        r#"{"type":"object","properties":{"action":{"type":"string"},"name":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "run",
        CommandGroup::WorkflowsFlows,
        "Execute sandboxed Lua workflow script with step/memory limits and JSONL trace",
        true,
        false,
        true,
        false,
        LUA_SCHEMA,
    ),
    cmd(
        "script",
        CommandGroup::WorkflowsFlows,
        "Run a sandboxed Lua workflow script (same as run)",
        true,
        false,
        true,
        false,
        LUA_SCHEMA,
    ),
    cmd(
        "batch",
        CommandGroup::WorkflowsFlows,
        "Execute multi-step declarative command batch in 1 RTT",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"steps":{"type":"array"}},"required":["steps"]}"#,
    ),
    cmd(
        "flow",
        CommandGroup::WorkflowsFlows,
        "Record, inspect, or replay first-party HTTP flows directly",
        true,
        false,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"name":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "webmcp",
        CommandGroup::WorkflowsFlows,
        "Discover and invoke page-exposed WebMCP tools",
        true,
        true,
        true,
        true,
        r#"{"type":"object","properties":{"action":{"type":"string"},"tool":{"type":"string"}},"required":["action"]}"#,
    ),
    cmd(
        "close",
        CommandGroup::IntegrationsSetup,
        "Close active session and flush profile state",
        true,
        true,
        true,
        true,
        EMPTY_OBJ,
    ),
];

pub use self::CANONICAL_COMMANDS as COMMAND_CATALOG;

pub fn canonical_commands() -> &'static [CommandSpec] {
    CANONICAL_COMMANDS
}

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    CANONICAL_COMMANDS.iter().find(|c| c.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_caps::{engine_caps, require_cap};
    use crate::types::{EngineKind, RenderMode, SessionConfig};
    use std::collections::HashSet;

    #[test]
    fn default_engine_is_chrome_not_blood_browser() {
        let cfg = SessionConfig::default();
        assert_eq!(cfg.engine, EngineKind::Chrome);
        assert_eq!(cfg.render_mode, RenderMode::Headless);
    }

    #[test]
    fn engine_kind_round_trips() {
        for kind in [
            EngineKind::Chrome,
            EngineKind::BloodBrowser,
            EngineKind::Firefox,
            EngineKind::Lightpanda,
            EngineKind::Obscura,
        ] {
            assert_eq!(EngineKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(EngineKind::parse("chromium"), Some(EngineKind::Chrome));
        assert_eq!(EngineKind::parse("blood"), Some(EngineKind::BloodBrowser));
        assert_eq!(EngineKind::parse("unknown"), None);
    }

    #[test]
    fn engine_caps_enforced_explicitly() {
        let chrome = engine_caps(EngineKind::Chrome);
        let blood = engine_caps(EngineKind::BloodBrowser);
        assert!(chrome.has_cdp && chrome.has_webrtc_headful && chrome.has_extensions);
        assert!(blood.has_cdp && blood.has_axtree && blood.has_screencast);
        assert!(!blood.has_webrtc_headful && !blood.has_extensions);
        assert!(require_cap(EngineKind::BloodBrowser, "extensions", blood.has_extensions).is_err());
    }

    #[test]
    fn canonical_commands_are_unique_valid_json_and_exclude_plugins() {
        let cmds = canonical_commands();
        assert!(cmds.len() >= 50);
        let mut seen = HashSet::new();
        for c in cmds {
            assert!(seen.insert(c.name), "duplicate command: {}", c.name);
            let parsed: serde_json::Value =
                serde_json::from_str(c.input_schema_json).expect("valid JSON schema");
            assert_eq!(parsed["type"], "object");
        }
        assert!(find_command("snapshot").is_some());
        assert!(find_command("fetch").is_some());
        assert!(find_command("flow").is_some());
        assert!(find_command("run").is_some());
        assert!(find_command("vps").is_some());
        for name in [
            "headers",
            "highlight",
            "profiler",
            "script",
            "scrollintoview",
            "state",
        ] {
            assert!(find_command(name).is_some_and(|c| c.expose_mcp), "{name}");
        }
        assert!(!cmds.iter().any(|c| c.name.contains("plugin")));
    }
}
