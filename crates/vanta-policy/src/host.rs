use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Host {
    Ip(IpAddr),
    Name(String),
}

impl Host {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Ip(ip) => ip.to_string(),
            Self::Name(name) => name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebUrl {
    pub(crate) scheme: &'static str,
    pub(crate) host: Host,
    pub(crate) port: u16,
}

impl WebUrl {
    pub(crate) fn origin(&self) -> String {
        let host = match &self.host {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            other => other.text(),
        };
        if self.port == default_port(self.scheme) {
            format!("{}://{host}", self.scheme)
        } else {
            format!("{}://{host}:{}", self.scheme, self.port)
        }
    }
}

fn default_port(scheme: &str) -> u16 {
    match scheme {
        "https" | "wss" => 443,
        _ => 80,
    }
}

fn invalid(message: &str) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}

pub(crate) fn parse_url(url: &str) -> Result<Option<WebUrl>, VantaError> {
    if url == "about:blank" {
        return Ok(None);
    }

    if url.bytes().any(|b| b.is_ascii_control()) || url.trim() != url {
        return Err(invalid("URL contains control characters or outer spaces"));
    }
    let (scheme, rest) = url
        .split_once(':')
        .ok_or_else(|| invalid("URL has no scheme"))?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" => "http",
        "https" => "https",
        "ws" => "ws",
        "wss" => "wss",
        _ => {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "only http, https, ws, and wss URLs are allowed",
            ));
        }
    };

    let is_slash = |c: char| c == '/' || c == '\\';
    let rest = rest
        .strip_prefix(is_slash)
        .and_then(|rest| rest.strip_prefix(is_slash))
        .ok_or_else(|| invalid("URL has no '//' before its host"))?;
    let end = rest
        .find(|c| is_slash(c) || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    let host_end = if host_port.starts_with('[') {
        host_port
            .find(']')
            .map(|i| i + 1)
            .ok_or_else(|| invalid("URL has an unclosed '['"))?
    } else {
        host_port.find(':').unwrap_or(host_port.len())
    };
    let (host, port) = host_port.split_at(host_end);
    Ok(Some(WebUrl {
        scheme,
        host: parse_host(host)?,
        port: parse_port(port, default_port(scheme))?,
    }))
}

fn parse_port(text: &str, default: u16) -> Result<u16, VantaError> {
    if text.is_empty() || text == ":" {
        return Ok(default);
    }
    text.strip_prefix(':')
        .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| digits.parse().ok())
        .ok_or_else(|| invalid("URL has a bad port"))
}

pub(crate) fn parse_host(raw: &str) -> Result<Host, VantaError> {
    if let Some(inner) = raw.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        let ip: Ipv6Addr = inner.parse().map_err(|_| invalid("bad IPv6 address"))?;
        return Ok(Host::Ip(IpAddr::V6(ip).to_canonical()));
    }
    let name = raw.strip_suffix('.').unwrap_or(raw).to_ascii_lowercase();
    let last = name.rsplit('.').next().unwrap_or_default();
    if is_numeric_label(last) {
        return parse_ipv4(&name)
            .map(|ip| Host::Ip(ip.into()))
            .ok_or_else(|| invalid("bad IPv4 address"));
    }
    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    if valid {
        Ok(Host::Name(name))
    } else {
        Err(invalid(
            "not a host name (write international names in Punycode)",
        ))
    }
}

fn is_numeric_label(label: &str) -> bool {
    match label.strip_prefix("0x") {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()),
    }
}

fn parse_ipv4(text: &str) -> Option<Ipv4Addr> {
    let parts: Vec<u32> = text
        .split('.')
        .map(parse_ipv4_part)
        .collect::<Option<_>>()?;
    let (last, leading) = parts.split_last()?;
    if leading.len() > 3 || leading.iter().any(|part| *part > 255) {
        return None;
    }

    let last_bits = 32 - 8 * leading.len() as u32;
    if u64::from(*last) >> last_bits != 0 {
        return None;
    }
    let high = leading
        .iter()
        .zip([24, 16, 8])
        .fold(0, |bits, (part, shift)| bits | (part << shift));
    Some(Ipv4Addr::from_bits(high | last))
}

fn parse_ipv4_part(part: &str) -> Option<u32> {
    let (digits, radix) = match part.strip_prefix("0x") {
        Some("") => return Some(0),
        Some(hex) => (hex, 16),
        None if part.len() > 1 && part.starts_with('0') => (&part[1..], 8),
        None => (part, 10),
    };
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct HostSet {
    any: bool,
    exact: BTreeSet<String>,
    suffixes: BTreeSet<String>,
}

impl HostSet {
    pub(crate) fn from_patterns(patterns: &[String]) -> Result<Self, VantaError> {
        let mut set = Self::default();
        for pattern in patterns {
            set.add(pattern.trim())?;
        }
        Ok(set)
    }

    pub(crate) fn add(&mut self, pattern: &str) -> Result<(), VantaError> {
        let bad = |why: &str| VantaError::with_detail(ErrorCode::InvalidArgument, why, pattern);
        if pattern == "*" {
            self.any = true;
        } else if let Some(suffix) = pattern.strip_prefix("*.") {
            match parse_host(suffix) {
                Ok(Host::Name(name)) => self.suffixes.insert(name),
                _ => return Err(bad("'*.' must be followed by a host name")),
            };
        } else {
            let host = parse_rule_host(pattern).map_err(|error| bad(&error.message))?;
            self.exact.insert(host.text());
        }
        Ok(())
    }

    pub(crate) fn contains(&self, host: &str) -> bool {
        self.any
            || self.exact.contains(host)
            || self.suffixes.contains(host)
            || host
                .match_indices('.')
                .any(|(dot, _)| self.suffixes.contains(&host[dot + 1..]))
    }

    pub(crate) fn matches_any_host(&self) -> bool {
        self.any
    }
}

pub(crate) fn parse_rule_host(text: &str) -> Result<Host, VantaError> {
    match text.parse::<Ipv6Addr>() {
        Ok(ip) => Ok(Host::Ip(IpAddr::V6(ip).to_canonical())),
        Err(_) => parse_host(text),
    }
}
