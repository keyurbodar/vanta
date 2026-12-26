#![forbid(unsafe_code)]

pub mod tokens;
pub mod vault;

pub use tokens::{
    MIN_HS256_SECRET_LEN, SessionTokenClaims, TokenAlgorithm, TokenSigner, TokenVerifier,
    VerifiedSessionToken,
};
pub use vault::{
    Argon2Config, HEADER_LEN, KEY_LEN, MIN_BLOB_LEN, MIN_SALT_LEN, NONCE_LEN, TAG_LEN,
    VAULT_WIRE_VERSION, VaultKey, decrypt_blob, decrypt_blob_base64, derive_key_argon2,
    derive_key_argon2_with_config, encrypt_blob, encrypt_blob_base64, encrypt_blob_with_nonce,
};
