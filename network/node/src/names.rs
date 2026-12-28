//! Nombre único → wallet. El nombre es público. La frase no se guarda aquí.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NameRecord {
    pub name: String,
    pub address: String,
    pub account_id: String,
    pub public_key: String,
    /// Sal y verificador. Nunca la contraseña.
    #[serde(default)]
    pub password_salt: String,
    #[serde(default)]
    pub password_hash: String,
}

pub struct NameBook {
    path: PathBuf,
    queue_path: PathBuf,
    inner: Mutex<BTreeMap<String, NameRecord>>,
    /// Nombres ya dentro de un bloque. La frase y la contraseña no están aquí.
    chain: Mutex<BTreeMap<String, NameRecord>>,
    queued: Mutex<Vec<Vec<u8>>>,
}

impl NameBook {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let queue_path = path.with_file_name("wallet-name-queue.json");
        let inner = load(&path).unwrap_or_default();
        let queued = load_queue(&queue_path);
        Self {
            path,
            queue_path,
            inner: Mutex::new(inner),
            chain: Mutex::new(BTreeMap::new()),
            queued: Mutex::new(queued),
        }
    }

    pub fn lookup(&self, name: &str) -> Result<NameRecord, ()> {
        let (key, _) = normalize(name)?;
        if let Some(record) = self.chain_record(&key) {
            return Ok(self.with_password(record));
        }
        if let Some(record) = self.pending_record(&key) {
            return Ok(self.with_password(record));
        }
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.get(&key).cloned().ok_or(())
    }

    pub fn insert(&self, record: NameRecord) -> Result<(), ()> {
        let (key, _) = normalize(&record.name)?;
        if self.lookup(&record.name).is_ok() {
            return Err(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if guard.contains_key(&key) {
            return Err(());
        }
        if guard
            .values()
            .any(|known| known.account_id == record.account_id)
        {
            return Err(());
        }
        guard.insert(key, record);
        save(&self.path, &guard)
    }

    /// Firma el nombre con la wallet y lo deja listo para el próximo bloque.
    pub fn queue_claim(&self, wallet: &rsc_wallet::Wallet, display: &str) -> Result<(), ()> {
        let wire = sign_claim(wallet, display)?;
        self.queue_wire(wire)
    }
}

/// Nombre, dirección y clave pública de un sobre ya verificado.
pub struct ClaimView {
    pub name: String,
    pub address: String,
    pub account_id: String,
    pub public_key: String,
}

/// Comprueba la firma del sobre. No lo guarda.
pub fn read_signed_claim(wire: &[u8]) -> Result<ClaimView, ()> {
    let claim = read_claim(wire)?;
    Ok(ClaimView {
        name: claim.name,
        address: claim.address,
        account_id: claim.account_id,
        public_key: claim.public_key,
    })
}

impl NameBook {
    /// Guarda un sobre de nombre ya firmado por la wallet. La frase no entra aquí.
    pub fn queue_wire(&self, wire: Vec<u8>) -> Result<(), ()> {
        let claim = read_claim(&wire)?;
        let (key, _) = normalize(&claim.name)?;
        if self.chain_record(&key).is_some() || self.pending_record(&key).is_some() {
            return Err(());
        }
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(local) = guard.get(&key) {
            if local.account_id != claim.account_id {
                return Err(());
            }
        }
        drop(guard);
        let mut queued = self.queued.lock().unwrap_or_else(|err| err.into_inner());
        if queued.iter().any(|pending| {
            read_claim(pending)
                .ok()
                .and_then(|known| normalize(&known.name).ok())
                .is_some_and(|(known_key, _)| known_key == key)
        }) {
            return Err(());
        }
        queued.push(wire);
        save_queue(&self.queue_path, &queued)
    }

    pub fn queued_wires(&self) -> Vec<Vec<u8>> {
        self.queued
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// El sobre ya está en un bloque. El primero que llega se queda el nombre.
    pub fn ingest_included(&self, wire: &[u8]) {
        let Ok(claim) = read_claim(wire) else {
            return;
        };
        let Ok((key, display)) = normalize(&claim.name) else {
            return;
        };
        let mut chain = self.chain.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(known) = chain.get(&key) {
            if known.account_id != claim.account_id {
                return;
            }
        } else if chain
            .values()
            .any(|known| known.account_id == claim.account_id)
        {
            return;
        } else {
            chain.insert(
                key.clone(),
                NameRecord {
                    name: display,
                    address: claim.address,
                    account_id: claim.account_id,
                    public_key: claim.public_key,
                    password_salt: String::new(),
                    password_hash: String::new(),
                },
            );
        }
        drop(chain);
        let mut queued = self.queued.lock().unwrap_or_else(|err| err.into_inner());
        queued.retain(|pending| pending.as_slice() != wire);
        let _ = save_queue(&self.queue_path, &queued);
    }

    pub fn mark_anchored(&self, wires: &[Vec<u8>]) {
        for wire in wires {
            self.ingest_included(wire);
        }
    }

    fn chain_record(&self, key: &str) -> Option<NameRecord> {
        self.chain
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(key)
            .cloned()
    }

    fn pending_record(&self, key: &str) -> Option<NameRecord> {
        let queued = self.queued.lock().unwrap_or_else(|err| err.into_inner());
        for wire in queued.iter() {
            let Ok(claim) = read_claim(wire) else {
                continue;
            };
            let Ok((claim_key, display)) = normalize(&claim.name) else {
                continue;
            };
            if claim_key == key {
                return Some(NameRecord {
                    name: display,
                    address: claim.address,
                    account_id: claim.account_id,
                    public_key: claim.public_key,
                    password_salt: String::new(),
                    password_hash: String::new(),
                });
            }
        }
        None
    }

    /// Cambia el verificador. La contraseña no entra en el bloque del nombre.
    pub fn replace_password(
        &self,
        name: &str,
        account_id: &str,
        salt: String,
        hash: String,
    ) -> Result<(), ()> {
        let (key, display) = normalize(name)?;
        let current = self.lookup(name)?;
        if current.account_id != account_id {
            return Err(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let record = guard.entry(key).or_insert(NameRecord {
            name: display,
            address: current.address,
            account_id: current.account_id,
            public_key: current.public_key,
            password_salt: String::new(),
            password_hash: String::new(),
        });
        if record.account_id != account_id {
            return Err(());
        }
        record.password_salt = salt;
        record.password_hash = hash;
        save(&self.path, &guard)
    }

    fn with_password(&self, mut record: NameRecord) -> NameRecord {
        let Ok((key, _)) = normalize(&record.name) else {
            return record;
        };
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(local) = guard.get(&key) {
            if local.account_id == record.account_id {
                record.password_salt = local.password_salt.clone();
                record.password_hash = local.password_hash.clone();
            }
        }
        record
    }
}

const CLAIM_PREFIX: &str = "RSC/WALLET_NAME/V1";

struct Claim {
    name: String,
    address: String,
    account_id: String,
    public_key: String,
}

fn sign_claim(wallet: &rsc_wallet::Wallet, display: &str) -> Result<Vec<u8>, ()> {
    let (_, display) = normalize(display)?;
    let message = format!("{CLAIM_PREFIX}\n{}\n{display}", wallet.address());
    let key = rsc_crypto::PrivateKey::from_bytes(&wallet.signing_key_bytes()).map_err(|_| ())?;
    let signature = rsc_crypto::sign(
        &key,
        rsc_crypto::CryptoDomain::AccountIdentity,
        message.as_bytes(),
    )
    .map_err(|_| ())?;
    let mut wire = rsc_ledger::WALLET_NAME_PREFIX.to_vec();
    wire.extend_from_slice(&signature.to_bytes());
    wire.extend_from_slice(wallet.public_key());
    wire.extend_from_slice(message.as_bytes());
    read_claim(&wire)?;
    Ok(wire)
}

fn read_claim(wire: &[u8]) -> Result<Claim, ()> {
    let body = wire
        .strip_prefix(rsc_ledger::WALLET_NAME_PREFIX)
        .ok_or(())?;
    if body.len() < 96 {
        return Err(());
    }
    let (sig_bytes, rest) = body.split_at(64);
    let (pk_bytes, message_bytes) = rest.split_at(32);
    let message = std::str::from_utf8(message_bytes).map_err(|_| ())?;
    let public_key = rsc_crypto::PublicKey::from_bytes(pk_bytes).map_err(|_| ())?;
    let signature = rsc_crypto::Signature::from_bytes(sig_bytes).map_err(|_| ())?;
    rsc_crypto::verify(
        &public_key,
        rsc_crypto::CryptoDomain::AccountIdentity,
        message.as_bytes(),
        &signature,
    )
    .map_err(|_| ())?;
    let mut lines = message.lines();
    if lines.next() != Some(CLAIM_PREFIX) {
        return Err(());
    }
    let address = lines.next().unwrap_or("").to_string();
    let name = lines.next().unwrap_or("").to_string();
    if lines.next().is_some() {
        return Err(());
    }
    let account = rsc_state::derive_account_id(&public_key.key_id());
    let expected = format!("rsc{}", hex(account.as_bytes()));
    if address != expected {
        return Err(());
    }
    let (_, display) = normalize(&name)?;
    if display != name {
        return Err(());
    }
    Ok(Claim {
        name,
        address: address.clone(),
        account_id: address.trim_start_matches("rsc").to_string(),
        public_key: hex(pk_bytes),
    })
}

fn load_queue(path: &Path) -> Vec<Vec<u8>> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<String>>(&text) else {
        return Vec::new();
    };
    items.iter().filter_map(|item| unhex(item)).collect()
}

fn save_queue(path: &Path, queued: &[Vec<u8>]) -> Result<(), ()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|_| ())?;
    }
    let items: Vec<String> = queued.iter().map(|wire| hex(wire)).collect();
    let text = serde_json::to_string(&items).map_err(|_| ())?;
    fs::write(path, text).map_err(|_| ())
}

pub fn ensure_public_name(
    book: &NameBook,
    name: &str,
    address: &str,
    account_id: &str,
    public_key: &str,
) {
    if book.lookup(name).is_ok() {
        return;
    }
    let Ok((_, display)) = normalize(name) else {
        return;
    };
    let _ = book.insert(NameRecord {
        name: display,
        address: address.to_string(),
        account_id: account_id.to_string(),
        public_key: public_key.to_string(),
        password_salt: String::new(),
        password_hash: String::new(),
    });
}

/// 8 a 128 caracteres. No se recorta: el espacio forma parte de la contraseña.
pub fn accept_password(password: &str) -> Result<(), ()> {
    let len = password.chars().count();
    if !(8..=128).contains(&len) || password.chars().all(char::is_whitespace) {
        return Err(());
    }
    Ok(())
}

const ARGON2ID_PREFIX: &str = "$argon2id$";

/// OWASP: 19 MiB, 2 pasadas, 1 hilo. Dos hashes a la vez caben en el droplet de 2 GB.
const ARGON2_M_KIB: u32 = 19_456;
const ARGON2_T: u32 = 2;
const ARGON2_P: u32 = 1;
const ARGON2_SLOTS: usize = 2;

static ARGON2_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Fallo al sellar o comprobar una contraseña.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordError {
    /// La contraseña no cumple el formato, o el verificador no se pudo armar.
    Rejected,
    /// Ya hay dos Argon2 en curso. El cliente puede reintentar.
    Busy,
}

struct ArgonSlot;

impl ArgonSlot {
    fn take() -> Result<Self, PasswordError> {
        loop {
            let current = ARGON2_ACTIVE.load(Ordering::Acquire);
            if current >= ARGON2_SLOTS {
                return Err(PasswordError::Busy);
            }
            if ARGON2_ACTIVE
                .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Self);
            }
        }
    }
}

impl Drop for ArgonSlot {
    fn drop(&mut self) {
        ARGON2_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

fn argon2() -> Result<argon2::Argon2<'static>, PasswordError> {
    let params = argon2::Params::new(ARGON2_M_KIB, ARGON2_T, ARGON2_P, None)
        .map_err(|_| PasswordError::Rejected)?;
    Ok(argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params,
    ))
}

/// Sal aleatoria y verificador Argon2id. La contraseña no sale de esta función.
pub fn seal_password(password: &str) -> Result<(String, String), PasswordError> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    accept_password(password).map_err(|_| PasswordError::Rejected)?;
    let _slot = ArgonSlot::take()?;
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).map_err(|_| PasswordError::Rejected)?;
    let encoded = SaltString::encode_b64(&salt).map_err(|_| PasswordError::Rejected)?;
    let phc = argon2()
        .and_then(|hasher| {
            hasher
                .hash_password(password.as_bytes(), &encoded)
                .map_err(|_| PasswordError::Rejected)
        })?
        .to_string();
    Ok((hex(&salt), phc))
}

/// El verificador es del formato viejo (SHA-256 iterado) y conviene rehacerlo.
pub fn needs_rehash(record: &NameRecord) -> bool {
    !record.password_hash.is_empty() && !record.password_hash.starts_with(ARGON2ID_PREFIX)
}

pub fn password_matches(record: &NameRecord, password: &str) -> Result<bool, PasswordError> {
    if record.password_hash.starts_with(ARGON2ID_PREFIX) {
        use argon2::password_hash::{PasswordHash, PasswordVerifier};
        let Ok(parsed) = PasswordHash::new(&record.password_hash) else {
            return Ok(false);
        };
        let Ok(params) = argon2::Params::try_from(&parsed) else {
            return Ok(false);
        };
        // Un verificador guardado no puede pedir más memoria que la que usamos al sellar.
        if params.m_cost() > ARGON2_M_KIB || params.t_cost() > ARGON2_T || params.p_cost() > ARGON2_P
        {
            return Ok(false);
        }
        let _slot = ArgonSlot::take()?;
        return Ok(argon2()
            .map(|hasher| hasher.verify_password(password.as_bytes(), &parsed).is_ok())
            .unwrap_or(false));
    }
    if record.password_salt.is_empty() || record.password_hash.is_empty() {
        return Ok(false);
    }
    let salt = match unhex(&record.password_salt) {
        Some(salt) if salt.len() == 16 => salt,
        _ => return Ok(false),
    };
    let expected = match unhex(&record.password_hash) {
        Some(hash) if hash.len() == 32 => hash,
        _ => return Ok(false),
    };
    let actual = stretch(password, &salt);
    Ok(same(&actual, &expected))
}

fn stretch(password: &str, salt: &[u8]) -> [u8; 32] {
    let mut material = Vec::with_capacity(salt.len() + password.len());
    material.extend_from_slice(salt);
    material.extend(password.as_bytes());
    let mut digest = rsc_crypto::hash(&material).to_bytes();
    for _ in 1..10_000 {
        let mut next = Vec::with_capacity(32 + password.len());
        next.extend_from_slice(&digest);
        next.extend(password.as_bytes());
        digest = rsc_crypto::hash(&next).to_bytes();
    }
    digest
}

fn same(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let hi = hex_value(bytes[index])?;
        let lo = hex_value(bytes[index + 1])?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Clave estable y nombre visible. Rechaza vacío, símbolos y más de 80 caracteres.
pub fn normalize(name: &str) -> Result<(String, String), ()> {
    let display = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = display.chars().count();
    if !(3..=80).contains(&len) {
        return Err(());
    }
    if !display
        .chars()
        .all(|c| c.is_alphabetic() || c == ' ' || c == '-' || c == '\'')
    {
        return Err(());
    }
    Ok((display.to_lowercase(), display))
}

fn load(path: &Path) -> Option<BTreeMap<String, NameRecord>> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save(path: &Path, book: &BTreeMap<String, NameRecord>) -> Result<(), ()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|_| ())?;
    }
    let text = serde_json::to_string_pretty(book).map_err(|_| ())?;
    fs::write(path, text).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_verifier_matches_only_the_same_secret() {
        assert!(accept_password("corta").is_err());
        let (salt, hash) = seal_password("clave-segura").unwrap();
        assert!(!salt.is_empty() && !hash.is_empty());
        assert!(!hash.contains("clave-segura"));
        let record = NameRecord {
            name: "Ana Costa".to_string(),
            address: "rsc00".to_string(),
            account_id: "aa".to_string(),
            public_key: "bb".to_string(),
            password_salt: salt,
            password_hash: hash,
        };
        assert!(record.password_hash.starts_with(ARGON2ID_PREFIX));
        assert!(!needs_rehash(&record));
        assert!(password_matches(&record, "clave-segura").unwrap());
        assert!(!password_matches(&record, "otra-clave").unwrap());
    }

    #[test]
    fn legacy_verifier_still_opens_and_asks_for_rehash() {
        let salt = [7u8; 16];
        let record = NameRecord {
            name: "Ana Costa".to_string(),
            address: "rsc00".to_string(),
            account_id: "aa".to_string(),
            public_key: "bb".to_string(),
            password_salt: hex(&salt),
            password_hash: hex(&stretch("clave-vieja", &salt)),
        };
        assert!(needs_rehash(&record));
        assert!(password_matches(&record, "clave-vieja").unwrap());
        assert!(!password_matches(&record, "otra-clave").unwrap());
    }

    #[test]
    fn oversized_argon_params_are_rejected_without_hashing() {
        let record = NameRecord {
            name: "Ana Costa".to_string(),
            address: "rsc00".to_string(),
            account_id: "aa".to_string(),
            public_key: "bb".to_string(),
            password_salt: "00".repeat(16),
            password_hash: "argon2id$v=19$m=1048576,t=2,p=1$c2FsdHNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        };
        assert!(!password_matches(&record, "clave-segura").unwrap());
    }

    #[test]
    fn a_signed_name_is_readable_and_a_forged_one_is_not() {
        let wallet = rsc_wallet::Wallet::generate().unwrap();
        let wire = sign_claim(&wallet, "Ana Costa").unwrap();
        let claim = read_claim(&wire).unwrap();
        assert_eq!(claim.name, "Ana Costa");
        assert_eq!(claim.address, wallet.address());
        let mut forged = wire.clone();
        let last = forged.len() - 1;
        forged[last] ^= 1;
        assert!(read_claim(&forged).is_err());
    }

    #[test]
    fn password_reset_stays_off_the_signed_name() {
        let dir = std::env::temp_dir().join(format!(
            "rsc-names-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let book = NameBook::open(dir.join("wallet-names.json"));
        let wallet = rsc_wallet::Wallet::generate().unwrap();
        let (salt, hash) = seal_password("clave-vieja").unwrap();
        book.insert(NameRecord {
            name: "Ana Costa".to_string(),
            address: wallet.address().to_string(),
            account_id: wallet.account_id_hex(),
            public_key: wallet.public_key_hex(),
            password_salt: salt,
            password_hash: hash,
        })
        .unwrap();
        let (next_salt, next_hash) = seal_password("clave-nueva").unwrap();
        book.replace_password("Ana Costa", &wallet.account_id_hex(), next_salt, next_hash)
            .unwrap();
        let record = book.lookup("Ana Costa").unwrap();
        assert!(password_matches(&record, "clave-nueva").unwrap());
        assert!(!password_matches(&record, "clave-vieja").unwrap());
        let wire = sign_claim(&wallet, "Ana Costa").unwrap();
        let text = String::from_utf8_lossy(&wire);
        assert!(!text.contains("clave-nueva"));
        assert!(!text.contains("clave-vieja"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
