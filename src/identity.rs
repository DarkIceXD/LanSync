//! Key generation and derivation shared by profiles, discovery and the channel.
use anyhow::{anyhow, Result};
use hkdf::Hkdf;
use sha2::Sha256;
use snow::Builder;

pub fn generate_private_key() -> Result<[u8; 32]> {
    builder()?
        .generate_keypair()?
        .private
        .try_into()
        .map_err(|_| anyhow!("unexpected private key size"))
}

pub fn key(secret: &[u8], purpose: &[u8]) -> [u8; 32] {
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(Some(b"lansync/v1"), secret)
        .expand(purpose, &mut key)
        .unwrap();
    key
}

pub fn builder() -> Result<Builder<'static>> {
    Ok(Builder::new(
        "Noise_XXpsk0_25519_ChaChaPoly_SHA256".parse()?,
    ))
}
