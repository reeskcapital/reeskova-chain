//! Prueba de que una wallet liga el nodo que cobra.
//!
//! El mensaje firmado es `RSC/NODE-LINK/V1` más la dirección. La firma usa
//! el dominio de identidad de nodo. El archivo que guarda el proceso no
//! incluye la frase ni la clave.

use rsc_crypto::{sign, verify, CryptoDomain, PrivateKey, PublicKey, Signature};

use crate::{account_id_of, hex, Wallet};

const LINK_PREFIX: &[u8] = b"RSC/NODE-LINK/V1\n";

/// La wallet no pudo ligar el nodo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorError {
    /// La frase o la clave no sirven.
    Wallet,
    /// La firma, la clave pública o la dirección no cierran.
    Proof,
}

impl std::fmt::Display for OperatorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wallet => write!(formatter, "wallet inválida"),
            Self::Proof => write!(formatter, "prueba inválida"),
        }
    }
}

/// Liga persistible: quién cobra, sin secreto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorProof {
    address: String,
    account_id: [u8; 32],
    public_key: [u8; 32],
    signature: [u8; 64],
}

impl OperatorProof {
    /// Genera una wallet nueva y la prueba de enlace.
    pub fn create() -> Result<(Wallet, Self), OperatorError> {
        let wallet = Wallet::generate().map_err(|_| OperatorError::Wallet)?;
        let proof = Self::from_wallet(&wallet)?;
        Ok((wallet, proof))
    }

    /// Recupera la wallet de la frase y firma el enlace.
    pub fn from_phrase(phrase: &str) -> Result<(Wallet, Self), OperatorError> {
        let wallet = Wallet::from_phrase(phrase).map_err(|_| OperatorError::Wallet)?;
        let proof = Self::from_wallet(&wallet)?;
        Ok((wallet, proof))
    }

    /// Comprueba que la clave pública firmó el enlace de `address`.
    pub fn verify(
        address: &str,
        public_key: &[u8],
        signature: &[u8],
    ) -> Result<Self, OperatorError> {
        let public_key = PublicKey::from_bytes(public_key).map_err(|_| OperatorError::Proof)?;
        let signature = Signature::from_bytes(signature).map_err(|_| OperatorError::Proof)?;
        let derived = address_of(&public_key);
        if address != derived {
            return Err(OperatorError::Proof);
        }
        verify(
            &public_key,
            CryptoDomain::NodeIdentity,
            &link_message(&derived),
            &signature,
        )
        .map_err(|_| OperatorError::Proof)?;
        Ok(Self {
            address: derived,
            account_id: account_id_of(&public_key.key_id()),
            public_key: public_key.to_bytes(),
            signature: signature.to_bytes(),
        })
    }

    /// Igual que [`Self::verify`] con hexadecimal (`0x` opcional).
    pub fn verify_hex(
        address: &str,
        public_key: &str,
        signature: &str,
    ) -> Result<Self, OperatorError> {
        let public_key = decode_hex_str(public_key)?;
        let signature = decode_hex_str(signature)?;
        Self::verify(address, &public_key, &signature)
    }

    /// Dirección `rsc…` que cobra.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Cuenta de 32 bytes.
    pub fn account_id(&self) -> [u8; 32] {
        self.account_id
    }

    /// Cuenta en hexadecimal minúsculo, sin prefijo.
    pub fn account_id_hex(&self) -> String {
        hex(&self.account_id)
    }

    /// Clave pública de 32 bytes.
    pub fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    /// Clave pública en hexadecimal minúsculo.
    pub fn public_key_hex(&self) -> String {
        hex(&self.public_key)
    }

    /// Firma de 64 bytes.
    pub fn signature(&self) -> [u8; 64] {
        self.signature
    }

    /// Firma en hexadecimal minúsculo.
    pub fn signature_hex(&self) -> String {
        hex(&self.signature)
    }

    fn from_wallet(wallet: &Wallet) -> Result<Self, OperatorError> {
        let key = PrivateKey::from_bytes(&wallet.signing_key_bytes())
            .map_err(|_| OperatorError::Wallet)?;
        let signature = sign(
            &key,
            CryptoDomain::NodeIdentity,
            &link_message(wallet.address()),
        )
        .map_err(|_| OperatorError::Proof)?;
        Ok(Self {
            address: wallet.address().to_string(),
            account_id: *wallet.account_id(),
            public_key: *wallet.public_key(),
            signature: signature.to_bytes(),
        })
    }
}

fn link_message(address: &str) -> Vec<u8> {
    let mut message = LINK_PREFIX.to_vec();
    message.extend_from_slice(address.as_bytes());
    message
}

fn address_of(public_key: &PublicKey) -> String {
    format!("rsc{}", hex(&account_id_of(&public_key.key_id())))
}

fn decode_hex_str(input: &str) -> Result<Vec<u8>, OperatorError> {
    decode_hex_bytes(input.as_bytes()).map_err(|_| OperatorError::Proof)
}

fn decode_hex_bytes(input: &[u8]) -> Result<Vec<u8>, ()> {
    let text = std::str::from_utf8(input).map_err(|_| ())?;
    let text = text.trim();
    let text = text.strip_prefix("0x").unwrap_or(text);
    if text.len() % 2 != 0 || text.is_empty() {
        return Err(());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_value(bytes[index])?;
        let low = hex_value(bytes[index + 1])?;
        out.push((high << 4) | low);
        index += 2;
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::OperatorProof;

    #[test]
    fn a_created_wallet_verifies_and_a_foreign_signature_does_not() {
        let (wallet, proof) = OperatorProof::create().unwrap();
        let again = OperatorProof::verify_hex(
            proof.address(),
            &proof.public_key_hex(),
            &proof.signature_hex(),
        )
        .unwrap();
        assert_eq!(again.address(), wallet.address());
        assert_eq!(again.account_id(), *wallet.account_id());

        let (other, _) = OperatorProof::create().unwrap();
        assert!(OperatorProof::verify_hex(
            other.address(),
            &proof.public_key_hex(),
            &proof.signature_hex(),
        )
        .is_err());
        assert!(
            OperatorProof::verify(proof.address(), &other.public_key(), &proof.signature(),)
                .is_err()
        );
    }

    #[test]
    fn a_phrase_links_the_same_address() {
        let (wallet, proof) = OperatorProof::create().unwrap();
        let (restored, linked) = OperatorProof::from_phrase(wallet.seed_phrase()).unwrap();
        assert_eq!(restored.address(), proof.address());
        let checked = OperatorProof::verify_hex(
            linked.address(),
            &linked.public_key_hex(),
            &linked.signature_hex(),
        )
        .unwrap();
        assert_eq!(checked.account_id_hex(), proof.account_id_hex());
        assert!(OperatorProof::from_phrase("no es una frase").is_err());
    }
}
