use crate::vault::VaultKey;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use std::fmt;
use vanta_proto::{ErrorCode, VantaError};

pub const MIN_HS256_SECRET_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTokenClaims {
    pub sid: String,

    pub read_only: bool,

    pub scope: String,

    pub node_id: String,

    pub exp: u64,

    pub iat: u64,

    pub iss: String,
}

impl SessionTokenClaims {
    fn validate_structure(&self) -> Result<(), VantaError> {
        if self.sid.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session token 'sid' must not be empty",
            ));
        }
        if self.scope.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session token 'scope' must not be empty",
            ));
        }
        if self.node_id.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session token 'node_id' must not be empty",
            ));
        }
        if self.iss.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session token 'iss' must not be empty",
            ));
        }
        if self.exp == 0 || self.exp <= self.iat {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session token 'exp' must be strictly greater than 'iat'",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TokenAlgorithm {
    Hs256,

    EdDsa,
}

impl TokenAlgorithm {
    fn to_jwt(self) -> Algorithm {
        match self {
            Self::Hs256 => Algorithm::HS256,
            Self::EdDsa => Algorithm::EdDSA,
        }
    }
}

pub struct TokenSigner {
    algorithm: TokenAlgorithm,
    encoding_key: EncodingKey,
}

impl TokenSigner {
    pub fn hs256(secret: &[u8]) -> Result<Self, VantaError> {
        if secret.len() < MIN_HS256_SECRET_LEN {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "HS256 secret must be at least {MIN_HS256_SECRET_LEN} bytes, got {}",
                    secret.len()
                ),
            ));
        }
        let encoding_key = EncodingKey::from_secret(secret).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid HS256 secret",
                e.to_string(),
            )
        })?;
        Ok(Self {
            algorithm: TokenAlgorithm::Hs256,
            encoding_key,
        })
    }

    pub fn hs256_from_vault_key(key: &VaultKey) -> Result<Self, VantaError> {
        Self::hs256(key.as_bytes())
    }

    pub fn ed_dsa_der(pkcs8_der: &[u8]) -> Result<Self, VantaError> {
        if pkcs8_der.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "EdDSA PKCS#8 DER key must not be empty",
            ));
        }
        Ok(Self {
            algorithm: TokenAlgorithm::EdDsa,
            encoding_key: EncodingKey::from_ed_der(pkcs8_der),
        })
    }

    pub fn ed_dsa_pem(pkcs8_pem: &[u8]) -> Result<Self, VantaError> {
        let encoding_key = EncodingKey::from_ed_pem(pkcs8_pem).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid EdDSA private key PEM",
                e.to_string(),
            )
        })?;
        Ok(Self {
            algorithm: TokenAlgorithm::EdDsa,
            encoding_key,
        })
    }

    pub fn algorithm(&self) -> TokenAlgorithm {
        self.algorithm
    }

    pub fn sign(&self, claims: &SessionTokenClaims) -> Result<String, VantaError> {
        claims.validate_structure()?;
        let header = Header::new(self.algorithm.to_jwt());
        encode(&header, claims, &self.encoding_key).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to sign session token",
                e.to_string(),
            )
        })
    }
}

impl fmt::Debug for TokenSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSigner")
            .field("algorithm", &self.algorithm)
            .field("encoding_key", &"[REDACTED]")
            .finish()
    }
}

pub struct TokenVerifier {
    algorithm: TokenAlgorithm,
    decoding_key: DecodingKey,
    expected_issuer: Option<String>,
}

impl TokenVerifier {
    pub fn hs256(secret: &[u8]) -> Result<Self, VantaError> {
        if secret.len() < MIN_HS256_SECRET_LEN {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "HS256 secret must be at least {MIN_HS256_SECRET_LEN} bytes, got {}",
                    secret.len()
                ),
            ));
        }
        let decoding_key = DecodingKey::from_secret(secret).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid HS256 secret",
                e.to_string(),
            )
        })?;
        Ok(Self {
            algorithm: TokenAlgorithm::Hs256,
            decoding_key,
            expected_issuer: None,
        })
    }

    pub fn hs256_from_vault_key(key: &VaultKey) -> Result<Self, VantaError> {
        Self::hs256(key.as_bytes())
    }

    pub fn ed_dsa_der(public_key_bytes: &[u8]) -> Result<Self, VantaError> {
        if public_key_bytes.len() != 32 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "EdDSA raw public key must be 32 bytes, got {}",
                    public_key_bytes.len()
                ),
            ));
        }
        Ok(Self {
            algorithm: TokenAlgorithm::EdDsa,
            decoding_key: DecodingKey::from_ed_der(public_key_bytes),
            expected_issuer: None,
        })
    }

    pub fn ed_dsa_pem(public_key_pem: &[u8]) -> Result<Self, VantaError> {
        let decoding_key = DecodingKey::from_ed_pem(public_key_pem).map_err(|e| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid EdDSA public key PEM",
                e.to_string(),
            )
        })?;
        Ok(Self {
            algorithm: TokenAlgorithm::EdDsa,
            decoding_key,
            expected_issuer: None,
        })
    }

    pub fn with_expected_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.expected_issuer = Some(issuer.into());
        self
    }

    pub fn algorithm(&self) -> TokenAlgorithm {
        self.algorithm
    }

    pub fn verify(&self, token: &str, now: u64) -> Result<VerifiedSessionToken, VantaError> {
        let mut validation = Validation::new(self.algorithm.to_jwt());
        validation.set_required_spec_claims(&["exp"]);
        validation.leeway = 0;

        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.validate_aud = false;

        if let Some(ref expected_iss) = self.expected_issuer {
            validation.set_issuer(&[expected_iss.as_str()]);
        }

        let token_data = decode::<SessionTokenClaims>(token, &self.decoding_key, &validation)
            .map_err(|e| {
                VantaError::with_detail(
                    ErrorCode::AuthFailed,
                    "session token verification failed",
                    e.to_string(),
                )
            })?;

        let claims = token_data.claims;

        if claims.sid.trim().is_empty()
            || claims.scope.trim().is_empty()
            || claims.node_id.trim().is_empty()
            || claims.iss.trim().is_empty()
        {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "session token contains empty required claim",
            ));
        }

        if claims.exp == 0 || claims.iat >= claims.exp {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "session token has invalid iat/exp bounds",
            ));
        }

        if now >= claims.exp {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "session token has expired",
            ));
        }

        Ok(VerifiedSessionToken { claims })
    }
}

impl fmt::Debug for TokenVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenVerifier")
            .field("algorithm", &self.algorithm)
            .field("expected_issuer", &self.expected_issuer)
            .field("decoding_key", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSessionToken {
    claims: SessionTokenClaims,
}

impl VerifiedSessionToken {
    pub fn claims(&self) -> &SessionTokenClaims {
        &self.claims
    }

    pub fn sid(&self) -> &str {
        &self.claims.sid
    }

    pub fn node_id(&self) -> &str {
        &self.claims.node_id
    }

    pub fn scope(&self) -> &str {
        &self.claims.scope
    }

    pub fn is_read_only(&self) -> bool {
        self.claims.read_only
    }

    pub fn require_writable(&self) -> Result<(), VantaError> {
        if self.claims.read_only {
            return Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                format!("session '{}' token is read-only", self.claims.sid),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use proptest::prelude::*;

    const ED25519_SEED_1: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    const ED25519_PUB_1: [u8; 32] = [
        0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07,
        0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07,
        0x51, 0x1a,
    ];

    const ED25519_SEED_2: [u8; 32] = [
        0x4c, 0xcd, 0x08, 0x9b, 0x28, 0xff, 0x96, 0xda, 0x9d, 0xb6, 0xc3, 0x46, 0xec, 0x11, 0x4e,
        0x0f, 0x5b, 0x8a, 0x31, 0x9f, 0x35, 0xab, 0xa6, 0x24, 0xda, 0x8c, 0xf6, 0xed, 0x4f, 0xb8,
        0xa6, 0xfb,
    ];
    const ED25519_PUB_2: [u8; 32] = [
        0x3d, 0x40, 0x17, 0xc3, 0xe8, 0x43, 0x89, 0x5a, 0x92, 0xb7, 0x0a, 0xa7, 0x4d, 0x1b, 0x7e,
        0xbc, 0x9c, 0x98, 0x2c, 0xcf, 0x2e, 0xc4, 0x96, 0x8c, 0xc0, 0xcd, 0x55, 0xf1, 0x2a, 0xf4,
        0x66, 0x0c,
    ];

    fn pkcs8_v1_ed25519_der(seed: &[u8; 32]) -> Vec<u8> {
        const PREFIX: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        let mut der = Vec::with_capacity(PREFIX.len() + seed.len());
        der.extend_from_slice(&PREFIX);
        der.extend_from_slice(seed);
        der
    }

    fn sample_claims(read_only: bool) -> SessionTokenClaims {
        SessionTokenClaims {
            sid: "sess_01HXYZ".to_string(),
            read_only,
            scope: "live-view".to_string(),
            node_id: "eu-central-1".to_string(),
            exp: 1_800_000_600,
            iat: 1_800_000_000,
            iss: "vanta-ctl".to_string(),
        }
    }

    #[test]
    fn hs256_sign_verify_and_writable_check() {
        let key = VaultKey::from_bytes([0x42u8; 32]);
        let signer = TokenSigner::hs256_from_vault_key(&key).expect("signer");
        let verifier = TokenVerifier::hs256_from_vault_key(&key)
            .expect("verifier")
            .with_expected_issuer("vanta-ctl");

        let rw_claims = sample_claims(false);
        let rw_token = signer.sign(&rw_claims).expect("sign rw");
        let verified_rw = verifier
            .verify(&rw_token, 1_800_000_100)
            .expect("verify rw");
        assert_eq!(verified_rw.claims(), &rw_claims);
        assert!(!verified_rw.is_read_only());
        verified_rw
            .require_writable()
            .expect("rw token must be writable");

        let ro_claims = sample_claims(true);
        let ro_token = signer.sign(&ro_claims).expect("sign ro");
        let verified_ro = verifier
            .verify(&ro_token, 1_800_000_100)
            .expect("verify ro");
        assert!(verified_ro.is_read_only());
        let err = verified_ro
            .require_writable()
            .expect_err("read-only token must fail require_writable");
        assert_eq!(err.code, ErrorCode::ReadOnlyViolation);
    }

    #[test]
    fn ed_dsa_sign_verify_and_wrong_key_rejection() {
        let signer_1 = TokenSigner::ed_dsa_der(&pkcs8_v1_ed25519_der(&ED25519_SEED_1))
            .expect("ed25519 signer 1");
        let verifier_1 = TokenVerifier::ed_dsa_der(&ED25519_PUB_1).expect("ed25519 verifier 1");
        let verifier_2 = TokenVerifier::ed_dsa_der(&ED25519_PUB_2).expect("ed25519 verifier 2");

        let claims = sample_claims(true);
        let token = signer_1.sign(&claims).expect("sign eddsa");

        let verified = verifier_1
            .verify(&token, 1_800_000_100)
            .expect("verify with matching Ed25519 key");
        assert_eq!(verified.claims(), &claims);
        assert_eq!(
            verified.require_writable().expect_err("ro").code,
            ErrorCode::ReadOnlyViolation
        );

        let err = verifier_2
            .verify(&token, 1_800_000_100)
            .expect_err("wrong Ed25519 key must fail");
        assert_eq!(err.code, ErrorCode::AuthFailed);

        let signer_2 = TokenSigner::ed_dsa_der(&pkcs8_v1_ed25519_der(&ED25519_SEED_2))
            .expect("ed25519 signer 2");
        let token_2 = signer_2.sign(&claims).expect("sign eddsa 2");
        verifier_2
            .verify(&token_2, 1_800_000_100)
            .expect("verify key 2");
    }

    #[test]
    fn expired_token_rejected_at_and_after_exp() {
        let secret = [0x55u8; 32];
        let signer = TokenSigner::hs256(&secret).expect("signer");
        let verifier = TokenVerifier::hs256(&secret).expect("verifier");
        let claims = sample_claims(false);
        let token = signer.sign(&claims).expect("sign");

        verifier
            .verify(&token, claims.exp - 1)
            .expect("valid before exp");

        let err_at = verifier
            .verify(&token, claims.exp)
            .expect_err("token at exact exp must fail");
        assert_eq!(err_at.code, ErrorCode::AuthFailed);

        let err_after = verifier
            .verify(&token, claims.exp + 10)
            .expect_err("expired token must fail");
        assert_eq!(err_after.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn wrong_key_and_algorithm_confusion_rejected() {
        let signer_a = TokenSigner::hs256(&[0x11u8; 32]).expect("signer a");
        let verifier_b = TokenVerifier::hs256(&[0x22u8; 32]).expect("verifier b");
        let claims = sample_claims(false);
        let token = signer_a.sign(&claims).expect("sign");

        let err = verifier_b
            .verify(&token, 1_800_000_100)
            .expect_err("wrong HS256 key must fail");
        assert_eq!(err.code, ErrorCode::AuthFailed);

        let ed_verifier = TokenVerifier::ed_dsa_der(&ED25519_PUB_1).expect("ed verifier");
        let err_alg = ed_verifier
            .verify(&token, 1_800_000_100)
            .expect_err("algorithm mismatch must fail");
        assert_eq!(err_alg.code, ErrorCode::AuthFailed);

        let none_header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("json"));
        let forged_none = format!("{none_header}.{payload}.");
        let err_none = verifier_b
            .verify(&forged_none, 1_800_000_100)
            .expect_err("alg:none must fail");
        assert_eq!(err_none.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn read_only_claim_tampering_rejected() {
        let secret = [0x77u8; 32];
        let signer = TokenSigner::hs256(&secret).expect("signer");
        let verifier = TokenVerifier::hs256(&secret).expect("verifier");

        let ro_claims = sample_claims(true);
        let ro_token = signer.sign(&ro_claims).expect("sign ro");

        let parts: Vec<&str> = ro_token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let mut escalated = ro_claims.clone();
        escalated.read_only = false;
        let forged_payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&escalated).expect("serialize"));
        let forged_token = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);

        let err = verifier
            .verify(&forged_token, 1_800_000_100)
            .expect_err("tampering read_only claim must fail signature check");
        assert_eq!(err.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn missing_exp_claim_is_rejected() {
        let secret = [0x88u8; 32];
        let verifier = TokenVerifier::hs256(&secret).expect("verifier");

        #[derive(Serialize)]
        struct ClaimsWithoutExp {
            sid: &'static str,
            read_only: bool,
            scope: &'static str,
            node_id: &'static str,
            iat: u64,
            iss: &'static str,
        }

        let encoding_key = EncodingKey::from_secret(&secret).expect("encoding key");
        let token = encode(
            &Header::new(Algorithm::HS256),
            &ClaimsWithoutExp {
                sid: "sess_no_exp",
                read_only: false,
                scope: "live-view",
                node_id: "us-east-1",
                iat: 1_800_000_000,
                iss: "vanta-ctl",
            },
            &encoding_key,
        )
        .expect("encode raw jwt");

        let err = verifier
            .verify(&token, 1_800_000_100)
            .expect_err("token without exp must be rejected");
        assert_eq!(err.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn signer_and_verifier_debug_redacts_keys() {
        let secret = [0xAAu8; 32];
        let signer = TokenSigner::hs256(&secret).expect("signer");
        let verifier = TokenVerifier::hs256(&secret).expect("verifier");
        let s_dbg = format!("{signer:?}");
        let v_dbg = format!("{verifier:?}");
        assert!(s_dbg.contains("[REDACTED]"));
        assert!(v_dbg.contains("[REDACTED]"));
    }

    proptest! {
        #[test]
        fn prop_hs256_round_trip_and_read_only_enforcement(
            secret in any::<[u8; 32]>(),
            read_only in any::<bool>(),
            iat in 1u64..1_900_000_000u64,
            ttl in 1u64..86_400u64,
            elapsed_ratio in 0u64..100u64,
        ) {
            let exp = iat.saturating_add(ttl);
            let now = iat + (ttl.saturating_sub(1) * elapsed_ratio / 100);
            let claims = SessionTokenClaims {
                sid: "sess_prop".to_string(),
                read_only,
                scope: "live-view".to_string(),
                node_id: "node-1".to_string(),
                exp,
                iat,
                iss: "vanta-ctl".to_string(),
            };

            let signer = TokenSigner::hs256(&secret).expect("signer");
            let verifier = TokenVerifier::hs256(&secret)
                .expect("verifier")
                .with_expected_issuer("vanta-ctl");

            let token = signer.sign(&claims).expect("sign");
            let verified = verifier.verify(&token, now).expect("verify");
            prop_assert_eq!(verified.claims(), &claims);
            prop_assert_eq!(verified.is_read_only(), read_only);

            if read_only {
                let err = verified.require_writable().expect_err("read-only must deny write");
                prop_assert_eq!(err.code, ErrorCode::ReadOnlyViolation);
            } else {
                prop_assert!(verified.require_writable().is_ok());
            }

            let expired_err = verifier.verify(&token, exp).expect_err("at exp must fail");
            prop_assert_eq!(expired_err.code, ErrorCode::AuthFailed);
        }
    }
}
