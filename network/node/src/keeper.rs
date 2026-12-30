//! Copia de la cadena pública para el guardián (`RSC_KEEP_NETWORK`).
//!
//! El guardián guarda cada bloque que continúa su tip. Cuando puede, repite la
//! ejecución. Los bloques históricos traen pagos que el productor aplicó fuera
//! del bloque: esos se guardan sin ejecutar y el estado se recupera con una
//! copia cuya raíz reconstruida coincide con la del bloque.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rsc_chain::{decode_block, validate_block, Block, ChainStore, ChainValidationContext, RawTransaction, RocksDbChainStore};
use rsc_core::{BlockHash, BlockHeight, Hash};
use rsc_ledger::Transaction;
use rsc_mempool::Mempool;
use rsc_monetary::{protocol_fee_pool_key_id, security_vault_key_id, MonetaryRuntime};
use rsc_rpc::{decode_hex, encode_hex, normalize_rpc_url};
use rsc_state::{derive_account_id, AccountId, State, StateOperation, StateTransition};
use rsc_storage::{ColumnFamily, RscDatabase, StorageBatch};

use super::{load_network_parameters, mesh, names::NameBook, social::SocialBook, tip_block, ChainBody, MONETARY_RUNTIME_KEY};

const PENDING_PAYOUTS: &[u8] = b"RSC/KEEPER/V1/PAYOUTS";
const SNAPSHOT_MAGIC: &[u8] = b"RSC/SNAPSHOT/V1\n";
const SNAPSHOT_REQUEST: &[u8] = b"RSC/GET-SNAPSHOT/V1";
pub(crate) const SNAPSHOT_CHUNK: usize = 256 * 1024;
const SNAPSHOT_MAX: usize = 64 * 1024 * 1024;
pub(crate) const RANGE_BLOCKS: u64 = 256;
pub(crate) const RANGE_BYTES: usize = 384 * 1024;

/// Registros que acompañan al estado y que el árbol no cubre.
const SIDE_PREFIXES: [&[u8]; 5] = [
    b"RSC/AMM/V1/",
    b"RSC/ASSETS/V1/",
    b"RSC/MONETARY/V1/",
    b"pay-issuer",
    b"pay-ref:",
];

pub(crate) fn enabled() -> bool {
    std::env::var("RSC_KEEP_NETWORK").ok().as_deref() == Some("1")
        && std::env::var("RSC_BLOCK_PRODUCER").ok().as_deref() != Some("1")
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn root_of(state: &State) -> Result<Hash, String> {
    Ok(Hash(*state.state_root().map_err(err)?.as_bytes()))
}

/// `true` si el estado local es el que anuncia el tip.
pub(crate) fn state_matches_tip(body: &ChainBody) -> bool {
    match (tip_block(&body.store), root_of(&body.state)) {
        (Ok(block), Ok(root)) => block.header.state_root == root,
        _ => false,
    }
}

// ---------------------------------------------------------------- pagos

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Payout {
    create_vault: bool,
    fee_debit: String,
    vault_debit: String,
    mint: String,
    payouts: Vec<(String, String)>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PayoutNote {
    payouts: Vec<Payout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
}

fn amount(text: &str) -> Result<u128, String> {
    text.parse().map_err(err)
}

fn account(text: &str) -> Result<AccountId, String> {
    let raw = decode_hex(text).map_err(|_| "cuenta inválida".to_string())?;
    AccountId::from_bytes(&raw).map_err(err)
}

fn pending(db: &RscDatabase) -> Result<PayoutNote, String> {
    match db.get(ColumnFamily::Default, PENDING_PAYOUTS).map_err(err)? {
        Some(raw) => serde_json::from_slice(raw.as_bytes()).map_err(err),
        None => Ok(PayoutNote::default()),
    }
}

/// Anota un pago aplicado fuera de bloque para que viaje en el próximo.
pub(crate) struct PaidOut {
    pub(crate) create_vault: bool,
    pub(crate) fee_debit: u128,
    pub(crate) vault_debit: u128,
    pub(crate) mint: u128,
    pub(crate) payouts: Vec<(AccountId, u128)>,
}

pub(crate) fn stage_payout(
    db: &RscDatabase,
    batch: &mut StorageBatch,
    paid: Option<PaidOut>,
    runtime: Option<&[u8]>,
) -> Result<(), String> {
    let mut note = pending(db)?;
    if let Some(paid) = paid {
        note.payouts.push(Payout {
            create_vault: paid.create_vault,
            fee_debit: paid.fee_debit.to_string(),
            vault_debit: paid.vault_debit.to_string(),
            mint: paid.mint.to_string(),
            payouts: paid
                .payouts
                .iter()
                .map(|(id, value)| (encode_hex(id.as_bytes()), value.to_string()))
                .collect(),
        });
    }
    if let Some(runtime) = runtime {
        note.runtime = Some(String::from_utf8(runtime.to_vec()).map_err(err)?);
    }
    batch.put(
        ColumnFamily::Default,
        PENDING_PAYOUTS,
        &serde_json::to_vec(&note).map_err(err)?,
    );
    Ok(())
}

/// Mete los pagos pendientes en el bloque que se está sellando.
pub(crate) fn attach_payouts(
    store: &RocksDbChainStore,
    batch: &mut StorageBatch,
    block: &mut Block,
) -> Result<(), String> {
    let db = store.database();
    let Some(raw) = db.get(ColumnFamily::Default, PENDING_PAYOUTS).map_err(err)? else {
        return Ok(());
    };
    let mut wire = rsc_ledger::PAYOUT_NOTE_PREFIX.to_vec();
    wire.extend_from_slice(raw.as_bytes());
    block.transactions.push(RawTransaction(wire));
    batch.delete(ColumnFamily::Default, PENDING_PAYOUTS);
    Ok(())
}

fn apply_payouts(body: &ChainBody, block: &Block) -> Result<(), String> {
    for raw in &block.transactions {
        let Some(json) = raw.0.strip_prefix(rsc_ledger::PAYOUT_NOTE_PREFIX) else {
            continue;
        };
        let note: PayoutNote = serde_json::from_slice(json).map_err(err)?;
        let vault_key = security_vault_key_id();
        for payout in note.payouts {
            let root = body.state.state_root().map_err(err)?;
            let version = body.state.version().map_err(err)?;
            let mut transition = StateTransition::new(root, version);
            if payout.create_vault {
                transition.push(StateOperation::CreateAccount {
                    owner_key_id: vault_key,
                });
            }
            let mut payouts = Vec::with_capacity(payout.payouts.len());
            for (id, value) in &payout.payouts {
                payouts.push((account(id)?, amount(value)?));
            }
            transition.push(StateOperation::PaySecurity {
                fee_pool: derive_account_id(&protocol_fee_pool_key_id()),
                fee_debit: amount(&payout.fee_debit)?,
                vault: derive_account_id(&vault_key),
                vault_debit: amount(&payout.vault_debit)?,
                mint: amount(&payout.mint)?,
                payouts,
            });
            let next = version.checked_add(1).ok_or("versión de estado agotada")?;
            body.state.apply_transition(&transition, next).map_err(err)?;
        }
        if let Some(runtime) = note.runtime {
            let parsed: MonetaryRuntime = serde_json::from_str(&runtime).map_err(err)?;
            super::persist_monetary_runtime(body.store.database().as_ref(), &parsed)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- copia

pub(crate) struct Books<'a> {
    pub(crate) pool: &'a Mempool,
    pub(crate) social: &'a SocialBook,
    pub(crate) names: Option<&'a NameBook>,
}

fn ingest_notes(books: &Books<'_>, block: &Block, hash: &BlockHash) {
    let mut label = None;
    for raw in &block.transactions {
        if rsc_ledger::is_social_envelope(&raw.0) {
            let label = label.get_or_insert_with(|| encode_hex(&hash.0 .0));
            let _ = books.social.ingest_included(
                &raw.0,
                label,
                block.header.height.0,
                block.header.timestamp.0,
            );
        } else if rsc_ledger::is_wallet_name_envelope(&raw.0) {
            if let Some(names) = books.names {
                names.ingest_included(&raw.0);
            }
        }
    }
}

/// Guarda un tramo de bloques consecutivos. Devuelve cuántos entraron.
///
/// Los bloques que no cambian el estado salen en una sola escritura.
pub(crate) fn follow_blocks(
    body: &mut ChainBody,
    books: &Books<'_>,
    blocks: &[Block],
) -> Result<usize, String> {
    let db = body.store.database();
    let limits = load_network_parameters(db.as_ref())?;
    let parent_hash = body
        .store
        .get_canonical_tip()
        .map_err(err)?
        .ok_or("falta tip")?;
    let mut parent = body
        .store
        .get_block(&parent_hash)
        .map_err(err)?
        .ok_or("bloque ausente")?;
    let mut root = root_of(&body.state)?;
    let mut batch = StorageBatch::new();
    let mut queued: Vec<(&Block, BlockHash)> = Vec::new();
    let mut applied = 0usize;

    let flush = |batch: &mut StorageBatch, queued: &mut Vec<(&Block, BlockHash)>| -> Result<(), String> {
        if queued.is_empty() {
            return Ok(());
        }
        db.write(std::mem::replace(batch, StorageBatch::new())).map_err(err)?;
        for (block, hash) in queued.drain(..) {
            ingest_notes(books, block, &hash);
        }
        Ok(())
    };

    for block in blocks {
        let hash = block.block_hash().map_err(err)?;
        if block.header.height.0 <= parent.header.height.0 {
            flush(&mut batch, &mut queued)?;
            let known = body
                .store
                .get_block_by_height(block.header.height)
                .map_err(err)?;
            if known == Some(hash) {
                continue;
            }
            return Err("invalid parent".into());
        }
        let checked = validate_block(
            block,
            &ChainValidationContext {
                expected_chain_id: parent.header.chain_id,
                expected_protocol_version: parent.header.version,
                max_block_size: limits.max_block_size as usize,
                max_transactions_per_block: limits.max_transactions_per_block as usize,
                parent: Some(parent.header.clone()),
            },
        )
        .map_err(err);
        if let Err(error) = checked {
            flush(&mut batch, &mut queued)?;
            return Err(error);
        }
        let mut executes = false;
        for raw in &block.transactions {
            if rsc_ledger::is_payout_note(&raw.0) {
                executes = true;
            } else if !rsc_ledger::is_block_note(&raw.0) {
                if let Err(error) = Transaction::from_canonical_bytes(&raw.0) {
                    flush(&mut batch, &mut queued)?;
                    return Err(err(error));
                }
                executes = true;
            }
        }
        if executes && root == parent.header.state_root {
            flush(&mut batch, &mut queued)?;
            let outcome = apply_payouts(body, block)
                .and_then(|()| mesh::import_block(body, books.pool, block, books.social));
            root = root_of(&body.state)?;
            let stored = body.store.get_canonical_tip().map_err(err)? == Some(hash);
            if stored {
                if let Some(names) = books.names {
                    for raw in &block.transactions {
                        if rsc_ledger::is_wallet_name_envelope(&raw.0) {
                            names.ingest_included(&raw.0);
                        }
                    }
                }
                if let Err(error) = outcome {
                    eprintln!("bloque {}: {error}", block.header.height.0);
                }
                parent = block.clone();
                applied += 1;
                continue;
            }
            if let Err(error) = outcome {
                eprintln!("bloque {} sin ejecutar: {error}", block.header.height.0);
            }
        }
        body.store.stage_canonical(&mut batch, block).map_err(err)?;
        queued.push((block, hash));
        parent = block.clone();
        applied += 1;
    }
    flush(&mut batch, &mut queued)?;
    Ok(applied)
}

// ---------------------------------------------------------------- estado

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

struct Snapshot {
    height: u64,
    hash: BlockHash,
    version: u64,
    state: Rows,
    side: Rows,
}

fn side_key(key: &[u8]) -> bool {
    SIDE_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

fn side_rows(db: &RscDatabase) -> Result<Rows, String> {
    let mut rows = Vec::new();
    for prefix in SIDE_PREFIXES {
        for (key, value) in db.scan(ColumnFamily::Default, prefix).map_err(err)? {
            rows.push((key.as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
    }
    Ok(rows)
}

fn put_rows(out: &mut Vec<u8>, rows: &Rows) {
    out.extend_from_slice(&(rows.len() as u32).to_be_bytes());
    for (key, value) in rows {
        out.extend_from_slice(&(key.len() as u32).to_be_bytes());
        out.extend_from_slice(key);
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(value);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        if self.0.len() < len {
            return Err("copia de estado cortada".into());
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(head)
    }
    fn u32(&mut self) -> Result<usize, String> {
        let raw: [u8; 4] = self.take(4)?.try_into().map_err(err)?;
        Ok(u32::from_be_bytes(raw) as usize)
    }
    fn u64(&mut self) -> Result<u64, String> {
        let raw: [u8; 8] = self.take(8)?.try_into().map_err(err)?;
        Ok(u64::from_be_bytes(raw))
    }
    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let len = self.u32()?;
        Ok(self.take(len)?.to_vec())
    }
    fn rows(&mut self) -> Result<Rows, String> {
        let count = self.u32()?;
        let mut rows = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            rows.push((self.bytes()?, self.bytes()?));
        }
        Ok(rows)
    }
}

fn decode_snapshot(bytes: &[u8]) -> Result<Snapshot, String> {
    if bytes.len() > SNAPSHOT_MAX {
        return Err("copia de estado demasiado grande".into());
    }
    let rest = bytes
        .strip_prefix(SNAPSHOT_MAGIC)
        .ok_or("copia de estado desconocida")?;
    let mut reader = Reader(rest);
    let height = reader.u64()?;
    let hash: [u8; 32] = reader.take(32)?.try_into().map_err(err)?;
    let version = reader.u64()?;
    let state = reader.rows()?;
    let side = reader.rows()?;
    if !reader.0.is_empty() {
        return Err("copia de estado con sobrante".into());
    }
    Ok(Snapshot {
        height,
        hash: BlockHash(Hash(hash)),
        version,
        state,
        side,
    })
}

/// Exporta el estado del tip. Falla si el estado no corresponde a ese tip.
pub(crate) fn export_snapshot(body: &ChainBody) -> Result<Vec<u8>, String> {
    let block = tip_block(&body.store).map_err(|_| "falta tip")?;
    if root_of(&body.state)? != block.header.state_root {
        return Err("estado fuera del tip".into());
    }
    let hash = block.block_hash().map_err(err)?;
    let mut out = SNAPSHOT_MAGIC.to_vec();
    out.extend_from_slice(&block.header.height.0.to_be_bytes());
    out.extend_from_slice(&hash.0 .0);
    out.extend_from_slice(&body.state.version().map_err(err)?.to_be_bytes());
    put_rows(&mut out, &body.state.export_records().map_err(err)?);
    put_rows(&mut out, &side_rows(body.store.database().as_ref())?);
    Ok(out)
}

pub(crate) fn snapshot_height(bytes: &[u8]) -> Result<u64, String> {
    Ok(decode_snapshot(bytes)?.height)
}

/// Instala una copia de estado sobre un bloque que ya está en la cadena local.
pub(crate) fn import_snapshot(
    body: &mut ChainBody,
    books: &Books<'_>,
    bytes: &[u8],
) -> Result<(), String> {
    let snapshot = decode_snapshot(bytes)?;
    let known = body
        .store
        .get_block_by_height(BlockHeight(snapshot.height))
        .map_err(err)?;
    if known != Some(snapshot.hash) {
        return Err("la copia de estado es de otra cadena".into());
    }
    let anchor = body
        .store
        .get_block(&snapshot.hash)
        .map_err(err)?
        .ok_or("bloque ausente")?;
    let db = body.store.database();
    let mut batch = StorageBatch::new();
    body.state
        .stage_import(
            &mut batch,
            &snapshot.state,
            anchor.header.state_root.0,
            snapshot.version,
        )
        .map_err(err)?;
    if snapshot.side.iter().any(|(key, _)| !side_key(key)) {
        return Err("registro lateral desconocido".into());
    }
    let runtime = snapshot
        .side
        .iter()
        .find(|(key, _)| key.as_slice() == MONETARY_RUNTIME_KEY)
        .ok_or("falta runtime monetario")?;
    serde_json::from_slice::<MonetaryRuntime>(&runtime.1).map_err(err)?;
    for (key, _) in side_rows(db.as_ref())? {
        batch.delete(ColumnFamily::Default, &key);
    }
    for (key, value) in &snapshot.side {
        batch.put(ColumnFamily::Default, key, value);
    }
    batch.delete(ColumnFamily::Default, PENDING_PAYOUTS);

    let tip = tip_block(&body.store).map_err(|_| "falta tip")?;
    let mut later = Vec::new();
    for height in snapshot.height.saturating_add(1)..=tip.header.height.0 {
        let hash = body
            .store
            .get_block_by_height(BlockHeight(height))
            .map_err(err)?
            .ok_or("bloque ausente")?;
        later.push(body.store.get_block(&hash).map_err(err)?.ok_or("bloque ausente")?);
    }
    body.store.stage_canonical(&mut batch, &anchor).map_err(err)?;
    db.write(batch).map_err(err)?;
    follow_blocks(body, books, &later)?;
    Ok(())
}

// ------------------------------------------------------ estado por P2P

pub(crate) fn snapshot_request(id: &[u8; 32], offset: usize) -> Vec<u8> {
    let mut out = SNAPSHOT_REQUEST.to_vec();
    out.extend_from_slice(id);
    out.extend_from_slice(&(offset as u64).to_be_bytes());
    out
}

pub(crate) fn parse_snapshot_request(raw: &[u8]) -> Option<([u8; 32], usize)> {
    let rest = raw.strip_prefix(SNAPSHOT_REQUEST)?;
    if rest.len() != 40 {
        return None;
    }
    let id: [u8; 32] = rest[..32].try_into().ok()?;
    let offset = u64::from_be_bytes(rest[32..].try_into().ok()?);
    Some((id, usize::try_from(offset).ok()?))
}

pub(crate) struct ServedSnapshot {
    id: [u8; 32],
    bytes: Vec<u8>,
}

pub(crate) fn serve_snapshot_chunk(
    body: &ChainBody,
    cache: &mut Option<ServedSnapshot>,
    id: [u8; 32],
    offset: usize,
) -> Option<Vec<Vec<u8>>> {
    if offset == 0 && id == [0u8; 32] {
        let bytes = export_snapshot(body).ok()?;
        *cache = Some(ServedSnapshot {
            id: rsc_crypto::hash(&bytes).to_bytes(),
            bytes,
        });
    }
    let served = cache.as_ref()?;
    if (id != [0u8; 32] && id != served.id) || offset >= served.bytes.len() {
        return None;
    }
    let end = offset.saturating_add(SNAPSHOT_CHUNK).min(served.bytes.len());
    Some(vec![
        served.id.to_vec(),
        (served.bytes.len() as u64).to_be_bytes().to_vec(),
        served.bytes[offset..end].to_vec(),
    ])
}

#[derive(Default)]
pub(crate) struct SnapshotDownload {
    pub(crate) id: [u8; 32],
    pub(crate) bytes: Vec<u8>,
}

impl SnapshotDownload {
    /// `Ok(true)` cuando la copia está completa.
    pub(crate) fn push(&mut self, payloads: &[Vec<u8>]) -> Result<bool, String> {
        let [id, total, chunk] = payloads else {
            return Err("trozo de estado inválido".into());
        };
        let id: [u8; 32] = id.as_slice().try_into().map_err(err)?;
        let total = u64::from_be_bytes(total.as_slice().try_into().map_err(err)?);
        let total = usize::try_from(total).map_err(err)?;
        if total > SNAPSHOT_MAX || chunk.is_empty() {
            return Err("trozo de estado inválido".into());
        }
        if self.bytes.is_empty() {
            self.id = id;
        } else if self.id != id {
            return Err("la copia de estado cambió".into());
        }
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > total {
            return Err("trozo de estado inválido".into());
        }
        if self.bytes.len() < total {
            return Ok(false);
        }
        if rsc_crypto::hash(&self.bytes).to_bytes() != self.id {
            return Err("copia de estado dañada".into());
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------- sello

/// Decide cuándo el guardián toma el relevo del productor.
pub(crate) struct SealClock {
    started: Instant,
    seen: Option<BlockHash>,
    since: Instant,
}

impl SealClock {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            seen: None,
            since: now,
        }
    }

    pub(crate) fn observe(&mut self, tip: BlockHash) {
        if self.seen != Some(tip) {
            self.seen = Some(tip);
            self.since = Instant::now();
        }
    }

    pub(crate) fn due(&self, block: &Block, own: bool, offset: u64, now: u64) -> bool {
        if self.started.elapsed() < Duration::from_secs(60) || block.header.height.0 == 0 {
            return false;
        }
        if own {
            return true;
        }
        let wait = 12 + offset;
        let quiet = self.since.elapsed().as_secs();
        let age = now.saturating_sub(block.header.timestamp.0);
        quiet >= wait && age >= wait
    }
}

// ---------------------------------------------------------------- HTTP

/// Semillas remotas. La URL de este mismo nodo no sirve para copiar.
pub(crate) fn remote_seeds(seeds: &[String], own: Option<&str>) -> Vec<String> {
    let own = own.and_then(normalize_rpc_url);
    let mut out = Vec::new();
    for seed in seeds {
        let Some(url) = normalize_rpc_url(seed) else {
            continue;
        };
        if Some(&url) == own.as_ref() || out.contains(&url) {
            continue;
        }
        out.push(url);
    }
    out
}

#[derive(Default)]
pub(crate) struct PublicView {
    pub(crate) height: Option<u64>,
    pub(crate) checked: bool,
}

async fn call(client: &reqwest::Client, seed: &str, method: &str, params: serde_json::Value) -> Option<serde_json::Value> {
    let response = client
        .post(seed)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .send()
        .await
        .ok()?;
    let mut body = response.json::<serde_json::Value>().await.ok()?;
    body.get_mut("result").map(serde_json::Value::take)
}

fn local_tip(chain: &Mutex<ChainBody>) -> Option<(u64, BlockHash)> {
    let body = chain.lock().ok()?;
    let block = tip_block(&body.store).ok()?;
    Some((block.header.height.0, block.block_hash().ok()?))
}

async fn remote_hash(client: &reqwest::Client, seed: &str, height: u64) -> Option<BlockHash> {
    let result = call(client, seed, "rsc_getBlockByHeight", serde_json::json!({ "height": height })).await?;
    let raw: [u8; 32] = decode_hex(result.get("hash")?.as_str()?).ok()?.try_into().ok()?;
    Some(BlockHash(Hash(raw)))
}

/// Si la cadena local se separó de la pública, vuelve al último bloque común.
async fn rejoin_public(client: &reqwest::Client, seed: &str, chain: &Mutex<ChainBody>, local: u64) {
    let mut probe = local;
    let mut step = 1u64;
    loop {
        probe = probe.saturating_sub(step);
        let Some(remote) = remote_hash(client, seed, probe).await else {
            return;
        };
        let Ok(body) = chain.lock() else {
            return;
        };
        if body.store.get_block_by_height(BlockHeight(probe)).ok().flatten() == Some(remote) {
            if let Ok(Some(block)) = body.store.get_block(&remote) {
                let mut batch = StorageBatch::new();
                if body.store.stage_canonical(&mut batch, &block).is_ok()
                    && body.store.database().write(batch).is_ok()
                {
                    eprintln!("cadena local separada: se retoma en {probe}");
                }
            }
            return;
        }
        if probe == 0 {
            return;
        }
        step = step.saturating_mul(2);
    }
}

async fn pull_range(
    client: &reqwest::Client,
    seed: &str,
    chain: &Mutex<ChainBody>,
    books: &Books<'_>,
    target: u64,
) -> bool {
    loop {
        let Some((local, _)) = local_tip(chain) else {
            return false;
        };
        if local >= target {
            return true;
        }
        let start = local + 1;
        let end = start.saturating_add(RANGE_BLOCKS - 1).min(target);
        let Some(result) = call(
            client,
            seed,
            "rsc_getRawBlockRange",
            serde_json::json!({ "start": start, "end": end }),
        )
        .await
        else {
            return false;
        };
        let Some(list) = result.as_array() else {
            return false;
        };
        let mut blocks = Vec::with_capacity(list.len());
        for item in list {
            let Some(block) = item
                .as_str()
                .and_then(|hex| decode_hex(hex).ok())
                .and_then(|bytes| decode_block(&bytes).ok())
            else {
                return false;
            };
            blocks.push(block);
        }
        let Ok(mut body) = chain.lock() else {
            return false;
        };
        match follow_blocks(&mut body, books, &blocks) {
            Ok(0) if blocks.is_empty() => return false,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// Vigila la red pública por HTTP sin frenar el bucle P2P.
pub(crate) async fn watch_public(
    chain: Arc<Mutex<ChainBody>>,
    pool: Arc<Mempool>,
    social: Arc<SocialBook>,
    names: Arc<NameBook>,
    seeds: Vec<String>,
    view: Arc<Mutex<PublicView>>,
) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
    else {
        if let Ok(mut view) = view.lock() {
            view.checked = true;
        }
        return;
    };
    let books = Books {
        pool: &pool,
        social: &social,
        names: Some(&names),
    };
    let mut last_local = 0u64;
    let mut http_paused: Option<Instant> = None;
    let mut last_snapshot: Option<Instant> = None;
    loop {
        let mut found = None;
        for seed in &seeds {
            if let Some(info) = call(&client, seed, "rsc_getNodeInfo", serde_json::json!({})).await {
                let height = info.get("latest_height").and_then(|value| value.as_u64());
                let hash = info
                    .get("latest_block_hash")
                    .and_then(|value| value.as_str())
                    .and_then(|hex| decode_hex(hex).ok())
                    .and_then(|raw| <[u8; 32]>::try_from(raw).ok())
                    .map(|raw| BlockHash(Hash(raw)));
                if let (Some(height), Some(hash)) = (height, hash) {
                    found = Some((seed.as_str(), height, hash));
                    break;
                }
            }
        }
        if let Ok(mut view) = view.lock() {
            view.height = found.map(|(_, height, _)| height);
            view.checked = true;
        }
        if let (Some((seed, public, public_hash)), Some((local, _))) = (found, local_tip(&chain)) {
            let shared = local.min(public);
            let remote = if shared == public {
                Some(public_hash)
            } else {
                remote_hash(&client, seed, shared).await
            };
            let mine = chain.lock().ok().and_then(|body| {
                body.store.get_block_by_height(BlockHeight(shared)).ok().flatten()
            });
            if let (Some(remote), Some(mine)) = (remote, mine) {
                if remote != mine {
                    rejoin_public(&client, seed, &chain, shared).await;
                }
            }
            let local = local_tip(&chain).map(|(height, _)| height).unwrap_or(local);
            let http_sync = http_paused.is_none_or(|at| at.elapsed() > Duration::from_secs(120));
            let stalled = local <= last_local
                || (public.saturating_sub(local) > 64 && local.saturating_sub(last_local) < 16);
            if http_sync && public > local && stalled {
                if !pull_range(&client, seed, &chain, &books, public).await {
                    http_paused = Some(Instant::now());
                }
            }
            let stale = chain.lock().map(|body| !state_matches_tip(&body)).unwrap_or(false);
            let due = last_snapshot.is_none_or(|at| at.elapsed() > Duration::from_secs(20));
            let caught = local_tip(&chain).is_some_and(|(now, _)| now + 4 >= public);
            if stale && due && caught && http_sync {
                last_snapshot = Some(Instant::now());
                let bytes = call(&client, seed, "rsc_getStateSnapshot", serde_json::json!({}))
                    .await
                    .and_then(|value| decode_hex(value.as_str()?).ok());
                if let Some(bytes) = bytes {
                    if let Ok(height) = snapshot_height(&bytes) {
                        if pull_range(&client, seed, &chain, &books, height).await {
                            if let Ok(mut body) = chain.lock() {
                                match import_snapshot(&mut body, &books, &bytes) {
                                    Ok(()) => eprintln!("estado recuperado en {height}"),
                                    Err(error) => eprintln!("copia de estado: {error}"),
                                }
                            }
                        }
                    }
                }
            }
        }
        last_local = local_tip(&chain).map(|(height, _)| height).unwrap_or(0);
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
}

/// `true` si el primer bloque de esta base lo selló este mismo guardián.
pub(crate) fn is_own_fork(store: &RocksDbChainStore, data_dir: &str) -> bool {
    let path = super::validator_key_path(data_dir);
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(key) = rsc_crypto::PrivateKey::from_bytes(&bytes) else {
        return false;
    };
    let Ok(Some(hash)) = store.get_block_by_height(BlockHeight(1)) else {
        return false;
    };
    store
        .get_block(&hash)
        .ok()
        .flatten()
        .is_some_and(|block| block.header.proposer == super::validator_account(&key))
}

/// Aparta una base que empezó su propia cadena y conserva las llaves.
pub(crate) fn set_aside_fork(data_dir: &str) -> Result<(), String> {
    let dir = std::path::Path::new(data_dir);
    let aside = dir.with_file_name(format!(
        "{}.fork-{}",
        dir.file_name().and_then(|name| name.to_str()).unwrap_or("red"),
        super::unix_now()
    ));
    std::fs::rename(dir, &aside).map_err(err)?;
    std::fs::create_dir_all(dir).map_err(err)?;
    for name in ["operator.json", "frase.txt", "p2p.key", "validator.key", "genesis.json", "peers.txt"] {
        let from = aside.join(name);
        if from.exists() {
            std::fs::copy(&from, dir.join(name)).map_err(err)?;
        }
    }
    Ok(())
}
