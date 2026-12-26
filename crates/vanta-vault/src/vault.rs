use aes_gcm::{
    Aes256Gcm, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rand::TryRng;
use rand::rngs::SysRng;
use std::fmt;
use vanta_proto::{ErrorCode, VantaError};
use zeroize::Zeroizing;

pub const VAULT_WIRE_VERSION: u8 = 1;

pub const KEY_LEN: usize = 32;

pub const NONCE_LEN: usize = 12;

pub const TAG_LEN: usize = 16;

pub const HEADER_LEN: usize = 1 + NONCE_LEN;

pub const MIN_BLOB_LEN: usize = HEADER_LEN + TAG_LEN;

pub const MIN_SALT_LEN: usize = 16;

#[derive(Clone)]
pub struct VaultKey(Zeroizing<[u8; KEY_LEN]>);

impl VaultKey {
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, VantaError> {
        let arr: [u8; KEY_LEN] = slice.try_into().map_err(|_| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "vault key must be exactly {KEY_LEN} bytes, got {}",
                    slice.len()
                ),
            )
        })?;
        Ok(Self::from_bytes(arr))
    }

    pub fn generate() -> Result<Self, VantaError> {
        let mut buf = Zeroizing::new([0u8; KEY_LEN]);
        fill_os_random(&mut buf[..])?;
        Ok(Self(buf))
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for VaultKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultKey([REDACTED])")
    }
}

impl PartialEq for VaultKey {
    fn eq(&self, other: &Self) -> bool {
        let mut diff = 0u8;
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

impl Eq for VaultKey {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Config {
    pub memory_kib: u32,

    pub iterations: u32,

    pub parallelism: u32,
}

impl Default for Argon2Config {
    fn default() -> Self {
        Self {
            memory_kib: Params::DEFAULT_M_COST,
            iterations: Params::DEFAULT_T_COST,
            parallelism: Params::DEFAULT_P_COST,
        }
    }
}

pub fn derive_key_argon2(passphrase: &[u8], salt: &[u8]) -> Result<VaultKey, VantaError> {
    derive_key_argon2_with_config(passphrase, salt, Argon2Config::default())
}

pub fn derive_key_argon2_with_config(
    passphrase: &[u8],
    salt: &[u8],
    config: Argon2Config,
) -> Result<VaultKey, VantaError> {
    if passphrase.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "passphrase must not be empty",
        ));
    }
    if salt.len() < MIN_SALT_LEN {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!(
                "salt must be at least {MIN_SALT_LEN} bytes, got {}",
                salt.len()
            ),
        ));
    }

    let params = Params::new(
        config.memory_kib,
        config.iterations,
        config.parallelism,
        Some(KEY_LEN),
    )
    .map_err(|e| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "invalid argon2 params",
            e.to_string(),
        )
    })?;

    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut output = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(passphrase, salt, &mut output[..])
        .map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "argon2 key derivation failed",
                e.to_string(),
            )
        })?;

    Ok(VaultKey(output))
}

pub fn encrypt_blob(key: &VaultKey, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, VantaError> {
    let mut nonce = [0u8; NONCE_LEN];
    fill_os_random(&mut nonce)?;
    encrypt_blob_with_nonce(key, &nonce, plaintext, aad)
}

pub fn encrypt_blob_with_nonce(
    key: &VaultKey,
    nonce_bytes: &[u8; NONCE_LEN],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, VantaError> {
    let cipher_key = Key::<Aes256Gcm>::from(*key.as_bytes());
    let cipher = Aes256Gcm::new(&cipher_key);
    let nonce = Nonce::from(*nonce_bytes);

    let ciphertext_and_tag = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| VantaError::new(ErrorCode::Internal, "vault encryption failed"))?;

    let mut out = Vec::with_capacity(HEADER_LEN + ciphertext_and_tag.len());
    out.push(VAULT_WIRE_VERSION);
    out.extend_from_slice(nonce_bytes);
    out.extend_from_slice(&ciphertext_and_tag);
    Ok(out)
}

pub fn decrypt_blob(key: &VaultKey, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>, VantaError> {
    if blob.len() < MIN_BLOB_LEN {
        return Err(VantaError::new(
            ErrorCode::AuthFailed,
            "vault blob is truncated or malformed",
        ));
    }

    if blob[0] != VAULT_WIRE_VERSION {
        return Err(VantaError::new(
            ErrorCode::AuthFailed,
            format!("unsupported vault wire version: {}", blob[0]),
        ));
    }

    let nonce_bytes: [u8; NONCE_LEN] = blob[1..HEADER_LEN]
        .try_into()
        .map_err(|_| VantaError::new(ErrorCode::AuthFailed, "invalid vault nonce"))?;
    let ciphertext_and_tag = &blob[HEADER_LEN..];

    let cipher_key = Key::<Aes256Gcm>::from(*key.as_bytes());
    let cipher = Aes256Gcm::new(&cipher_key);
    let nonce = Nonce::from(nonce_bytes);

    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext_and_tag,
                aad,
            },
        )
        .map_err(|_| {
            VantaError::new(
                ErrorCode::AuthFailed,
                "vault decryption failed: authentication tag mismatch",
            )
        })
}

pub fn encrypt_blob_base64(
    key: &VaultKey,
    plaintext: &[u8],
    aad: &[u8],
) -> Result<String, VantaError> {
    let blob = encrypt_blob(key, plaintext, aad)?;
    Ok(BASE64_STANDARD.encode(blob))
}

pub fn decrypt_blob_base64(
    key: &VaultKey,
    encoded: &str,
    aad: &[u8],
) -> Result<Vec<u8>, VantaError> {
    let blob = BASE64_STANDARD.decode(encoded).map_err(|e| {
        VantaError::with_detail(
            ErrorCode::AuthFailed,
            "vault blob is not valid base64",
            e.to_string(),
        )
    })?;
    decrypt_blob(key, &blob, aad)
}

fn fill_os_random(dest: &mut [u8]) -> Result<(), VantaError> {
    SysRng.try_fill_bytes(dest).map_err(|e| {
        VantaError::with_detail(ErrorCode::Internal, "os csprng failure", e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn vault_key_debug_is_redacted() {
        let secret = [0xABu8; KEY_LEN];
        let key = VaultKey::from_bytes(secret);
        let debug_str = format!("{key:?}");
        assert_eq!(debug_str, "VaultKey([REDACTED])");
        assert!(!debug_str.contains("171"));
        assert!(!debug_str.contains("ab"));
        assert!(!debug_str.contains("AB"));
    }

    #[test]
    fn vault_key_from_slice_validates_length() {
        assert!(VaultKey::from_slice(&[1u8; 31]).is_err());
        assert!(VaultKey::from_slice(&[1u8; 33]).is_err());
        let key = VaultKey::from_slice(&[7u8; 32]).expect("32-byte key should succeed");
        assert_eq!(key.as_bytes(), &[7u8; 32]);
    }

    #[test]
    fn encrypt_decrypt_round_trip_and_wire_layout() {
        let key = VaultKey::generate().expect("generate key");
        let plaintext = b"vanta encrypted profile delta";
        let aad = b"profile:default:epoch:42";

        let blob = encrypt_blob(&key, plaintext, aad).expect("encrypt");
        assert_eq!(blob[0], VAULT_WIRE_VERSION);
        assert_eq!(blob.len(), HEADER_LEN + plaintext.len() + TAG_LEN);

        let decrypted = decrypt_blob(&key, &blob, aad).expect("decrypt");
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn base64_round_trip() {
        let key = VaultKey::generate().expect("generate key");
        let encoded = encrypt_blob_base64(&key, b"cookie-jar", b"aad-v1").expect("encode");
        let decoded = decrypt_blob_base64(&key, &encoded, b"aad-v1").expect("decode");
        assert_eq!(decoded, b"cookie-jar");
    }

    #[test]
    fn wrong_key_is_rejected() {
        let key_a = VaultKey::from_bytes([0x11u8; KEY_LEN]);
        let key_b = VaultKey::from_bytes([0x22u8; KEY_LEN]);
        let blob = encrypt_blob(&key_a, b"secret-state", b"aad").expect("encrypt");
        let err = decrypt_blob(&key_b, &blob, b"aad").expect_err("wrong key must fail");
        assert_eq!(err.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn truncated_and_bad_version_blobs_are_rejected() {
        let key = VaultKey::from_bytes([0x33u8; KEY_LEN]);
        let err = decrypt_blob(&key, &[VAULT_WIRE_VERSION; MIN_BLOB_LEN - 1], b"")
            .expect_err("truncated blob must fail");
        assert_eq!(err.code, ErrorCode::AuthFailed);

        let mut blob = encrypt_blob(&key, b"hello", b"").expect("encrypt");
        blob[0] = VAULT_WIRE_VERSION + 1;
        let err = decrypt_blob(&key, &blob, b"").expect_err("bad version must fail");
        assert_eq!(err.code, ErrorCode::AuthFailed);
    }

    #[test]
    fn argon2_derivation_is_deterministic_and_validates_inputs() {
        let salt = b"0123456789abcdef";
        let k1 = derive_key_argon2(b"correct-horse-battery-staple", salt).expect("kdf 1");
        let k2 = derive_key_argon2(b"correct-horse-battery-staple", salt).expect("kdf 2");
        let k3 = derive_key_argon2(b"different-passphrase", salt).expect("kdf 3");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);

        let err_empty = derive_key_argon2(b"", salt).expect_err("empty passphrase must fail");
        assert_eq!(err_empty.code, ErrorCode::InvalidArgument);

        let err_short_salt =
            derive_key_argon2(b"passphrase", b"too-short").expect_err("short salt must fail");
        assert_eq!(err_short_salt.code, ErrorCode::InvalidArgument);
    }

    proptest! {
        #[test]
        fn prop_round_trip_any_plaintext_and_aad(
            key_bytes in any::<[u8; KEY_LEN]>(),
            nonce in any::<[u8; NONCE_LEN]>(),
            plaintext in proptest::collection::vec(any::<u8>(), 0..2048),
            aad in proptest::collection::vec(any::<u8>(), 0..256),
        ) {
            let key = VaultKey::from_bytes(key_bytes);
            let blob = encrypt_blob_with_nonce(&key, &nonce, &plaintext, &aad)
                .expect("encryption must succeed");
            prop_assert_eq!(blob[0], VAULT_WIRE_VERSION);
            prop_assert_eq!(&blob[1..HEADER_LEN], &nonce[..]);
            prop_assert_eq!(blob.len(), HEADER_LEN + plaintext.len() + TAG_LEN);

            let decrypted = decrypt_blob(&key, &blob, &aad).expect("decryption must succeed");
            prop_assert_eq!(decrypted, plaintext);
        }

        #[test]
        fn prop_single_bit_blob_tamper_rejected(
            key_bytes in any::<[u8; KEY_LEN]>(),
            nonce in any::<[u8; NONCE_LEN]>(),
            plaintext in proptest::collection::vec(any::<u8>(), 0..512),
            aad in proptest::collection::vec(any::<u8>(), 0..128),
            flip_index in any::<usize>(),
            flip_bit in 0u8..8u8,
        ) {
            let key = VaultKey::from_bytes(key_bytes);
            let mut blob = encrypt_blob_with_nonce(&key, &nonce, &plaintext, &aad)
                .expect("encryption must succeed");
            let idx = flip_index % blob.len();
            blob[idx] ^= 1u8 << flip_bit;

            let err = decrypt_blob(&key, &blob, &aad)
                .expect_err("any single-bit flip in header, nonce, ciphertext, or tag must fail");
            prop_assert_eq!(err.code, ErrorCode::AuthFailed);
        }

        #[test]
        fn prop_single_bit_aad_tamper_rejected(
            key_bytes in any::<[u8; KEY_LEN]>(),
            nonce in any::<[u8; NONCE_LEN]>(),
            plaintext in proptest::collection::vec(any::<u8>(), 0..512),
            aad in proptest::collection::vec(any::<u8>(), 1..128),
            flip_index in any::<usize>(),
            flip_bit in 0u8..8u8,
        ) {
            let key = VaultKey::from_bytes(key_bytes);
            let blob = encrypt_blob_with_nonce(&key, &nonce, &plaintext, &aad)
                .expect("encryption must succeed");

            let mut tampered_aad = aad;
            let idx = flip_index % tampered_aad.len();
            tampered_aad[idx] ^= 1u8 << flip_bit;

            let err = decrypt_blob(&key, &blob, &tampered_aad)
                .expect_err("any single-bit flip in AAD must fail");
            prop_assert_eq!(err.code, ErrorCode::AuthFailed);
        }

        #[test]
        fn prop_wrong_key_rejected(
            key_bytes in any::<[u8; KEY_LEN]>(),
            mut other_key_bytes in any::<[u8; KEY_LEN]>(),
            nonce in any::<[u8; NONCE_LEN]>(),
            plaintext in proptest::collection::vec(any::<u8>(), 0..256),
            aad in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            if other_key_bytes == key_bytes {
                other_key_bytes[0] ^= 0x01;
            }
            let key = VaultKey::from_bytes(key_bytes);
            let other_key = VaultKey::from_bytes(other_key_bytes);

            let blob = encrypt_blob_with_nonce(&key, &nonce, &plaintext, &aad)
                .expect("encryption must succeed");
            let err = decrypt_blob(&other_key, &blob, &aad)
                .expect_err("wrong key must always fail");
            prop_assert_eq!(err.code, ErrorCode::AuthFailed);
        }
    }
}
