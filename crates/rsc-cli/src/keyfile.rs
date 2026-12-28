//! Archivo de clave del desarrollador.
//!
//! JSON con la clave privada Ed25519 en hexadecimal. La dirección y la clave
//! pública se guardan solo como ayuda; la autoridad es siempre la privada.

use anyhow::{bail, Context, Result};
use rsc_contracts::format_address;
use rsc_core::AccountId;
use rsc_crypto::PrivateKey;
use rsc_state::derive_account_id;
use std::fs;
use std::path::Path;

pub struct Wallet {
    pub key: PrivateKey,
}

impl Wallet {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            key: PrivateKey::generate().map_err(|e| anyhow::anyhow!("keygen failed: {e}"))?,
        })
    }

    pub fn account(&self) -> AccountId {
        AccountId::from(derive_account_id(&self.key.public_key().key_id()))
    }

    pub fn address(&self) -> String {
        format_address(&self.account().0)
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.key.public_key().to_bytes())
    }

    /// Escribe el archivo. No sobrescribe uno existente.
    pub fn save(&self, path: &Path) -> Result<()> {
        if path.exists() {
            bail!("{} already exists; refusing to overwrite a key", path.display());
        }
        let body = serde_json::json!({
            "private_key": hex::encode(self.key.to_bytes()),
            "public_key": self.public_key_hex(),
            "address": self.address(),
        });
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        let mut file = options
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        file.write_all(serde_json::to_string_pretty(&body)?.as_bytes())?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read key file {}", path.display()))?;
        let json: serde_json::Value = serde_json::from_str(&text).context("key file is not JSON")?;
        let secret = json
            .get("private_key")
            .and_then(|v| v.as_str())
            .context("key file has no private_key")?;
        let bytes = hex::decode(secret).context("private_key is not hex")?;
        let key = PrivateKey::from_bytes(&bytes)
            .map_err(|e| anyhow::anyhow!("invalid private key: {e}"))?;
        Ok(Self { key })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_roundtrip_and_no_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dev.json");
        let wallet = Wallet::generate().unwrap();
        wallet.save(&path).unwrap();
        let loaded = Wallet::load(&path).unwrap();
        assert_eq!(loaded.address(), wallet.address());
        assert_eq!(loaded.address().len(), 64);
        assert!(wallet.save(&path).is_err());
    }
}
