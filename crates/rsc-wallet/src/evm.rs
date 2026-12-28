//! Cuentas EVM (BNB Chain, Ethereum, Polygon...) desde la misma frase.
//!
//! Ruta BIP-44 `m/44'/60'/0'/0/{index}`, la misma que MetaMask y Trust
//! Wallet. Una dirección sirve en todas las cadenas EVM.

use bip32::{DerivationPath, XPrv};
use k256::ecdsa::SigningKey;
use sha3::{Digest, Keccak256};
use zeroize::Zeroize;

use crate::{phrase, WalletError};

/// Deriva la clave secp256k1 de la cuenta `index`.
pub(crate) fn signing_key(words: &str, index: u32) -> Result<SigningKey, WalletError> {
    let path: DerivationPath = format!("m/44'/60'/0'/0/{index}")
        .parse()
        .map_err(|_| WalletError)?;
    let mut seed = phrase::seed_from_phrase(words)?;
    let derived = XPrv::derive_from_path(seed, &path);
    seed.zeroize();
    let xprv = derived.map_err(|_| WalletError)?;
    Ok(xprv.private_key().clone())
}

/// Dirección `0x` con mayúsculas de control EIP-55.
pub(crate) fn address_of(key: &SigningKey) -> String {
    let point = key.verifying_key().to_encoded_point(false);
    let digest = Keccak256::digest(&point.as_bytes()[1..]);
    checksum(&digest[12..])
}

fn checksum(address: &[u8]) -> String {
    let lower = crate::hex(address);
    let digest = Keccak256::digest(lower.as_bytes());
    let mut out = String::with_capacity(42);
    out.push_str("0x");
    for (i, c) in lower.chars().enumerate() {
        let nibble = (digest[i / 2] >> if i % 2 == 0 { 4 } else { 0 }) & 0x0f;
        if c.is_ascii_alphabetic() && nibble >= 8 {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push(c);
        }
    }
    out
}
