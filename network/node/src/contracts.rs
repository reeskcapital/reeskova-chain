//! Transacciones de contrato dentro del nodo.
//!
//! El productor y los seguidores llaman a [`plan_contract_block`] con el mismo
//! estado, la misma transacción y la misma cabecera, y obtienen la misma
//! transición: `ChargeFee` primero y después los cambios del contrato. Un
//! seguidor que obtiene otra raíz rechaza el bloque.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rsc_chain::{
    encode_block, validate_block, Block, BlockHeader, ChainStore, ChainValidationContext,
    RawTransaction, RocksDbChainStore,
};
use rsc_contracts::{BlockEnv, ContractEngine, ContractError, ContractReceipt, ContractTx};
use rsc_core::{AccountId, Hash};
use rsc_ledger::{Transaction, TransactionPayload};
use rsc_mempool::Mempool;
use rsc_monetary::{protocol_fee_pool_key_id, MonetaryRuntime, ProtocolFeePlan};
use rsc_state::{derive_account_id, State, StateOperation, StateTransition};
use rsc_rpc::{ContractService, ServiceError, ServiceFut};
use rsc_storage::{ColumnFamily, RscDatabase, StorageBatch};
use serde_json::Value;

use super::{
    load_monetary_runtime, load_network_parameters, persist_monetary_runtime, rebuild_ledger,
};

/// Prefijo de los recibos en `ColumnFamily::Receipts`.
const RECEIPT_PREFIX: &[u8] = b"RSC/CONTRACTS/RECEIPT/V1/";

static ENGINE: OnceLock<Result<ContractEngine, String>> = OnceLock::new();

fn cache_dir(db: &RscDatabase) -> PathBuf {
    if let Some(dir) = std::env::var_os("RSC_WASM_CACHE") {
        return PathBuf::from(dir);
    }
    if cfg!(test) {
        return std::env::temp_dir().join("rsc-wasm-cache-test");
    }
    let path = db.path();
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "rsc".into());
    name.push(".wasm-cache");
    path.with_file_name(name)
}

/// Motor del proceso. La caché es solo aceleración: el código está en el estado.
pub(crate) fn engine(db: &RscDatabase) -> Result<&'static ContractEngine, String> {
    ENGINE
        .get_or_init(|| ContractEngine::open(&cache_dir(db)).map_err(|err| err.to_string()))
        .as_ref()
        .map_err(Clone::clone)
}

/// Transición, plan de comisión y recibo de un bloque con una transacción de contrato.
pub(crate) struct ContractPlan {
    pub transition: StateTransition,
    pub fee_plan: Option<ProtocolFeePlan>,
    pub receipt: ContractReceipt,
}

/// Por qué no se pudo planificar.
pub(crate) enum PlanError {
    /// La transacción no se puede incluir nunca en este estado.
    Rejected(String),
    /// Fallo local o transitorio; se puede reintentar.
    Unavailable(String),
}

impl PlanError {
    pub(crate) fn into_message(self) -> String {
        match self {
            PlanError::Rejected(reason) | PlanError::Unavailable(reason) => reason,
        }
    }
}

pub(crate) fn is_contract(transaction: &Transaction) -> bool {
    matches!(transaction.payload, TransactionPayload::Contract { .. })
}

/// Ejecuta la transacción contra `state` y arma la transición completa.
///
/// Verifica antes que `raw_transaction` sea un cable v2 firmado por la clave
/// propietaria de `transaction.sender`; ni el productor ni un seguidor
/// ejecutan WASM sin firma Ed25519 válida vinculada al `KeyId` de la cuenta.
pub(crate) fn plan_contract_block(
    state: &State,
    db: &Arc<RscDatabase>,
    transaction: &Transaction,
    raw_transaction: &[u8],
    header: &BlockHeader,
) -> Result<ContractPlan, PlanError> {
    let TransactionPayload::Contract { call } = &transaction.payload else {
        return Err(PlanError::Rejected("payload distinto".into()));
    };
    let sender_id: rsc_state::AccountId = transaction.sender.into();
    let sender_account = state
        .get_account(&sender_id)
        .map_err(|err| PlanError::Unavailable(err.to_string()))?
        .ok_or_else(|| PlanError::Rejected("sender not found".into()))?;
    let verified = Transaction::from_verified_wire(raw_transaction, &sender_account.owner_key_id())
        .map_err(|err| PlanError::Rejected(err.to_string()))?;
    if verified != *transaction {
        return Err(PlanError::Rejected("transacción canónica distinta".into()));
    }
    let minimum_fee = load_network_parameters(db.as_ref())
        .map(|params| params.minimum_fee)
        .unwrap_or(0);
    let engine = engine(db).map_err(PlanError::Unavailable)?;
    let block = BlockEnv {
        height: header.height.0,
        time_nanos: header.timestamp.0.saturating_mul(1_000_000_000),
        chain_id: header.chain_id.0.to_string(),
    };
    let tx = ContractTx {
        sender: transaction.sender.into(),
        nonce: transaction.nonce,
        tx_hash: *transaction.id().0.as_bytes(),
        call: call.clone(),
        minimum_fee,
    };
    let outcome = engine.execute(db, &block, &tx).map_err(|err| match err {
        ContractError::Internal(reason) => PlanError::Unavailable(reason),
        other => PlanError::Rejected(other.to_string()),
    })?;
    let root = state
        .state_root()
        .map_err(|err| PlanError::Unavailable(err.to_string()))?;
    let version = state
        .version()
        .map_err(|err| PlanError::Unavailable(err.to_string()))?;
    if outcome.previous_root != root || outcome.previous_version != version {
        return Err(PlanError::Unavailable("estado cambió durante la ejecución".into()));
    }
    let fee_plan = MonetaryRuntime::plan_minimum_fee(outcome.fee)
        .map_err(|err| PlanError::Rejected(err.to_string()))?;
    let (validator_fee, burn_fee) = fee_plan
        .as_ref()
        .map_or((0, 0), |plan| (plan.validator_fee.0, plan.burn_fee.0));
    let mut transition = StateTransition::new(root, version);
    transition.push(StateOperation::ChargeFee {
        account: transaction.sender.into(),
        expected_nonce: transaction.nonce,
        validator_fee,
        burn_fee,
        fee_pool: derive_account_id(&protocol_fee_pool_key_id()),
    });
    for operation in outcome.operations {
        transition.push(operation);
    }
    Ok(ContractPlan {
        transition,
        fee_plan,
        receipt: outcome.receipt,
    })
}

pub(crate) fn receipt_key(tx_hash: &[u8; 32]) -> Vec<u8> {
    [RECEIPT_PREFIX, tx_hash.as_slice()].concat()
}

pub(crate) fn stage_receipt(
    batch: &mut StorageBatch,
    tx_hash: &[u8; 32],
    receipt: &ContractReceipt,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(receipt).map_err(|err| err.to_string())?;
    batch.put(ColumnFamily::Receipts, &receipt_key(tx_hash), &bytes);
    Ok(())
}

/// Recibo guardado de una transacción de contrato.
pub(crate) fn load_receipt(
    db: &RscDatabase,
    tx_hash: &[u8; 32],
) -> Result<Option<ContractReceipt>, String> {
    let Some(bytes) = db
        .get(ColumnFamily::Receipts, &receipt_key(tx_hash))
        .map_err(|err| err.to_string())?
    else {
        return Ok(None);
    };
    serde_json::from_slice(bytes.as_bytes())
        .map(Some)
        .map_err(|err| err.to_string())
}

pub(crate) fn settle_fee(db: &RscDatabase, plan: Option<ProtocolFeePlan>) -> Result<(), String> {
    if let Some(plan) = plan {
        let mut monetary = load_monetary_runtime(db)?;
        monetary
            .settle_protocol_fee(plan)
            .map_err(|err| err.to_string())?;
        persist_monetary_runtime(db, &monetary)?;
    }
    Ok(())
}

/// Sella un bloque con una transacción de contrato del mempool.
///
/// Una transacción que nunca podrá incluirse (mal formada, sin saldo para la
/// comisión máxima, nonce viejo) sale del mempool para no frenar al productor.
pub(crate) fn commit_ready_contract(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    transaction: &Transaction,
    raw_transaction: &[u8],
    proposer: AccountId,
    social_wires: &[Vec<u8>],
) -> Result<(), String> {
    let id = transaction.id();
    let pending_hash = rsc_core::TransactionId(Hash(*id.0.as_bytes()));
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let mut transactions = vec![RawTransaction(raw_transaction.to_vec())];
    for wire in social_wires {
        transactions.push(RawTransaction(wire.clone()));
    }
    let mut block = Block {
        header: BlockHeader {
            version: parent.header.version,
            chain_id: parent.header.chain_id,
            height: parent
                .header
                .height
                .checked_next()
                .map_err(|err| err.to_string())?,
            previous_block_hash: tip,
            timestamp: parent.header.timestamp,
            transactions_root: Hash::ZERO,
            state_root: Hash::ZERO,
            proposer,
        },
        transactions,
    };
    let db = store.database();
    let plan = match plan_contract_block(state, &db, transaction, raw_transaction, &block.header) {
        Ok(plan) => plan,
        Err(PlanError::Rejected(reason)) => {
            pool.remove(&pending_hash);
            return Err(reason);
        }
        Err(PlanError::Unavailable(reason)) => return Err(reason),
    };
    let version = plan.transition.expected_previous_version();
    let root = plan.transition.expected_previous_root();
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let mut batch = StorageBatch::new();
    let commitment = state
        .stage_transition(&mut batch, &plan.transition, next)
        .map_err(|err| err.to_string())?;
    if commitment.previous_root() != root
        || commitment.previous_version() != version
        || commitment.new_version() != next
        || commitment.new_root() == root
    {
        return Err("transición distinta".into());
    }
    block.header.state_root = Hash(*commitment.new_root().as_bytes());
    super::keeper::attach_payouts(store, &mut batch, &mut block)?;
    block.header.transactions_root = block.compute_transaction_root();
    let encoded = encode_block(&block).map_err(|err| err.to_string())?;
    validate_block(
        &block,
        &ChainValidationContext {
            expected_chain_id: parent.header.chain_id,
            expected_protocol_version: parent.header.version,
            max_block_size: encoded.len(),
            max_transactions_per_block: block.transaction_count(),
            parent: Some(parent.header.clone()),
        },
    )
    .map_err(|err| err.to_string())?;
    let mut ledger = rebuild_ledger(store)?;
    ledger.append(id).map_err(|err| err.to_string())?;
    let ledger_root = ledger.root();
    stage_receipt(&mut batch, id.0.as_bytes(), &plan.receipt)?;
    let hash = store
        .stage_canonical(&mut batch, &block)
        .map_err(|err| err.to_string())?;
    db.write(batch).map_err(|err| err.to_string())?;
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(hash) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    settle_fee(db.as_ref(), plan.fee_plan)?;
    pool.remove_committed(&[pending_hash]);
    Ok(())
}

fn parse_id(hex: &str) -> Result<[u8; 32], ServiceError> {
    rsc_contracts::parse_address(hex).ok_or(ServiceError::InvalidState)
}

const TOKEN_FACTORY_LABEL: &str = "rsc-token-factory";

/// Tras no encontrar la fábrica, no se vuelve a recorrer el registro antes de esto.
const FACTORY_RETRY: Duration = Duration::from_secs(30);

/// Checksums del código que este binario reconoce como oficial.
struct OfficialCodes {
    factory: [u8; 32],
    token: [u8; 32],
    nft: [u8; 32],
    rwa: [u8; 32],
}

fn official_codes() -> &'static OfficialCodes {
    static CODES: OnceLock<OfficialCodes> = OnceLock::new();
    let sum = |wasm: &[u8]| *rsc_crypto::hash(wasm).as_bytes();
    CODES.get_or_init(|| OfficialCodes {
        factory: sum(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/rsc-token-factory/artifacts/rsc_token_factory.wasm"
        ))),
        token: sum(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/rsc-token/artifacts/rsc_token.wasm"
        ))),
        nft: sum(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/rsc-nft/artifacts/rsc_nft.wasm"
        ))),
        rwa: sum(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/rsc-rwa-token/artifacts/rsc_rwa_token.wasm"
        ))),
    })
}

#[derive(Default)]
struct FactoryCache {
    found: Option<rsc_state::AccountId>,
    last_miss: Option<Instant>,
}

static TOKEN_FACTORY: Mutex<FactoryCache> = Mutex::new(FactoryCache {
    found: None,
    last_miss: None,
});

fn query_json(
    engine: &ContractEngine,
    db: &Arc<RscDatabase>,
    block: &BlockEnv,
    contract: &rsc_state::AccountId,
    msg: &Value,
) -> Result<Value, ServiceError> {
    let msg = serde_json::to_vec(msg).map_err(|_| ServiceError::Internal)?;
    let raw = engine
        .query_smart(db, block, contract, &msg)
        .map_err(|_| ServiceError::InvalidState)?;
    serde_json::from_slice(&raw).map_err(|_| ServiceError::Internal)
}

fn code_is(db: &Arc<RscDatabase>, code_id: Option<u64>, expected: &[u8; 32]) -> Result<bool, ServiceError> {
    let Some(code_id) = code_id else {
        return Ok(true);
    };
    let info = ContractEngine::code_info(db, code_id).map_err(|_| ServiceError::Internal)?;
    Ok(info.is_some_and(|code| code.checksum == *expected))
}

/// Una fábrica es oficial si su código lo es y si solo crea activos con código oficial.
fn verified_factory(
    engine: &ContractEngine,
    db: &Arc<RscDatabase>,
    block: &BlockEnv,
    contract: &rsc_state::AccountId,
) -> Result<bool, ServiceError> {
    let codes = official_codes();
    let Some(info) = ContractEngine::contract_info(db, contract).map_err(|_| ServiceError::Internal)?
    else {
        return Ok(false);
    };
    if !code_is(db, Some(info.code_id), &codes.factory)? {
        return Ok(false);
    }
    let config = query_json(engine, db, block, contract, &serde_json::json!({ "config": {} }))?;
    let id = |key: &str| config.get(key).and_then(Value::as_u64);
    Ok(id("token_code_id").is_some()
        && code_is(db, id("token_code_id"), &codes.token)?
        && code_is(db, id("nft_code_id"), &codes.nft)?
        && code_is(db, id("rwa_code_id"), &codes.rwa)?)
}

impl super::NodeRpc {
    /// Base compartida y cabecera de la punta, sin retener el candado de la cadena
    /// mientras corre la VM.
    fn contract_view(&self) -> Result<(Arc<RscDatabase>, BlockEnv), ServiceError> {
        let chain = self.lock_chain()?;
        let block = super::tip_block(&chain.store)?;
        Ok((
            chain.store.database(),
            BlockEnv {
                height: block.header.height.0,
                time_nanos: block.header.timestamp.0.saturating_mul(1_000_000_000),
                chain_id: block.header.chain_id.0.to_string(),
            },
        ))
    }

    fn query_contract_json(&self, contract: &str, msg: &Value) -> Result<Value, ServiceError> {
        let contract = rsc_state::AccountId::from_bytes(&parse_id(contract)?)
            .map_err(|_| ServiceError::InvalidState)?;
        let msg = serde_json::to_vec(msg).map_err(|_| ServiceError::InvalidState)?;
        let (db, block) = self.contract_view()?;
        let engine = engine(&db).map_err(|_| ServiceError::Unavailable)?;
        match engine.query_smart(&db, &block, &contract, &msg) {
            Ok(bytes) => serde_json::from_slice(&bytes).or_else(|_| {
                Ok(serde_json::json!({ "raw": rsc_contracts::format_hex(&bytes) }))
            }),
            Err(ContractError::ContractNotFound) => Err(ServiceError::NotFound),
            Err(ContractError::QueryFailed(_)) => Err(ServiceError::InvalidState),
            Err(_) => Err(ServiceError::Internal),
        }
    }

    fn contract_info_json(&self, contract: &str) -> Result<Value, ServiceError> {
        let contract = rsc_state::AccountId::from_bytes(&parse_id(contract)?)
            .map_err(|_| ServiceError::InvalidState)?;
        let (db, _) = self.contract_view()?;
        let info = ContractEngine::contract_info(&db, &contract)
            .map_err(|_| ServiceError::Internal)?
            .ok_or(ServiceError::NotFound)?;
        Ok(serde_json::json!({
            "contract": rsc_contracts::format_address(info.address.as_bytes()),
            "code_id": info.code_id,
            "creator": rsc_contracts::format_address(info.creator.as_bytes()),
            "admin": info.admin.map(|admin| rsc_contracts::format_address(admin.as_bytes())),
            "created_height": info.created_height,
            "label": info.label,
        }))
    }

    fn code_info_json(&self, code_id: u64) -> Result<Value, ServiceError> {
        let (db, _) = self.contract_view()?;
        let info = ContractEngine::code_info(&db, code_id)
            .map_err(|_| ServiceError::Internal)?
            .ok_or(ServiceError::NotFound)?;
        Ok(serde_json::json!({
            "code_id": info.code_id,
            "checksum": rsc_contracts::format_address(&info.checksum),
            "creator": rsc_contracts::format_address(info.creator.as_bytes()),
            "wasm_len": info.wasm_len,
        }))
    }

    fn contract_storage_json(&self, contract: &str, key: &[u8]) -> Result<Value, ServiceError> {
        let contract = rsc_state::AccountId::from_bytes(&parse_id(contract)?)
            .map_err(|_| ServiceError::InvalidState)?;
        let (db, _) = self.contract_view()?;
        let value = ContractEngine::raw_storage(&db, &contract, key)
            .map_err(|_| ServiceError::Internal)?;
        Ok(serde_json::json!({
            "value": value.map(|bytes| rsc_contracts::format_hex(&bytes)),
        }))
    }

    fn contract_receipt_json(&self, tx_hash: &str) -> Result<Value, ServiceError> {
        let hash = parse_id(tx_hash)?;
        let (db, _) = self.contract_view()?;
        let receipt = load_receipt(&db, &hash)
            .map_err(|_| ServiceError::Internal)?
            .ok_or(ServiceError::NotFound)?;
        serde_json::to_value(receipt).map_err(|_| ServiceError::Internal)
    }

    fn resolve_p2p_contract(&self, db: &Arc<RscDatabase>) -> Result<rsc_state::AccountId, ServiceError> {
        if let Ok(explicit) = std::env::var("RSC_P2P_ESCROW_CONTRACT") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                let raw = trimmed.strip_prefix("rsc").unwrap_or(trimmed);
                let bytes = parse_id(raw)?;
                return rsc_state::AccountId::from_bytes(&bytes)
                    .map_err(|_| ServiceError::InvalidState);
            }
        }
        let info = ContractEngine::latest_contract_by_label(db, "rsc-p2p-escrow")
            .map_err(|_| ServiceError::Internal)?
            .ok_or(ServiceError::NotFound)?;
        Ok(info.address)
    }

    fn p2p_market_json(&self) -> Result<Value, ServiceError> {
        let (db, block) = self.contract_view()?;
        let contract = self.resolve_p2p_contract(&db)?;
        let engine = engine(&db).map_err(|_| ServiceError::Unavailable)?;
        let cfg_bytes = engine
            .query_smart(&db, &block, &contract, br#"{"config":{}}"#)
            .map_err(|_| ServiceError::InvalidState)?;
        let stats_bytes = engine
            .query_smart(&db, &block, &contract, br#"{"stats":{}}"#)
            .map_err(|_| ServiceError::InvalidState)?;
        let cfg: Value = serde_json::from_slice(&cfg_bytes).map_err(|_| ServiceError::Internal)?;
        let stats: Value =
            serde_json::from_slice(&stats_bytes).map_err(|_| ServiceError::Internal)?;
        Ok(serde_json::json!({
            "contract": rsc_contracts::format_address(contract.as_bytes()),
            "config": cfg,
            "stats": stats,
        }))
    }

    fn p2p_orders_json(&self, account: &str) -> Result<Value, ServiceError> {
        let acct_bytes = parse_id(account)?;
        let acct_hex = rsc_contracts::format_address(&acct_bytes);
        let (db, block) = self.contract_view()?;
        let contract = self.resolve_p2p_contract(&db)?;
        let engine = engine(&db).map_err(|_| ServiceError::Unavailable)?;
        let query = serde_json::to_vec(&serde_json::json!({
            "trades_by_account": {
                "account": acct_hex,
                "include_closed": true,
                "limit": 30
            }
        }))
        .map_err(|_| ServiceError::Internal)?;
        let raw = engine
            .query_smart(&db, &block, &contract, &query)
            .map_err(|_| ServiceError::InvalidState)?;
        let parsed: Value = serde_json::from_slice(&raw).map_err(|_| ServiceError::Internal)?;
        let trades = parsed
            .get("trades")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let orders: Vec<Value> = trades
            .into_iter()
            .map(|trade| {
                let id_num = trade.get("id").and_then(Value::as_u64).unwrap_or(0);
                let status = trade
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let buyer = trade.get("buyer").and_then(Value::as_str).unwrap_or("");
                let side = if buyer == acct_hex { "BUY" } else { "SELL" };
                let fiat = trade
                    .get("fiat_currency")
                    .and_then(Value::as_str)
                    .unwrap_or("USD");
                let method = trade
                    .get("payment_method")
                    .and_then(Value::as_str)
                    .unwrap_or("p2p");
                let amount = trade
                    .get("amount")
                    .and_then(Value::as_str)
                    .unwrap_or("0")
                    .to_string();
                serde_json::json!({
                    "id": format!("p2p-{id_num}"),
                    "order_id": id_num,
                    "title": format!("{side} #{id_num} · {}", method.to_uppercase()),
                    "detail": format!("{status} · {fiat}"),
                    "status": status,
                    "amount": amount,
                    "trade": trade,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "contract": rsc_contracts::format_address(contract.as_bytes()),
            "orders": orders,
        }))
    }

    /// Fábrica de tokens oficial. `RSC_TOKEN_FACTORY_CONTRACT` la fija; sin él,
    /// gana la más antigua que pasa [`verified_factory`], así que desplegar una
    /// copia después no desplaza a la original.
    fn resolve_token_factory(
        &self,
        engine: &ContractEngine,
        db: &Arc<RscDatabase>,
        block: &BlockEnv,
    ) -> Result<rsc_state::AccountId, ServiceError> {
        if let Ok(pinned) = std::env::var("RSC_TOKEN_FACTORY_CONTRACT") {
            let pinned = pinned.trim();
            if !pinned.is_empty() {
                let bytes = parse_id(pinned.strip_prefix("rsc").unwrap_or(pinned))?;
                let contract = rsc_state::AccountId::from_bytes(&bytes)
                    .map_err(|_| ServiceError::InvalidState)?;
                return if verified_factory(engine, db, block, &contract)? {
                    Ok(contract)
                } else {
                    Err(ServiceError::Unavailable)
                };
            }
        }
        let mut cache = TOKEN_FACTORY.lock().map_err(|_| ServiceError::Internal)?;
        if let Some(found) = cache.found {
            return Ok(found);
        }
        if cache.last_miss.is_some_and(|at| at.elapsed() < FACTORY_RETRY) {
            return Err(ServiceError::NotFound);
        }
        let candidates =
            ContractEngine::contracts_with_code(db, TOKEN_FACTORY_LABEL, &official_codes().factory)
                .map_err(|_| ServiceError::Internal)?;
        for info in candidates {
            if verified_factory(engine, db, block, &info.address)? {
                cache.found = Some(info.address);
                return Ok(info.address);
            }
        }
        cache.last_miss = Some(Instant::now());
        Err(ServiceError::NotFound)
    }

    fn token_page(
        engine: &ContractEngine,
        db: &Arc<RscDatabase>,
        block: &BlockEnv,
        factory: &rsc_state::AccountId,
        start_after: Option<u64>,
        limit: u32,
        creator: Option<&str>,
    ) -> Result<Vec<Value>, ServiceError> {
        let msg = match creator {
            Some(creator) => serde_json::json!({ "tokens_by_creator": {
                "creator": creator, "start_after": start_after, "limit": limit
            }}),
            None => serde_json::json!({ "tokens": { "start_after": start_after, "limit": limit } }),
        };
        let page = query_json(engine, db, block, factory, &msg)?;
        Ok(page
            .get("tokens")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn token_list_json(
        &self,
        start_after: Option<u64>,
        limit: u32,
        creator: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let (db, block) = self.contract_view()?;
        let engine = engine(&db).map_err(|_| ServiceError::Unavailable)?;
        let factory = self.resolve_token_factory(engine, &db, &block)?;
        let config = query_json(engine, &db, &block, &factory, &serde_json::json!({ "config": {} }))?;
        let tokens = Self::token_page(engine, &db, &block, &factory, start_after, limit, creator)?;
        Ok(serde_json::json!({
            "factory": rsc_contracts::format_address(factory.as_bytes()),
            "config": config,
            "tokens": tokens,
        }))
    }

    fn token_balances_json(
        &self,
        account: &str,
        start_after: Option<u64>,
        limit: u32,
    ) -> Result<Value, ServiceError> {
        let (db, block) = self.contract_view()?;
        let engine = engine(&db).map_err(|_| ServiceError::Unavailable)?;
        let factory = self.resolve_token_factory(engine, &db, &block)?;
        let tokens = Self::token_page(engine, &db, &block, &factory, start_after, limit, None)?;
        let full_page = tokens.len() == limit as usize;
        let mut last_id = None;
        let mut balances = Vec::with_capacity(tokens.len());
        for mut token in tokens {
            last_id = token.get("id").and_then(Value::as_u64);
            let address = token
                .get("address")
                .and_then(Value::as_str)
                .ok_or(ServiceError::Internal)?;
            let contract = rsc_state::AccountId::from_bytes(&parse_id(address)?)
                .map_err(|_| ServiceError::Internal)?;
            let ask = |msg: Value| query_json(engine, &db, &block, &contract, &msg);
            let entry = token.as_object_mut().ok_or(ServiceError::Internal)?;
            let kind = entry.get("kind").and_then(Value::as_str).map(str::to_owned);
            match kind.as_deref() {
                Some("nft") => {
                    let owned = ask(serde_json::json!({ "tokens": { "owner": account, "limit": 100 } }))?;
                    let ids = owned.get("tokens").cloned().unwrap_or(Value::Array(Vec::new()));
                    let count = ids.as_array().map_or(0, Vec::len);
                    entry.insert("balance".into(), Value::String(count.to_string()));
                    entry.insert("nft_ids".into(), ids);
                }
                kind => {
                    let balance = ask(serde_json::json!({ "balance": { "address": account } }))?;
                    entry.insert(
                        "balance".into(),
                        balance.get("balance").cloned().unwrap_or(Value::String("0".into())),
                    );
                    if kind == Some("rwa") {
                        let compliance = ask(serde_json::json!({ "compliance": { "address": account } }))?;
                        entry.insert("compliance".into(), compliance);
                    }
                }
            }
            balances.push(token);
        }
        Ok(serde_json::json!({
            "factory": rsc_contracts::format_address(factory.as_bytes()),
            "account": account,
            "balances": balances,
            "next_start_after": if full_page { last_id } else { None },
        }))
    }
}

impl ContractService for super::NodeRpc {
    fn query_contract(&self, contract: &str, msg: &Value) -> ServiceFut<'_, Value> {
        let result = self.query_contract_json(contract, msg);
        Box::pin(async move { result })
    }

    fn contract_info(&self, contract: &str) -> ServiceFut<'_, Value> {
        let result = self.contract_info_json(contract);
        Box::pin(async move { result })
    }

    fn code_info(&self, code_id: u64) -> ServiceFut<'_, Value> {
        let result = self.code_info_json(code_id);
        Box::pin(async move { result })
    }

    fn contract_storage(&self, contract: &str, key: &[u8]) -> ServiceFut<'_, Value> {
        let result = self.contract_storage_json(contract, key);
        Box::pin(async move { result })
    }

    fn contract_receipt(&self, tx_hash: &str) -> ServiceFut<'_, Value> {
        let result = self.contract_receipt_json(tx_hash);
        Box::pin(async move { result })
    }

    fn p2p_market(&self) -> ServiceFut<'_, Value> {
        let result = self.p2p_market_json();
        Box::pin(async move { result })
    }

    fn p2p_orders(&self, account: &str) -> ServiceFut<'_, Value> {
        let result = self.p2p_orders_json(account);
        Box::pin(async move { result })
    }

    fn token_list(
        &self,
        start_after: Option<u64>,
        limit: u32,
        creator: Option<&str>,
    ) -> ServiceFut<'_, Value> {
        let result = self.token_list_json(start_after, limit, creator);
        Box::pin(async move { result })
    }

    fn token_balances(
        &self,
        account: &str,
        start_after: Option<u64>,
        limit: u32,
    ) -> ServiceFut<'_, Value> {
        let result = self.token_balances_json(account, start_after, limit);
        Box::pin(async move { result })
    }
}

/// Comisión máxima y fondos de una llamada, para la admisión al mempool.
pub(crate) fn admission_debit(call: &[u8], minimum_fee: u128) -> Option<u128> {
    let (fee, funds) = ContractEngine::max_fee_for(call, minimum_fee).ok()?;
    fee.checked_add(funds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsc_contracts::{contract_address, format_address, ContractCall, ContractCallKind};
    use rsc_core::{BlockHeight, ChainId};
    use rsc_crypto::PrivateKey;
    use rsc_genesis::{Genesis, GenesisAccount, GenesisAllocationCategory, NetworkParameters};
    use rsc_ledger::TRANSACTION_VERSION_V1;
    use std::sync::Mutex;

    fn wait<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn wat_string(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn sample_wasm(recipient: &AccountId) -> Vec<u8> {
        let ok = r#"{"ok":{"messages":[],"attributes":[{"key":"step","value":"stored"}],"events":[],"data":"cG9uZw=="}}"#;
        let send = format!(
            r#"{{"ok":{{"messages":[{{"id":0,"payload":"","msg":{{"bank":{{"send":{{"to_address":"{}","amount":[{{"denom":"areesk","amount":"25"}}]}}}}}},"gas_limit":null,"reply_on":"never"}}],"attributes":[{{"key":"paid","value":"25"}}],"events":[],"data":"cGFpZA=="}}}}"#,
            format_address(&recipient.0)
        );
        let query = r#"{"ok":"eyJzdGF0dXMiOiJyZWFkeSJ9"}"#;
        let wat = format!(
            r#"(module
  (import "env" "db_write" (func $db_write (param i32 i32)))
  (memory (export "memory") 4)
  (global $heap (mut i32) (i32.const 65536))
  (data (i32.const 1024) "{ok}")
  (data (i32.const 4096) "{send}")
  (data (i32.const 8192) "{query}")
  (data (i32.const 12288) "slot")
  (func $bump (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap
      (i32.add (global.get $heap)
        (i32.and (i32.add (local.get $size) (i32.const 7)) (i32.const -8))))
    (local.get $p))
  (func $region (param $offset i32) (param $capacity i32) (param $len i32) (result i32)
    (local $r i32)
    (local.set $r (call $bump (i32.const 12)))
    (i32.store (local.get $r) (local.get $offset))
    (i32.store offset=4 (local.get $r) (local.get $capacity))
    (i32.store offset=8 (local.get $r) (local.get $len))
    (local.get $r))
  (func (export "allocate") (param $size i32) (result i32)
    (call $region (call $bump (local.get $size)) (local.get $size) (i32.const 0)))
  (func (export "deallocate") (param i32))
  (func (export "interface_version_8"))
  (func (export "instantiate") (param i32 i32 i32) (result i32)
    (call $db_write (call $region (i32.const 12288) (i32.const 4) (i32.const 4)) (local.get 2))
    (call $region (i32.const 1024) (i32.const {ok_len}) (i32.const {ok_len})))
  (func (export "execute") (param i32 i32 i32) (result i32)
    (call $db_write (call $region (i32.const 12288) (i32.const 4) (i32.const 4)) (local.get 2))
    (call $region (i32.const 4096) (i32.const {send_len}) (i32.const {send_len})))
  (func (export "query") (param i32 i32) (result i32)
    (call $region (i32.const 8192) (i32.const {query_len}) (i32.const {query_len})))
)"#,
            ok = wat_string(ok),
            send = wat_string(&send),
            query = wat_string(query),
            ok_len = ok.len(),
            send_len = send.len(),
            query_len = query.len(),
        );
        wat::parse_str(wat).unwrap()
    }

    fn write_rich_genesis(dir: &std::path::Path) -> (String, PrivateKey, AccountId, AccountId) {
        let alice_sk = PrivateKey::from_bytes(&[0x41; 32]).unwrap();
        let bob_sk = PrivateKey::from_bytes(&[0x42; 32]).unwrap();
        let alice_id = AccountId::from(derive_account_id(&alice_sk.public_key().key_id()));
        let bob_id = AccountId::from(derive_account_id(&bob_sk.public_key().key_id()));
        let params = NetworkParameters {
            amount_scale: 1_000_000,
            max_block_size: 2 * 1024 * 1024,
            max_transactions_per_block: 1_000,
            max_transaction_bytes: 256 * 1024,
            minimum_fee: 1_000,
            committee_size: 8,
            epoch_length: 32,
            min_validator_weight: 1,
            max_validator_weight: 1_000,
            min_validators_for_distributed: 8,
            consensus_randomness_seed: Hash([0xA5; 32]),
        };
        let genesis = Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            ChainId(3),
            1_700_000_000,
            params,
            vec![
                GenesisAccount {
                    account_id: alice_id,
                    owner_key_id: alice_sk.public_key().key_id(),
                    native_balance: 10u128.pow(22),
                    allocation: GenesisAllocationCategory::Community,
                },
                GenesisAccount {
                    account_id: bob_id,
                    owner_key_id: bob_sk.public_key().key_id(),
                    native_balance: 500,
                    allocation: GenesisAllocationCategory::Community,
                },
            ],
            Vec::new(),
        );
        let file = dir.join("genesis.json");
        std::fs::write(&file, serde_json::to_vec(&genesis).unwrap()).unwrap();
        (file.to_str().unwrap().to_string(), alice_sk, alice_id, bob_id)
    }

    fn boot_node(
        genesis: &str,
    ) -> (
        tempfile::TempDir,
        super::super::Config,
        State,
        RocksDbChainStore,
        Arc<Mempool>,
        rsc_consensus::ConsensusEngine,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config = super::super::Config {
            data_dir: dir.path().to_str().unwrap().to_string(),
            network_id: "devnet".into(),
            chain_id: 3,
            genesis: Some(genesis.to_string()),
            amm_admin_token: None,
            rpc_bind: "127.0.0.1:8545".parse().unwrap(),
            rpc_cors: Vec::new(),
            rpc_public_url: None,
            rpc_seeds: Vec::new(),
            p2p_peers: Vec::new(),
            p2p_listen: None,
            registry_url: None,
            join_public: false,
        };
        let db = Arc::new(super::super::open_database(&config).unwrap());
        let (state, store) = super::super::share_database(db).unwrap();
        super::super::ensure_tip(&state, &store, &config).unwrap();
        let (pool, _exec, consensus) = super::super::open_services(&store).unwrap();
        (dir, config, state, store, pool, consensus)
    }

    #[test]
    fn producer_rpc_and_follower_verify_contract_blocks_end_to_end() {
        let gdir = tempfile::tempdir().unwrap();
        let (genesis, alice_sk, alice, bob) = write_rich_genesis(gdir.path());
        let (_pdir, pcfg, pstate, pstore, ppool, _pcons) = boot_node(&genesis);
        let (_fdir, fcfg, fstate, fstore, fpool, fcons) = boot_node(&genesis);
        assert_eq!(pstate.state_root().unwrap(), fstate.state_root().unwrap());

        let rpc_state = State::open(pstore.database()).unwrap();
        let rpc_store = RocksDbChainStore::from_shared(pstore.database());
        let (_xpool, _xexec, rpc_cons) = super::super::open_services(&rpc_store).unwrap();
        let ctx = super::super::rpc_context(&pcfg, rpc_state, rpc_store, rpc_cons, Arc::clone(&ppool));

        // 1) Ataque: transacción v1 sin clave pública o v2 firmada por un intruso se rechaza en admisión.
        let wasm = sample_wasm(&bob);
        let store_call = ContractCall {
            gas_limit: 2_000_000,
            kind: ContractCallKind::StoreCode { wasm },
        }
        .encode();
        let mut unkeyed_v1 = Transaction {
            version: TRANSACTION_VERSION_V1,
            sender: alice,
            nonce: 0,
            payload: TransactionPayload::Contract {
                call: store_call.clone(),
            },
            signature: rsc_crypto::Signature::from_bytes(&[0u8; 64]).unwrap(),
        };
        unkeyed_v1.sign(&alice_sk).unwrap();
        assert!(ppool.insert(unkeyed_v1.canonical_bytes()).is_err());

        let attacker_sk = PrivateKey::from_bytes(&[0x99; 32]).unwrap();
        let (_, forged_wire) =
            Transaction::signed_contract_v2(alice, 0, store_call.clone(), &attacker_sk).unwrap();
        assert!(ppool.insert(forged_wire).is_err());

        // 2) StoreCode firmado por Alice entra por RPC, sella bloque 1 y registra code_id = 1.
        let (tx0, wire0) =
            Transaction::signed_contract_v2(alice, 0, store_call, &alice_sk).unwrap();
        let tx0_hex = rsc_rpc::encode_hex(tx0.id().0.as_bytes());
        let submitted = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_sendTransaction",
            Some(&serde_json::json!({ "signed_transaction": rsc_rpc::encode_hex(&wire0) })),
        ))
        .unwrap();
        assert_eq!(submitted["transaction_hash"], serde_json::json!(tx0_hex));
        super::super::commit_ready(&pstate, &pstore, &ppool, AccountId::ZERO).unwrap();

        let code_info = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getCodeInfo",
            Some(&serde_json::json!({ "code_id": 1 })),
        ))
        .unwrap();
        assert_eq!(code_info["code_id"], serde_json::json!(1));
        assert_eq!(
            code_info["creator"],
            serde_json::json!(format_address(&alice.0))
        );

        // 3) Instantiate con 100 areesk de fondos sella bloque 2 y crea el contrato 1.
        let inst_call = ContractCall {
            gas_limit: 2_000_000,
            kind: ContractCallKind::Instantiate {
                code_id: 1,
                funds: 100,
                label: "vault-v1".into(),
                msg: br#"{"init":true}"#.to_vec(),
            },
        }
        .encode();
        let (_, wire1) =
            Transaction::signed_contract_v2(alice, 1, inst_call, &alice_sk).unwrap();
        ppool.insert(wire1).unwrap();
        super::super::commit_ready(&pstate, &pstore, &ppool, AccountId::ZERO).unwrap();

        let contract_state_id = contract_address(1);
        let contract_hex = format_address(contract_state_id.as_bytes());
        let info = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getContractInfo",
            Some(&serde_json::json!({ "contract": contract_hex })),
        ))
        .unwrap();
        assert_eq!(info["code_id"], serde_json::json!(1));
        assert_eq!(info["label"], serde_json::json!("vault-v1"));
        assert_eq!(info["created_height"], serde_json::json!(2));

        // 4) Execute actualiza storage y envía 25 areesk del contrato a Bob (bloque 3).
        let exec_call = ContractCall {
            gas_limit: 2_000_000,
            kind: ContractCallKind::Execute {
                contract: contract_state_id.to_bytes(),
                funds: 0,
                msg: br#"{"pay":25}"#.to_vec(),
            },
        }
        .encode();
        let (tx2, wire2) =
            Transaction::signed_contract_v2(alice, 2, exec_call, &alice_sk).unwrap();
        let tx2_hex = rsc_rpc::encode_hex(tx2.id().0.as_bytes());
        ppool.insert(wire2).unwrap();
        super::super::commit_ready(&pstate, &pstore, &ppool, AccountId::ZERO).unwrap();

        assert_eq!(
            pstate.get_account(&bob.into()).unwrap().unwrap().native_balance(),
            525
        );
        assert_eq!(
            pstate
                .get_account(&contract_state_id)
                .unwrap()
                .unwrap()
                .native_balance(),
            75
        );

        // Consultas RPC de solo lectura: recibo, storage crudo y smart query.
        let receipt = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getContractReceipt",
            Some(&serde_json::json!({ "tx_hash": tx2_hex })),
        ))
        .unwrap();
        assert_eq!(receipt["success"], serde_json::json!(true));

        let raw_slot = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getContractStorage",
            Some(&serde_json::json!({
                "contract": contract_hex,
                "key": rsc_rpc::encode_hex(b"slot"),
            })),
        ))
        .unwrap();
        assert_eq!(
            raw_slot["value"],
            serde_json::json!(rsc_rpc::encode_hex(br#"{"pay":25}"#))
        );

        let smart = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_queryContract",
            Some(&serde_json::json!({
                "contract": contract_hex,
                "msg": { "ping": true },
            })),
        ))
        .unwrap();
        assert_eq!(smart, serde_json::json!({ "status": "ready" }));

        // 5) Seguidor independiente re-ejecuta los bloques 1..=3 y exige el mismo StateRoot.
        let fsocial = super::super::social::SocialBook::open(&fcfg.data_dir);
        let mut fbody = super::super::ChainBody {
            state: fstate,
            store: fstore,
            consensus: Some(fcons),
        };
        for h in 1..=3u64 {
            let bhash = pstore.get_block_by_height(BlockHeight(h)).unwrap().unwrap();
            let block = pstore.get_block(&bhash).unwrap().unwrap();
            if h == 3 {
                // Un bloque con state_root adulterado por 1 bit es rechazado sin corromper al seguidor.
                let mut tampered = block.clone();
                tampered.header.state_root.0[0] ^= 0x01;
                assert!(super::super::mesh::import_block(&mut fbody, &fpool, &tampered, &fsocial).is_err());
            }
            super::super::mesh::import_block(&mut fbody, &fpool, &block, &fsocial).unwrap();
        }
        assert_eq!(
            fbody.state.state_root().unwrap(),
            pstate.state_root().unwrap()
        );
        assert_eq!(
            fbody.state.get_account(&bob.into()).unwrap().unwrap().native_balance(),
            525
        );
        assert_eq!(
            load_monetary_runtime(fbody.store.database().as_ref())
                .unwrap()
                .burn
                .total_burned,
            load_monetary_runtime(pstore.database().as_ref())
                .unwrap()
                .burn
                .total_burned
        );
        let _ = Mutex::new(());
    }

    const TOKEN_WASM: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/rsc-token/artifacts/rsc_token.wasm"
    );

    /// Un desarrollador con el CLI despliega y usa el token real a traves de HTTP.
    #[test]
    fn cli_deploys_and_uses_the_real_token_over_http() {
        use rsc_cli::client::{Client, GAS_DEFAULT, GAS_STORE};
        use rsc_cli::keyfile::Wallet;
        use rsc_cli::{load_wasm, parse_contract};
        use serde_json::json;
        use std::time::Duration;

        let gdir = tempfile::tempdir().unwrap();
        let (genesis, alice_sk, alice, bob) = write_rich_genesis(gdir.path());
        let (_pdir, pcfg, pstate, pstore, ppool, _pcons) = boot_node(&genesis);
        let rpc_state = State::open(pstore.database()).unwrap();
        let rpc_store = RocksDbChainStore::from_shared(pstore.database());
        let (_xpool, _xexec, rpc_cons) = super::super::open_services(&rpc_store).unwrap();
        let ctx = super::super::rpc_context(&pcfg, rpc_state, rpc_store, rpc_cons, Arc::clone(&ppool));

        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = rsc_rpc::RpcServer::new(
            ctx,
            rsc_rpc::RpcConfig {
                bind_address: addr,
                ..Default::default()
            },
        );
        runtime.spawn(async move {
            let _ = server.run().await;
        });
        for _ in 0..100 {
            if std::net::TcpStream::connect(addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let key_dir = tempfile::tempdir().unwrap();
        let key_path = key_dir.path().join("dev.json");
        std::fs::write(
            &key_path,
            format!(
                r#"{{"private_key":"{}"}}"#,
                rsc_contracts::format_hex(&alice_sk.to_bytes())
            ),
        )
        .unwrap();
        let alice_hex = format_address(&alice.0);
        let bob_hex = format_address(&bob.0);
        let url = format!("http://{addr}");

        let worker = std::thread::spawn(move || -> Result<Vec<Value>, String> {
            let fmt = |err| format!("{err:#}");
            let wallet = Wallet::load(&key_path).map_err(fmt)?;
            if wallet.address() != alice_hex {
                return Err("the CLI derived a different address than the node".into());
            }
            let client = Client::new(&url, Duration::from_secs(60));
            let wasm = load_wasm(std::path::Path::new(TOKEN_WASM), true).map_err(fmt)?;
            let code_id = client.store(&wallet, wasm, GAS_STORE).map_err(fmt)?;
            let init = json!({
                "name": "Rock Token", "symbol": "ROCK", "decimals": 6,
                "initial_balances": [{ "address": alice_hex, "amount": "1000" }],
                "mint": null
            });
            let contract = client
                .instantiate(
                    &wallet,
                    code_id,
                    "rock",
                    serde_json::to_vec(&init).unwrap(),
                    0,
                    GAS_DEFAULT,
                )
                .map_err(fmt)?;
            let target = parse_contract(&contract).map_err(fmt)?;
            let transfer = json!({ "transfer": { "recipient": bob_hex, "amount": "250" } });
            client
                .execute(
                    &wallet,
                    target,
                    serde_json::to_vec(&transfer).unwrap(),
                    0,
                    GAS_DEFAULT,
                )
                .map_err(fmt)?;
            let bob_balance = client
                .query(&contract, json!({ "balance": { "address": bob_hex } }))
                .map_err(fmt)?;
            let alice_balance = client
                .query(&contract, json!({ "balance": { "address": alice_hex } }))
                .map_err(fmt)?;
            let overdraft = json!({ "transfer": { "recipient": bob_hex, "amount": "10000" } });
            let failure = client
                .execute(
                    &wallet,
                    target,
                    serde_json::to_vec(&overdraft).unwrap(),
                    0,
                    GAS_DEFAULT,
                )
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default();
            let info = client
                .rpc
                .call("rsc_getContractInfo", json!({ "contract": contract }))
                .map_err(fmt)?;
            Ok(vec![
                json!(code_id),
                json!(contract),
                bob_balance,
                alice_balance,
                json!(failure),
                info,
            ])
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        while !worker.is_finished() {
            assert!(std::time::Instant::now() < deadline, "CLI flow timed out");
            let _ = super::super::commit_ready(&pstate, &pstore, &ppool, AccountId::ZERO);
            std::thread::sleep(Duration::from_millis(100));
        }
        let out = worker.join().unwrap().unwrap();
        assert_eq!(out[0], json!(1));
        assert_eq!(out[1], json!(format_address(contract_address(1).as_bytes())));
        assert_eq!(out[2], json!({ "balance": "250" }));
        assert_eq!(out[3], json!({ "balance": "750" }));
        assert!(
            out[4].as_str().unwrap().contains("insufficient balance"),
            "{}",
            out[4]
        );
        assert_eq!(out[5]["label"], json!("rock"));
        assert_eq!(out[5]["creator"], json!(format_address(&alice.0)));
        runtime.shutdown_background();
    }
}
