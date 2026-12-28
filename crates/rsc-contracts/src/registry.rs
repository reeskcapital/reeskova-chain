//! Registro de código y contratos dentro del espacio de sistema.
//!
//! Claves del espacio [`crate::REGISTRY_SPACE`]:
//!
//! ```text
//! code_seq            -> u64            último code_id asignado
//! instance_seq        -> u64            último número de instancia
//! code/<u64>          -> CodeInfo
//! wasm/<u64>          -> módulo WASM crudo
//! contract/<[32]>     -> ContractInfo
//! ```
//!
//! Los valores siguen un encoding binario fijo. Un registro que no decodifica
//! es corrupción del estado y se trata como error interno.

use rsc_state::{AccountId, StateError};

const RECORD_VERSION_V1: u8 = 1;
pub(crate) const CODE_SEQ_KEY: &[u8] = b"code_seq";
pub(crate) const INSTANCE_SEQ_KEY: &[u8] = b"instance_seq";

/// Lector de registros de datos: `(espacio, clave) -> valor`.
pub(crate) type Reader<'a> = dyn Fn(&[u8; 32], &[u8]) -> Result<Option<Vec<u8>>, StateError> + 'a;

/// Metadatos de un código subido.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeInfo {
    /// Identificador secuencial, desde 1.
    pub code_id: u64,
    /// SHA-256 del módulo crudo.
    pub checksum: [u8; 32],
    /// Cuenta que lo subió.
    pub creator: AccountId,
    /// Tamaño del módulo crudo.
    pub wasm_len: u32,
}

/// Metadatos de un contrato instanciado.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractInfo {
    /// Dirección del contrato.
    pub address: AccountId,
    /// Código que ejecuta. No cambia nunca.
    pub code_id: u64,
    /// Cuenta que lo instanció.
    pub creator: AccountId,
    /// Administrador declarado. Informativo: no hay migración.
    pub admin: Option<AccountId>,
    /// Altura del bloque en que se creó.
    pub created_height: u64,
    /// Etiqueta legible.
    pub label: String,
}

pub(crate) fn code_key(code_id: u64) -> Vec<u8> {
    [b"code/".as_slice(), &code_id.to_be_bytes()].concat()
}

pub(crate) fn wasm_key(code_id: u64) -> Vec<u8> {
    [b"wasm/".as_slice(), &code_id.to_be_bytes()].concat()
}

pub(crate) fn contract_key(address: &AccountId) -> Vec<u8> {
    [b"contract/".as_slice(), address.as_bytes()].concat()
}

pub(crate) fn encode_seq(value: u64) -> Vec<u8> {
    value.to_be_bytes().to_vec()
}

pub(crate) fn decode_seq(bytes: Option<Vec<u8>>) -> Result<u64, StateError> {
    match bytes {
        None => Ok(0),
        Some(bytes) => Ok(u64::from_be_bytes(
            bytes.try_into().map_err(|_| StateError::InvalidData)?,
        )),
    }
}

impl CodeInfo {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![RECORD_VERSION_V1];
        out.extend_from_slice(&self.checksum);
        out.extend_from_slice(self.creator.as_bytes());
        out.extend_from_slice(&self.wasm_len.to_be_bytes());
        out
    }

    pub(crate) fn decode(code_id: u64, bytes: &[u8]) -> Result<Self, StateError> {
        let mut reader = Cursor(bytes);
        if reader.u8()? != RECORD_VERSION_V1 {
            return Err(StateError::InvalidData);
        }
        let info = Self {
            code_id,
            checksum: reader.array()?,
            creator: AccountId::from_bytes(&reader.array::<32>()?)?,
            wasm_len: u32::from_be_bytes(reader.array()?),
        };
        reader.finish()?;
        Ok(info)
    }
}

impl ContractInfo {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![RECORD_VERSION_V1];
        out.extend_from_slice(&self.code_id.to_be_bytes());
        out.extend_from_slice(self.creator.as_bytes());
        match &self.admin {
            None => out.push(0),
            Some(admin) => {
                out.push(1);
                out.extend_from_slice(admin.as_bytes());
            }
        }
        out.extend_from_slice(&self.created_height.to_be_bytes());
        out.extend_from_slice(&(self.label.len() as u16).to_be_bytes());
        out.extend_from_slice(self.label.as_bytes());
        out
    }

    pub(crate) fn decode(address: AccountId, bytes: &[u8]) -> Result<Self, StateError> {
        let mut reader = Cursor(bytes);
        if reader.u8()? != RECORD_VERSION_V1 {
            return Err(StateError::InvalidData);
        }
        let code_id = u64::from_be_bytes(reader.array()?);
        let creator = AccountId::from_bytes(&reader.array::<32>()?)?;
        let admin = match reader.u8()? {
            0 => None,
            1 => Some(AccountId::from_bytes(&reader.array::<32>()?)?),
            _ => return Err(StateError::InvalidData),
        };
        let created_height = u64::from_be_bytes(reader.array()?);
        let label_len = usize::from(u16::from_be_bytes(reader.array()?));
        let label = String::from_utf8(reader.take(label_len)?.to_vec())
            .map_err(|_| StateError::InvalidData)?;
        reader.finish()?;
        Ok(Self {
            address,
            code_id,
            creator,
            admin,
            created_height,
            label,
        })
    }
}

pub(crate) fn load_code(
    read: &Reader<'_>,
    space: &[u8; 32],
    code_id: u64,
) -> Result<Option<CodeInfo>, StateError> {
    read(space, &code_key(code_id))?
        .map(|bytes| CodeInfo::decode(code_id, &bytes))
        .transpose()
}

pub(crate) fn load_contract(
    read: &Reader<'_>,
    space: &[u8; 32],
    address: &AccountId,
) -> Result<Option<ContractInfo>, StateError> {
    read(space, &contract_key(address))?
        .map(|bytes| ContractInfo::decode(*address, &bytes))
        .transpose()
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], StateError> {
        if self.0.len() < len {
            return Err(StateError::InvalidData);
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], StateError> {
        self.take(N)?.try_into().map_err(|_| StateError::InvalidData)
    }

    fn u8(&mut self) -> Result<u8, StateError> {
        Ok(self.array::<1>()?[0])
    }

    fn finish(&self) -> Result<(), StateError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(StateError::InvalidData)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_roundtrip_and_reject_trailing() {
        let code = CodeInfo {
            code_id: 4,
            checksum: [1; 32],
            creator: AccountId::from_bytes(&[2; 32]).unwrap(),
            wasm_len: 99,
        };
        let bytes = code.encode();
        assert_eq!(CodeInfo::decode(4, &bytes).unwrap(), code);
        assert!(CodeInfo::decode(4, &[bytes.as_slice(), &[0]].concat()).is_err());

        let address = AccountId::from_bytes(&[3; 32]).unwrap();
        for admin in [None, Some(address)] {
            let contract = ContractInfo {
                address,
                code_id: 4,
                creator: code.creator,
                admin,
                created_height: 10,
                label: "cw20".into(),
            };
            let bytes = contract.encode();
            assert_eq!(ContractInfo::decode(address, &bytes).unwrap(), contract);
            assert!(ContractInfo::decode(address, &bytes[..bytes.len() - 1]).is_err());
        }
    }
}
