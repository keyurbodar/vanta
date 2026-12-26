use crate::host::{Host, HostSet, parse_rule_host, parse_url};
use crate::json::parse_strict;
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddressClass {
    Global,
    Loopback,
    Private,
    LinkLocal,
    Metadata,
    Reserved,
}

const fn v4(a: u8, b: u8, c: u8, d: u8, prefix: u8) -> Ipv4Net {
    Ipv4Net::new_assert(Ipv4Addr::new(a, b, c, d), prefix)
}

const fn v6(a: u16, b: u16, c: u16, prefix: u8) -> Ipv6Net {
    Ipv6Net::new_assert(Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0), prefix)
}

const SPECIAL_V4: [(Ipv4Net, AddressClass); 15] = [
    (v4(0, 0, 0, 0, 8), AddressClass::Reserved),
    (v4(10, 0, 0, 0, 8), AddressClass::Private),
    (v4(100, 64, 0, 0, 10), AddressClass::Private),
    (v4(127, 0, 0, 0, 8), AddressClass::Loopback),
    (v4(169, 254, 0, 0, 16), AddressClass::LinkLocal),
    (v4(172, 16, 0, 0, 12), AddressClass::Private),
    (v4(192, 0, 0, 0, 24), AddressClass::Reserved),
    (v4(192, 0, 2, 0, 24), AddressClass::Reserved),
    (v4(192, 88, 99, 0, 24), AddressClass::Reserved),
    (v4(192, 168, 0, 0, 16), AddressClass::Private),
    (v4(198, 18, 0, 0, 15), AddressClass::Reserved),
    (v4(198, 51, 100, 0, 24), AddressClass::Reserved),
    (v4(203, 0, 113, 0, 24), AddressClass::Reserved),
    (v4(224, 0, 0, 0, 4), AddressClass::Reserved),
    (v4(240, 0, 0, 0, 4), AddressClass::Reserved),
];

const METADATA_V4: [Ipv4Addr; 6] = [
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
    Ipv4Addr::new(169, 254, 170, 23),
    Ipv4Addr::new(100, 100, 100, 200),
    Ipv4Addr::new(192, 0, 0, 192),
    Ipv4Addr::new(168, 63, 129, 16),
];

const METADATA_V6: [Ipv6Addr; 3] = [
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254),
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23),
    Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
];

const SPECIAL_V6: [(Ipv6Net, AddressClass); 7] = [
    (v6(0xfc00, 0, 0, 7), AddressClass::Private),
    (v6(0xfe80, 0, 0, 10), AddressClass::LinkLocal),
    (v6(0xfec0, 0, 0, 10), AddressClass::Private),
    (v6(0x2001, 0, 0, 23), AddressClass::Reserved),
    (v6(0x2001, 0xdb8, 0, 32), AddressClass::Reserved),
    (v6(0x2002, 0, 0, 16), AddressClass::Reserved),
    (v6(0x3fff, 0, 0, 20), AddressClass::Reserved),
];

const GLOBAL_V6: Ipv6Net = v6(0x2000, 0, 0, 3);
const NAT64: Ipv6Net = v6(0x64, 0xff9b, 0, 96);
const MAPPED_V4: Ipv6Net = Ipv6Net::new_assert(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(), 96);

fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    (MAPPED_V4.contains(&ip) || NAT64.contains(&ip))
        .then(|| Ipv4Addr::from_bits((ip.to_bits() & 0xffff_ffff) as u32))
}

fn classify_v4(ip: Ipv4Addr) -> AddressClass {
    if METADATA_V4.contains(&ip) {
        return AddressClass::Metadata;
    }
    SPECIAL_V4
        .iter()
        .find(|(net, _)| net.contains(&ip))
        .map_or(AddressClass::Global, |(_, class)| *class)
}

fn classify_v6(ip: Ipv6Addr) -> AddressClass {
    if let Some(inner) = embedded_v4(ip) {
        return classify_v4(inner);
    }
    if ip.is_loopback() {
        return AddressClass::Loopback;
    }
    if METADATA_V6.contains(&ip) {
        return AddressClass::Metadata;
    }
    if let Some((_, class)) = SPECIAL_V6.iter().find(|(net, _)| net.contains(&ip)) {
        return *class;
    }
    if GLOBAL_V6.contains(&ip) {
        AddressClass::Global
    } else {
        AddressClass::Reserved
    }
}

pub fn classify_ip(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(ip) => classify_v4(ip),
        IpAddr::V6(ip) => classify_v6(ip),
    }
}

fn classify_name(host: &str) -> AddressClass {
    const METADATA: [&str; 6] = [
        "metadata",
        "metadata.google.internal",
        "metadata.goog",
        "metadata.tencentyun.com",
        "instance-data",
        "instance-data.ec2.internal",
    ];
    const INTERNAL: [&str; 4] = [".internal", ".local", ".localdomain", ".home.arpa"];
    if METADATA.contains(&host) {
        AddressClass::Metadata
    } else if host == "localhost" || host.ends_with(".localhost") {
        AddressClass::Loopback
    } else if !host.contains('.') || INTERNAL.iter().any(|suffix| host.ends_with(suffix)) {
        AddressClass::Private
    } else {
        AddressClass::Global
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EgressConfig {
    pub allow: Option<Vec<String>>,
    pub block: Vec<String>,

    pub allow_private_networks: bool,

    pub allow_metadata: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressTarget {
    Blank,
    Address { ip: IpAddr, port: u16 },
    Name { host: String, port: u16 },
}

#[derive(Debug, Clone, Default)]
struct RuleSet {
    hosts: HostSet,
    nets: Vec<IpNet>,
}

impl RuleSet {
    fn new(rules: &[String]) -> Result<Self, VantaError> {
        let mut set = Self::default();
        for rule in rules {
            let rule = rule.trim();
            if rule.contains('/') {
                set.nets.push(parse_net(rule)?);
            } else if let Ok(Host::Ip(ip)) = parse_rule_host(rule) {
                set.nets.push(ip.into());
            } else {
                set.hosts.add(rule)?;
            }
        }
        Ok(set)
    }

    fn covers_ip(&self, ip: IpAddr) -> bool {
        let inner = match ip {
            IpAddr::V4(_) => None,
            IpAddr::V6(ip) => embedded_v4(ip).map(IpAddr::V4),
        };
        self.nets
            .iter()
            .any(|net| net.contains(&ip) || inner.is_some_and(|inner| net.contains(&inner)))
    }
}

fn parse_net(rule: &str) -> Result<IpNet, VantaError> {
    let bad = |why: &str| VantaError::with_detail(ErrorCode::InvalidArgument, why, rule);
    let net: IpNet = rule.parse().map_err(|_| bad("not an address range"))?;
    if net.trunc() != net {
        return Err(bad("range has address bits past its prefix"));
    }
    if matches!(net, IpNet::V6(net) if MAPPED_V4.contains(&net)) {
        return Err(bad("write an IPv4-mapped range as IPv4"));
    }
    Ok(net)
}

fn denied(message: &str, target: &str) -> VantaError {
    VantaError::with_detail(ErrorCode::PolicyDenied, message, target)
}

#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    allow: Option<RuleSet>,
    block: RuleSet,
    allow_private_networks: bool,
    allow_metadata: bool,
}

impl EgressPolicy {
    pub fn new(config: &EgressConfig) -> Result<Self, VantaError> {
        if config.allow.as_ref().is_some_and(Vec::is_empty) {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "egress allowlist is empty: name a destination or remove the list",
            ));
        }
        Ok(Self {
            allow: config.allow.as_deref().map(RuleSet::new).transpose()?,
            block: RuleSet::new(&config.block)?,
            allow_private_networks: config.allow_private_networks,
            allow_metadata: config.allow_metadata,
        })
    }

    pub fn network_policy(&self) -> NetworkEgressPolicy {
        NetworkEgressPolicy {
            filtered: self.allow.is_some(),
        }
    }

    pub fn check_url(&self, url: &str) -> Result<EgressTarget, VantaError> {
        let Some(url) = parse_url(url)? else {
            return Ok(EgressTarget::Blank);
        };
        let port = url.port;
        match url.host {
            Host::Ip(ip) => {
                self.check_ip(ip, false)?;
                Ok(EgressTarget::Address { ip, port })
            }
            Host::Name(host) => {
                self.check_name(&host)?;
                Ok(EgressTarget::Name { host, port })
            }
        }
    }

    pub fn check_resolved_ip(&self, host: &str, ip: IpAddr) -> Result<IpAddr, VantaError> {
        let named = match parse_rule_host(host)? {
            Host::Ip(_) => false,
            Host::Name(name) => self.check_name(&name)?,
        };
        let ip = ip.to_canonical();
        self.check_ip(ip, named)?;
        Ok(ip)
    }

    pub fn check_resolved_ips(
        &self,
        host: &str,
        ips: &[IpAddr],
    ) -> Result<Vec<IpAddr>, VantaError> {
        if ips.is_empty() {
            return Err(VantaError::with_detail(
                ErrorCode::NotFound,
                "host has no addresses",
                host,
            ));
        }
        ips.iter()
            .map(|ip| self.check_resolved_ip(host, *ip))
            .collect()
    }

    fn check_class(&self, class: AddressClass, target: &str) -> Result<(), VantaError> {
        let open = match class {
            AddressClass::Global => true,
            AddressClass::Loopback | AddressClass::Private => self.allow_private_networks,
            AddressClass::Metadata => self.allow_metadata,

            AddressClass::LinkLocal => self.allow_private_networks && self.allow_metadata,
            AddressClass::Reserved => false,
        };
        if open {
            return Ok(());
        }
        let message = match class {
            AddressClass::Metadata => "cloud metadata services are blocked",
            _ => "private and special-purpose networks are blocked",
        };
        Err(VantaError::with_detail(
            ErrorCode::SsrfBlocked,
            message,
            target,
        ))
    }

    fn check_ip(&self, ip: IpAddr, named: bool) -> Result<(), VantaError> {
        let text = ip.to_string();
        if self.block.hosts.matches_any_host() || self.block.covers_ip(ip) {
            return Err(denied("address is blocked by an egress rule", &text));
        }
        self.check_class(classify_ip(ip), &text)?;
        match &self.allow {
            Some(allow) if !named && !allow.hosts.matches_any_host() && !allow.covers_ip(ip) => {
                Err(denied("address is not in the egress allowlist", &text))
            }
            _ => Ok(()),
        }
    }

    fn check_name(&self, host: &str) -> Result<bool, VantaError> {
        if self.block.hosts.contains(host) {
            return Err(denied("host is blocked by an egress rule", host));
        }
        self.check_class(classify_name(host), host)?;
        match &self.allow {
            None => Ok(true),
            Some(allow) if allow.hosts.contains(host) => Ok(true),
            Some(allow) if allow.nets.is_empty() => {
                Err(denied("host is not in the egress allowlist", host))
            }
            Some(_) => Ok(false),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkEgressPolicy {
    pub filtered: bool,
}

impl NetworkEgressPolicy {
    pub fn restore(stored: Option<&str>) -> Self {
        match stored {
            None => Self { filtered: false },
            Some(text) => serde_json::from_str(text).unwrap_or(Self { filtered: true }),
        }
    }

    pub fn check_cdp_command(
        self,
        method: &str,
        params_json: Option<&str>,
    ) -> Result<(), VantaError> {
        const GATED: [&str; 2] = ["Target.createBrowserContext", "Target.sendMessageToTarget"];
        if !self.filtered || !GATED.contains(&method) {
            return Ok(());
        }
        let params = params_json
            .map_or(Ok(Value::Null), parse_strict)
            .map_err(|_| unreadable())?;
        check_gated_command(method, &params)
    }
}

fn unreadable() -> VantaError {
    VantaError::new(
        ErrorCode::PolicyDenied,
        "unreadable CDP command on a session with an egress allowlist",
    )
}

fn check_gated_command(method: &str, params: &Value) -> Result<(), VantaError> {
    match method {
        "Target.createBrowserContext" => {
            let params = match params {
                Value::Null => return Ok(()),
                Value::Object(params) => params,
                _ => return Err(unreadable()),
            };

            match ["proxyServer", "proxyBypassList"]
                .into_iter()
                .find(|name| params.contains_key(*name))
            {
                None => Ok(()),
                Some(name) => Err(denied(
                    "a browser context cannot set its own proxy on a session with an egress allowlist",
                    name,
                )),
            }
        }
        "Target.sendMessageToTarget" => {
            let message = params["message"].as_str().ok_or_else(unreadable)?;
            let inner = parse_strict(message).map_err(|_| unreadable())?;
            let method = inner["method"].as_str().ok_or_else(unreadable)?;

            check_gated_command(method, &inner["params"])
        }
        _ => Ok(()),
    }
}
