use crate::config::NodeConfig;
use crate::runtime::{NodeRuntime, WeakNodeRuntime};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use vanta_mesh::{
    ClientAuth, MeshClient, MeshClientConfig, MeshServer, MeshServerConfig, NodeHeartbeat,
    NodeIdentity, PeerTrust,
};
use vanta_proto::{ErrorCode, NodeHealth, NodeInfo, RenderMode, VantaError};

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_MS: std::ops::RangeInclusive<u64> = 100..=60_000;

const HTTP_ENDPOINT_TAG: &str = "http-endpoint=";

fn invalid(message: impl Into<String>, detail: impl ToString) -> VantaError {
    VantaError::with_detail(ErrorCode::InvalidArgument, message, detail.to_string())
}

fn read_certs(path: &Path, flag: &str) -> Result<Vec<CertificateDer<'static>>, VantaError> {
    let pem =
        std::fs::read(path).map_err(|error| invalid(format!("failed to read {flag}"), error))?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| invalid(format!("invalid PEM in {flag}"), error))?;
    if certs.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("no certificates found in {flag}"),
        ));
    }
    Ok(certs)
}

fn identity(config: &NodeConfig) -> Result<Option<NodeIdentity>, VantaError> {
    let (Some(cert), Some(key)) = (&config.tls_cert, &config.tls_key) else {
        return Ok(None);
    };
    let read = |path: &Path, flag: &str| {
        std::fs::read_to_string(path)
            .map_err(|error| invalid(format!("failed to read {flag}"), error))
    };
    NodeIdentity::from_pem(&read(cert, "--tls-cert")?, &read(key, "--tls-key")?).map(Some)
}

fn ctl_trust(config: &NodeConfig) -> Result<Option<PeerTrust>, VantaError> {
    Ok(if let Some(ca) = &config.ctl_ca {
        Some(PeerTrust::Ca(read_certs(ca, "--ctl-ca")?))
    } else if let Some(pin) = &config.ctl_pin {
        Some(PeerTrust::Pinned(read_certs(pin, "--ctl-pin")?))
    } else {
        None
    })
}

pub fn start_mesh_server(runtime: &NodeRuntime) -> Result<Option<MeshServer>, VantaError> {
    let config = runtime.config();
    let (Some(port), Some(identity)) = (config.listen_port, identity(config)?) else {
        return Ok(None);
    };
    let client_auth = ctl_trust(config)?.map_or(ClientAuth::Anonymous, ClientAuth::Required);
    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    MeshServer::bind(
        MeshServerConfig::new(bind, identity, client_auth),
        runtime.clone(),
    )
    .map(Some)
}

fn split_endpoint(endpoint: &str) -> Result<(&str, u16), VantaError> {
    let authority = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest)
        .trim_end_matches('/');
    authority
        .rsplit_once(':')
        .and_then(|(host, port)| {
            let host = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host);
            Some((host, port.parse().ok()?)).filter(|(host, _)| !host.is_empty())
        })
        .ok_or_else(|| invalid("--ctl must be host:port", endpoint))
}

pub fn start_registration(
    runtime: &NodeRuntime,
    mesh_addr: Option<SocketAddr>,
    http_addr: SocketAddr,
) -> Result<Option<JoinHandle<()>>, VantaError> {
    let config = runtime.config();
    let Some(endpoint) = config.ctl_endpoint.as_deref().filter(|e| !e.is_empty()) else {
        return Ok(None);
    };
    split_endpoint(endpoint)?;
    if mesh_addr.is_none() || ctl_trust(config)?.is_none() {
        tracing::warn!(
            ctl = endpoint,
            "not registering: this needs --listen-port, --tls-cert, --tls-key, and --ctl-ca or --ctl-pin"
        );
        return Ok(None);
    }
    let link = Link {
        runtime: runtime.downgrade(),
        endpoint: endpoint.to_owned(),
        mesh_port: mesh_addr.map_or(0, |addr| addr.port()),
        http_addr,
    };
    Ok(Some(tokio::spawn(link.keep())))
}

struct Link {
    runtime: WeakNodeRuntime,
    endpoint: String,
    mesh_port: u16,
    http_addr: SocketAddr,
}

impl Link {
    async fn keep(self) {
        let mut retry = RETRY_MIN;
        let mut seq = 0;
        loop {
            let before = seq;
            match self.serve(&mut seq).await {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!(ctl = self.endpoint, %error, "control plane link lost; retrying");
                }
            }
            if seq > before {
                retry = RETRY_MIN;
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    async fn serve(&self, seq: &mut u64) -> Result<(), VantaError> {
        let Some((client, info)) = self.connect().await? else {
            return Ok(());
        };
        let registered = client.register_node(info).await?;
        let interval = registered
            .heartbeat_interval_ms
            .clamp(*HEARTBEAT_MS.start(), *HEARTBEAT_MS.end());
        tracing::info!(
            ctl = self.endpoint,
            interval,
            "registered with the control plane"
        );
        loop {
            tokio::time::sleep(Duration::from_millis(interval)).await;
            let Some(runtime) = self.runtime.upgrade() else {
                client.close().await;
                return Ok(());
            };
            *seq += 1;
            client.heartbeat(heartbeat(runtime, *seq).await?).await?;
        }
    }

    async fn connect(&self) -> Result<Option<(MeshClient, NodeInfo)>, VantaError> {
        let (host, port) = split_endpoint(&self.endpoint)?;
        let addr = tokio::net::lookup_host((host, port))
            .await
            .ok()
            .and_then(|mut addrs| addrs.next())
            .ok_or_else(|| {
                VantaError::new(
                    ErrorCode::TransportFailed,
                    format!("cannot resolve '{host}'"),
                )
            })?;
        let Some(runtime) = self.runtime.upgrade() else {
            return Ok(None);
        };

        let (Some(identity), Some(trust)) =
            (identity(runtime.config())?, ctl_trust(runtime.config())?)
        else {
            return Err(invalid("the node has no mesh certificate", ""));
        };
        let info = self.describe(runtime, addr).await?;
        let mut config = MeshClientConfig::new(addr, host, trust).with_identity(identity);
        config.rpc_timeout = RPC_TIMEOUT;
        Ok(Some((MeshClient::connect(config).await?, info)))
    }

    async fn describe(
        &self,
        runtime: NodeRuntime,
        ctl: SocketAddr,
    ) -> Result<NodeInfo, VantaError> {
        let now = heartbeat(runtime.clone(), 0).await?;
        let config = runtime.config();

        let serves_ctl = !self.http_addr.ip().is_loopback() || ctl.ip().is_loopback();
        Ok(NodeInfo {
            id: config.node_name.clone(),
            name: config.node_name.clone(),
            zone: config.zone.clone(),
            endpoint: format!("0.0.0.0:{}", self.mesh_port),
            health: now.health,
            engines: runtime.browsers().available_engines(),
            supports_headful: config.render_mode == RenderMode::Headful,
            warm_chrome_slots: now.warm_chrome_slots,
            total_ram_mb: ram_mb().0,
            free_ram_mb: now.free_ram_mb,
            cpu_cores: std::thread::available_parallelism()
                .ok()
                .and_then(|cores| u32::try_from(cores.get()).ok())
                .unwrap_or(1),
            active_sessions: now.active_sessions,
            tags: serves_ctl
                .then(|| format!("{HTTP_ENDPOINT_TAG}{}", self.http_addr))
                .into_iter()
                .collect(),
            last_heartbeat_ms: now.sent_at_ms,
        })
    }
}

async fn heartbeat(runtime: NodeRuntime, seq: u64) -> Result<NodeHeartbeat, VantaError> {
    tokio::task::spawn_blocking(move || measure(&runtime, seq))
        .await
        .map_err(|error| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "heartbeat worker failed",
                error.to_string(),
            )
        })
}

fn measure(runtime: &NodeRuntime, seq: u64) -> NodeHeartbeat {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    NodeHeartbeat {
        node_id: runtime.config().node_name.clone(),
        seq,
        sent_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| i64::try_from(now.as_millis()).ok())
            .unwrap_or(0),
        health: if runtime.is_healthy() {
            NodeHealth::Healthy
        } else {
            NodeHealth::Degraded
        },
        free_ram_mb: ram_mb().1,
        active_sessions: count(runtime.browsers().session_count()),
        warm_chrome_slots: count(runtime.warm_pool_stats().idle),
    }
}

fn ram_mb() -> (u64, u64) {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |name: &str| {
        info.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(0, |kb| kb / 1024)
    };
    let total = field("MemTotal:").max(1);
    (total, field("MemAvailable:").min(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_may_carry_a_scheme() {
        assert_eq!(split_endpoint("ctl:10000").unwrap(), ("ctl", 10000));
        assert_eq!(split_endpoint("https://ctl:1/").unwrap(), ("ctl", 1));
        assert_eq!(split_endpoint("[::1]:2").unwrap(), ("::1", 2));
        for bad in ["ctl", ":1", "ctl:x", ""] {
            assert!(split_endpoint(bad).is_err(), "{bad}");
        }
    }
}
