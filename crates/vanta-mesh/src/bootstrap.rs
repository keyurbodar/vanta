use crate::tls::{NodeIdentity, parse_certs};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use vanta_proto::{ErrorCode, VantaError};

const SERVICE: &str = "vanta-node.service";
const BINARY_PATH: &str = "/usr/local/bin/vanta-node";
const UNIT_PATH: &str = "/etc/systemd/system/vanta-node.service";
const TLS_DIR: &str = "/etc/vanta/tls";
const ENV_PATH: &str = "/etc/vanta/node.env";

const DISPLAY: &str = ":1";
const DEFAULT_HTTP_PORT: u16 = 10_001;

const MIN_JWT_SECRET_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlTrust {
    PinnedCert(String),
    Ca(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupLimits {
    pub memory_high_percent: u8,

    pub memory_max_percent: u8,

    pub cpu_quota_percent: Option<u32>,
    pub tasks_max: u32,
}

impl Default for CgroupLimits {
    fn default() -> Self {
        Self {
            memory_high_percent: 80,
            memory_max_percent: 90,
            cpu_quota_percent: None,
            tasks_max: 8192,
        }
    }
}

#[derive(Debug)]
pub struct VpsInitConfig {
    pub ssh_target: String,
    pub node_name: String,
    pub zone: String,

    pub ctl_endpoint: String,

    pub listen_port: u16,

    pub binary_url: String,

    pub binary_sha256: String,
    pub identity: NodeIdentity,
    pub ctl_trust: CtlTrust,
    pub limits: CgroupLimits,
}

impl VpsInitConfig {
    pub fn validate(&self) -> Result<(), VantaError> {
        validate_ssh_target(&self.ssh_target)?;
        validate_label("node name", &self.node_name)?;
        validate_label("zone", &self.zone)?;
        validate_endpoint(&self.ctl_endpoint)?;
        if self.listen_port < 1024 {
            return Err(invalid("listen port", "must be 1024 or above"));
        }
        validate_url(&self.binary_url)?;
        if self.binary_sha256.len() != 64
            || !self.binary_sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid("binary sha256", "must be 64 hex digits"));
        }
        let limits = &self.limits;
        if limits.memory_high_percent == 0
            || limits.memory_high_percent > limits.memory_max_percent
            || limits.memory_max_percent > 100
        {
            return Err(invalid("memory limits", "need 0 < high <= max <= 100"));
        }
        if limits.cpu_quota_percent == Some(0) || limits.tasks_max == 0 {
            return Err(invalid("cgroup limits", "must not be zero"));
        }
        Ok(())
    }

    pub fn ssh_argv(&self) -> Result<Vec<String>, VantaError> {
        validate_ssh_target(&self.ssh_target)?;
        let remote = if self.ssh_target.starts_with("root@") {
            "bash -s"
        } else {
            "sudo -n bash -s"
        };
        Ok(["ssh", "--", &self.ssh_target, remote]
            .map(str::to_owned)
            .to_vec())
    }
}

#[derive(Clone)]
pub struct NodeServeOptions {
    pub http_bind: SocketAddr,

    pub webrtc_public_ip: Option<IpAddr>,

    pub api_token: Option<String>,

    pub jwt_secret: Option<String>,

    pub headful: bool,
}

impl Default for NodeServeOptions {
    fn default() -> Self {
        Self {
            http_bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_HTTP_PORT),
            webrtc_public_ip: None,
            api_token: None,
            jwt_secret: None,
            headful: false,
        }
    }
}

impl std::fmt::Debug for NodeServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secret = |value: &Option<String>| value.as_ref().map(|_| "[redacted]");
        f.debug_struct("NodeServeOptions")
            .field("http_bind", &self.http_bind)
            .field("webrtc_public_ip", &self.webrtc_public_ip)
            .field("api_token", &secret(&self.api_token))
            .field("jwt_secret", &secret(&self.jwt_secret))
            .field("headful", &self.headful)
            .finish()
    }
}

impl NodeServeOptions {
    pub fn validate(&self) -> Result<(), VantaError> {
        if self.http_bind.port() < 1024 {
            return Err(invalid("http bind", "port must be 1024 or above"));
        }
        if self.http_bind.ip().to_canonical().is_loopback() {
            return Err(invalid(
                "http bind",
                "vanta-ctl cannot reach a loopback address",
            ));
        }
        if self
            .webrtc_public_ip
            .is_some_and(|ip| ip.is_unspecified() || ip.is_multicast())
        {
            return Err(invalid("webrtc public ip", "not the address of a host"));
        }
        validate_secret("api token", self.api_token.as_deref(), 1)?;
        validate_secret("jwt secret", self.jwt_secret.as_deref(), MIN_JWT_SECRET_LEN)
    }

    fn public_ip(&self, ssh_target: &str) -> Option<IpAddr> {
        self.webrtc_public_ip.or_else(|| {
            let (_, host) = ssh_target.split_once('@')?;
            host.parse().ok().filter(|ip| is_public(*ip))
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            let carrier_nat = a == 100 && (64..128).contains(&b);
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || carrier_nat)
        }
        IpAddr::V6(ip) => ip.segments()[0] & 0xe000 == 0x2000,
    }
}

fn validate_secret(field: &str, value: Option<&str>, min_len: usize) -> Result<(), VantaError> {
    let Some(value) = value else { return Ok(()) };
    if value.len() < min_len {
        return Err(invalid(
            field,
            &format!("must have at least {min_len} characters"),
        ));
    }
    let plain = |b: u8| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'\\' | b'`');
    if value.bytes().all(plain) {
        Ok(())
    } else {
        Err(invalid(
            field,
            "use printable ASCII without spaces, quotes or backslashes",
        ))
    }
}

fn invalid(field: &str, reason: &str) -> VantaError {
    VantaError::new(
        ErrorCode::InvalidArgument,
        format!("invalid {field}: {reason}"),
    )
}

fn validate_label(field: &str, value: &str) -> Result<(), VantaError> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 63
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(invalid(
            field,
            "use 1-63 letters, digits, '-', '_' or '.', starting with a letter or digit",
        ));
    }
    Ok(())
}

fn is_hostname(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn validate_endpoint(value: &str) -> Result<(), VantaError> {
    const FIELD: &str = "ctl endpoint";

    if !value.contains('%')
        && let Ok(addr) = value.parse::<SocketAddr>()
    {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            return Err(invalid(FIELD, "address is not connectable"));
        }
        return Ok(());
    }
    let valid = value.rsplit_once(':').is_some_and(|(host, port)| {
        is_hostname(host)
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0)
    });
    if valid {
        Ok(())
    } else {
        Err(invalid(FIELD, "expected host:port"))
    }
}

fn validate_ssh_target(value: &str) -> Result<(), VantaError> {
    let valid = value.split_once('@').is_some_and(|(user, host)| {
        user.len() <= 32
            && user
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && (is_hostname(host) || (!host.contains('%') && host.parse::<IpAddr>().is_ok()))
    });
    if valid {
        Ok(())
    } else {
        Err(invalid("ssh target", "expected user@host"))
    }
}

fn validate_url(value: &str) -> Result<(), VantaError> {
    let valid = value.len() <= 2048
        && value.strip_prefix("https://").is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_ascii_alphanumeric())
                && rest.contains('/')
                && rest.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'_' | b'~' | b'/' | b':' | b'-')
                })
        });
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "binary url",
            "expected https:// with only letters, digits and ._~/:-",
        ))
    }
}

fn clean_pem(field: &str, pem: &str) -> Result<String, VantaError> {
    let pem = pem.replace("\r\n", "\n");
    let safe =
        |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b' ' | b'\n');
    if !pem.bytes().all(safe) {
        return Err(invalid(field, "unexpected characters in PEM"));
    }
    Ok(pem.trim().to_owned())
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

pub fn generate_systemd_unit(config: &VpsInitConfig) -> Result<String, VantaError> {
    render_systemd_unit(config, &NodeServeOptions::default())
}

pub fn render_systemd_unit(
    config: &VpsInitConfig,
    options: &NodeServeOptions,
) -> Result<String, VantaError> {
    config.validate()?;
    options.validate()?;
    let ctl_trust_flag = match config.ctl_trust {
        CtlTrust::PinnedCert(_) => "--ctl-pin",
        CtlTrust::Ca(_) => "--ctl-ca",
    };
    let display_flags = if options.headful {
        format!(" --headful --display {DISPLAY}")
    } else {
        String::new()
    };
    let limits = &config.limits;
    let mut resources = format!(
        "MemoryHigh={}%\nMemoryMax={}%\nTasksMax={}\n",
        limits.memory_high_percent, limits.memory_max_percent, limits.tasks_max
    );
    if let Some(quota) = limits.cpu_quota_percent {
        let _ = writeln!(resources, "CPUQuota={quota}%");
    }
    Ok(format!(
        "\
# Managed by `hb vps init`; local edits are overwritten.
[Unit]
Description=Vanta node ({name})
Wants=network-online.target
After=network-online.target
StartLimitIntervalSec=0

[Service]
Type=exec
User=vanta
Group=vanta
# Read by systemd as root: VANTA_API_TOKEN, VANTA_JWT_SECRET, VANTA_WEBRTC_PUBLIC_IP, and maybe VANTA_CHROME_BIN.
EnvironmentFile={ENV_PATH}
ExecStart={BINARY_PATH} serve --name {name} --zone {zone} --bind {bind} --webrtc-public-ip ${{VANTA_WEBRTC_PUBLIC_IP}} --listen-port {port}{display_flags} --ctl {ctl} --tls-cert {TLS_DIR}/node.crt --tls-key {TLS_DIR}/node.key {ctl_trust_flag} {TLS_DIR}/ctl.crt
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=30
StateDirectory=vanta
LimitNOFILE=1048576

# cgroups v2: limits cover all browsers; the subtree is delegated for per-session limits.
Delegate=yes
OOMPolicy=continue
{resources}
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
",
        name = config.node_name,
        zone = config.zone,
        port = config.listen_port,
        bind = options.http_bind,
        ctl = config.ctl_endpoint,
    ))
}

pub fn generate_vps_init_script(config: &VpsInitConfig) -> Result<String, VantaError> {
    render_bootstrap_script(config, &NodeServeOptions::default())
}

pub fn render_bootstrap_script(
    config: &VpsInitConfig,
    options: &NodeServeOptions,
) -> Result<String, VantaError> {
    let unit = render_systemd_unit(config, options)?;
    let (CtlTrust::PinnedCert(ctl_pem) | CtlTrust::Ca(ctl_pem)) = &config.ctl_trust;
    parse_certs(ctl_pem)?;
    let ctl_pem = clean_pem("ctl certificate", ctl_pem)?;
    let cert_pem = clean_pem("node certificate", config.identity.cert_pem())?;
    let key_pem = clean_pem("node key", config.identity.key_pem())?;

    Ok(format!(
        r#"#!/usr/bin/env bash
# Generated by `hb vps init`. Contains a private key: do not store or share.
set -euo pipefail
umask 077

BINARY_URL={url}
BINARY_SHA256={sha}
# Empty values are filled in on the node.
API_TOKEN={api_token}
JWT_SECRET={jwt_secret}
PUBLIC_IP={public_ip}
HEADFUL={headful}
# May name a browser outside the usual places.
CHROME_BIN="${{VANTA_CHROME_BIN:-}}"
CHANGED=0

die() {{ echo "hb vps init: $*" >&2; exit 1; }}

# install_file SOURCE DEST MODE GROUP: replace DEST only if its content differs.
install_file() {{
  if cmp -s "$1" "$2"; then
    chown "root:$4" "$2"
    chmod "$3" "$2"
  else
    install -o root -g "$4" -m "$3" "$1" "$2"
    CHANGED=1
  fi
}}

# write_file DEST MODE GROUP CONTENT
write_file() {{
  printf '%s\n' "$4" > "$WORK/file"
  install_file "$WORK/file" "$1" "$2" "$3"
}}

# known NAME: the value an earlier run saved.
known() {{
  [ ! -f {ENV_PATH} ] || sed -n "s/^$1=\"\\(.*\\)\"\$/\\1/p" {ENV_PATH}
}}

random_secret() {{
  od -An -N32 -tx1 /dev/urandom | tr -d ' \n'
}}

is_public() {{
  case "$1" in
    ''|10.*|127.*|169.254.*|192.168.*|172.1[6-9].*|172.2[0-9].*|172.3[01].*) return 1 ;;
    100.6[4-9].*|100.[7-9][0-9].*|100.1[01][0-9].*|100.12[0-7].*) return 1 ;;
  esac
}}

# The source address of outgoing traffic, or behind NAT the one the internet sees.
find_public_ip() {{
  local ip="" seen
  if command -v ip >/dev/null; then
    ip="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1)"
  fi
  if ! is_public "$ip" && curl --fail --silent --proto '=https' --max-time 5 \
    --output "$WORK/ip" https://checkip.amazonaws.com < /dev/null; then
    seen="$(tr -d '[:space:]' < "$WORK/ip")"
    [[ ! "$seen" =~ ^[0-9]+(\.[0-9]+){{3}}$ ]] || ip="$seen"
  fi
  echo "$ip"
}}

# Snaps cannot start inside the service's sandbox, and Ubuntu's chromium-browser only calls one.
is_snap() {{
  case "$1" in /snap/*) return 0 ;; esac
  head -c 4096 "$1" | tr -d '\0' | grep '/snap/bin/' >/dev/null
}}

# Whether vanta-node will find a browser.
find_browser() {{
  local name path
  [ -z "$CHROME_BIN" ] || return 0
  for name in google-chrome-stable google-chrome chromium chromium-browser; do
    path="$(command -v "$name")" || continue
    is_snap "$path" || return 0
  done
  return 1
}}

# The script itself arrives on stdin, so nothing here may read it. Packages need the usual umask,
# and services they start must not inherit the lock.
apt() {{
  (umask 022; DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=300 -qq "$@") \
    < /dev/null 9>&- >&2
}}

# require_apt WHAT HINT
require_apt() {{
  local distro=""
  [ ! -f /etc/os-release ] \
    || distro="$(sed -n 's/^ID\(_LIKE\)\{{0,1\}}=//p' /etc/os-release | tr '"\n' '  ')"
  case " $distro " in
    *" debian "*|*" ubuntu "*) command -v apt-get >/dev/null && return 0 ;;
  esac
  die "$1 is missing and can only be installed automatically on Debian and Ubuntu: $2, then run this again"
}}

install_browser() {{
  local hint="install Google Chrome or Chromium (not as a snap), or set VANTA_CHROME_BIN to its path"
  require_apt "a Chrome or Chromium browser" "$hint"
  [ "$(dpkg --print-architecture)" = amd64 ] \
    || die "Google Chrome has no package for this machine's architecture: $hint, then run this again"
  curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 --retry 3 \
    --output "$WORK/chrome.deb" \
    https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb < /dev/null
  apt update
  apt install -y "$WORK/chrome.deb"
  find_browser || die "google-chrome-stable was installed but cannot be found: $hint"
  CHANGED=1
}}

install_xvfb() {{
  require_apt "Xvfb, which headful browsers need," "install Xvfb"
  apt update
  apt install -y xvfb
  command -v Xvfb >/dev/null || die "xvfb was installed but Xvfb cannot be found"
  CHANGED=1
}}

# Wrapped in a function so that a truncated transfer runs nothing.
main() {{
  [ "$(id -u)" -eq 0 ] || die "must run as root"
  [ -d /run/systemd/system ] || die "systemd is required"
  [ -f /sys/fs/cgroup/cgroup.controllers ] || die "cgroups v2 is required"
  local tool
  for tool in curl sha256sum cmp install flock useradd sed od tr head grep; do
    command -v "$tool" >/dev/null || die "missing required tool: $tool"
  done

  exec 9> /run/hb-vps-init.lock
  flock -n 9 || die "another bootstrap is running"
  WORK="$(mktemp -d)"
  trap 'rm -rf "$WORK"' EXIT

  if [ -n "$CHROME_BIN" ]; then
    [[ "$CHROME_BIN" =~ ^/[A-Za-z0-9._/+-]+$ ]] \
      || die "VANTA_CHROME_BIN must be an absolute path without spaces or quotes"
    case "$CHROME_BIN" in
      /home/*|/root/*) die "VANTA_CHROME_BIN is in a home directory, which the service cannot read" ;;
    esac
    [ -f "$CHROME_BIN" ] && [ -x "$CHROME_BIN" ] \
      || die "VANTA_CHROME_BIN is not an executable file: $CHROME_BIN"
  else
    CHROME_BIN="$(known VANTA_CHROME_BIN)"
    [ -x "$CHROME_BIN" ] || CHROME_BIN=""
  fi
  find_browser || install_browser
  if [ "$HEADFUL" -eq 1 ] && ! command -v Xvfb >/dev/null; then
    install_xvfb
  fi

  if ! id -u vanta >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --home-dir /var/lib/vanta \
      --shell /usr/sbin/nologin vanta
  fi

  if ! echo "$BINARY_SHA256  {BINARY_PATH}" | sha256sum --check --status 2>/dev/null; then
    curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 --retry 3 \
      --output "$WORK/vanta-node" "$BINARY_URL" < /dev/null
    echo "$BINARY_SHA256  $WORK/vanta-node" | sha256sum --check --status \
      || die "vanta-node checksum mismatch"
    install_file "$WORK/vanta-node" {BINARY_PATH} 0755 root
  fi

  install -d -o root -g vanta -m 0750 /etc/vanta {TLS_DIR}
  write_file {TLS_DIR}/node.crt 0640 vanta {cert}
  write_file {TLS_DIR}/node.key 0640 vanta {key}
  write_file {TLS_DIR}/ctl.crt 0640 vanta {ctl}

  [ -n "$API_TOKEN" ] || API_TOKEN="$(known VANTA_API_TOKEN)"
  [ -n "$API_TOKEN" ] || API_TOKEN="$(random_secret)"
  [ -n "$JWT_SECRET" ] || JWT_SECRET="$(known VANTA_JWT_SECRET)"
  [ -n "$JWT_SECRET" ] || JWT_SECRET="$(random_secret)"
  [ -n "$PUBLIC_IP" ] || PUBLIC_IP="$(known VANTA_WEBRTC_PUBLIC_IP)"
  [ -n "$PUBLIC_IP" ] || PUBLIC_IP="$(find_public_ip)"
  [ -n "$PUBLIC_IP" ] || die "cannot find this machine's public address: configure --webrtc-public-ip"
  write_file {ENV_PATH} 0600 root "VANTA_API_TOKEN=\"$API_TOKEN\"
VANTA_JWT_SECRET=\"$JWT_SECRET\"
VANTA_WEBRTC_PUBLIC_IP=\"$PUBLIC_IP\"${{CHROME_BIN:+
VANTA_CHROME_BIN=\"$CHROME_BIN\"}}"
  write_file {UNIT_PATH} 0644 root {unit}

  systemctl daemon-reload
  systemctl enable --quiet {SERVICE}
  # The node registers itself with vanta-ctl whenever it starts.
  if [ "$CHANGED" -eq 1 ] || ! systemctl is-active --quiet {SERVICE}; then
    systemctl restart {SERVICE}
  fi
  sleep 2
  systemctl is-active --quiet {SERVICE} \
    || die "{SERVICE} failed to start; see: journalctl -u {SERVICE}"
  echo "hb vps init: node {name} is running (changed=$CHANGED)"
}}

main "$@"
"#,
        url = sh_quote(&config.binary_url),
        sha = sh_quote(&config.binary_sha256.to_ascii_lowercase()),
        api_token = sh_quote(options.api_token.as_deref().unwrap_or_default()),
        jwt_secret = sh_quote(options.jwt_secret.as_deref().unwrap_or_default()),
        public_ip = sh_quote(
            &options
                .public_ip(&config.ssh_target)
                .map(|ip| ip.to_string())
                .unwrap_or_default()
        ),
        headful = u8::from(options.headful),
        cert = sh_quote(&cert_pem),
        key = sh_quote(&key_pem),
        ctl = sh_quote(&ctl_pem),
        unit = sh_quote(unit.trim_end()),
        name = config.node_name,
    ))
}
