use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_name;
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ParsedCertificate, WebPkiClientVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, RootCertStore,
    ServerConfig, SignatureScheme,
};
use std::fmt;
use std::sync::Arc;
use vanta_proto::{ErrorCode, VantaError};

pub const ALPN_VANTA_MESH: &[u8] = b"vanta-mesh/1";

pub const RESERVED_CTL_NAMES: [&str; 3] = ["vanta-ctl", "localhost", "local"];

const ROLE_SUFFIX: &str = ".hb.internal";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeshRole {
    ControlPlane,

    WorkerNode,
}

impl MeshRole {
    pub const fn dns_name(self) -> &'static str {
        match self {
            Self::ControlPlane => "role-ctl.hb.internal",
            Self::WorkerNode => "role-node.hb.internal",
        }
    }

    pub fn of_certificate(cert: &CertificateDer<'_>) -> Option<Self> {
        let cert = ParsedCertificate::try_from(cert).ok()?;

        [Self::WorkerNode, Self::ControlPlane]
            .into_iter()
            .find(|role| {
                ServerName::try_from(role.dns_name())
                    .is_ok_and(|name| verify_server_name(&cert, &name).is_ok())
            })
    }
}

fn canonical_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

pub fn is_reserved_node_name(name: &str) -> bool {
    let name = canonical_name(name);
    RESERVED_CTL_NAMES.contains(&name.as_str()) || is_role_name(&name)
}

fn is_role_name(canonical: &str) -> bool {
    canonical.ends_with(ROLE_SUFFIX)
}

pub(crate) fn tls_error(message: &str, error: impl fmt::Display) -> VantaError {
    VantaError::with_detail(ErrorCode::InvalidArgument, message, error.to_string())
}

pub struct NodeIdentity {
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    cert_pem: String,
    key_pem: String,
}

impl fmt::Debug for NodeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeIdentity")
            .field("cert_pem", &self.cert_pem)
            .field("key", &"[redacted]")
            .finish()
    }
}

impl NodeIdentity {
    pub fn self_signed(names: &[&str]) -> Result<Self, VantaError> {
        let key = generate_key()?;
        let cert = leaf_params(names)?
            .self_signed(&key)
            .map_err(|e| tls_error("cannot self-sign certificate", e))?;
        Self::from_pem(&cert.pem(), &key.serialize_pem())
    }

    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, VantaError> {
        Ok(Self {
            cert_chain: parse_certs(cert_pem)?,
            key: PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                .map_err(|e| tls_error("invalid private key PEM", e))?,
            cert_pem: cert_pem.to_owned(),
            key_pem: key_pem.to_owned(),
        })
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub fn key_pem(&self) -> &str {
        &self.key_pem
    }

    pub fn cert_der(&self) -> CertificateDer<'static> {
        self.cert_chain[0].clone()
    }
}

pub struct MeshCa {
    issuer: Issuer<'static, KeyPair>,
    cert: CertificateDer<'static>,
    cert_pem: String,
}

impl fmt::Debug for MeshCa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeshCa")
            .field("cert_pem", &self.cert_pem)
            .field("key", &"[redacted]")
            .finish()
    }
}

impl MeshCa {
    pub fn generate(common_name: &str) -> Result<Self, VantaError> {
        let mut params = CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);

        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = generate_key()?;
        let cert = params
            .self_signed(&key)
            .map_err(|e| tls_error("cannot self-sign CA certificate", e))?;
        Self::from_pem(&cert.pem(), &key.serialize_pem())
    }

    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, VantaError> {
        let key = KeyPair::from_pem(key_pem).map_err(|e| tls_error("invalid CA key PEM", e))?;
        Ok(Self {
            cert: CertificateDer::from_pem_slice(cert_pem.as_bytes())
                .map_err(|e| tls_error("invalid CA certificate PEM", e))?,
            issuer: Issuer::from_ca_cert_pem(cert_pem, key)
                .map_err(|e| tls_error("invalid CA certificate", e))?,
            cert_pem: cert_pem.to_owned(),
        })
    }

    pub fn issue(&self, names: &[&str]) -> Result<NodeIdentity, VantaError> {
        self.issue_with_role(names, None)
    }

    pub fn issue_node_cert(&self, names: &[&str]) -> Result<NodeIdentity, VantaError> {
        if let Some(name) = names.iter().find(|name| is_reserved_node_name(name)) {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("'{name}' is reserved for the control plane"),
            ));
        }
        self.issue_with_role(names, Some(MeshRole::WorkerNode))
    }

    pub fn issue_ctl_cert(&self, names: &[&str]) -> Result<NodeIdentity, VantaError> {
        self.issue_with_role(names, Some(MeshRole::ControlPlane))
    }

    fn issue_with_role(
        &self,
        names: &[&str],
        role: Option<MeshRole>,
    ) -> Result<NodeIdentity, VantaError> {
        let key = generate_key()?;
        let mut params = leaf_params(names)?;
        if let Some(role) = role {
            let name = role
                .dns_name()
                .try_into()
                .map_err(|e| tls_error("invalid role name", e))?;
            params.subject_alt_names.push(SanType::DnsName(name));
        }
        params.use_authority_key_identifier_extension = true;
        let cert = params
            .signed_by(&key, &self.issuer)
            .map_err(|e| tls_error("cannot issue node certificate", e))?;
        NodeIdentity::from_pem(&cert.pem(), &key.serialize_pem())
    }

    pub fn cert_der(&self) -> CertificateDer<'static> {
        self.cert.clone()
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub fn key_pem(&self) -> String {
        self.issuer.key().serialize_pem()
    }
}

fn generate_key() -> Result<KeyPair, VantaError> {
    KeyPair::generate().map_err(|e| {
        VantaError::with_detail(ErrorCode::Internal, "key generation failed", e.to_string())
    })
}

fn leaf_params(names: &[&str]) -> Result<CertificateParams, VantaError> {
    let Some(first) = names.first() else {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "certificate needs at least one name",
        ));
    };
    if let Some(name) = names.iter().find(|n| is_role_name(&canonical_name(n))) {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("certificate name '{name}' is reserved for mesh roles"),
        ));
    }
    let mut params =
        CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
            .map_err(|e| tls_error("invalid certificate name", e))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, *first);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    Ok(params)
}

pub(crate) fn parse_certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, VantaError> {
    let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| tls_error("invalid certificate PEM", e))?;
    if certs.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "no certificate in PEM",
        ));
    }
    Ok(certs)
}

#[derive(Debug, Clone)]
pub enum PeerTrust {
    Pinned(Vec<CertificateDer<'static>>),

    Ca(Vec<CertificateDer<'static>>),
}

#[derive(Debug, Clone)]
pub enum ClientAuth {
    Required(PeerTrust),

    Anonymous,
}

#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn root_store(cas: &[CertificateDer<'static>]) -> Result<Arc<RootCertStore>, VantaError> {
    let mut roots = RootCertStore::empty();
    for ca in cas {
        roots
            .add(ca.clone())
            .map_err(|e| tls_error("invalid CA certificate", e))?;
    }
    Ok(Arc::new(roots))
}

pub(crate) fn server_tls(
    identity: &NodeIdentity,
    client_auth: &ClientAuth,
) -> Result<ServerConfig, VantaError> {
    let provider = provider();
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| tls_error("TLS 1.3 unavailable", e))?;
    let builder = match client_auth {
        ClientAuth::Anonymous => builder.with_no_client_auth(),
        ClientAuth::Required(PeerTrust::Pinned(pins)) => {
            builder.with_client_cert_verifier(Arc::new(PinnedVerifier::new(pins, &provider)?))
        }
        ClientAuth::Required(PeerTrust::Ca(cas)) => builder.with_client_cert_verifier(
            WebPkiClientVerifier::builder_with_provider(root_store(cas)?, provider)
                .build()
                .map_err(|e| tls_error("invalid client CA set", e))?,
        ),
    };
    let mut config = builder
        .with_single_cert(identity.cert_chain.clone(), identity.key.clone_key())
        .map_err(|e| tls_error("certificate and key do not match", e))?;
    config.alpn_protocols = vec![ALPN_VANTA_MESH.to_vec()];
    Ok(config)
}

pub(crate) fn client_tls(
    trust: &PeerTrust,
    identity: Option<&NodeIdentity>,
) -> Result<ClientConfig, VantaError> {
    let provider = provider();
    let verifier: Arc<dyn ServerCertVerifier> = match trust {
        PeerTrust::Pinned(pins) => Arc::new(PinnedVerifier::new(pins, &provider)?),
        PeerTrust::Ca(cas) => {
            WebPkiServerVerifier::builder_with_provider(root_store(cas)?, provider.clone())
                .build()
                .map_err(|e| tls_error("invalid server CA set", e))?
        }
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| tls_error("TLS 1.3 unavailable", e))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut config = match identity {
        None => builder.with_no_client_auth(),
        Some(id) => builder
            .with_client_auth_cert(id.cert_chain.clone(), id.key.clone_key())
            .map_err(|e| tls_error("certificate and key do not match", e))?,
    };
    config.alpn_protocols = vec![ALPN_VANTA_MESH.to_vec()];
    Ok(config)
}

#[derive(Debug)]
struct PinnedVerifier {
    pins: Vec<CertificateDer<'static>>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl PinnedVerifier {
    fn new(
        pins: &[CertificateDer<'static>],
        provider: &CryptoProvider,
    ) -> Result<Self, VantaError> {
        if pins.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "pinned certificate list is empty",
            ));
        }
        Ok(Self {
            pins: pins.to_vec(),
            algorithms: provider.signature_verification_algorithms,
        })
    }

    fn check_pin(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        if self.pins.iter().any(|pin| pin.as_ref() == cert.as_ref()) {
            Ok(())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }
}

fn no_tls12() -> Result<HandshakeSignatureValid, rustls::Error> {
    Err(rustls::Error::General("TLS 1.2 is not supported".into()))
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check_pin(end_entity)?;
        verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        no_tls12()
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for PinnedVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check_pin(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        no_tls12()
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
