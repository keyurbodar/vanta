use crate::config::{NodeConfig, ScreenSize, UdpPorts};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use vanta_policy::EgressConfig;
use vanta_proto::{EngineKind, RenderMode};

#[derive(Debug, Parser)]
#[command(name = "vanta-node", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Serve(ServeArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliEngine {
    Chrome,
    #[value(name = "blood-browser", alias = "blood")]
    BloodBrowser,
    Firefox,
    Lightpanda,
    Obscura,
}

impl From<CliEngine> for EngineKind {
    fn from(value: CliEngine) -> Self {
        match value {
            CliEngine::Chrome => Self::Chrome,
            CliEngine::BloodBrowser => Self::BloodBrowser,
            CliEngine::Firefox => Self::Firefox,
            CliEngine::Lightpanda => Self::Lightpanda,
            CliEngine::Obscura => Self::Obscura,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    #[arg(long, env = "VANTA_PID1", default_value_t = false)]
    pub pid1: bool,

    #[arg(long, env = "VANTA_ENGINE", value_enum, default_value_t = CliEngine::Chrome)]
    pub engine: CliEngine,

    #[arg(long, conflicts_with = "headless", default_value_t = false)]
    pub headful: bool,

    #[arg(long, conflicts_with = "headful", default_value_t = false)]
    pub headless: bool,

    #[arg(long, env = "VANTA_BIND", default_value = "127.0.0.1:10001")]
    pub bind: SocketAddr,

    #[arg(long, env = "VANTA_CDP_PORT", default_value_t = 0)]
    pub cdp_port: u16,

    #[arg(long, env = "VANTA_ALLOW_ORIGIN", value_delimiter = ',')]
    pub allow_origin: Vec<String>,

    #[arg(
        long,
        env = "VANTA_EGRESS_ALLOW",
        value_name = "HOST_OR_CIDR",
        value_delimiter = ','
    )]
    pub egress_allow: Vec<String>,

    #[arg(
        long,
        env = "VANTA_EGRESS_DENY",
        value_name = "HOST_OR_CIDR",
        value_delimiter = ','
    )]
    pub egress_deny: Vec<String>,

    #[arg(long, env = "VANTA_EGRESS_ALLOW_PRIVATE", default_value_t = false)]
    pub egress_allow_private: bool,

    #[arg(long, env = "VANTA_PROFILE_ROOT")]
    pub profile_root: Option<PathBuf>,

    #[arg(long, env = "VANTA_JAIL_ROOT")]
    pub jail_root: Option<PathBuf>,

    #[arg(long, env = "DISPLAY")]
    pub display: Option<String>,

    #[arg(long, env = "VANTA_SCREEN_SIZE", value_name = "WxH", default_value_t = ScreenSize::default())]
    pub screen_size: ScreenSize,

    #[arg(long, env = "VANTA_JWT_SECRET", hide_env_values = true)]
    pub jwt_secret: Option<String>,

    #[arg(long, env = "VANTA_API_TOKEN", hide_env_values = true)]
    pub api_token: Option<String>,

    #[arg(long, env = "VANTA_NODE_NAME", default_value = "vanta-node-local")]
    pub name: String,

    #[arg(long, env = "VANTA_NODE_ZONE", default_value = "local")]
    pub zone: String,

    #[arg(long, env = "VANTA_MESH_LISTEN_PORT")]
    pub listen_port: Option<u16>,

    #[arg(long, env = "VANTA_CTL_ENDPOINT")]
    pub ctl: Option<String>,

    #[arg(long, env = "VANTA_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    #[arg(long, env = "VANTA_TLS_KEY")]
    pub tls_key: Option<PathBuf>,

    #[arg(long, env = "VANTA_CTL_PIN", conflicts_with = "ctl_ca")]
    pub ctl_pin: Option<PathBuf>,

    #[arg(long, env = "VANTA_NO_SANDBOX", default_value_t = false)]
    pub no_sandbox: bool,

    #[arg(long, env = "VANTA_WEBRTC_PUBLIC_IP")]
    pub webrtc_public_ip: Option<IpAddr>,

    #[arg(long, env = "VANTA_WEBRTC_UDP_PORTS", value_name = "FIRST-LAST")]
    pub webrtc_udp_ports: Option<UdpPorts>,

    #[arg(long, env = "VANTA_WARM_POOL_MIN", default_value_t = 0)]
    pub warm_pool_min: usize,

    #[arg(long, env = "VANTA_WARM_POOL_MAX", default_value_t = 1)]
    pub warm_pool_max: usize,

    #[arg(long, env = "VANTA_CTL_CA", conflicts_with = "ctl_pin")]
    pub ctl_ca: Option<PathBuf>,
}

fn non_empty(values: Vec<String>) -> Vec<String> {
    let mut values = values;
    values.retain(|value| !value.trim().is_empty());
    values
}

fn state_dir_profiles() -> Option<PathBuf> {
    let dir = std::env::var_os("STATE_DIRECTORY").filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(dir).join("profiles"))
}

impl ServeArgs {
    pub fn into_node_config(self) -> NodeConfig {
        let render_mode = if self.headful {
            RenderMode::Headful
        } else {
            RenderMode::Headless
        };
        let jail_root = self
            .jail_root
            .unwrap_or_else(|| std::env::temp_dir().join("vanta-node-jail"));
        NodeConfig {
            node_name: self.name,
            zone: self.zone,
            pid1: self.pid1,
            engine: self.engine.into(),
            render_mode,
            bind_addr: self.bind,
            cdp_port: self.cdp_port,
            jail_root,
            profile_root: self.profile_root.or_else(state_dir_profiles),
            allow_origins: non_empty(self.allow_origin),
            egress_config: EgressConfig {
                allow: Some(non_empty(self.egress_allow)).filter(|rules| !rules.is_empty()),
                block: non_empty(self.egress_deny),
                allow_private_networks: self.egress_allow_private,
                ..EgressConfig::default()
            },
            display: self.display,
            jwt_secret: self.jwt_secret,
            api_token: self.api_token,
            listen_port: self.listen_port,
            ctl_endpoint: self.ctl,
            tls_cert: self.tls_cert,
            tls_key: self.tls_key,
            ctl_pin: self.ctl_pin,
            ctl_ca: self.ctl_ca,
            no_sandbox: self.no_sandbox,
            webrtc_public_ip: self.webrtc_public_ip,
            webrtc_udp_ports: self.webrtc_udp_ports,
            screen_size: self.screen_size,
            warm_pool_min: self.warm_pool_min,

            warm_pool_max: self.warm_pool_max.max(self.warm_pool_min),
            ..NodeConfig::default()
        }
    }
}
