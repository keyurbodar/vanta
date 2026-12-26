use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use vanta_engines::EngineLocator;
use vanta_policy::EgressConfig;
use vanta_proto::{EngineKind, ErrorCode, RenderMode, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenSize {
    pub width: u16,
    pub height: u16,
}

impl Default for ScreenSize {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
        }
    }
}

impl fmt::Display for ScreenSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl FromStr for ScreenSize {
    type Err = VantaError;

    fn from_str(text: &str) -> Result<Self, VantaError> {
        let side = |text: &str| text.parse().ok().filter(|n| (64..=16_384).contains(n));
        text.split_once(['x', 'X'])
            .and_then(|(width, height)| {
                Some(Self {
                    width: side(width)?,
                    height: side(height)?,
                })
            })
            .ok_or_else(|| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    "a screen size looks like 1920x1080, with sides from 64 to 16384",
                )
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpPorts {
    pub first: u16,
    pub last: u16,
}

impl FromStr for UdpPorts {
    type Err = VantaError;

    fn from_str(text: &str) -> Result<Self, VantaError> {
        let (first, last) = text.split_once('-').unwrap_or((text, text));
        match (first.parse(), last.parse()) {
            (Ok(first), Ok(last)) if 0 < first && first <= last => Ok(Self { first, last }),
            _ => Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "a port range looks like 40000-40049",
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub node_name: String,
    pub zone: String,
    pub pid1: bool,
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub bind_addr: SocketAddr,

    pub cdp_port: u16,
    pub jail_root: PathBuf,
    pub display: Option<String>,
    pub jwt_secret: Option<String>,

    pub api_token: Option<String>,
    pub listen_port: Option<u16>,
    pub ctl_endpoint: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub ctl_pin: Option<PathBuf>,
    pub ctl_ca: Option<PathBuf>,

    pub profile_root: Option<PathBuf>,

    pub allow_origins: Vec<String>,

    pub egress_config: EgressConfig,

    pub engine_locator: Option<EngineLocator>,

    pub no_sandbox: bool,

    pub webrtc_public_ip: Option<IpAddr>,

    pub webrtc_udp_ports: Option<UdpPorts>,

    pub screen_size: ScreenSize,

    pub warm_pool_min: usize,

    pub warm_pool_max: usize,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            node_name: "vanta-node-local".to_string(),
            zone: "local".to_string(),
            pid1: false,
            engine: EngineKind::Chrome,
            render_mode: RenderMode::Headless,
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10001),
            cdp_port: 0,
            jail_root: std::env::temp_dir().join("vanta-node-jail"),
            display: None,
            jwt_secret: None,
            api_token: None,
            listen_port: None,
            ctl_endpoint: None,
            tls_cert: None,
            tls_key: None,
            ctl_pin: None,
            ctl_ca: None,
            profile_root: None,
            allow_origins: Vec::new(),
            egress_config: EgressConfig::default(),
            engine_locator: None,
            no_sandbox: false,
            webrtc_public_ip: None,
            webrtc_udp_ports: None,
            screen_size: ScreenSize::default(),
            warm_pool_min: 0,
            warm_pool_max: 1,
        }
    }
}

fn is_set(secret: Option<&String>) -> bool {
    secret.is_some_and(|secret| !secret.is_empty())
}

impl NodeConfig {
    pub fn check_exposure(&self) -> Result<(), VantaError> {
        if self.bind_addr.ip().to_canonical().is_loopback() {
            return Ok(());
        }
        let missing: Vec<&str> = [
            (
                "--api-token (VANTA_API_TOKEN)",
                is_set(self.api_token.as_ref()),
            ),
            (
                "--jwt-secret (VANTA_JWT_SECRET)",
                is_set(self.jwt_secret.as_ref()),
            ),
        ]
        .into_iter()
        .filter_map(|(name, set)| (!set).then_some(name))
        .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!(
                "--bind {} is reachable from the network: set {}",
                self.bind_addr,
                missing.join(" and ")
            ),
        ))
    }

    pub fn advertised_ip(&self) -> Option<IpAddr> {
        self.webrtc_public_ip.or_else(|| {
            let bound = self.bind_addr.ip().to_canonical();
            (!bound.is_loopback() && !bound.is_unspecified()).then_some(bound)
        })
    }

    pub fn profile_root(&self) -> PathBuf {
        self.profile_root.clone().unwrap_or_else(|| {
            let mut name = self.jail_root.file_name().unwrap_or_default().to_owned();
            name.push("-profiles");
            self.jail_root.with_file_name(name)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_specific_bind_address_is_advertised_unless_another_is_given() {
        let advertised = |bind: &str, public: Option<&str>| {
            let config = NodeConfig {
                bind_addr: bind.parse().unwrap(),
                webrtc_public_ip: public.map(|ip| ip.parse().unwrap()),
                ..NodeConfig::default()
            };
            config.advertised_ip().map(|ip| ip.to_string())
        };
        assert_eq!(advertised("10.1.2.3:1", None).unwrap(), "10.1.2.3");
        assert_eq!(advertised("[2001:db8::1]:1", None).unwrap(), "2001:db8::1");
        assert_eq!(advertised("[::ffff:10.1.2.3]:1", None).unwrap(), "10.1.2.3");
        for quiet in ["127.0.0.1:1", "[::1]:1", "0.0.0.0:1", "[::]:1"] {
            assert_eq!(advertised(quiet, None), None, "{quiet}");
        }
        let given = advertised("10.1.2.3:1", Some("203.0.113.7"));
        assert_eq!(given.unwrap(), "203.0.113.7");
    }

    #[test]
    fn sizes_and_ranges_are_checked() {
        let size: ScreenSize = "2560x1440".parse().unwrap();
        assert_eq!((size.width, size.height), (2560, 1440));
        assert_eq!(size.to_string(), "2560x1440");
        assert_eq!(ScreenSize::default().to_string(), "1920x1080");
        for bad in [
            "",
            "1920",
            "0x5",
            "1920x",
            "1920x1080x24",
            "-1x99",
            "99999x99",
        ] {
            assert!(bad.parse::<ScreenSize>().is_err(), "{bad}");
        }
        let range: UdpPorts = "40000-40049".parse().unwrap();
        assert_eq!((range.first, range.last), (40_000, 40_049));
        assert!("5000".parse::<UdpPorts>().is_ok());
        for bad in ["", "0-5", "9-8", "1-70000", "a-b"] {
            assert!(bad.parse::<UdpPorts>().is_err(), "{bad}");
        }
    }
}
