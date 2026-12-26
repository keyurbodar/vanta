use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use vanta_policy::{EgressConfig, EgressPolicy, EgressTarget, NetworkEgressPolicy};
use vanta_proto::{ErrorCode, VantaError};

const DNS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct EgressGate {
    configured: EgressPolicy,
    tightened: EgressPolicy,
    is_tightened: AtomicBool,
    changes: watch::Sender<()>,
}

impl EgressGate {
    pub fn new(config: &EgressConfig) -> Result<Self, VantaError> {
        Ok(Self {
            configured: EgressPolicy::new(config)?,
            tightened: EgressPolicy::new(&EgressConfig {
                allow_private_networks: false,
                allow_metadata: false,
                ..config.clone()
            })?,
            is_tightened: AtomicBool::new(false),
            changes: watch::channel(()).0,
        })
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn policy(&self) -> &EgressPolicy {
        if self.is_tightened.load(Ordering::Acquire) {
            &self.tightened
        } else {
            &self.configured
        }
    }

    pub fn network_policy(&self) -> NetworkEgressPolicy {
        NetworkEgressPolicy {
            filtered: self.is_tightened.load(Ordering::Acquire)
                || self.configured.network_policy().filtered,
        }
    }

    pub fn set_network_policy(&self, policy: NetworkEgressPolicy) -> NetworkEgressPolicy {
        self.is_tightened.store(policy.filtered, Ordering::Release);
        self.changes.send_replace(());
        self.network_policy()
    }

    pub async fn check_destination(&self, url: &str) -> Result<(), VantaError> {
        self.pin_destination(url).await.map(drop)
    }

    pub async fn pin_destination(&self, url: &str) -> Result<Vec<SocketAddr>, VantaError> {
        let (host, port) = match self.policy().check_url(url)? {
            EgressTarget::Blank => return Ok(Vec::new()),
            EgressTarget::Address { ip, port } => {
                return Ok(vec![SocketAddr::new(ip.to_canonical(), port)]);
            }
            EgressTarget::Name { host, port } => (host, port),
        };
        let lookup = tokio::net::lookup_host((host.as_str(), port));
        let ips: Vec<IpAddr> = match tokio::time::timeout(DNS_TIMEOUT, lookup).await {
            Ok(Ok(addrs)) => addrs.map(|addr| addr.ip()).collect(),
            Ok(Err(error)) => {
                return Err(VantaError::with_detail(
                    ErrorCode::NotFound,
                    format!("could not resolve '{host}'"),
                    error.to_string(),
                ));
            }
            Err(_) => {
                return Err(VantaError::new(
                    ErrorCode::Timeout,
                    format!("resolving '{host}' timed out"),
                ));
            }
        };
        let policy = self.policy();

        policy.check_url(url)?;
        let pinned = policy.check_resolved_ips(&host, &ips)?;
        Ok(pinned
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }

    pub fn still_allows(&self, url: &str, addr: SocketAddr) -> bool {
        let policy = self.policy();
        match policy.check_url(url) {
            Ok(EgressTarget::Name { host, .. }) => {
                policy.check_resolved_ip(&host, addr.ip()).is_ok()
            }
            Ok(EgressTarget::Address { .. }) => true,
            Ok(EgressTarget::Blank) | Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(config: EgressConfig) -> EgressGate {
        EgressGate::new(&config).unwrap()
    }

    #[tokio::test]
    async fn names_are_judged_by_their_addresses() {
        let strict = gate(EgressConfig::default());
        for url in ["http://127.0.0.1/", "http://localhost:8080/"] {
            let error = strict.check_destination(url).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::SsrfBlocked, "{url}");
        }
        let policy = strict.policy();
        let rebound =
            policy.check_resolved_ips("127.0.0.1.nip.io", &["127.0.0.1".parse().unwrap()]);
        assert_eq!(rebound.unwrap_err().code, ErrorCode::SsrfBlocked);
    }

    #[tokio::test]
    async fn api_can_tighten_but_not_loosen_the_operator_policy() {
        let open = gate(EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        });
        assert!(open.check_destination("http://127.0.0.1/").await.is_ok());
        open.set_network_policy(NetworkEgressPolicy { filtered: true });
        assert!(open.check_destination("http://127.0.0.1/").await.is_err());
        open.set_network_policy(NetworkEgressPolicy { filtered: false });
        assert!(open.check_destination("http://127.0.0.1/").await.is_ok());

        let listed = gate(EgressConfig {
            allow: Some(vec!["example.com".into()]),
            ..EgressConfig::default()
        });
        let effective = listed.set_network_policy(NetworkEgressPolicy { filtered: false });
        assert!(effective.filtered, "an operator allowlist stays in force");
        assert!(listed.policy().check_url("https://other.test/").is_err());
    }
}
