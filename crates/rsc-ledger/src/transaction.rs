//! Transacción canónica de RSC Chain v1.
//!
//! El encoding es big-endian y el orden de campos es fijo. La firma cubre el
//! cuerpo sin la propia firma. La identidad es un hash de ese mismo cuerpo
//! bajo otro dominio. Este módulo no consulta saldos, nonces de estado ni
//! existencia de cuentas.

use rsc_core::AccountId;
use rsc_crypto::{
    encode_domain_payload, hash, sign, verify, CryptoDomain, CryptoError, CryptoVersion, Hash256,
    KeyId, PrivateKey, PublicKey, Signature,
};
use thiserror::Error;

/// Versión histórica. No lleva la clave pública en el cable, así que el nodo no
/// puede comprobar su firma. Solo se lee, no se admite en la red.
pub const TRANSACTION_VERSION_V1: u32 = 1;

/// Versión con clave pública en el cable: `cuerpo || clave (32) || firma (64)`.
/// El nodo comprueba que la clave es la dueña de `sender` y que la firma es válida.
pub const TRANSACTION_VERSION_V2: u32 = 2;

const WIRE_KEY_LEN: usize = 32;
const WIRE_SIGNATURE_LEN: usize = 64;

/// Dominio del identificador. No es el sobre de firma de `CryptoDomain`.
const DOMAIN_TRANSACTION_ID: &[u8] = b"RSC-LEDGER-TX-ID\0";

const PAYLOAD_CREATE_ACCOUNT: u8 = 0x01;
const PAYLOAD_TRANSFER: u8 = 0x02;
const PAYLOAD_AMM: u8 = 0x03;
const PAYLOAD_CONTRACT: u8 = 0x04;
const PAYLOAD_TRANSFER_ASSET: u8 = 0x05;
const PAYLOAD_ISSUE_ASSET: u8 = 0x06;
const PAYLOAD_REDEEM_ASSET: u8 = 0x07;

/// Tamaño máximo del cuerpo opaco de una instrucción AMM (bytes canónicos).
pub const AMM_INSTRUCTION_MAX_LEN: usize = 512;

/// Tamaño máximo del cuerpo opaco de una llamada de contrato.
pub const CONTRACT_CALL_MAX_LEN: usize = 128 * 1024;

/// Prefijo de un sobre social dentro de un bloque.
///
/// No es una [`Transaction`]. El libro monetario lo salta. El texto de un chat
/// no va aquí: el sobre trae firma, clave pública y el mensaje de ancla.
pub const SOCIAL_ENVELOPE_PREFIX: &[u8] = b"RSC/SOCIAL/ENVELOPE/V1\n";

/// El bloque puede mezclar transacciones de ledger y sobres sociales.
pub fn is_social_envelope(raw: &[u8]) -> bool {
    raw.starts_with(SOCIAL_ENVELOPE_PREFIX)
}

/// Prefijo del nombre de wallet dentro de un bloque.
///
/// No es una [`Transaction`]. El libro monetario lo salta. El sobre lleva la
/// firma de la wallet, su clave pública y el nombre. La frase no va aquí.
pub const WALLET_NAME_PREFIX: &[u8] = b"RSC/WALLET-NAME/V1\n";

/// `true` si el bloque trae un nombre de wallet, no un movimiento de saldo.
pub fn is_wallet_name_envelope(raw: &[u8]) -> bool {
    raw.starts_with(WALLET_NAME_PREFIX)
}

/// Prefijo de los pagos que el productor aplicó antes de sellar el bloque.
///
/// No es una [`Transaction`]. Un seguidor repite esos pagos para llegar a la
/// misma raíz de estado.
pub const PAYOUT_NOTE_PREFIX: &[u8] = b"RSC/PAYOUT/V1\n";

/// `true` si `raw` describe pagos previos al bloque.
pub fn is_payout_note(raw: &[u8]) -> bool {
    raw.starts_with(PAYOUT_NOTE_PREFIX)
}

/// Sobre que el ledger no interpreta: social, nombre de wallet o pagos.
pub fn is_block_note(raw: &[u8]) -> bool {
    is_social_envelope(raw) || is_wallet_name_envelope(raw) || is_payout_note(raw)
}

/// Carga útil de una transacción v1.
///
/// Alta de cuenta, transferencia nativa e instrucción AMM opaca. El ledger no
/// interpreta el cuerpo AMM: lo decodifica `rsc-amm` en el ejecutor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionPayload {
    /// Alta de cuenta. El identificador de clave ya viene derivado.
    ///
    /// No crea la cuenta en el estado.
    CreateAccount {
        /// Propietario criptográfico. No es una clave privada.
        owner_key_id: KeyId,
    },
    /// Transferencia de valor nativo.
    ///
    /// El ledger no comprueba si el emisor tiene saldo.
    Transfer {
        /// Cuenta destino. No se comprueba que exista.
        recipient: AccountId,
        /// Importe. Cero se rechaza en [`Transaction::validate`].
        amount: u128,
    },
    /// Instrucción AMM (encoding canónico de `rsc_amm::native::AmmInstruction`).
    ///
    /// El ledger solo valida longitud y no vaciedad. Firmas, nonces y saldos
    /// los comprueba el ejecutor / `rsc-state` / `rsc-assets`.
    Amm {
        /// Cuerpo canónico de la instrucción.
        instruction: Vec<u8>,
    },
    /// Llamada de smart contract (encoding canónico de `rsc_contracts::ContractCall`).
    ///
    /// El ledger solo valida longitud y no vaciedad. Gas, fondos, código y
    /// mensaje los interpreta `rsc-contracts` en el ejecutor.
    Contract {
        /// Cuerpo canónico de la llamada.
        call: Vec<u8>,
    },
    /// Transferencia de un activo del ledger multi-activo (`rsc-assets`).
    ///
    /// Mueve `amount` del activo `asset` del emisor a `recipient`. El ledger no
    /// comprueba saldo ni que el activo esté registrado: lo hace el ejecutor.
    TransferAsset {
        /// Identificador del activo (32 bytes).
        asset: [u8; 32],
        /// Cuenta destino. No se comprueba que exista.
        recipient: AccountId,
        /// Importe en unidades mínimas del activo. Cero se rechaza.
        amount: u128,
    },
    /// Emisión de un activo hacia una cuenta. Solo la firma la cuenta emisora.
    ///
    /// `reference` evita acreditar dos veces el mismo depósito. El ejecutor
    /// comprueba que el emisor es el operador guardado en el nodo.
    IssueAsset {
        /// Identificador del activo (32 bytes).
        asset: [u8; 32],
        /// Cuenta que recibe el saldo.
        recipient: AccountId,
        /// Importe en unidades mínimas. Cero se rechaza.
        amount: u128,
        /// Clave de idempotencia de 32 bytes.
        reference: [u8; 32],
    },
    /// Retiro: quema saldo de la cuenta emisora para pagarlo fuera de la cadena.
    RedeemAsset {
        /// Identificador del activo (32 bytes).
        asset: [u8; 32],
        /// Importe en unidades mínimas. Cero se rechaza.
        amount: u128,
        /// Clave de idempotencia de 32 bytes.
        reference: [u8; 32],
    },
}

/// Identidad canónica de una transacción.
///
/// Es el SHA-256 del cuerpo firmado bajo [`DOMAIN_TRANSACTION_ID`]. La firma
/// no entra. No es un hash de bloque ni un `StateRoot`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId(pub Hash256);

impl core::fmt::Debug for TransactionId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "TransactionId({:02x}{:02x}..)",
            self.0.as_bytes()[0],
            self.0.as_bytes()[1]
        )
    }
}

/// Transacción firmada.
///
/// Construirla no valida. La aceptación local es [`Self::validate`]. El
/// orden en el ledger lo decide quien llama a [`crate::Ledger::append`].
///
/// `sender` es un [`AccountId`], no una clave pública. La verificación de
/// firma recibe la [`PublicKey`] aparte: este crate no la busca en el estado.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// Versión de formato. v1 solo acepta [`TRANSACTION_VERSION_V1`].
    pub version: u32,
    /// Cuenta que emite la transacción.
    pub sender: AccountId,
    /// Contador declarado por el emisor.
    ///
    /// Cualquier `u64` es representable. Que coincida con el nonce de estado
    /// lo decide `rsc-state`, no este crate.
    pub nonce: u64,
    /// Qué pide la transacción.
    pub payload: TransactionPayload,
    /// Firma Ed25519 del cuerpo canónico. No forma parte del cuerpo.
    pub signature: Signature,
}

/// Fallo local de una transacción.
///
/// No incluye saldo, cuenta ausente, nonce de estado, almacenamiento,
/// consenso, ejecución ni red.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TransactionError {
    /// `version` distinta de [`TRANSACTION_VERSION_V1`].
    #[error("unsupported transaction version")]
    UnsupportedVersion,
    /// `Transfer.amount` es cero.
    #[error("transfer amount must be greater than zero")]
    InvalidAmount,
    /// Discriminante de payload desconocido.
    #[error("invalid transaction payload")]
    InvalidPayload,
    /// Bytes canónicos incompletos o de longitud inesperada.
    #[error("invalid transaction encoding")]
    InvalidEncoding,
    /// La firma no corresponde a la clave y al cuerpo canónico.
    #[error("invalid transaction signature")]
    InvalidSignature,
    /// Un campo fijo no tiene la longitud que exige el tipo.
    #[error("invalid transaction field")]
    InvalidField,
}

impl Transaction {
    /// Firma el cuerpo canónico y sustituye [`Self::signature`].
    ///
    /// El mensaje firmado es `version || sender || nonce || payload`. El
    /// sobre de dominio lo aplica `rsc-crypto` con [`CryptoDomain::Transaction`].
    /// No comprueba saldos ni que la clave sea dueña de `sender`.
    pub fn sign(&mut self, key: &PrivateKey) -> Result<(), TransactionError> {
        self.signature = sign(key, CryptoDomain::Transaction, &self.unsigned_body())
            .map_err(map_crypto_error)?;
        Ok(())
    }

    /// Bytes que cubre la firma, incluido el sobre de `rsc-crypto`.
    ///
    /// Forma: `RSC || version_le || CryptoDomain::Transaction || cuerpo`.
    /// El cuerpo es `version || sender || nonce || payload`, big-endian.
    /// La firma no entra. Dos transacciones con los mismos campos firmados
    /// producen el mismo vector.
    pub fn signing_bytes(&self) -> Vec<u8> {
        encode_domain_payload(
            CryptoDomain::Transaction,
            CryptoVersion::V1,
            &self.unsigned_body(),
        )
    }

    /// Identidad determinista. No incluye la firma.
    pub fn transaction_id(&self) -> TransactionId {
        let body = self.unsigned_body();
        let mut preimage = Vec::with_capacity(DOMAIN_TRANSACTION_ID.len() + body.len());
        preimage.extend_from_slice(DOMAIN_TRANSACTION_ID);
        preimage.extend_from_slice(&body);
        TransactionId(hash(&preimage))
    }

    /// Igual que [`Self::transaction_id`].
    pub fn id(&self) -> TransactionId {
        self.transaction_id()
    }

    /// Bytes que un bloque puede guardar: el cuerpo de [`Self::transaction_id`] y después la firma.
    ///
    /// La firma ocupa los últimos 64 bytes y no entra en el identificador.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = self.unsigned_body();
        out.extend_from_slice(&self.signature.to_bytes());
        out
    }

    /// Cable de una transacción v2: `cuerpo || clave pública || firma`.
    ///
    /// Solo v2 lleva la clave. La firma debe ser ya la de [`Self::sign`].
    pub fn canonical_bytes_with_key(&self, public: &PublicKey) -> Result<Vec<u8>, TransactionError> {
        if self.version != TRANSACTION_VERSION_V2 {
            return Err(TransactionError::UnsupportedVersion);
        }
        let mut out = self.unsigned_body();
        out.extend_from_slice(&public.to_bytes());
        out.extend_from_slice(&self.signature.to_bytes());
        Ok(out)
    }

    /// Construye y firma una transacción de contrato v2 lista para el cable (`cuerpo || clave || firma`).
    pub fn signed_contract_v2(
        sender: AccountId,
        nonce: u64,
        call: Vec<u8>,
        signer: &PrivateKey,
    ) -> Result<(Self, Vec<u8>), TransactionError> {
        let mut tx = Self {
            version: TRANSACTION_VERSION_V2,
            sender,
            nonce,
            payload: TransactionPayload::Contract { call },
            signature: Signature::from_bytes(&[0u8; 64]).expect("64 zero bytes"),
        };
        tx.validate_payload()?;
        tx.sign(signer)?;
        let wire = tx.canonical_bytes_with_key(&signer.public_key())?;
        Ok((tx, wire))
    }

    /// Clave pública que viaja en un cable v2. `None` para v1.
    pub fn wire_public_key(bytes: &[u8]) -> Result<Option<PublicKey>, TransactionError> {
        if wire_version(bytes)? != TRANSACTION_VERSION_V2 {
            return Ok(None);
        }
        let tail = WIRE_KEY_LEN + WIRE_SIGNATURE_LEN;
        if bytes.len() < tail {
            return Err(TransactionError::InvalidEncoding);
        }
        let key = &bytes[bytes.len() - tail..bytes.len() - WIRE_SIGNATURE_LEN];
        PublicKey::from_bytes(key)
            .map(Some)
            .map_err(|_| TransactionError::InvalidField)
    }

    /// Lee un cable v2 y comprueba que lo firmó el dueño de la cuenta.
    ///
    /// La clave del cable tiene que derivar `owner` y la firma tiene que cubrir
    /// el cuerpo. Rechaza v1: no trae clave y no se puede verificar.
    pub fn from_verified_wire(bytes: &[u8], owner: &KeyId) -> Result<Self, TransactionError> {
        let public = Self::wire_public_key(bytes)?.ok_or(TransactionError::UnsupportedVersion)?;
        if public.key_id() != *owner {
            return Err(TransactionError::InvalidSignature);
        }
        let transaction = Self::from_canonical_bytes(bytes)?;
        transaction.validate(&public)?;
        Ok(transaction)
    }

    /// Recupera una transacción escrita con [`Self::canonical_bytes`] o, en v2,
    /// con [`Self::canonical_bytes_with_key`].
    ///
    /// No verifica la firma. Una longitud distinta de la del payload es
    /// [`TransactionError::InvalidEncoding`].
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, TransactionError> {
        const PREFIX_LEN: usize = 4 + 32 + 8;
        let version = wire_version(bytes)?;
        let tail = if version == TRANSACTION_VERSION_V2 {
            WIRE_KEY_LEN + WIRE_SIGNATURE_LEN
        } else {
            WIRE_SIGNATURE_LEN
        };
        if bytes.len() < PREFIX_LEN + 1 + tail {
            return Err(TransactionError::InvalidEncoding);
        }
        let (body, _) = bytes.split_at(bytes.len() - tail);
        let signature_bytes = &bytes[bytes.len() - WIRE_SIGNATURE_LEN..];
        let sender =
            AccountId::from_slice(&body[4..36]).map_err(|_| TransactionError::InvalidField)?;
        let mut nonce_bytes = [0u8; 8];
        nonce_bytes.copy_from_slice(&body[36..44]);
        let payload = decode_payload(&body[44..])?;
        let signature = Signature::from_bytes(signature_bytes)
            .map_err(|_| TransactionError::InvalidSignature)?;
        Ok(Self {
            version,
            sender,
            nonce: u64::from_be_bytes(nonce_bytes),
            payload,
            signature,
        })
    }

    /// Comprueba la firma contra `signer`.
    ///
    /// Cubre exactamente versión, emisor, nonce y payload. No consulta estado.
    pub fn verify_signature(&self, signer: &PublicKey) -> Result<(), TransactionError> {
        verify(
            signer,
            CryptoDomain::Transaction,
            &self.unsigned_body(),
            &self.signature,
        )
        .map_err(map_crypto_error)
    }

    /// Validación local: versión, payload y firma.
    ///
    /// Rechaza versión distinta de 1 y un importe de transferencia igual a
    /// cero. No decide si `sender` existe, si `recipient` existe, si el nonce
    /// es el actual ni si hay saldo.
    pub fn validate(&self, signer: &PublicKey) -> Result<(), TransactionError> {
        if self.version != TRANSACTION_VERSION_V1 && self.version != TRANSACTION_VERSION_V2 {
            return Err(TransactionError::UnsupportedVersion);
        }
        self.validate_payload()?;
        self.verify_signature(signer)
    }

    fn validate_payload(&self) -> Result<(), TransactionError> {
        match &self.payload {
            TransactionPayload::CreateAccount { .. } => Ok(()),
            TransactionPayload::Transfer { amount, .. } => {
                if *amount == 0 {
                    Err(TransactionError::InvalidAmount)
                } else {
                    Ok(())
                }
            }
            TransactionPayload::Amm { instruction } => {
                if instruction.is_empty() || instruction.len() > AMM_INSTRUCTION_MAX_LEN {
                    Err(TransactionError::InvalidPayload)
                } else {
                    Ok(())
                }
            }
            TransactionPayload::Contract { call } => {
                if call.is_empty() || call.len() > CONTRACT_CALL_MAX_LEN {
                    Err(TransactionError::InvalidPayload)
                } else {
                    Ok(())
                }
            }
            TransactionPayload::TransferAsset {
                recipient, amount, ..
            } => {
                if *amount == 0 {
                    Err(TransactionError::InvalidAmount)
                } else if *recipient == self.sender {
                    Err(TransactionError::InvalidPayload)
                } else {
                    Ok(())
                }
            }
            TransactionPayload::IssueAsset {
                recipient, amount, ..
            } => {
                if *amount == 0 {
                    Err(TransactionError::InvalidAmount)
                } else if *recipient == self.sender {
                    Err(TransactionError::InvalidPayload)
                } else {
                    Ok(())
                }
            }
            TransactionPayload::RedeemAsset { amount, .. } => {
                if *amount == 0 {
                    Err(TransactionError::InvalidAmount)
                } else {
                    Ok(())
                }
            }
        }
    }

    fn unsigned_body(&self) -> Vec<u8> {
        let payload = encode_payload(&self.payload);
        let mut out = Vec::with_capacity(4 + 32 + 8 + payload.len());
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(&self.sender.0);
        out.extend_from_slice(&self.nonce.to_be_bytes());
        out.extend_from_slice(&payload);
        out
    }
}

fn encode_payload(payload: &TransactionPayload) -> Vec<u8> {
    match payload {
        TransactionPayload::CreateAccount { owner_key_id } => {
            let mut out = Vec::with_capacity(1 + 32);
            out.push(PAYLOAD_CREATE_ACCOUNT);
            out.extend_from_slice(owner_key_id.as_bytes());
            out
        }
        TransactionPayload::Transfer { recipient, amount } => {
            let mut out = Vec::with_capacity(1 + 32 + 16);
            out.push(PAYLOAD_TRANSFER);
            out.extend_from_slice(&recipient.0);
            out.extend_from_slice(&amount.to_be_bytes());
            out
        }
        TransactionPayload::Amm { instruction } => {
            let mut out = Vec::with_capacity(1 + 4 + instruction.len());
            out.push(PAYLOAD_AMM);
            out.extend_from_slice(&(instruction.len() as u32).to_be_bytes());
            out.extend_from_slice(instruction);
            out
        }
        TransactionPayload::Contract { call } => {
            let mut out = Vec::with_capacity(1 + 4 + call.len());
            out.push(PAYLOAD_CONTRACT);
            out.extend_from_slice(&(call.len() as u32).to_be_bytes());
            out.extend_from_slice(call);
            out
        }
        TransactionPayload::TransferAsset {
            asset,
            recipient,
            amount,
        } => {
            let mut out = Vec::with_capacity(1 + 32 + 32 + 16);
            out.push(PAYLOAD_TRANSFER_ASSET);
            out.extend_from_slice(asset);
            out.extend_from_slice(&recipient.0);
            out.extend_from_slice(&amount.to_be_bytes());
            out
        }
        TransactionPayload::IssueAsset {
            asset,
            recipient,
            amount,
            reference,
        } => {
            let mut out = Vec::with_capacity(1 + 32 + 32 + 16 + 32);
            out.push(PAYLOAD_ISSUE_ASSET);
            out.extend_from_slice(asset);
            out.extend_from_slice(&recipient.0);
            out.extend_from_slice(&amount.to_be_bytes());
            out.extend_from_slice(reference);
            out
        }
        TransactionPayload::RedeemAsset {
            asset,
            amount,
            reference,
        } => {
            let mut out = Vec::with_capacity(1 + 32 + 16 + 32);
            out.push(PAYLOAD_REDEEM_ASSET);
            out.extend_from_slice(asset);
            out.extend_from_slice(&amount.to_be_bytes());
            out.extend_from_slice(reference);
            out
        }
    }
}

fn wire_version(bytes: &[u8]) -> Result<u32, TransactionError> {
    let head: [u8; 4] = bytes
        .get(0..4)
        .ok_or(TransactionError::InvalidEncoding)?
        .try_into()
        .map_err(|_| TransactionError::InvalidEncoding)?;
    Ok(u32::from_be_bytes(head))
}

fn map_crypto_error(error: CryptoError) -> TransactionError {
    match error {
        CryptoError::SignatureVerificationFailed | CryptoError::InvalidSignature => {
            TransactionError::InvalidSignature
        }
        CryptoError::InvalidPublicKey | CryptoError::InvalidPrivateKey => {
            TransactionError::InvalidField
        }
        CryptoError::InvalidHashLength
        | CryptoError::InvalidEncoding
        | CryptoError::InvalidDomain
        | CryptoError::UnsupportedAlgorithm
        | CryptoError::UnsupportedVersion
        | CryptoError::RandomnessFailure => TransactionError::InvalidEncoding,
    }
}

fn decode_payload(bytes: &[u8]) -> Result<TransactionPayload, TransactionError> {
    let (tag, rest) = bytes
        .split_first()
        .ok_or(TransactionError::InvalidEncoding)?;
    match *tag {
        PAYLOAD_CREATE_ACCOUNT => {
            if rest.len() != 32 {
                return Err(TransactionError::InvalidEncoding);
            }
            let owner_key_id =
                KeyId::from_bytes(rest).map_err(|_| TransactionError::InvalidField)?;
            Ok(TransactionPayload::CreateAccount { owner_key_id })
        }
        PAYLOAD_TRANSFER => {
            if rest.len() != 48 {
                return Err(TransactionError::InvalidEncoding);
            }
            let recipient =
                AccountId::from_slice(&rest[..32]).map_err(|_| TransactionError::InvalidField)?;
            let mut amount_bytes = [0u8; 16];
            amount_bytes.copy_from_slice(&rest[32..48]);
            Ok(TransactionPayload::Transfer {
                recipient,
                amount: u128::from_be_bytes(amount_bytes),
            })
        }
        PAYLOAD_AMM => {
            if rest.len() < 4 {
                return Err(TransactionError::InvalidEncoding);
            }
            let mut len_bytes = [0u8; 4];
            len_bytes.copy_from_slice(&rest[..4]);
            let len = u32::from_be_bytes(len_bytes) as usize;
            if len == 0 || len > AMM_INSTRUCTION_MAX_LEN || rest.len() != 4 + len {
                return Err(TransactionError::InvalidEncoding);
            }
            Ok(TransactionPayload::Amm {
                instruction: rest[4..].to_vec(),
            })
        }
        PAYLOAD_CONTRACT => {
            if rest.len() < 4 {
                return Err(TransactionError::InvalidEncoding);
            }
            let mut len_bytes = [0u8; 4];
            len_bytes.copy_from_slice(&rest[..4]);
            let len = u32::from_be_bytes(len_bytes) as usize;
            if len == 0 || len > CONTRACT_CALL_MAX_LEN || rest.len() != 4 + len {
                return Err(TransactionError::InvalidEncoding);
            }
            Ok(TransactionPayload::Contract {
                call: rest[4..].to_vec(),
            })
        }
        PAYLOAD_TRANSFER_ASSET => {
            if rest.len() != 32 + 32 + 16 {
                return Err(TransactionError::InvalidEncoding);
            }
            let mut asset = [0u8; 32];
            asset.copy_from_slice(&rest[..32]);
            let recipient =
                AccountId::from_slice(&rest[32..64]).map_err(|_| TransactionError::InvalidField)?;
            let mut amount_bytes = [0u8; 16];
            amount_bytes.copy_from_slice(&rest[64..80]);
            Ok(TransactionPayload::TransferAsset {
                asset,
                recipient,
                amount: u128::from_be_bytes(amount_bytes),
            })
        }
        PAYLOAD_ISSUE_ASSET => {
            if rest.len() != 32 + 32 + 16 + 32 {
                return Err(TransactionError::InvalidEncoding);
            }
            let mut asset = [0u8; 32];
            asset.copy_from_slice(&rest[..32]);
            let recipient =
                AccountId::from_slice(&rest[32..64]).map_err(|_| TransactionError::InvalidField)?;
            let mut amount_bytes = [0u8; 16];
            amount_bytes.copy_from_slice(&rest[64..80]);
            let mut reference = [0u8; 32];
            reference.copy_from_slice(&rest[80..112]);
            Ok(TransactionPayload::IssueAsset {
                asset,
                recipient,
                amount: u128::from_be_bytes(amount_bytes),
                reference,
            })
        }
        PAYLOAD_REDEEM_ASSET => {
            if rest.len() != 32 + 16 + 32 {
                return Err(TransactionError::InvalidEncoding);
            }
            let mut asset = [0u8; 32];
            asset.copy_from_slice(&rest[..32]);
            let mut amount_bytes = [0u8; 16];
            amount_bytes.copy_from_slice(&rest[32..48]);
            let mut reference = [0u8; 32];
            reference.copy_from_slice(&rest[48..80]);
            Ok(TransactionPayload::RedeemAsset {
                asset,
                amount: u128::from_be_bytes(amount_bytes),
                reference,
            })
        }
        _ => Err(TransactionError::InvalidPayload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(byte: u8) -> AccountId {
        AccountId([byte; 32])
    }

    fn key(byte: u8) -> PrivateKey {
        PrivateKey::from_bytes(&[byte; 32]).unwrap()
    }

    fn blank_signature() -> Signature {
        Signature::from_bytes(&[0u8; 64]).unwrap()
    }

    fn signed(mut tx: Transaction, sk: &PrivateKey) -> Transaction {
        tx.sign(sk).unwrap();
        tx
    }

    fn transfer(
        sender: u8,
        nonce: u64,
        recipient: u8,
        amount: u128,
        sk: &PrivateKey,
    ) -> Transaction {
        signed(
            Transaction {
                version: TRANSACTION_VERSION_V1,
                sender: account(sender),
                nonce,
                payload: TransactionPayload::Transfer {
                    recipient: account(recipient),
                    amount,
                },
                signature: blank_signature(),
            },
            sk,
        )
    }

    fn create_account(sender: u8, nonce: u64, owner: u8, sk: &PrivateKey) -> Transaction {
        signed(
            Transaction {
                version: TRANSACTION_VERSION_V1,
                sender: account(sender),
                nonce,
                payload: TransactionPayload::CreateAccount {
                    owner_key_id: key(owner).key_id(),
                },
                signature: blank_signature(),
            },
            sk,
        )
    }

    #[test]
    fn valid_create_account_transaction() {
        let sk = key(1);
        let tx = create_account(0x11, 0, 0x22, &sk);
        assert_eq!(tx.validate(&sk.public_key()), Ok(()));
    }

    #[test]
    fn valid_transfer_transaction() {
        let sk = key(2);
        let tx = transfer(0x11, 4, 0x22, 100, &sk);
        assert_eq!(tx.validate(&sk.public_key()), Ok(()));
    }

    #[test]
    fn unsupported_version_rejected() {
        let sk = key(3);
        let mut tx = transfer(0x11, 1, 0x22, 5, &sk);
        tx.version = 3;
        tx.sign(&sk).unwrap();
        assert_eq!(
            tx.validate(&sk.public_key()),
            Err(TransactionError::UnsupportedVersion)
        );
    }

    #[test]
    fn zero_transfer_amount_rejected() {
        let sk = key(4);
        let tx = transfer(0x11, 1, 0x22, 0, &sk);
        assert_eq!(
            tx.validate(&sk.public_key()),
            Err(TransactionError::InvalidAmount)
        );
    }

    #[test]
    fn deterministic_signing_bytes() {
        let sk = key(5);
        let tx = transfer(0x11, 7, 0x33, 9, &sk);
        assert_eq!(tx.signing_bytes(), tx.signing_bytes());
    }

    #[test]
    fn deterministic_transaction_id() {
        let sk = key(6);
        let tx = transfer(0x11, 7, 0x33, 9, &sk);
        assert_eq!(tx.transaction_id(), tx.id());
        assert_eq!(tx.id(), tx.id());
    }

    #[test]
    fn canonical_bytes_roundtrip_keeps_the_id() {
        let sk = key(6);
        let tx = transfer(0x11, 7, 0x33, 9, &sk);
        let restored = Transaction::from_canonical_bytes(&tx.canonical_bytes()).unwrap();
        assert_eq!(restored, tx);
        assert_eq!(restored.id(), tx.id());
        let created = create_account(0x11, 0, 0x22, &sk);
        let restored = Transaction::from_canonical_bytes(&created.canonical_bytes()).unwrap();
        assert_eq!(restored.id(), created.id());
        assert_eq!(
            Transaction::from_canonical_bytes(&[0u8; 10]).unwrap_err(),
            TransactionError::InvalidEncoding
        );
    }

    #[test]
    fn same_transaction_same_id() {
        let sk = key(7);
        let a = transfer(0x11, 3, 0x44, 8, &sk);
        let b = transfer(0x11, 3, 0x44, 8, &sk);
        assert_eq!(a.id(), b.id());
        assert_eq!(a.signing_bytes(), b.signing_bytes());
    }

    #[test]
    fn nonce_change_changes_id() {
        let sk = key(8);
        let a = transfer(0x11, 1, 0x44, 8, &sk);
        let b = transfer(0x11, 2, 0x44, 8, &sk);
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn sender_change_changes_id() {
        let sk = key(9);
        let a = transfer(0x11, 1, 0x44, 8, &sk);
        let b = transfer(0x12, 1, 0x44, 8, &sk);
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn payload_change_changes_id() {
        let sk = key(10);
        let transfer_tx = transfer(0x11, 1, 0x44, 8, &sk);
        let create_tx = create_account(0x11, 1, 0x44, &sk);
        assert_ne!(transfer_tx.id(), create_tx.id());
    }

    #[test]
    fn recipient_change_changes_id() {
        let sk = key(11);
        let a = transfer(0x11, 1, 0x44, 8, &sk);
        let b = transfer(0x11, 1, 0x45, 8, &sk);
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn amount_change_changes_id() {
        let sk = key(12);
        let a = transfer(0x11, 1, 0x44, 8, &sk);
        let b = transfer(0x11, 1, 0x44, 9, &sk);
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn version_change_changes_id() {
        let sk = key(13);
        let a = transfer(0x11, 1, 0x44, 8, &sk);
        let mut b = a.clone();
        b.version = 2;
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn invalid_signature_rejected() {
        let sk = key(14);
        let mut tx = transfer(0x11, 1, 0x44, 8, &sk);
        let mut raw = tx.signature.to_bytes();
        raw[0] ^= 0xff;
        tx.signature = Signature::from_bytes(&raw).unwrap();
        assert_eq!(
            tx.verify_signature(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
        assert_eq!(
            tx.validate(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn modified_payload_invalidates_signature() {
        let sk = key(15);
        let mut tx = transfer(0x11, 1, 0x44, 8, &sk);
        tx.payload = TransactionPayload::Transfer {
            recipient: account(0x44),
            amount: 9,
        };
        assert_eq!(
            tx.verify_signature(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn modified_sender_invalidates_signature() {
        let sk = key(16);
        let mut tx = transfer(0x11, 1, 0x44, 8, &sk);
        tx.sender = account(0x99);
        assert_eq!(
            tx.verify_signature(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn modified_nonce_invalidates_signature() {
        let sk = key(17);
        let mut tx = transfer(0x11, 1, 0x44, 8, &sk);
        tx.nonce = 99;
        assert_eq!(
            tx.verify_signature(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn signature_change_does_not_change_signing_preimage_or_id() {
        let sk = key(18);
        let tx = transfer(0x11, 1, 0x44, 8, &sk);
        let mut other = tx.clone();
        let mut raw = other.signature.to_bytes();
        raw[3] ^= 0x01;
        other.signature = Signature::from_bytes(&raw).unwrap();
        assert_eq!(tx.signing_bytes(), other.signing_bytes());
        assert_eq!(tx.id(), other.id());
    }

    #[test]
    fn amm_payload_roundtrip_and_bounds() {
        let sk = key(21);
        let body = vec![0x01u8; 10];
        let tx = signed(
            Transaction {
                version: TRANSACTION_VERSION_V1,
                sender: account(0x11),
                nonce: 1,
                payload: TransactionPayload::Amm {
                    instruction: body.clone(),
                },
                signature: blank_signature(),
            },
            &sk,
        );
        assert_eq!(tx.validate(&sk.public_key()), Ok(()));
        let restored = Transaction::from_canonical_bytes(&tx.canonical_bytes()).unwrap();
        assert_eq!(restored.payload, TransactionPayload::Amm { instruction: body });
        let empty = signed(
            Transaction {
                version: TRANSACTION_VERSION_V1,
                sender: account(0x11),
                nonce: 2,
                payload: TransactionPayload::Amm {
                    instruction: Vec::new(),
                },
                signature: blank_signature(),
            },
            &sk,
        );
        assert_eq!(
            empty.validate(&sk.public_key()),
            Err(TransactionError::InvalidPayload)
        );
    }

    #[test]
    fn contract_payload_roundtrip_bounds_and_signature_cover() {
        let sk = key(22);
        let contract = |call: Vec<u8>, nonce: u64| {
            signed(
                Transaction {
                    version: TRANSACTION_VERSION_V1,
                    sender: account(0x11),
                    nonce,
                    payload: TransactionPayload::Contract { call },
                    signature: blank_signature(),
                },
                &sk,
            )
        };
        let tx = contract(vec![0x01, 0x02, 0x03], 1);
        assert_eq!(tx.validate(&sk.public_key()), Ok(()));
        let restored = Transaction::from_canonical_bytes(&tx.canonical_bytes()).unwrap();
        assert_eq!(restored, tx);

        let mut tampered = tx.clone();
        tampered.payload = TransactionPayload::Contract {
            call: vec![0x01, 0x02, 0x04],
        };
        assert_eq!(
            tampered.verify_signature(&sk.public_key()),
            Err(TransactionError::InvalidSignature)
        );
        assert_ne!(tampered.id(), tx.id());

        assert_eq!(
            contract(Vec::new(), 2).validate(&sk.public_key()),
            Err(TransactionError::InvalidPayload)
        );
        assert_eq!(
            contract(vec![0; CONTRACT_CALL_MAX_LEN + 1], 3).validate(&sk.public_key()),
            Err(TransactionError::InvalidPayload)
        );
        let mut truncated = tx.canonical_bytes();
        truncated.remove(48);
        assert!(Transaction::from_canonical_bytes(&truncated).is_err());
    }

    fn asset_transfer_v2(sk: &PrivateKey, sender: AccountId, nonce: u64, amount: u128) -> Transaction {
        signed(
            Transaction {
                version: TRANSACTION_VERSION_V2,
                sender,
                nonce,
                payload: TransactionPayload::TransferAsset {
                    asset: [0xAB; 32],
                    recipient: account(0x22),
                    amount,
                },
                signature: blank_signature(),
            },
            sk,
        )
    }

    #[test]
    fn transfer_asset_roundtrips_and_validates() {
        let sk = key(30);
        let tx = asset_transfer_v2(&sk, account(0x11), 5, 1_250);
        assert_eq!(tx.validate(&sk.public_key()), Ok(()));
        let wire = tx.canonical_bytes_with_key(&sk.public_key()).unwrap();
        let restored = Transaction::from_canonical_bytes(&wire).unwrap();
        assert_eq!(restored, tx);
        assert_eq!(restored.id(), tx.id());
        assert_eq!(
            Transaction::wire_public_key(&wire).unwrap(),
            Some(sk.public_key())
        );
        let zero = asset_transfer_v2(&sk, account(0x11), 6, 0);
        assert_eq!(
            zero.validate(&sk.public_key()),
            Err(TransactionError::InvalidAmount)
        );
        let to_self = asset_transfer_v2(&sk, account(0x22), 7, 10);
        assert_eq!(
            to_self.validate(&sk.public_key()),
            Err(TransactionError::InvalidPayload)
        );
    }

    #[test]
    fn a_v2_wire_is_accepted_only_for_the_owner_of_the_account() {
        let owner = key(31);
        let tx = asset_transfer_v2(&owner, account(0x11), 1, 50);
        let wire = tx.canonical_bytes_with_key(&owner.public_key()).unwrap();
        let verified = Transaction::from_verified_wire(&wire, &owner.key_id()).unwrap();
        assert_eq!(verified, tx);

        let thief = key(32);
        assert_eq!(
            Transaction::from_verified_wire(&wire, &thief.key_id()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn a_forged_or_tampered_v2_wire_is_rejected() {
        let owner = key(33);
        let thief = key(34);
        // El ladrón firma con su clave pero dice ser la cuenta de otro.
        let forged = asset_transfer_v2(&thief, account(0x11), 1, 50);
        let wire = forged.canonical_bytes_with_key(&thief.public_key()).unwrap();
        assert_eq!(
            Transaction::from_verified_wire(&wire, &owner.key_id()),
            Err(TransactionError::InvalidSignature)
        );
        // Pone la clave del dueño pero la firma es del ladrón.
        let swapped = forged.canonical_bytes_with_key(&owner.public_key()).unwrap();
        assert_eq!(
            Transaction::from_verified_wire(&swapped, &owner.key_id()),
            Err(TransactionError::InvalidSignature)
        );
        // Cambia el importe después de firmar.
        let tx = asset_transfer_v2(&owner, account(0x11), 2, 50);
        let mut wire = tx.canonical_bytes_with_key(&owner.public_key()).unwrap();
        let amount_end = wire.len() - 32 - 64;
        wire[amount_end - 1] ^= 0x01;
        assert_eq!(
            Transaction::from_verified_wire(&wire, &owner.key_id()),
            Err(TransactionError::InvalidSignature)
        );
        // Una firma en blanco no pasa.
        let blank = Transaction {
            signature: blank_signature(),
            ..asset_transfer_v2(&owner, account(0x11), 3, 50)
        };
        let wire = blank.canonical_bytes_with_key(&owner.public_key()).unwrap();
        assert_eq!(
            Transaction::from_verified_wire(&wire, &owner.key_id()),
            Err(TransactionError::InvalidSignature)
        );
    }

    #[test]
    fn a_v1_wire_has_no_key_and_cannot_be_verified() {
        let sk = key(35);
        let v1 = transfer(0x11, 1, 0x22, 10, &sk);
        let wire = v1.canonical_bytes();
        assert_eq!(Transaction::wire_public_key(&wire).unwrap(), None);
        assert_eq!(
            Transaction::from_verified_wire(&wire, &sk.key_id()),
            Err(TransactionError::UnsupportedVersion)
        );
        // v1 histórica se sigue leyendo.
        assert_eq!(Transaction::from_canonical_bytes(&wire).unwrap(), v1);
        // Un v1 no puede llevar clave.
        assert_eq!(
            v1.canonical_bytes_with_key(&sk.public_key()),
            Err(TransactionError::UnsupportedVersion)
        );
    }

    #[test]
    fn canonical_payload_encoding_is_deterministic() {
        let sk = key(19);
        let owner = key(0x20).key_id();
        let tx = signed(
            Transaction {
                version: TRANSACTION_VERSION_V1,
                sender: account(0x11),
                nonce: 0x0102,
                payload: TransactionPayload::CreateAccount {
                    owner_key_id: owner,
                },
                signature: blank_signature(),
            },
            &sk,
        );
        let body = tx.unsigned_body();
        assert_eq!(body, tx.unsigned_body());
        assert_eq!(&body[0..4], &1u32.to_be_bytes());
        assert_eq!(&body[4..36], &[0x11; 32]);
        assert_eq!(&body[36..44], &0x0102u64.to_be_bytes());
        assert_eq!(body[44], PAYLOAD_CREATE_ACCOUNT);
        assert_eq!(&body[45..77], owner.as_bytes());
        assert_eq!(decode_payload(&body[44..]).unwrap(), tx.payload);

        let transfer_tx = transfer(0x01, 1, 0x02, 1, &sk);
        let payload = encode_payload(&transfer_tx.payload);
        assert_eq!(payload, encode_payload(&transfer_tx.payload));
        assert_eq!(payload[0], PAYLOAD_TRANSFER);
        assert_eq!(&payload[1..33], &[0x02; 32]);
        assert_eq!(&payload[33..49], &1u128.to_be_bytes());
        assert_eq!(decode_payload(&payload).unwrap(), transfer_tx.payload);
        assert_eq!(
            decode_payload(&[0x09]).unwrap_err(),
            TransactionError::InvalidPayload
        );
        assert_eq!(
            decode_payload(&[]).unwrap_err(),
            TransactionError::InvalidEncoding
        );
    }
}
