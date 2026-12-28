//! Herramientas para desplegar y usar contratos en RSC Chain.

pub mod client;
pub mod keyfile;
pub mod rpc;

use anyhow::{bail, Context, Result};
use rsc_contracts::{decode_wasm, parse_address, MAX_WASM_SIZE};
use std::io::Write;
use std::path::Path;

/// Límite del cuerpo de una llamada de contrato en la cadena.
pub const CALL_MAX_BYTES: usize = 128 * 1024;

/// Lee un módulo WASM y lo comprime con gzip salvo que se pida lo contrario.
pub fn load_wasm(path: &Path, gzip: bool) -> Result<Vec<u8>> {
    let raw = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if !raw.starts_with(b"\0asm") {
        bail!("{} is not a WebAssembly module", path.display());
    }
    if raw.len() > MAX_WASM_SIZE {
        bail!(
            "module is {} bytes; the limit is {MAX_WASM_SIZE} bytes",
            raw.len()
        );
    }
    let mut payload = if gzip {
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&raw)?;
        encoder.finish()?
    } else {
        raw.clone()
    };
    // flate2 no siempre baja de 128 KiB. Si hay un `.wasm.gz` al lado (zopfli u
    // otro gzip válido) y descomprime al mismo módulo, se usa ese.
    if gzip && payload.len() + 64 > CALL_MAX_BYTES {
        let sidecar = path.with_extension("wasm.gz");
        if sidecar.exists() {
            let packed = std::fs::read(&sidecar)
                .with_context(|| format!("cannot read {}", sidecar.display()))?;
            if decode_wasm(&packed).map_err(|e| anyhow::anyhow!("{e}"))? == raw {
                payload = packed;
            }
        }
    }
    if payload.len() + 64 > CALL_MAX_BYTES {
        bail!(
            "module is {} bytes after packing; a transaction carries at most {CALL_MAX_BYTES} bytes. \
             Optimize it with `wasm-opt -Os` or the CosmWasm optimizer",
            payload.len()
        );
    }
    // El nodo aplicará exactamente esta decodificación.
    if decode_wasm(&payload).map_err(|e| anyhow::anyhow!("{e}"))? != raw {
        bail!("internal error: packed module does not roundtrip");
    }
    Ok(payload)
}

/// Mensaje JSON: texto literal o `@archivo.json`. Se valida y se compacta.
pub fn read_msg(arg: &str) -> Result<Vec<u8>> {
    let text = match arg.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("cannot read message file {path}"))?,
        None => arg.to_string(),
    };
    let value: serde_json::Value =
        serde_json::from_str(&text).context("message is not valid JSON")?;
    Ok(serde_json::to_vec(&value)?)
}

/// Dirección de contrato en su forma canónica (64 hex en minúscula).
pub fn parse_contract(text: &str) -> Result<[u8; 32]> {
    parse_address(text)
        .ok_or_else(|| anyhow::anyhow!("contract address must be 64 lowercase hex characters"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyfile::Wallet;
    use rsc_contracts::{ContractCall, ContractCallKind};
    use rsc_ledger::Transaction;

    #[test]
    fn msg_is_validated_and_compacted() {
        assert_eq!(read_msg(r#"{ "a" : 1 }"#).unwrap(), br#"{"a":1}"#);
        assert!(read_msg("{nope").is_err());
    }

    #[test]
    fn contract_address_must_be_canonical() {
        assert!(parse_contract(&"ab".repeat(32)).is_ok());
        assert!(parse_contract(&"AB".repeat(32)).is_err());
        assert!(parse_contract("0xab").is_err());
    }

    #[test]
    fn wasm_is_packed_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wasm");
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        wasm.extend(std::iter::repeat(7u8).take(10_000));
        std::fs::write(&path, &wasm).unwrap();
        let packed = load_wasm(&path, true).unwrap();
        assert!(packed.len() < wasm.len());
        assert_eq!(decode_wasm(&packed).unwrap(), wasm);
        std::fs::write(dir.path().join("b.wasm"), b"hello").unwrap();
        assert!(load_wasm(&dir.path().join("b.wasm"), true).is_err());
    }

    #[test]
    fn signed_wire_verifies_against_the_wallet_key_id() {
        let wallet = Wallet::generate().unwrap();
        let call = ContractCall {
            gas_limit: 1_000_000,
            kind: ContractCallKind::Execute {
                contract: [9; 32],
                funds: 0,
                msg: b"{}".to_vec(),
            },
        };
        let (tx, wire) =
            Transaction::signed_contract_v2(wallet.account(), 4, call.encode(), &wallet.key)
                .unwrap();
        let owner = wallet.key.public_key().key_id();
        let verified = Transaction::from_verified_wire(&wire, &owner).unwrap();
        assert_eq!(verified, tx);
        let stranger = Wallet::generate().unwrap().key.public_key().key_id();
        assert!(Transaction::from_verified_wire(&wire, &stranger).is_err());
    }
}
