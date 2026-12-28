//! Direcciones de contrato y formato de dirección dentro de CosmWasm.
//!
//! Un contrato es una cuenta de `rsc-state` cuyo propietario es un `KeyId`
//! derivado del número de instancia. Ese `KeyId` sale de un dominio distinto
//! del de las claves públicas, así que nadie tiene la clave privada de un
//! contrato: solo el runtime mueve sus fondos.

use rsc_crypto::{HashBuilder, KeyId};
use rsc_state::{derive_account_id, AccountId};
use std::sync::OnceLock;

const CONTRACT_KEY_DOMAIN: &[u8] = b"RSC/CONTRACTS/CONTRACT-KEY/V1";
const REGISTRY_DOMAIN: &[u8] = b"RSC/CONTRACTS/REGISTRY/V1";

fn domain_hash(domain: &[u8], data: &[u8]) -> [u8; 32] {
    let mut builder = HashBuilder::new();
    builder.update(domain);
    builder.update(data);
    builder.finalize().to_bytes()
}

/// Espacio de datos del registro: secuencias, código y metadatos de contratos.
pub static REGISTRY_SPACE: RegistrySpace = RegistrySpace(OnceLock::new());

/// Espacio de datos de sistema, calculado una vez.
pub struct RegistrySpace(OnceLock<[u8; 32]>);

impl RegistrySpace {
    /// Los 32 bytes del espacio.
    pub fn get(&self) -> &[u8; 32] {
        self.0.get_or_init(|| domain_hash(REGISTRY_DOMAIN, &[]))
    }
}

/// Propietario sintético de la cuenta del contrato número `instance`.
pub(crate) fn contract_key_id(instance: u64) -> KeyId {
    KeyId::from_bytes(&domain_hash(CONTRACT_KEY_DOMAIN, &instance.to_be_bytes()))
        .expect("32 bytes")
}

/// Dirección del contrato número `instance`.
pub fn contract_address(instance: u64) -> AccountId {
    derive_account_id(&contract_key_id(instance))
}

/// Forma humana: 64 caracteres hexadecimales en minúscula.
pub fn format_address(id: &[u8; 32]) -> String {
    format_hex(id)
}

/// Hexadecimal en minúscula, sin prefijo.
pub fn format_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Acepta solo la forma canónica de [`format_address`]. Mayúsculas, prefijos
/// o longitudes distintas se rechazan para que una dirección tenga una sola
/// representación.
pub fn parse_address(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        out[index] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_text_is_canonical() {
        let id = [0xabu8; 32];
        let text = format_address(&id);
        assert_eq!(parse_address(&text), Some(id));
        assert_eq!(parse_address(&text.to_uppercase()), None);
        assert_eq!(parse_address(&text[1..]), None);
        assert_eq!(parse_address(&format!("0x{}", &text[2..])), None);
    }

    #[test]
    fn contract_addresses_are_unique_and_not_registry() {
        let a = contract_address(1);
        let b = contract_address(2);
        assert_ne!(a, b);
        assert_eq!(a, contract_address(1));
        assert_ne!(a.as_bytes(), REGISTRY_SPACE.get());
    }
}
