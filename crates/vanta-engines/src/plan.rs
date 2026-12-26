use crate::engines;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use vanta_proto::{
    EngineKind, ErrorCode, RenderMode, SessionConfig, VantaError, Viewport, engine_caps,
    require_cap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ControlProtocol {
    Cdp,
    WebDriverBidi,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchOptions {
    pub engine: EngineKind,
    pub render_mode: RenderMode,

    pub debug_port: u16,

    pub viewport: Viewport,

    pub user_data_dir: Option<PathBuf>,
    pub proxy_url: Option<String>,
    pub user_agent: Option<String>,
    pub stealth: bool,

    pub allow_private_networks: bool,

    pub no_sandbox: bool,

    pub display: Option<String>,
    pub extensions: Vec<PathBuf>,
    pub extra_args: Vec<String>,

    pub binary: Option<PathBuf>,
}

impl LaunchOptions {
    pub fn for_engine(engine: EngineKind) -> Self {
        Self {
            engine,
            ..Self::default()
        }
    }
}

impl From<&SessionConfig> for LaunchOptions {
    fn from(config: &SessionConfig) -> Self {
        Self {
            engine: config.engine,
            render_mode: config.render_mode,
            viewport: config.viewport,
            proxy_url: config.proxy_url.clone(),
            user_agent: config.user_agent.clone(),
            stealth: config.stealth,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileFile {
    pub name: String,
    pub contents: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaunchPlan {
    options: LaunchOptions,
    protocol: ControlProtocol,
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    profile_files: Vec<ProfileFile>,
}

impl LaunchPlan {
    pub fn engine(&self) -> EngineKind {
        self.options.engine
    }

    pub fn render_mode(&self) -> RenderMode {
        self.options.render_mode
    }

    pub fn options(&self) -> &LaunchOptions {
        &self.options
    }

    pub fn protocol(&self) -> ControlProtocol {
        self.protocol
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub fn profile_files(&self) -> &[ProfileFile] {
        &self.profile_files
    }
}

pub(crate) struct CommandLine {
    pub protocol: ControlProtocol,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub profile_files: Vec<ProfileFile>,
}

impl CommandLine {
    pub fn cdp(args: Vec<String>) -> Self {
        Self {
            protocol: ControlProtocol::Cdp,
            args,
            env: Vec::new(),
            profile_files: Vec::new(),
        }
    }
}

pub fn build_launch_plan(options: LaunchOptions) -> Result<LaunchPlan, VantaError> {
    let engine = options.engine;
    let caps = engine_caps(engine);
    if options.render_mode == RenderMode::Headful {
        require_cap(engine, "headful", caps.has_webrtc_headful)?;
    }
    if !options.extensions.is_empty() {
        require_cap(engine, "extensions", caps.has_extensions)?;
    }
    validate_viewport(&options.viewport)?;
    if let Some(agent) = &options.user_agent
        && (agent.is_empty() || agent.chars().any(char::is_control))
    {
        return Err(invalid(
            "user agent must be non-empty and free of control characters",
        ));
    }
    if let Some(arg) = options.extra_args.iter().find(|arg| is_managed_flag(arg)) {
        let name = arg.split('=').next().unwrap_or_default();
        return Err(invalid(format!(
            "'{name}' is managed by the launcher; use the matching launch option"
        )));
    }

    let proxy = options
        .proxy_url
        .as_deref()
        .map(ProxyUrl::parse)
        .transpose()?;
    let mut line = match engine {
        EngineKind::Chrome => engines::chrome::command_line(&options, proxy.as_ref())?,
        EngineKind::BloodBrowser => engines::blood_browser::command_line(&options, proxy.as_ref())?,
        EngineKind::Firefox => engines::firefox::command_line(&options, proxy.as_ref())?,
        EngineKind::Lightpanda => engines::lightpanda::command_line(&options, proxy.as_ref())?,
        EngineKind::Obscura => engines::obscura::command_line(&options, proxy.as_ref())?,
    };
    line.args.extend(options.extra_args.iter().cloned());
    if options.render_mode == RenderMode::Headful
        && let Some(display) = &options.display
    {
        line.env.push(("DISPLAY".into(), display.clone()));
    }

    Ok(LaunchPlan {
        program: options
            .binary
            .clone()
            .unwrap_or_else(|| engines::binary_names(engine)[0].into()),
        protocol: line.protocol,
        args: line.args,
        env: line.env,
        profile_files: line.profile_files,
        options,
    })
}

fn is_managed_flag(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or_default();
    name.starts_with("--remote-debugging-")
        || matches!(
            name,
            "--port"
                | "-p"
                | "--host"
                | "--token"
                | "--user-data-dir"
                | "--storage-dir"
                | "-profile"
                | "--profile"
        )
}

pub(crate) fn validate_viewport(viewport: &Viewport) -> Result<(), VantaError> {
    let side = 1..=10_000_000;
    if side.contains(&viewport.width)
        && side.contains(&viewport.height)
        && viewport.device_scale_factor.is_finite()
        && viewport.device_scale_factor > 0.0
    {
        Ok(())
    } else {
        Err(invalid(format!(
            "viewport {}x{}@{} is out of range",
            viewport.width, viewport.height, viewport.device_scale_factor
        )))
    }
}

pub(crate) fn path_arg(path: &Path) -> Result<&str, VantaError> {
    path.to_str()
        .ok_or_else(|| invalid(format!("path '{}' is not UTF-8", path.display())))
}

pub(crate) fn invalid(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyUrl {
    pub raw: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub has_credentials: bool,
}

impl ProxyUrl {
    pub fn parse(raw: &str) -> Result<Self, VantaError> {
        let bad = || invalid("proxy URL must look like scheme://[user:pass@]host:port");
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad());
        }
        let (scheme, rest) = raw.split_once("://").ok_or_else(bad)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (has_credentials, authority) = match rest.rsplit_once('@') {
            Some((_, authority)) => (true, authority),
            None => (false, rest),
        };
        let (host, port) = authority.rsplit_once(':').ok_or_else(bad)?;
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let bracketed = host.starts_with('[') && host.ends_with(']');
        if bare.is_empty()
            || host.contains(['/', '?', '#', ',', ';'])
            || bare.contains(':') != bracketed
        {
            return Err(bad());
        }
        let port = port.parse().ok().filter(|p| *p != 0).ok_or_else(bad)?;
        Ok(Self {
            raw: raw.to_string(),
            scheme: scheme.to_ascii_lowercase(),
            host: host.to_string(),
            port,
            has_credentials,
        })
    }

    pub fn require_scheme(&self, engine: EngineKind, allowed: &[&str]) -> Result<(), VantaError> {
        let supported = allowed.contains(&self.scheme.as_str());
        require_cap(engine, &format!("{} proxy", self.scheme), supported)
    }

    pub fn reject_credentials(&self, engine: EngineKind) -> Result<(), VantaError> {
        require_cap(engine, "proxy credentials at launch", !self.has_credentials)
    }
}
