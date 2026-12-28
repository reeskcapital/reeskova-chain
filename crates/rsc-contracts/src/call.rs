//! Encoding canónico de una llamada de contrato.
//!
//! Big-endian, campos en orden fijo, sin bytes sobrantes:
//!
//! ```text
//! version:u8 = 1 || gas_limit:u64 || kind:u8 || cuerpo
//! StoreCode   (1): wasm_len:u32 || wasm            (crudo o gzip)
//! Instantiate (2): code_id:u64 || funds:u128 || label_len:u16 || label || msg_len:u32 || msg
//! Execute     (3): contract:[32] || funds:u128 || msg_len:u32 || msg
//! ```

use crate::{ContractError, MAX_LABEL_LEN, MAX_WASM_SIZE};
use std::io::Read;

const CALL_VERSION_V1: u8 = 1;
const KIND_STORE_CODE: u8 = 1;
const KIND_INSTANTIATE: u8 = 2;
const KIND_EXECUTE: u8 = 3;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const WASM_MAGIC: [u8; 4] = [0x00, 0x61, 0x73, 0x6d];

/// Llamada decodificada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractCall {
    /// Gas RSC máximo que el emisor acepta pagar.
    pub gas_limit: u64,
    /// Qué pide la llamada.
    pub kind: ContractCallKind,
}

/// Acción de la llamada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContractCallKind {
    /// Sube un módulo WASM. Recibe un `code_id` nuevo.
    StoreCode {
        /// Módulo crudo o comprimido con gzip.
        wasm: Vec<u8>,
    },
    /// Crea un contrato a partir de un `code_id`.
    Instantiate {
        /// Código ya subido.
        code_id: u64,
        /// Unidades mínimas que pasan del emisor al contrato.
        funds: u128,
        /// Etiqueta legible, UTF-8, de 1 a [`MAX_LABEL_LEN`] bytes.
        label: String,
        /// Mensaje JSON de `instantiate`.
        msg: Vec<u8>,
    },
    /// Llama a `execute` de un contrato existente.
    Execute {
        /// Dirección del contrato.
        contract: [u8; 32],
        /// Unidades mínimas que pasan del emisor al contrato.
        funds: u128,
        /// Mensaje JSON de `execute`.
        msg: Vec<u8>,
    },
}

impl ContractCall {
    /// Fondos que la llamada mueve del emisor al contrato.
    pub fn funds(&self) -> u128 {
        match &self.kind {
            ContractCallKind::StoreCode { .. } => 0,
            ContractCallKind::Instantiate { funds, .. } | ContractCallKind::Execute { funds, .. } => {
                *funds
            }
        }
    }

    /// Bytes canónicos.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![CALL_VERSION_V1];
        out.extend_from_slice(&self.gas_limit.to_be_bytes());
        match &self.kind {
            ContractCallKind::StoreCode { wasm } => {
                out.push(KIND_STORE_CODE);
                put_bytes32(&mut out, wasm);
            }
            ContractCallKind::Instantiate {
                code_id,
                funds,
                label,
                msg,
            } => {
                out.push(KIND_INSTANTIATE);
                out.extend_from_slice(&code_id.to_be_bytes());
                out.extend_from_slice(&funds.to_be_bytes());
                let label = label.as_bytes();
                out.extend_from_slice(&(label.len() as u16).to_be_bytes());
                out.extend_from_slice(label);
                put_bytes32(&mut out, msg);
            }
            ContractCallKind::Execute {
                contract,
                funds,
                msg,
            } => {
                out.push(KIND_EXECUTE);
                out.extend_from_slice(contract);
                out.extend_from_slice(&funds.to_be_bytes());
                put_bytes32(&mut out, msg);
            }
        }
        out
    }

    /// Decodifica y valida la forma. No consulta estado.
    pub fn decode(bytes: &[u8]) -> Result<Self, ContractError> {
        let mut reader = Reader(bytes);
        if reader.u8()? != CALL_VERSION_V1 {
            return Err(ContractError::Malformed);
        }
        let gas_limit = reader.u64()?;
        let kind = match reader.u8()? {
            KIND_STORE_CODE => {
                let wasm = reader.bytes32()?;
                if wasm.is_empty() {
                    return Err(ContractError::Malformed);
                }
                ContractCallKind::StoreCode { wasm }
            }
            KIND_INSTANTIATE => {
                let code_id = reader.u64()?;
                let funds = reader.u128()?;
                let label_len = usize::from(reader.u16()?);
                let label = String::from_utf8(reader.take(label_len)?.to_vec())
                    .map_err(|_| ContractError::Malformed)?;
                if label.is_empty() || label.len() > MAX_LABEL_LEN || label.trim() != label {
                    return Err(ContractError::Malformed);
                }
                let msg = reader.bytes32()?;
                ContractCallKind::Instantiate {
                    code_id,
                    funds,
                    label,
                    msg,
                }
            }
            KIND_EXECUTE => {
                let contract: [u8; 32] = reader
                    .take(32)?
                    .try_into()
                    .map_err(|_| ContractError::Malformed)?;
                let funds = reader.u128()?;
                let msg = reader.bytes32()?;
                ContractCallKind::Execute {
                    contract,
                    funds,
                    msg,
                }
            }
            _ => return Err(ContractError::Malformed),
        };
        if !reader.0.is_empty() {
            return Err(ContractError::Malformed);
        }
        Ok(Self { gas_limit, kind })
    }
}

/// Devuelve el módulo crudo. Acepta gzip y corta la descompresión en
/// [`MAX_WASM_SIZE`] bytes, así que una bomba de compresión no agota memoria.
pub fn decode_wasm(bytes: &[u8]) -> Result<Vec<u8>, ContractError> {
    let wasm = if bytes.starts_with(&GZIP_MAGIC) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .take(MAX_WASM_SIZE as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|_| ContractError::Malformed)?;
        out
    } else {
        bytes.to_vec()
    };
    if wasm.len() > MAX_WASM_SIZE || !wasm.starts_with(&WASM_MAGIC) {
        return Err(ContractError::Malformed);
    }
    Ok(wasm)
}

fn put_bytes32(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], ContractError> {
        if self.0.len() < len {
            return Err(ContractError::Malformed);
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ContractError> {
        self.take(N)?.try_into().map_err(|_| ContractError::Malformed)
    }

    fn u8(&mut self) -> Result<u8, ContractError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, ContractError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, ContractError> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    fn u128(&mut self) -> Result<u128, ContractError> {
        Ok(u128::from_be_bytes(self.array()?))
    }

    fn bytes32(&mut self) -> Result<Vec<u8>, ContractError> {
        let len = u32::from_be_bytes(self.array()?) as usize;
        Ok(self.take(len)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn calls() -> Vec<ContractCall> {
        vec![
            ContractCall {
                gas_limit: 1_000_000,
                kind: ContractCallKind::StoreCode {
                    wasm: b"\0asm\x01\0\0\0".to_vec(),
                },
            },
            ContractCall {
                gas_limit: 7,
                kind: ContractCallKind::Instantiate {
                    code_id: 3,
                    funds: 5,
                    label: "token".into(),
                    msg: br#"{"a":1}"#.to_vec(),
                },
            },
            ContractCall {
                gas_limit: 9,
                kind: ContractCallKind::Execute {
                    contract: [4; 32],
                    funds: 0,
                    msg: b"{}".to_vec(),
                },
            },
        ]
    }

    #[test]
    fn roundtrip_is_exact() {
        for call in calls() {
            let bytes = call.encode();
            assert_eq!(ContractCall::decode(&bytes).unwrap(), call);
        }
    }

    #[test]
    fn trailing_truncated_and_unknown_are_rejected() {
        for call in calls() {
            let mut bytes = call.encode();
            bytes.push(0);
            assert_eq!(ContractCall::decode(&bytes), Err(ContractError::Malformed));
            let bytes = call.encode();
            for cut in 0..bytes.len() {
                assert!(ContractCall::decode(&bytes[..cut]).is_err());
            }
        }
        let mut bytes = calls()[2].encode();
        bytes[9] = 9;
        assert_eq!(ContractCall::decode(&bytes), Err(ContractError::Malformed));
        bytes = calls()[2].encode();
        bytes[0] = 2;
        assert_eq!(ContractCall::decode(&bytes), Err(ContractError::Malformed));
    }

    #[test]
    fn labels_must_be_clean() {
        for label in ["", " pad", "x".repeat(MAX_LABEL_LEN + 1).as_str()] {
            let call = ContractCall {
                gas_limit: 1,
                kind: ContractCallKind::Instantiate {
                    code_id: 1,
                    funds: 0,
                    label: label.to_string(),
                    msg: b"{}".to_vec(),
                },
            };
            assert_eq!(
                ContractCall::decode(&call.encode()),
                Err(ContractError::Malformed)
            );
        }
    }

    #[test]
    fn gzip_is_bounded() {
        let raw = b"\0asm\x01\0\0\0".to_vec();
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).unwrap();
        assert_eq!(decode_wasm(&encoder.finish().unwrap()).unwrap(), raw);

        let mut bomb = b"\0asm\x01\0\0\0".to_vec();
        bomb.resize(MAX_WASM_SIZE + 1, 0);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&bomb).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < 16 * 1024);
        assert_eq!(decode_wasm(&compressed), Err(ContractError::Malformed));
        assert_eq!(decode_wasm(b"not wasm"), Err(ContractError::Malformed));
    }
}
