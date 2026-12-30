//! Lee la configuración, abre una base, escribe el bloque 0 si falta el tip, reconstruye el ledger, arranca el mempool y el swarm. El motor de consenso solo existe si el génesis trae un comité. Con `RSC_BLOCK_PRODUCER=1` este proceso sella un bloque por intervalo: el `proposer` es la wallet ligada en `operator.json`, y la liquidación paga esa cuenta si minó. Sin esa variable retiene el bloque que llega por gossip y solo lo escribe cuando el comité lo finaliza.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rsc_amm::native::{AmmRuntime, BlockContext};
use rsc_chain::{
    encode_block, validate_block, Block, BlockHeader, ChainStore, ChainValidationContext,
    RawTransaction, RocksDbChainStore,
};
use rsc_consensus::{
    ConsensusConfig, ConsensusEngine, ConsensusEvent, ConsensusPhase, FinalityProof, NetworkMode,
    ParticipationScore, QuorumCertificate, ValidatorRecord, ValidatorSet, Vote, VotePhase,
};
use rsc_core::{AccountId, BlockHash, BlockHeight, Hash, Nonce, Timestamp};
use rsc_execution::{ExecutionConfig, ExecutionEngine};
use rsc_genesis::GenesisAllocationCategory;
use rsc_genesis::{Genesis, NetworkParameters};
use rsc_ledger::{
    Ledger, Transaction, TransactionPayload, TRANSACTION_VERSION_V1, TRANSACTION_VERSION_V2,
};
use rsc_mempool::{
    Mempool, MempoolConfig, MempoolError, MempoolTransaction, MempoolValidationError,
    MempoolValidator, NonceLookupError, PendingNonceProvider,
};
use rsc_monetary::{
    protocol_fee_pool_key_id, security_vault_key_id, EmissionCategory, MonetaryRuntime,
};
use rsc_p2p::{
    classify_ingress, DiscoveryConfig, GossipAcceptance, GossipTopic, Ingress, LocalPeerIdentity,
    NetworkConfig, NetworkEvent, NetworkHandle, RscNetwork,
};
use rsc_rpc::{
    decode_hex, encode_hex, merge_rpc_endpoints, normalize_rpc_url, AmmService, ChainService,
    ConsensusService, NodeService, RpcAccount, RpcAddLiquidityQuote, RpcAsset, RpcAssetBalance,
    SocialService,
    RpcBalance, RpcBlock, RpcConfig, RpcContext, RpcEndpoint, RpcFinality, RpcLpPosition,
    RpcNodeInfo, RpcNodeLink, RpcPool, RpcServer, RpcStatus, RpcSubmitResult, RpcSwapQuote,
    RpcTransaction, RpcValidator, RpcWalletCreated, ServiceError, ServiceFut, StateService,
    TransactionService,
};
use rsc_state::derive_account_id;
use rsc_state::{
    GenesisAccount as StateGenesisAccount, State, StateError, StateOperation, StateTransition,
};
use rsc_storage::{ColumnFamily, DatabaseConfig, RscDatabase, StorageBatch, StorageError};

mod account_tx;
mod contracts;
mod keeper;
mod mesh;
mod names;
mod social;

/// Tope de valor que `DatabaseConfig` exige para abrir. No entra en la identidad.
const MAX_VALUE_SIZE: usize = 8 * 1024 * 1024;

/// Segundos entre un bloque sellado y el siguiente. El bloque sale aunque no haya transacciones.
const BLOCK_INTERVAL_SECS: u64 = 4;

/// Clave de la `FinalityProof` en `ColumnFamily::Default`. La misma que usa el validador.
const FINALITY_KEY: &[u8] = b"finality";

/// Parámetros de red persistidos tras el génesis (`NetworkParameters` JSON).
const NETWORK_PARAMS_KEY: &[u8] = b"RSC/NETWORK/V1/PARAMETERS";

/// Runtime monetario persistido (`MonetaryRuntime` JSON).
const MONETARY_RUNTIME_KEY: &[u8] = b"RSC/MONETARY/V1/RUNTIME";

/// Alta de cuenta firmada, pendiente de entrar en el próximo bloque.
#[derive(Clone)]
struct WalletOpening {
    public_key: [u8; 32],
    raw: Vec<u8>,
}

#[derive(Debug)]
struct Config {
    data_dir: String,
    network_id: String,
    chain_id: u32,
    genesis: Option<String>,
    /// Token admin AMM (testnet). Flag `--amm-admin-token` o env `AMM_ADMIN_TOKEN`.
    /// No activar en un RPC público de mainnet.
    amm_admin_token: Option<String>,
    /// `--rpc-bind` o `RSC_RPC_BIND`. Default `127.0.0.1:8545`.
    rpc_bind: SocketAddr,
    /// `--rpc-cors <origin>`, repetible. Vacío desactiva CORS.
    rpc_cors: Vec<String>,
    /// URL pública de este nodo (`--rpc-public-url` / `RSC_RPC_PUBLIC_URL`).
    /// Se anuncia en el registro interno. `rsc_getRpcEndpoints` no publica URLs.
    rpc_public_url: Option<String>,
    /// Semillas RPC (`--rpc-seed` repetible / `RSC_RPC_SEEDS` CSV / `rpc-seeds.json`).
    rpc_seeds: Vec<String>,
    /// Nodos ya conocidos (`--peer` repetible). No es un registro central.
    p2p_peers: Vec<String>,
    /// `--listen`. Vacío usa el puerto por defecto.
    p2p_listen: Option<String>,
    /// `--registry-url`. `None` usa `RSC_REGISTRY_URL` o el registro local.
    registry_url: Option<String>,
    /// Arranque sin flags: red pública, génesis embebido y wallet de esta máquina.
    join_public: bool,
}

const PUBLIC_HOST: &str = "137.184.37.72";
const PUBLIC_RPC: &str = "http://137.184.37.72/rpc";
const PUBLIC_ORIGIN: &str = "http://137.184.37.72";
const PUBLIC_PEER_URL: &str = "http://137.184.37.72/peer";
const EMBEDDED_GENESIS: &str = include_str!("../../../deploy/public-rpc/var/genesis.json");

fn main() -> ExitCode {
    arm_network_keeper();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            pause_if_console();
            ExitCode::from(1)
        }
    }
}

/// `rsc-nodo-red`, `rsc-nodo-red-mobile` y `librsc_nodo_red` son el mismo
/// programa con otro nombre: copia la cadena, liga la wallet y sella cuando
/// el productor público lleva un rato callado.
fn arm_network_keeper() {
    let Ok(path) = std::env::current_exe() else {
        return;
    };
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let name = stem.to_ascii_lowercase();
    if name == "rsc-nodo-red" || name == "rsc-nodo-red-mobile" || name == "librsc_nodo_red" {
        std::env::set_var("RSC_KEEP_NETWORK", "1");
    }
}

fn pause_if_console() {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        eprintln!();
        eprintln!("Presiona Enter para cerrar.");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
}

fn run() -> Result<(), String> {
    let mut config = parse_args(env::args().skip(1))?;
    if config.join_public {
        eprintln!("buscando el primer nodo en {PUBLIC_PEER_URL}");
        prepare_public_join(&mut config)?;
    }
    let db = Arc::new(open_database(&config).map_err(|err| err.to_string())?);
    let (mut state, mut store) = share_database(db).map_err(|err| err.to_string())?;
    if keeper::enabled() && config.join_public && keeper::is_own_fork(&store, &config.data_dir) {
        eprintln!("esta base tenía una cadena propia; se aparta y se copia la pública");
        drop(state);
        drop(store);
        keeper::set_aside_fork(&config.data_dir)?;
        let db = Arc::new(open_database(&config).map_err(|err| err.to_string())?);
        (state, store) = share_database(db).map_err(|err| err.to_string())?;
    }
    ensure_tip(&state, &store, &config)?;
    store.backfill_heights().map_err(|err| err.to_string())?;
    ensure_usdt_pool(&store, &config)?;
    ensure_pay_assets(&store)?;
    if !keeper::enabled() {
        persist_pay_issuer(&store, &config.data_dir)?;
    }
    eprintln!("leyendo la cadena");
    rebuild_ledger(&store)?;
    eprintln!("cadena leída");
    let (pool, execution) = open_pool(&store)?;
    let consensus = open_observer(&store, &config)?;
    let consensus = match consensus {
        Some(engine) => Some(engine),
        None if std::env::var("RSC_BLOCK_PRODUCER").ok().as_deref() == Some("1") => {
            match open_producer_engine(&store, &config.data_dir) {
                Ok(engine) => Some(engine),
                Err(err) => {
                    eprintln!("validador: {err}");
                    None
                }
            }
        }
        None => None,
    };
    note_local_chain(&store, consensus.is_some())?;
    let _ = execution;
    serve_rpc(&config, state, store, consensus, pool)
}

fn ensure_tip(state: &State, store: &RocksDbChainStore, config: &Config) -> Result<(), String> {
    if store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let path = config.genesis.as_deref().ok_or("falta genesis")?;
    let text = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
    let genesis: Genesis = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    genesis.validate().map_err(|err| err.to_string())?;
    if genesis.chain_id.0 != config.chain_id {
        return Err("chain-id del genesis distinto".into());
    }
    let mut accounts = Vec::with_capacity(genesis.initial_accounts.len());
    for account in &genesis.initial_accounts {
        let staged = StateGenesisAccount::new(account.owner_key_id, account.native_balance);
        let derived = AccountId::from(staged.account_id());
        if derived != account.account_id {
            return Err("genesis account id distinto".into());
        }
        accounts.push(staged);
    }
    state
        .initialize_genesis(&accounts, u64::from(genesis.version))
        .map_err(|err| err.to_string())?;
    apply_amm_genesis(store.database(), &genesis)?;

    let fee_pool_key = protocol_fee_pool_key_id();
    let fee_pool_state = derive_account_id(&fee_pool_key);
    let mut version = u64::from(genesis.version);
    if state
        .get_account(&fee_pool_state)
        .map_err(|err| err.to_string())?
        .is_none()
    {
        let root = state.state_root().map_err(|err| err.to_string())?;
        let mut transition = StateTransition::new(root, version);
        transition.push(StateOperation::CreateAccount {
            owner_key_id: fee_pool_key,
        });
        version = version.checked_add(1).ok_or("versión de estado agotada")?;
        state
            .apply_transition(&transition, version)
            .map_err(|err| err.to_string())?;
    }

    persist_network_parameters(store.database().as_ref(), &genesis.parameters)?;
    let mut monetary = MonetaryRuntime::v1();
    let allocations: Vec<(EmissionCategory, rsc_core::Amount)> = genesis
        .initial_accounts
        .iter()
        .map(|account| {
            (
                emission_category(account.allocation),
                rsc_core::Amount(account.native_balance),
            )
        })
        .collect();
    monetary
        .bootstrap_from_allocations(&allocations)
        .map_err(|err| err.to_string())?;
    persist_monetary_runtime(store.database().as_ref(), &monetary)?;

    let root = state.state_root().map_err(|err| err.to_string())?;
    let mut block = Block {
        header: BlockHeader {
            version: genesis.version,
            chain_id: genesis.chain_id,
            height: BlockHeight::GENESIS,
            previous_block_hash: BlockHash::ZERO,
            timestamp: Timestamp::from_secs(genesis.timestamp),
            transactions_root: Hash::ZERO,
            state_root: Hash(*root.as_bytes()),
            proposer: AccountId::ZERO,
        },
        transactions: Vec::new(),
    };
    block.header.transactions_root = block.compute_transaction_root();
    let limits = genesis.parameters;
    validate_block(
        &block,
        &ChainValidationContext {
            expected_chain_id: genesis.chain_id,
            expected_protocol_version: genesis.version,
            max_block_size: limits.max_block_size as usize,
            max_transactions_per_block: limits.max_transactions_per_block as usize,
            parent: None,
        },
    )
    .map_err(|err| err.to_string())?;
    store.put_block(&block).map_err(|err| err.to_string())?;
    let hash = block.block_hash().map_err(|err| err.to_string())?;
    store
        .set_canonical_tip(&hash)
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn emission_category(allocation: GenesisAllocationCategory) -> EmissionCategory {
    match allocation {
        GenesisAllocationCategory::Mining => EmissionCategory::Mining,
        GenesisAllocationCategory::Validators => EmissionCategory::Validators,
        GenesisAllocationCategory::Community => EmissionCategory::Community,
        GenesisAllocationCategory::Treasury => EmissionCategory::Treasury,
        GenesisAllocationCategory::HolderRewards => EmissionCategory::HolderRewards,
        GenesisAllocationCategory::OperatorRewards => EmissionCategory::OperatorRewards,
    }
}

/// Registra activos AMM, fondea saldos, fija governors y policy solo en génesis.
///
/// En restart `AmmStore` / `AssetLedger` ya traen los bytes; `ensure_tip` no
/// vuelve a entrar aquí porque el tip canónico ya existe.
fn apply_amm_genesis(db: Arc<RscDatabase>, genesis: &Genesis) -> Result<(), String> {
    let needs_amm = !genesis.amm_assets.is_empty()
        || !genesis.amm_balances.is_empty()
        || !genesis.amm_governors.is_empty()
        || !genesis.amm_permissionless_creation;
    if !needs_amm {
        return Ok(());
    }
    let state = State::open(Arc::clone(&db)).map_err(|err| err.to_string())?;
    let runtime = AmmRuntime::new(db, state);
    for asset in &genesis.amm_assets {
        runtime
            .register_asset(
                rsc_amm::AssetId(asset.asset_id),
                asset.decimals,
                &asset.symbol,
            )
            .map_err(|err| err.to_string())?;
    }
    for balance in &genesis.amm_balances {
        runtime
            .credit_asset(
                balance.account_id,
                rsc_amm::AssetId(balance.asset_id),
                rsc_core::Amount(balance.amount),
            )
            .map_err(|err| err.to_string())?;
    }
    runtime
        .set_policy(rsc_amm::PoolPolicy {
            permissionless_creation: genesis.amm_permissionless_creation,
            min_liquidity: rsc_amm::DEFAULT_MIN_LIQUIDITY,
        })
        .map_err(|err| err.to_string())?;
    if !genesis.amm_governors.is_empty() {
        runtime
            .set_governors(genesis.amm_governors.clone())
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// 1 REESK de inventario contra 1 USDT de colateral. El precio de apertura es 1.
const COLLATERAL_REESK: u128 = 1_000_000_000_000_000_000;
/// 1 USDT, con 6 decimales.
const COLLATERAL_USDT: u128 = 1_000_000;

/// Registra REESK y USDT y abre el pool si todavía no existe.
///
/// El génesis ya sellado no se reescribe. El colateral USDT vive en el ledger
/// del swap, no en el saldo nativo de la cuenta.
fn ensure_usdt_pool(store: &RocksDbChainStore, config: &Config) -> Result<(), String> {
    let Some(genesis) = load_optional_genesis(config) else {
        return Ok(());
    };
    let Some(account) = genesis.initial_accounts.first().map(|item| item.account_id) else {
        return Ok(());
    };
    let db = store.database();
    let state = State::open(Arc::clone(&db)).map_err(|err| err.to_string())?;
    let runtime = AmmRuntime::new(Arc::clone(&db), state);
    let reesk = rsc_amm::AssetId(rsc_genesis::typed_native_asset_id());
    let usdt = rsc_amm::AssetId(rsc_genesis::usdt_asset_id());
    let fee = rsc_amm::FeeBps::new(rsc_amm::DEFAULT_SWAP_FEE_BPS).map_err(|err| err.to_string())?;
    if runtime
        .load_store()
        .map_err(|err| err.to_string())?
        .pools
        .pool_exists(reesk, usdt, fee)
    {
        return Ok(());
    }
    register_swap_asset(&runtime, reesk, 18, "REESK")?;
    register_swap_asset(&runtime, usdt, 6, "USDT")?;
    let mut governors = runtime
        .load_store()
        .map_err(|err| err.to_string())?
        .governors;
    if !governors.contains(&account) {
        governors.push(account);
        runtime
            .set_governors(governors)
            .map_err(|err| err.to_string())?;
    }
    runtime
        .credit_asset(account, reesk, rsc_core::Amount(COLLATERAL_REESK))
        .map_err(|err| err.to_string())?;
    runtime
        .credit_asset(account, usdt, rsc_core::Amount(COLLATERAL_USDT))
        .map_err(|err| err.to_string())?;
    runtime
        .open_collateral_pool(
            account,
            reesk,
            usdt,
            rsc_core::Amount(COLLATERAL_REESK),
            rsc_core::Amount(COLLATERAL_USDT),
        )
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// Guarda la cuenta del operador. Las emisiones en bloque solo las firma esa cuenta.
fn persist_pay_issuer(store: &RocksDbChainStore, data_dir: &str) -> Result<(), String> {
    let Some(proof) = load_operator(&operator_path(data_dir))? else {
        return Ok(());
    };
    store
        .database()
        .put(
            ColumnFamily::Default,
            b"pay-issuer",
            &proof.account_id(),
        )
        .map_err(|err| err.to_string())
}

/// Registra las monedas de Reeskova Pay (BRL, USD, USDC, BTC) si todavía no están.
///
/// Solo registra el activo: no emite saldo. Los saldos entran por transacciones firmadas.
fn ensure_pay_assets(store: &RocksDbChainStore) -> Result<(), String> {
    let db = store.database();
    let state = State::open(Arc::clone(&db)).map_err(|err| err.to_string())?;
    let runtime = AmmRuntime::new(db, state);
    for (symbol, decimals) in rsc_genesis::PAY_ASSETS {
        let asset = rsc_amm::AssetId(rsc_genesis::pay_asset_id(symbol));
        register_swap_asset(&runtime, asset, decimals, symbol)?;
    }
    Ok(())
}

fn register_swap_asset(
    runtime: &AmmRuntime,
    asset: rsc_amm::AssetId,
    decimals: u8,
    symbol: &str,
) -> Result<(), String> {
    let ledger = runtime.load_assets().map_err(|err| err.to_string())?;
    if ledger.is_registered(&rsc_amm::native::assets_asset_id(asset)) {
        return Ok(());
    }
    runtime
        .register_asset(asset, decimals, symbol)
        .map_err(|err| err.to_string())
}

fn persist_network_parameters(db: &RscDatabase, params: &NetworkParameters) -> Result<(), String> {
    let bytes = serde_json::to_vec(params).map_err(|err| err.to_string())?;
    db.put(ColumnFamily::Default, NETWORK_PARAMS_KEY, &bytes)
        .map_err(|err| err.to_string())
}

fn load_network_parameters(db: &RscDatabase) -> Result<NetworkParameters, String> {
    let bytes = db
        .get(ColumnFamily::Default, NETWORK_PARAMS_KEY)
        .map_err(|err| err.to_string())?
        .ok_or("faltan parámetros de red")?;
    serde_json::from_slice(bytes.as_bytes()).map_err(|err| err.to_string())
}

fn persist_monetary_runtime(db: &RscDatabase, runtime: &MonetaryRuntime) -> Result<(), String> {
    let bytes = serde_json::to_vec(runtime).map_err(|err| err.to_string())?;
    db.put(ColumnFamily::Default, MONETARY_RUNTIME_KEY, &bytes)
        .map_err(|err| err.to_string())
}

fn load_monetary_runtime(db: &RscDatabase) -> Result<MonetaryRuntime, String> {
    let bytes = db
        .get(ColumnFamily::Default, MONETARY_RUNTIME_KEY)
        .map_err(|err| err.to_string())?
        .ok_or("falta runtime monetario")?;
    serde_json::from_slice(bytes.as_bytes()).map_err(|err| err.to_string())
}

fn push_transfer_operation(
    transition: &mut StateTransition,
    sender: AccountId,
    recipient: AccountId,
    amount: u128,
    nonce: u64,
    minimum_fee: u128,
) -> Result<Option<rsc_monetary::ProtocolFeePlan>, String> {
    let plan = MonetaryRuntime::plan_minimum_fee(minimum_fee).map_err(|err| err.to_string())?;
    match plan {
        None => {
            transition.push(StateOperation::Transfer {
                from: sender.into(),
                to: recipient.into(),
                amount,
                expected_nonce: nonce,
            });
            Ok(None)
        }
        Some(plan) => {
            transition.push(StateOperation::TransferWithFee {
                from: sender.into(),
                to: recipient.into(),
                amount,
                validator_fee: plan.validator_fee.0,
                burn_fee: plan.burn_fee.0,
                fee_pool: derive_account_id(&protocol_fee_pool_key_id()),
                expected_nonce: nonce,
            });
            Ok(Some(plan))
        }
    }
}

struct ChainAdmission {
    state: State,
    db: Arc<RscDatabase>,
    minimum_fee: u128,
}

impl MempoolValidator for ChainAdmission {
    fn validate(
        &self,
        raw_transaction: &[u8],
    ) -> Result<MempoolTransaction, MempoolValidationError> {
        let transaction = Transaction::from_canonical_bytes(raw_transaction)
            .map_err(|_| MempoolValidationError::InvalidTransaction)?;
        // La red solo admite v2: lleva la clave pública y se puede comprobar la firma.
        // v1 no trae clave; aceptarla dejaría gastar la cuenta de cualquiera.
        if transaction.version != TRANSACTION_VERSION_V2 {
            return Err(MempoolValidationError::ValidationFailed);
        }
        match &transaction.payload {
            TransactionPayload::Transfer { amount, .. } if *amount == 0 => {
                return Err(MempoolValidationError::ValidationFailed);
            }
            TransactionPayload::Amm { instruction } if instruction.is_empty() => {
                return Err(MempoolValidationError::ValidationFailed);
            }
            _ => {}
        }
        let sender = rsc_state::AccountId::from(transaction.sender);
        let account = match self.state.get_account(&sender) {
            Ok(Some(account)) => account,
            Ok(None) => return Err(MempoolValidationError::ValidationFailed),
            Err(_) => return Err(MempoolValidationError::ValidationUnavailable),
        };
        // La clave del cable tiene que ser la dueña de la cuenta y la firma tiene que cubrir
        // el cuerpo. Sin esto cualquiera podría firmar en nombre de otra cuenta.
        let verified = Transaction::from_verified_wire(raw_transaction, &account.owner_key_id())
            .map_err(|_| MempoolValidationError::ValidationFailed)?;
        if verified != transaction {
            return Err(MempoolValidationError::ValidationFailed);
        }
        if let TransactionPayload::IssueAsset {
            asset,
            recipient,
            amount,
            reference,
        } = &transaction.payload
        {
            let issuer = self
                .db
                .get(ColumnFamily::Default, b"pay-issuer")
                .map_err(|_| MempoolValidationError::ValidationUnavailable)?;
            let Some(issuer) = issuer else {
                return Err(MempoolValidationError::ValidationFailed);
            };
            if issuer.as_bytes() != transaction.sender.0 {
                return Err(MempoolValidationError::ValidationFailed);
            }
            let recipient_id = rsc_state::AccountId::from(*recipient);
            if self
                .state
                .get_account(&recipient_id)
                .map_err(|_| MempoolValidationError::ValidationUnavailable)?
                .is_none()
            {
                return Err(MempoolValidationError::ValidationFailed);
            }
            let assets = rsc_assets::AssetLedger::load(&self.db)
                .map_err(|_| MempoolValidationError::ValidationUnavailable)?;
            if !assets.is_registered(&rsc_assets::AssetId(Hash(*asset)))
                || pay_reference_used(&self.db, reference)?
            {
                return Err(MempoolValidationError::ValidationFailed);
            }
            let _ = amount;
        }
        if let TransactionPayload::RedeemAsset {
            asset,
            amount,
            reference,
        } = &transaction.payload
        {
            let assets = rsc_assets::AssetLedger::load(&self.db)
                .map_err(|_| MempoolValidationError::ValidationUnavailable)?;
            let asset_id = rsc_assets::AssetId(Hash(*asset));
            if !assets.is_registered(&asset_id)
                || assets.balance_of(&transaction.sender, &asset_id).0 < *amount
                || pay_reference_used(&self.db, reference)?
            {
                return Err(MempoolValidationError::ValidationFailed);
            }
        }
        if let TransactionPayload::TransferAsset { asset, amount, .. } = &transaction.payload {
            let assets = rsc_assets::AssetLedger::load(&self.db)
                .map_err(|_| MempoolValidationError::ValidationUnavailable)?;
            let asset_id = rsc_assets::AssetId(Hash(*asset));
            if !assets.is_registered(&asset_id)
                || assets.balance_of(&transaction.sender, &asset_id).0 < *amount
            {
                return Err(MempoolValidationError::ValidationFailed);
            }
        }
        if let TransactionPayload::Transfer { amount, .. } = &transaction.payload {
            let debit = amount
                .checked_add(self.minimum_fee)
                .ok_or(MempoolValidationError::ValidationFailed)?;
            if account.native_balance() < debit {
                return Err(MempoolValidationError::ValidationFailed);
            }
        }
        if let TransactionPayload::Contract { call } = &transaction.payload {
            Transaction::from_verified_wire(raw_transaction, &account.owner_key_id())
                .map_err(|_| MempoolValidationError::ValidationFailed)?;
            let debit = contracts::admission_debit(call, self.minimum_fee)
                .ok_or(MempoolValidationError::ValidationFailed)?;
            if account.native_balance() < debit {
                return Err(MempoolValidationError::ValidationFailed);
            }
        }
        let id = transaction.id();
        Ok(MempoolTransaction {
            hash: rsc_core::TransactionId(Hash(*id.0.as_bytes())),
            sender: transaction.sender,
            nonce: Nonce(transaction.nonce),
            raw_transaction: raw_transaction.to_vec(),
            received_at: Instant::now(),
        })
    }
}

impl PendingNonceProvider for ChainAdmission {
    fn current_nonce(&self, sender: &AccountId) -> Result<Nonce, NonceLookupError> {
        match self.state.get_account(&rsc_state::AccountId::from(*sender)) {
            Ok(Some(account)) => Ok(Nonce(account.nonce())),
            Ok(None) | Err(_) => Err(NonceLookupError::Unavailable),
        }
    }
}

fn open_pool(store: &RocksDbChainStore) -> Result<(Arc<Mempool>, ExecutionEngine), String> {
    let minimum_fee = load_network_parameters(store.database().as_ref())
        .map(|params| params.minimum_fee)
        .unwrap_or(0);
    let admission = Arc::new(ChainAdmission {
        state: State::open(store.database()).map_err(|err| err.to_string())?,
        db: store.database(),
        minimum_fee,
    });
    let pool = Arc::new(Mempool::new(
        MempoolConfig::default(),
        Arc::clone(&admission) as Arc<dyn MempoolValidator>,
        admission,
    ));
    let execution =
        ExecutionEngine::new(ExecutionConfig::default()).map_err(|err| err.to_string())?;
    Ok((pool, execution))
}

fn open_observer(
    store: &RocksDbChainStore,
    config: &Config,
) -> Result<Option<ConsensusEngine>, String> {
    let Some(path) = config.genesis.as_deref() else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
    let genesis: Genesis = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    genesis.validate().map_err(|err| err.to_string())?;
    if genesis.chain_id.0 != config.chain_id {
        return Err("chain-id del genesis distinto".into());
    }
    let set = genesis.validator_set().map_err(|err| err.to_string())?;
    if !set.validators.iter().any(|validator| validator.eligible) {
        return Ok(None);
    }
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let consensus_config = genesis
        .parameters
        .consensus_config()
        .map_err(|err| err.to_string())?;
    match ConsensusEngine::new(
        consensus_config,
        set,
        genesis.parameters.consensus_randomness_seed,
        AccountId::ZERO,
        block.header.height.0,
    ) {
        Ok(engine) => {
            if engine
                .state()
                .committee
                .members
                .iter()
                .any(|member| member.validator_id == AccountId::ZERO)
            {
                return Err(
                    "el observador coincide con un validador del génesis; no se abre el motor"
                        .into(),
                );
            }
            Ok(Some(engine))
        }
        Err(rsc_consensus::ConsensusError::EmptyCommittee) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn extension_warning(height: u64, committee: bool) -> Option<&'static str> {
    if height > 0 && !committee {
        Some(
            "cadena local por encima del génesis sin comité autorizado; no se extiende ni se borra",
        )
    } else {
        None
    }
}

fn note_local_chain(store: &RocksDbChainStore, committee: bool) -> Result<(), String> {
    if std::env::var("RSC_BLOCK_PRODUCER").ok().as_deref() == Some("1")
        || std::env::var("RSC_KEEP_NETWORK").ok().as_deref() == Some("1")
    {
        return Ok(());
    }
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    if let Some(warning) = extension_warning(block.header.height.0, committee) {
        eprintln!("{warning}");
    }
    Ok(())
}

#[cfg(test)]
fn node_bootstrap_signer() -> rsc_crypto::PrivateKey {
    rsc_crypto::PrivateKey::from_bytes(&[0u8; 32]).expect("32 bytes")
}

#[cfg(test)]
fn open_services(
    store: &RocksDbChainStore,
) -> Result<(Arc<Mempool>, ExecutionEngine, ConsensusEngine), String> {
    let (pool, execution) = open_pool(store)?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let signer = node_bootstrap_signer();
    let consensus = ConsensusEngine::new(
        ConsensusConfig {
            committee_size: 1,
            epoch_length: 1,
            min_validator_weight: 1,
            max_validator_weight: 1,
            min_validators_for_distributed: 1,
        },
        ValidatorSet {
            validators: vec![ValidatorRecord {
                id: AccountId::ZERO,
                owner_key_id: signer.key_id(),
                owner_public_key: signer.public_key(),
                voting_power: 1,
                participation_score: ParticipationScore(0),
                eligible: true,
            }],
            mode: NetworkMode::Bootstrap,
        },
        Hash::ZERO,
        AccountId::ZERO,
        block.header.height.0,
    )
    .map_err(|err| err.to_string())?;
    Ok((pool, execution, consensus))
}

#[cfg(test)]
fn prepare_ready(state: &State, pool: &Mempool) -> Result<(), String> {
    let Some(pending) = pool.ready_transactions(1).into_iter().next() else {
        return Ok(());
    };
    let transaction = Transaction::from_canonical_bytes(&pending.raw_transaction)
        .map_err(|err| err.to_string())?;
    let id = transaction.id();
    if pending.hash != rsc_core::TransactionId(Hash(*id.0.as_bytes())) {
        return Err("hash distinto".into());
    }
    let TransactionPayload::Transfer { recipient, amount } = transaction.payload else {
        return Err("payload distinto".into());
    };
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let mut transition = StateTransition::new(root, version);
    let _plan = push_transfer_operation(
        &mut transition,
        transaction.sender,
        recipient,
        amount,
        transaction.nonce,
        0,
    )?;
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let commitment = state
        .apply_transition(&transition, next)
        .map_err(|err| err.to_string())?;
    if commitment.previous_root() != root
        || commitment.previous_version() != version
        || commitment.new_version() != next
        || commitment.new_root() == root
    {
        return Err("transición distinta".into());
    }
    Ok(())
}

fn commit_ready(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    proposer: AccountId,
) -> Result<(), String> {
    commit_ready_with(state, store, pool, proposer, &[])
}

fn commit_ready_with(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    proposer: AccountId,
    social_wires: &[Vec<u8>],
) -> Result<(), String> {
    let Some(pending) = pool.ready_transactions(1).into_iter().next() else {
        return Ok(());
    };
    let transaction = Transaction::from_canonical_bytes(&pending.raw_transaction)
        .map_err(|err| err.to_string())?;
    let id = transaction.id();
    if pending.hash != rsc_core::TransactionId(Hash(*id.0.as_bytes())) {
        return Err("hash distinto".into());
    }
    if matches!(
        &transaction.payload,
        TransactionPayload::Amm { .. }
            | TransactionPayload::TransferAsset { .. }
            | TransactionPayload::IssueAsset { .. }
            | TransactionPayload::RedeemAsset { .. }
    ) {
        return commit_ready_amm(
            state,
            store,
            pool,
            &transaction,
            &pending.raw_transaction,
            proposer,
        );
    }
    if contracts::is_contract(&transaction) {
        return contracts::commit_ready_contract(
            state,
            store,
            pool,
            &transaction,
            &pending.raw_transaction,
            proposer,
            social_wires,
        );
    }
    let TransactionPayload::Transfer { recipient, amount } = transaction.payload.clone() else {
        return Err("payload distinto".into());
    };
    let minimum_fee = load_network_parameters(store.database().as_ref())
        .map(|params| params.minimum_fee)
        .unwrap_or(0);
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let mut transition = StateTransition::new(root, version);
    let fee_plan = push_transfer_operation(
        &mut transition,
        transaction.sender,
        recipient,
        amount,
        transaction.nonce,
        minimum_fee,
    )?;
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let mut batch = StorageBatch::new();
    let commitment = state
        .stage_transition(&mut batch, &transition, next)
        .map_err(|err| err.to_string())?;
    if commitment.previous_root() != root
        || commitment.previous_version() != version
        || commitment.new_version() != next
        || commitment.new_root() == root
    {
        return Err("transición distinta".into());
    }
    let mut transactions = vec![RawTransaction(pending.raw_transaction.clone())];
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
            state_root: Hash(*commitment.new_root().as_bytes()),
            proposer,
        },
        transactions,
    };
    keeper::attach_payouts(store, &mut batch, &mut block)?;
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
    let hash = store
        .stage_canonical(&mut batch, &block)
        .map_err(|err| err.to_string())?;
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(hash) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    if let Some(plan) = fee_plan {
        let mut monetary = load_monetary_runtime(store.database().as_ref())?;
        monetary
            .settle_protocol_fee(plan)
            .map_err(|err| err.to_string())?;
        persist_monetary_runtime(store.database().as_ref(), &monetary)?;
    }
    pool.remove_committed(&[pending.hash]);
    Ok(())
}

fn commit_ready_amm(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    transaction: &Transaction,
    raw_transaction: &[u8],
    proposer: AccountId,
) -> Result<(), String> {
    let id = transaction.id();
    let version = state.version().map_err(|err| err.to_string())?;
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let height = parent
        .header
        .height
        .checked_next()
        .map_err(|err| err.to_string())?;
    // Misma base que `state`; el stage usa un State hermano sobre el Arc compartido.
    let runtime = AmmRuntime::new(
        store.database(),
        State::open(store.database()).map_err(|err| err.to_string())?,
    );
    let mut batch = StorageBatch::new();
    let result = runtime
        .stage_transaction(
            &mut batch,
            transaction,
            BlockContext {
                height,
                new_state_version: next,
            },
        )
        .map_err(|err| err.to_string())?;
    let commitment = result.state_commitment;
    if commitment.previous_version() != version || commitment.new_version() != next {
        return Err("transición amm distinta".into());
    }
    // ConsumeNonce cambia la hoja de cuenta → raíz distinta.
    if commitment.new_root() == commitment.previous_root() {
        return Err("transición amm sin cambio de raíz".into());
    }
    let mut block = Block {
        header: BlockHeader {
            version: parent.header.version,
            chain_id: parent.header.chain_id,
            height,
            previous_block_hash: tip,
            timestamp: parent.header.timestamp,
            transactions_root: Hash::ZERO,
            state_root: Hash(*commitment.new_root().as_bytes()),
            proposer,
        },
        transactions: vec![RawTransaction(raw_transaction.to_vec())],
    };
    keeper::attach_payouts(store, &mut batch, &mut block)?;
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
    let hash = store
        .stage_canonical(&mut batch, &block)
        .map_err(|err| err.to_string())?;
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(hash) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    let pending_hash = rsc_core::TransactionId(Hash(*id.0.as_bytes()));
    pool.remove_committed(&[pending_hash]);
    Ok(())
}

/// Tope de altas pendientes. Cada una espera a un bloque; sin tope la cola crece sin límite.
const MAX_PENDING_OPENINGS: usize = 256;

fn opening_from_client(public_key: &str, signed_transaction: &str) -> Result<WalletOpening, ServiceError> {
    let key_bytes = decode_hex(public_key).map_err(|_| ServiceError::InvalidState)?;
    let public_key: [u8; 32] = key_bytes.try_into().map_err(|_| ServiceError::InvalidState)?;
    let raw = decode_hex(signed_transaction).map_err(|_| ServiceError::InvalidState)?;
    let public = rsc_crypto::PublicKey::from_bytes(&public_key).map_err(|_| ServiceError::InvalidState)?;
    let transaction =
        Transaction::from_canonical_bytes(&raw).map_err(|_| ServiceError::InvalidTransaction)?;
    transaction
        .validate(&public)
        .map_err(|_| ServiceError::InvalidTransaction)?;
    let TransactionPayload::CreateAccount { owner_key_id } = transaction.payload else {
        return Err(ServiceError::InvalidTransaction);
    };
    if owner_key_id != public.key_id() || transaction.nonce != 0 {
        return Err(ServiceError::InvalidTransaction);
    }
    let derived = rsc_state::derive_account_id(&owner_key_id);
    if transaction.sender.0 != *derived.as_bytes() {
        return Err(ServiceError::InvalidTransaction);
    }
    Ok(WalletOpening { public_key, raw })
}

fn queue_opening(
    queue: &Mutex<VecDeque<WalletOpening>>,
    opening: WalletOpening,
) -> Result<(), ServiceError> {
    let mut guard = queue.lock().map_err(|_| ServiceError::Internal)?;
    if guard.len() >= MAX_PENDING_OPENINGS {
        return Err(ServiceError::Unavailable);
    }
    guard.push_back(opening);
    Ok(())
}

fn created_wallet(opening: &WalletOpening) -> RpcWalletCreated {
    let public = rsc_crypto::PublicKey::from_bytes(&opening.public_key)
        .expect("opening_from_client already checked the key");
    let account = rsc_state::derive_account_id(&public.key_id());
    RpcWalletCreated {
        address: format!("rsc{}", encode_hex(account.as_bytes())),
        account_id: encode_hex(account.as_bytes()),
        public_key: encode_hex(&opening.public_key),
    }
}

fn password_error(err: names::PasswordError) -> ServiceError {
    match err {
        names::PasswordError::Busy => ServiceError::Unavailable,
        names::PasswordError::Rejected => ServiceError::InvalidState,
    }
}

fn creation_transaction(wallet: &rsc_wallet::Wallet) -> Result<WalletOpening, String> {
    let key = rsc_crypto::PrivateKey::from_bytes(&wallet.signing_key_bytes())
        .map_err(|err| err.to_string())?;
    let mut transaction = Transaction {
        version: TRANSACTION_VERSION_V1,
        sender: AccountId(*wallet.account_id()),
        nonce: 0,
        payload: TransactionPayload::CreateAccount {
            owner_key_id: wallet.key_id(),
        },
        signature: rsc_crypto::Signature::from_bytes(&[0u8; 64]).map_err(|err| err.to_string())?,
    };
    transaction.sign(&key).map_err(|err| err.to_string())?;
    Ok(WalletOpening {
        public_key: *wallet.public_key(),
        raw: transaction.canonical_bytes(),
    })
}

fn commit_created(
    state: &State,
    store: &RocksDbChainStore,
    opening: &WalletOpening,
    proposer: AccountId,
    name_wires: &[Vec<u8>],
) -> Result<(), String> {
    let public =
        rsc_crypto::PublicKey::from_bytes(&opening.public_key).map_err(|err| err.to_string())?;
    let transaction =
        Transaction::from_canonical_bytes(&opening.raw).map_err(|err| err.to_string())?;
    transaction
        .validate(&public)
        .map_err(|err| err.to_string())?;
    let TransactionPayload::CreateAccount { owner_key_id } = transaction.payload else {
        return Err("payload distinto".into());
    };
    if owner_key_id != public.key_id() {
        return Err("clave distinta".into());
    }
    let derived = rsc_state::derive_account_id(&owner_key_id);
    if transaction.sender.0 != *derived.as_bytes() || transaction.nonce != 0 {
        return Err("cuenta distinta".into());
    }
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let mut transition = StateTransition::new(root, version);
    transition.push(StateOperation::CreateAccount { owner_key_id });
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let mut batch = StorageBatch::new();
    let commitment = state
        .stage_transition(&mut batch, &transition, next)
        .map_err(|err| err.to_string())?;
    if commitment.previous_root() != root
        || commitment.previous_version() != version
        || commitment.new_version() != next
        || commitment.new_root() == root
    {
        return Err("transición distinta".into());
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
            state_root: Hash(*commitment.new_root().as_bytes()),
            proposer,
        },
        transactions: {
            let mut transactions = vec![RawTransaction(opening.raw.clone())];
            for wire in name_wires {
                transactions.push(RawTransaction(wire.clone()));
            }
            transactions
        },
    };
    keeper::attach_payouts(store, &mut batch, &mut block)?;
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
    let id = transaction.id();
    let mut ledger = rebuild_ledger(store)?;
    ledger.append(id).map_err(|err| err.to_string())?;
    let ledger_root = ledger.root();
    let hash = store
        .stage_canonical(&mut batch, &block)
        .map_err(|err| err.to_string())?;
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(hash) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    Ok(())
}

#[cfg(test)]
fn align_engine(
    state: &State,
    store: &RocksDbChainStore,
    consensus: &mut ConsensusEngine,
) -> Result<(), String> {
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let height = consensus.state().height;
    if block.header.height.0 != height {
        return Ok(());
    }
    let phase = consensus.state().phase;
    let view = consensus.state().view;
    let proposal = consensus.state().proposal;
    let locked = consensus.state().locked;
    if phase != ConsensusPhase::NewView || view != 0 || proposal.is_some() || locked.is_some() {
        return Err("fase distinta".into());
    }
    propose_tip(store, consensus)?;
    let prepare = cast_local_vote(store, consensus, VotePhase::Prepare)?;
    accept_prepare_quorum(consensus, &prepare)?;
    let precommit = cast_local_vote(store, consensus, VotePhase::PreCommit)?;
    accept_precommit_quorum(consensus, &precommit)?;
    let commit = cast_local_vote(store, consensus, VotePhase::Commit)?;
    let proof = accept_commit(consensus, &commit)?;
    apply_finalized(state, store, consensus, &proof)?;
    if store
        .get_block_by_height(BlockHeight(consensus.state().height))
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Err("bloque de más".into());
    }
    Ok(())
}

#[cfg(test)]
fn resume(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    consensus: &mut ConsensusEngine,
) -> Result<(), String> {
    propose_tip(store, consensus)?;
    let prepare = cast_local_vote(store, consensus, VotePhase::Prepare)?;
    accept_prepare_quorum(consensus, &prepare)?;
    let precommit = cast_local_vote(store, consensus, VotePhase::PreCommit)?;
    accept_precommit_quorum(consensus, &precommit)?;
    let commit = cast_local_vote(store, consensus, VotePhase::Commit)?;
    let proof = accept_commit(consensus, &commit)?;
    apply_finalized(state, store, consensus, &proof)?;
    commit_ready(state, store, pool, AccountId::ZERO)?;
    align_engine(state, store, consensus)?;
    Ok(())
}

const SECURITY_SEATS_KEY: &[u8] = b"RSC/MONETARY/V1/SEATS";

/// Lee `security-seats.json` del directorio de datos y lo deja en la base.
///
/// Cada entrada es un asiento que puede cobrar: `community` con una persona,
/// o `mobile` con cuatro. Estar en el archivo no paga solo: la liquidación
/// deja a quien además minó un bloque de ese día. Si el archivo no está, el
/// nodo parte de los miembros del comité y aplica la misma regla.
fn refresh_security_roster(store: &RocksDbChainStore, data_dir: &str) -> Result<(), String> {
    let path = std::path::Path::new(data_dir).join("security-seats.json");
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let seats: Vec<rsc_monetary::SecuritySeat> =
        serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let bytes = serde_json::to_vec(&seats).map_err(|err| err.to_string())?;
    store
        .database()
        .put(ColumnFamily::Default, SECURITY_SEATS_KEY, &bytes)
        .map_err(|err| err.to_string())
}

fn operator_path(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("operator.json")
}

fn load_operator(
    path: &std::path::Path,
) -> Result<Option<rsc_wallet::operator::OperatorProof>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let address = value
        .get("address")
        .and_then(|item| item.as_str())
        .ok_or("operator inválido")?;
    let public_key = value
        .get("public_key")
        .and_then(|item| item.as_str())
        .ok_or("operator inválido")?;
    let signature = value
        .get("signature")
        .and_then(|item| item.as_str())
        .ok_or("operator inválido")?;
    rsc_wallet::operator::OperatorProof::verify_hex(address, public_key, signature)
        .map(Some)
        .map_err(|err| err.to_string())
}

fn save_operator(
    path: &std::path::Path,
    proof: &rsc_wallet::operator::OperatorProof,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let value = serde_json::json!({
        "address": proof.address(),
        "account_id": proof.account_id_hex(),
        "public_key": proof.public_key_hex(),
        "signature": proof.signature_hex(),
    });
    let text = serde_json::to_string(&value).map_err(|err| err.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text).map_err(|err| err.to_string())?;
    std::fs::rename(&temporary, path).map_err(|err| err.to_string())
}

fn operator_seat(data_dir: &str) -> Result<Option<rsc_monetary::SecuritySeat>, String> {
    match load_operator(&operator_path(data_dir))? {
        Some(proof) => Ok(Some(rsc_monetary::SecuritySeat::community(AccountId(
            proof.account_id(),
        )))),
        None => Ok(None),
    }
}

fn offer_account(node: &NodeRpc, opening: WalletOpening) {
    if let Ok(mut queue) = node.wallets.lock() {
        queue.push_back(opening.clone());
    }
    if node.pool.insert(opening.raw.clone()).is_ok() {
        if let Ok(slot) = node.outbound.lock() {
            if let Some(handle) = slot.as_ref() {
                let _ = handle.publish(GossipTopic::Transactions, opening.raw);
            }
        }
    }
}

fn link_response(proof: Option<&rsc_wallet::operator::OperatorProof>, phrase: &str) -> RpcNodeLink {
    match proof {
        Some(proof) => RpcNodeLink {
            linked: true,
            address: proof.address().to_string(),
            account_id: proof.account_id_hex(),
            public_key: proof.public_key_hex(),
            signature: proof.signature_hex(),
            seed_phrase: phrase.to_string(),
        },
        None => RpcNodeLink {
            linked: false,
            address: String::new(),
            account_id: String::new(),
            public_key: String::new(),
            signature: String::new(),
            seed_phrase: String::new(),
        },
    }
}

fn load_security_roster(store: &RocksDbChainStore) -> Vec<rsc_monetary::SecuritySeat> {
    let Ok(Some(bytes)) = store
        .database()
        .get(ColumnFamily::Default, SECURITY_SEATS_KEY)
    else {
        return Vec::new();
    };
    serde_json::from_slice(bytes.as_bytes()).unwrap_or_default()
}

fn state_id(account: rsc_core::AccountId) -> Result<rsc_state::AccountId, String> {
    rsc_state::AccountId::from_bytes(&account.0).map_err(|err| err.to_string())
}

fn account_balance(state: &State, account: &rsc_state::AccountId) -> Result<u128, String> {
    Ok(state
        .get_account(account)
        .map_err(|err| err.to_string())?
        .map(|account| account.native_balance())
        .unwrap_or(0))
}

fn seat_is_payable(state: &State, seat: &rsc_monetary::SecuritySeat) -> bool {
    seat.accounts().iter().all(|account| {
        state_id(*account)
            .ok()
            .and_then(|id| state.get_account(&id).ok().flatten())
            .is_some()
    })
}

fn committee_seats(state: &State, consensus: &ConsensusEngine) -> Vec<rsc_monetary::SecuritySeat> {
    let mut seats = Vec::new();
    for member in &consensus.state().committee.members {
        if member.validator_id == rsc_core::AccountId::ZERO {
            continue;
        }
        let Ok(id) = state_id(member.validator_id) else {
            continue;
        };
        if state.get_account(&id).ok().flatten().is_none() {
            continue;
        }
        seats.push(rsc_monetary::SecuritySeat::community(member.validator_id));
    }
    seats
}

fn active_security_seats(
    state: &State,
    store: &RocksDbChainStore,
    consensus: &ConsensusEngine,
) -> Vec<rsc_monetary::SecuritySeat> {
    let roster: Vec<_> = load_security_roster(store)
        .into_iter()
        .filter(|seat| seat_is_payable(state, seat))
        .collect();
    let committee = committee_seats(state, consensus);
    if committee.is_empty() {
        roster
    } else if roster.is_empty() {
        committee
    } else {
        let ids: Vec<_> = committee.iter().flat_map(|seat| seat.accounts()).collect();
        let matched: Vec<_> = roster
            .iter()
            .filter(|seat| seat.accounts().iter().any(|account| ids.contains(account)))
            .cloned()
            .collect();
        if matched.is_empty() {
            committee
        } else {
            matched
        }
    }
}

fn block_miners(
    store: &RocksDbChainStore,
    genesis_timestamp: u64,
    settled_days: u64,
    through_day: u64,
) -> Result<Vec<AccountId>, String> {
    let mut miners = Vec::new();
    let Some(mut hash) = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
    else {
        return Ok(miners);
    };
    for _ in 0..1_000_000 {
        let block = store
            .get_block(&hash)
            .map_err(|err| err.to_string())?
            .ok_or("bloque ausente")?;
        let day = rsc_monetary::chain_day(genesis_timestamp, block.header.timestamp.0);
        if day > settled_days && day <= through_day && block.header.proposer != AccountId::ZERO {
            if !miners.contains(&block.header.proposer) {
                miners.push(block.header.proposer);
            }
        }
        if block.header.height.0 == 0 || day <= settled_days {
            break;
        }
        hash = block.header.previous_block_hash;
    }
    Ok(miners)
}

fn genesis_timestamp_of(store: &RocksDbChainStore, start: BlockHash) -> Result<u64, String> {
    if let Ok(Some(genesis)) = store.get_block_by_height(BlockHeight::GENESIS) {
        if let Ok(Some(block)) = store.get_block(&genesis) {
            return Ok(block.header.timestamp.0);
        }
    }
    let mut hash = start;
    for _ in 0..1_000_000 {
        let block = store
            .get_block(&hash)
            .map_err(|err| err.to_string())?
            .ok_or("bloque ausente")?;
        if block.header.height.0 == 0 {
            return Ok(block.header.timestamp.0);
        }
        hash = block.header.previous_block_hash;
    }
    Err("génesis no encontrado".into())
}

/// Liquida el subsidio de minería y el 70% de las comisiones del día.
///
/// Cobra quien minó un bloque de ese día y sigue ligado: su cuenta es el
/// `proposer` del bloque y está en el asiento o en `operator.json`. Cada
/// una de esas personas cobra lo mismo, 0,10 REESK al día hasta 900, y
/// después una parte de los 90 REESK del día. Un móvil 4/4 son cuatro
/// personas. Ligado sin bloque, o bloque sin wallet, no cobra. Sin gente,
/// el subsidio de ese día no se emite. Lo que no se puede entregar se
/// queda en la bóveda de seguridad, no en el fee pool.
fn settle_security(
    state: &State,
    store: &RocksDbChainStore,
    consensus: &ConsensusEngine,
    block_timestamp: u64,
    data_dir: &str,
) -> Result<(), String> {
    let mut runtime = match load_monetary_runtime(store.database().as_ref()) {
        Ok(runtime) => runtime,
        Err(_) => return Ok(()),
    };
    if !runtime.security_armed {
        let tip = store
            .get_canonical_tip()
            .map_err(|err| err.to_string())?
            .ok_or("falta tip")?;
        runtime
            .arm_security(genesis_timestamp_of(store, tip)?)
            .map_err(|err| err.to_string())?;
        let bytes = serde_json::to_vec(&runtime).map_err(|err| err.to_string())?;
        let db = store.database();
        let mut batch = StorageBatch::new();
        batch.put(ColumnFamily::Default, MONETARY_RUNTIME_KEY, &bytes);
        keeper::stage_payout(db.as_ref(), &mut batch, None, Some(&bytes))?;
        db.write(batch).map_err(|err| err.to_string())?;
    }
    let Some(day) = runtime.open_day(block_timestamp) else {
        return Ok(());
    };
    if day <= runtime.settled_days {
        return Ok(());
    }
    let miners = block_miners(store, runtime.genesis_timestamp, runtime.settled_days, day)?;
    let mut seats: Vec<_> = active_security_seats(state, store, consensus)
        .into_iter()
        .filter(|seat| {
            seat.accounts()
                .iter()
                .any(|account| miners.contains(account))
        })
        .collect();
    if let Some(seat) = operator_seat(data_dir)? {
        let accounts = seat.accounts();
        let mined = accounts.iter().any(|account| miners.contains(account));
        let present = seats.iter().any(|existing| {
            existing
                .accounts()
                .iter()
                .any(|known| accounts.contains(known))
        });
        if mined && !present && seat_is_payable(state, &seat) {
            seats.push(seat);
        }
    }
    let payees = u64::try_from(rsc_monetary::payee_accounts(&seats).len()).unwrap_or(0);
    let mint = runtime.subsidy_due(block_timestamp, payees);
    let fee_pool = derive_account_id(&protocol_fee_pool_key_id());
    let vault_key = security_vault_key_id();
    let vault = derive_account_id(&vault_key);
    let fee_balance = account_balance(state, &fee_pool)?;
    let vault_exists = state
        .get_account(&vault)
        .map_err(|err| err.to_string())?
        .is_some();
    let vault_balance = if vault_exists {
        account_balance(state, &vault)?
    } else {
        0
    };
    let pot = mint
        .checked_add(fee_balance)
        .and_then(|sum| sum.checked_add(vault_balance))
        .ok_or("premio de seguridad desborda")?;
    if pot == 0 {
        runtime
            .note_security_subsidy(day, 0)
            .map_err(|err| err.to_string())?;
        let bytes = serde_json::to_vec(&runtime).map_err(|err| err.to_string())?;
        let db = store.database();
        let mut batch = StorageBatch::new();
        batch.put(ColumnFamily::Default, MONETARY_RUNTIME_KEY, &bytes);
        keeper::stage_payout(db.as_ref(), &mut batch, None, Some(&bytes))?;
        return db.write(batch).map_err(|err| err.to_string());
    }
    let credits = rsc_monetary::split_security_pot(pot, &seats);
    let mut payouts = Vec::new();
    for (account, amount) in credits {
        let id = state_id(account)?;
        if state
            .get_account(&id)
            .map_err(|err| err.to_string())?
            .is_some()
        {
            payouts.push((id, amount));
        }
    }
    runtime
        .note_security_subsidy(day, mint)
        .map_err(|err| err.to_string())?;
    let runtime_bytes = serde_json::to_vec(&runtime).map_err(|err| err.to_string())?;
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let mut transition = StateTransition::new(root, version);
    if !vault_exists {
        transition.push(StateOperation::CreateAccount {
            owner_key_id: vault_key,
        });
    }
    let paid = keeper::PaidOut {
        create_vault: !vault_exists,
        fee_debit: fee_balance,
        vault_debit: vault_balance,
        mint,
        payouts: payouts.clone(),
    };
    transition.push(StateOperation::PaySecurity {
        fee_pool,
        fee_debit: fee_balance,
        vault,
        vault_debit: vault_balance,
        mint,
        payouts,
    });
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let mut batch = StorageBatch::new();
    keeper::stage_payout(
        store.database().as_ref(),
        &mut batch,
        Some(paid),
        Some(&runtime_bytes),
    )?;
    state
        .stage_transition(&mut batch, &transition, next)
        .map_err(|err| err.to_string())?;
    batch.put(ColumnFamily::Default, MONETARY_RUNTIME_KEY, &runtime_bytes);
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct MinerPaid {
    started: u64,
    paid: String,
}

/// Suma al saldo lo que el móvil ya muestra como recompensa y todavía no se abonó.
///
/// Solo lo hace el productor del droplet. Cada cuarto cobra la diferencia desde
/// la última vez, en la misma cuenta `rsc…` que firmó al minar.
fn credit_mobile_rewards(
    state: &State,
    store: &RocksDbChainStore,
    data_dir: &str,
) -> Result<(), String> {
    let path = mobile_state_path(data_dir);
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let nodes = rsc_mobile_node::MobileNodes::load_from_str("http://127.0.0.1:8545/rpc", &text)
        .map_err(|err| err.to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let started = nodes.export().started;
    let mut paid = read_mobile_paid(data_dir);
    let mut payouts = Vec::new();
    for (miner, session) in &started {
        let earned = nodes.reward_units(miner, now);
        if earned == 0 {
            continue;
        }
        let already = paid
            .get(miner)
            .filter(|row| row.started == *session)
            .and_then(|row| row.paid.parse::<u128>().ok())
            .unwrap_or(0);
        let delta = earned.saturating_sub(already);
        if delta == 0 {
            continue;
        }
        let Some(account) = miner_account(miner) else {
            continue;
        };
        if state
            .get_account(&account)
            .map_err(|err| err.to_string())?
            .is_none()
        {
            continue;
        }
        payouts.push((account, delta));
        paid.insert(
            miner.clone(),
            MinerPaid {
                started: *session,
                paid: earned.to_string(),
            },
        );
    }
    if payouts.is_empty() {
        return Ok(());
    }
    let mint = payouts
        .iter()
        .try_fold(0u128, |sum, (_, amount)| sum.checked_add(*amount))
        .ok_or("recompensa móvil desborda")?;
    apply_mobile_payout(state, store, mint, payouts)?;
    write_mobile_paid(data_dir, &paid)
}

fn mobile_state_path(data_dir: &str) -> PathBuf {
    if let Ok(path) = std::env::var("RSC_MOBILE_STATE") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from(data_dir).join("../mobile-state.json")
}

fn mobile_paid_path(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("mobile-paid.json")
}

fn read_mobile_paid(data_dir: &str) -> std::collections::BTreeMap<String, MinerPaid> {
    let Ok(text) = std::fs::read_to_string(mobile_paid_path(data_dir)) else {
        return std::collections::BTreeMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn write_mobile_paid(
    data_dir: &str,
    paid: &std::collections::BTreeMap<String, MinerPaid>,
) -> Result<(), String> {
    let path = mobile_paid_path(data_dir);
    let text = serde_json::to_string(paid).map_err(|err| err.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text).map_err(|err| err.to_string())?;
    match std::fs::rename(&temporary, &path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&path);
            std::fs::rename(&temporary, &path).map_err(|_| err.to_string())
        }
    }
}

fn miner_account(address: &str) -> Option<rsc_state::AccountId> {
    let hex = address.strip_prefix("rsc")?;
    if hex.len() != 64 || !hex.chars().all(|char| char.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    rsc_state::AccountId::from_bytes(&bytes).ok()
}

fn apply_mobile_payout(
    state: &State,
    store: &RocksDbChainStore,
    mint: u128,
    payouts: Vec<(rsc_state::AccountId, u128)>,
) -> Result<(), String> {
    let fee_pool = derive_account_id(&protocol_fee_pool_key_id());
    let vault_key = security_vault_key_id();
    let vault = derive_account_id(&vault_key);
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let mut transition = StateTransition::new(root, version);
    let create_vault = state
        .get_account(&vault)
        .map_err(|err| err.to_string())?
        .is_none();
    if create_vault {
        transition.push(StateOperation::CreateAccount {
            owner_key_id: vault_key,
        });
    }
    let paid = keeper::PaidOut {
        create_vault,
        fee_debit: 0,
        vault_debit: 0,
        mint,
        payouts: payouts.clone(),
    };
    transition.push(StateOperation::PaySecurity {
        fee_pool,
        fee_debit: 0,
        vault,
        vault_debit: 0,
        mint,
        payouts,
    });
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let mut batch = StorageBatch::new();
    keeper::stage_payout(store.database().as_ref(), &mut batch, Some(paid), None)?;
    state
        .stage_transition(&mut batch, &transition, next)
        .map_err(|err| err.to_string())?;
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())
}

/// Sella un bloque en las pruebas de laboratorio. El binario público no lo llama.
#[cfg(test)]
fn produce_block(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    consensus: &mut ConsensusEngine,
    wallets: &Mutex<VecDeque<WalletOpening>>,
) -> Result<u64, String> {
    let engine = consensus.state();
    if engine.phase != ConsensusPhase::NewView
        || engine.view != 0
        || engine.proposal.is_some()
        || engine.locked.is_some()
    {
        return Err("fase distinta".into());
    }
    let engine_height = engine.height;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let parent_height = parent.header.height.0;
    if parent_height + 1 == engine_height {
        let when = next_timestamp(parent.header.timestamp);
        settle_security(state, store, consensus, when.0, "")?;
        let opening = wallets
            .lock()
            .map_err(|err| err.to_string())?
            .front()
            .cloned();
        if let Some(opening) = opening {
            match commit_created(state, store, &opening, AccountId::ZERO, &[]) {
                Ok(()) => {
                    wallets.lock().map_err(|err| err.to_string())?.pop_front();
                }
                Err(err) if err.contains("account already exists") => {
                    wallets.lock().map_err(|err| err.to_string())?.pop_front();
                    seal_pending(state, store, pool, AccountId::ZERO)?;
                }
                Err(err) => return Err(err),
            }
        } else {
            seal_pending(state, store, pool, AccountId::ZERO)?;
        }
    } else if parent_height != engine_height {
        return Err("altura distinta".into());
    }
    let sealed_hash = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let sealed = store
        .get_block(&sealed_hash)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    if sealed.header.height.0 != engine_height {
        return Err("altura distinta".into());
    }
    align_engine(state, store, consensus)?;
    Ok(engine_height)
}

fn seal_pending(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    proposer: AccountId,
) -> Result<(), String> {
    seal_pending_with(state, store, pool, proposer, &[])
}

fn seal_pending_with(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    proposer: AccountId,
    social_wires: &[Vec<u8>],
) -> Result<(), String> {
    if pool.ready_transactions(1).is_empty() {
        seal_empty_with(state, store, proposer, social_wires)
    } else {
        commit_ready_with(state, store, pool, proposer, social_wires)
    }
}

fn seal_empty_with(
    state: &State,
    store: &RocksDbChainStore,
    proposer: AccountId,
    social_wires: &[Vec<u8>],
) -> Result<(), String> {
    let root = state.state_root().map_err(|err| err.to_string())?;
    let version = state.version().map_err(|err| err.to_string())?;
    let ledger_root = rebuild_ledger(store)?.root();
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let mut transactions = Vec::new();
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
            timestamp: next_timestamp(parent.header.timestamp),
            transactions_root: Hash::ZERO,
            state_root: Hash(*root.as_bytes()),
            proposer,
        },
        transactions,
    };
    let mut batch = StorageBatch::new();
    keeper::attach_payouts(store, &mut batch, &mut block)?;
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
    let hash = store
        .stage_canonical(&mut batch, &block)
        .map_err(|err| err.to_string())?;
    store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(hash) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != root
        || state.version().map_err(|err| err.to_string())? != version
    {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    Ok(())
}

fn settlement_engine(store: &RocksDbChainStore) -> Result<ConsensusEngine, String> {
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let signer = rsc_crypto::PrivateKey::from_bytes(&[0u8; 32]).map_err(|err| err.to_string())?;
    ConsensusEngine::new(
        ConsensusConfig {
            committee_size: 1,
            epoch_length: 1,
            min_validator_weight: 1,
            max_validator_weight: 1,
            min_validators_for_distributed: 1,
        },
        ValidatorSet {
            validators: vec![ValidatorRecord {
                id: AccountId::ZERO,
                owner_key_id: signer.key_id(),
                owner_public_key: signer.public_key(),
                voting_power: 1,
                participation_score: ParticipationScore(0),
                eligible: true,
            }],
            mode: NetworkMode::Bootstrap,
        },
        Hash::ZERO,
        AccountId::ZERO,
        block.header.height.0,
    )
    .map_err(|err| err.to_string())
}

fn validator_key_path(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("validator.key")
}

/// Escribe un secreto sin dejarlo a medias: temporal nuevo, `0600` en Unix, fsync, rename.
fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut name = path.file_name().ok_or("ruta sin nombre")?.to_os_string();
    name.push(".tmp");
    let temporary = path.with_file_name(name);
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|err| err.to_string())?;
    file.write_all(bytes).map_err(|err| err.to_string())?;
    file.sync_all().map_err(|err| err.to_string())?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|err| err.to_string())
}

/// Un secreto que otros usuarios del sistema pueden leer pasa a `0600`.
fn restrict_secret_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|err| err.to_string())?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|err| err.to_string())?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn load_or_create_validator_key(data_dir: &str) -> Result<rsc_crypto::PrivateKey, String> {
    let path = validator_key_path(data_dir);
    if path.exists() {
        restrict_secret_file(&path)?;
        let bytes = std::fs::read(&path).map_err(|err| err.to_string())?;
        return rsc_crypto::PrivateKey::from_bytes(&bytes).map_err(|err| err.to_string());
    }
    let key = rsc_crypto::PrivateKey::generate().map_err(|err| err.to_string())?;
    write_secret_file(&path, &key.to_bytes())?;
    Ok(key)
}

fn validator_account(key: &rsc_crypto::PrivateKey) -> AccountId {
    AccountId::from(derive_account_id(&key.key_id()))
}

fn open_producer_engine(
    store: &RocksDbChainStore,
    data_dir: &str,
) -> Result<ConsensusEngine, String> {
    let key = load_or_create_validator_key(data_dir)?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let height = block
        .header
        .height
        .0
        .checked_add(1)
        .ok_or("altura distinta")?;
    ConsensusEngine::new(
        ConsensusConfig {
            committee_size: 1,
            epoch_length: 1,
            min_validator_weight: 1,
            max_validator_weight: 1,
            min_validators_for_distributed: 1,
        },
        ValidatorSet {
            validators: vec![ValidatorRecord {
                id: validator_account(&key),
                owner_key_id: key.key_id(),
                owner_public_key: key.public_key(),
                voting_power: 1,
                participation_score: ParticipationScore(0),
                eligible: true,
            }],
            mode: NetworkMode::Bootstrap,
        },
        Hash::ZERO,
        validator_account(&key),
        height,
    )
    .map_err(|err| err.to_string())
}

fn certify_producer_tip(
    state: &State,
    store: &RocksDbChainStore,
    consensus: &mut ConsensusEngine,
    data_dir: &str,
) -> Result<(), String> {
    let key = load_or_create_validator_key(data_dir)?;
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    if block.header.height.0 != consensus.state().height
        || block.header.proposer != validator_account(&key)
    {
        return Ok(());
    }
    let engine = consensus.state();
    if engine.phase != ConsensusPhase::NewView
        || engine.view != 0
        || engine.proposal.is_some()
        || engine.locked.is_some()
    {
        return Ok(());
    }
    let event = consensus
        .receive_proposal(&block, None)
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::ProposalAccepted {
        return Err("propuesta no aceptada".into());
    }
    let prepare = consensus
        .create_vote(VotePhase::Prepare, &key)
        .map_err(|err| err.to_string())?;
    let event = consensus
        .receive_vote(prepare)
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::QuorumReached(VotePhase::Prepare) {
        return Err("quorum distinto".into());
    }
    let precommit = consensus
        .create_vote(VotePhase::PreCommit, &key)
        .map_err(|err| err.to_string())?;
    let event = consensus
        .receive_vote(precommit)
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::QuorumReached(VotePhase::PreCommit) {
        return Err("quorum distinto".into());
    }
    let commit = consensus
        .create_vote(VotePhase::Commit, &key)
        .map_err(|err| err.to_string())?;
    let event = consensus
        .receive_vote(commit)
        .map_err(|err| err.to_string())?;
    let ConsensusEvent::BlockFinalized(proof) = event else {
        return Err("finality distinta".into());
    };
    rsc_consensus::verify_commit_chain(&proof, &consensus.state().committee)
        .map_err(|err| err.to_string())?;
    apply_finalized(state, store, consensus, &proof)
}

/// Sella un bloque y liquida el día. Hace falta la wallet de `operator.json`.
/// El proposer del bloque es la clave de `validator.key`, que también firma la finalidad.
fn seal_social(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    proposer: AccountId,
    social: &social::SocialBook,
    names: &names::NameBook,
) -> Result<(), String> {
    let mut queued = social.queued_wires();
    let name_wires = names.queued_wires();
    queued.extend(name_wires.iter().cloned());
    seal_pending_with(state, store, pool, proposer, &queued)?;
    if queued.is_empty() {
        return Ok(());
    }
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let included: Vec<Vec<u8>> = queued
        .into_iter()
        .filter(|wire| block.transactions.iter().any(|raw| raw.0 == *wire))
        .collect();
    let social_included: Vec<Vec<u8>> = included
        .iter()
        .filter(|wire| rsc_ledger::is_social_envelope(wire))
        .cloned()
        .collect();
    if !social_included.is_empty() {
        social.mark_anchored(&social_included, &encode_hex(&tip.0 .0), block.header.height.0);
    }
    let names_included: Vec<Vec<u8>> = included
        .into_iter()
        .filter(|wire| rsc_ledger::is_wallet_name_envelope(wire))
        .collect();
    if !names_included.is_empty() {
        names.mark_anchored(&names_included);
    }
    Ok(())
}

fn extend_linked_chain(
    state: &State,
    store: &RocksDbChainStore,
    pool: &Mempool,
    wallets: &Mutex<VecDeque<WalletOpening>>,
    data_dir: &str,
    social: &social::SocialBook,
    names: &names::NameBook,
) -> Result<(), String> {
    let Some(seat) = operator_seat(data_dir)? else {
        return Ok(());
    };
    let proposer = match load_or_create_validator_key(data_dir) {
        Ok(key) => validator_account(&key),
        Err(_) => seat.accounts().into_iter().next().unwrap_or(AccountId::ZERO),
    };
    if proposer == AccountId::ZERO {
        return Ok(());
    }
    // La liquidación va antes del sello: así viaja dentro del bloque y el
    // estado queda igual a la raíz del tip.
    let engine = settlement_engine(store)?;
    let parent = tip_block(store).map_err(|_| "falta tip")?;
    let when = next_timestamp(parent.header.timestamp);
    settle_security(state, store, &engine, when.0, data_dir)?;
    let opening = wallets
        .lock()
        .map_err(|err| err.to_string())?
        .front()
        .cloned();
    if let Some(opening) = opening {
        let name_wires = names.queued_wires();
        match commit_created(state, store, &opening, proposer, &name_wires) {
            Ok(()) => {
                wallets.lock().map_err(|err| err.to_string())?.pop_front();
                names.mark_anchored(&name_wires);
            }
            Err(err) if err.contains("account already exists") => {
                wallets.lock().map_err(|err| err.to_string())?.pop_front();
                seal_social(state, store, pool, proposer, social, names)?;
            }
            Err(err) => return Err(err),
        }
    } else {
        seal_social(state, store, pool, proposer, social, names)?;
    }
    Ok(())
}

fn next_timestamp(parent: Timestamp) -> Timestamp {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(parent.0);
    Timestamp(now.max(parent.0))
}

#[cfg(test)]
fn propose_tip(store: &RocksDbChainStore, consensus: &mut ConsensusEngine) -> Result<(), String> {
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let event = consensus
        .receive_proposal(&block, None)
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::ProposalAccepted {
        return Err("propuesta no aceptada".into());
    }
    Ok(())
}

#[cfg(test)]
fn cast_local_vote(
    store: &RocksDbChainStore,
    consensus: &mut ConsensusEngine,
    phase: VotePhase,
) -> Result<Vote, String> {
    let expected = match phase {
        VotePhase::Prepare => ConsensusPhase::Propose,
        VotePhase::PreCommit => ConsensusPhase::Prepare,
        VotePhase::Commit => ConsensusPhase::PreCommit,
    };
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let vote = consensus
        .create_vote(phase, &node_bootstrap_signer())
        .map_err(|err| err.to_string())?;
    let state = consensus.state();
    let lock_ok = match phase {
        VotePhase::Commit => state.locked == Some(tip),
        VotePhase::Prepare | VotePhase::PreCommit => state.locked.is_none(),
    };
    if vote.block_hash != tip
        || state.proposal != Some(tip)
        || vote.epoch != state.epoch
        || vote.height != state.height
        || vote.view != state.view
        || vote.phase != phase
        || state.phase != expected
        || !lock_ok
    {
        return Err("voto distinto".into());
    }
    verify_vote_signature(&vote)?;
    Ok(vote)
}

#[cfg(test)]
fn verify_vote_signature(vote: &Vote) -> Result<(), String> {
    if vote.validator != AccountId::ZERO {
        return Err("invalid signature".into());
    }
    let key = node_bootstrap_signer();
    let signature =
        rsc_crypto::Signature::from_bytes(&vote.signature.0).map_err(|err| err.to_string())?;
    rsc_crypto::verify(
        &key.public_key(),
        rsc_crypto::CryptoDomain::ConsensusVote,
        &rsc_consensus::finality::vote_bytes(vote),
        &signature,
    )
    .map_err(|err| err.to_string())
}

#[cfg(test)]
fn accept_prepare_quorum(
    consensus: &mut ConsensusEngine,
    vote: &Vote,
) -> Result<QuorumCertificate, String> {
    let event = consensus
        .receive_vote(vote.clone())
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::QuorumReached(VotePhase::Prepare) {
        return Err("quorum distinto".into());
    }
    {
        let state = consensus.state();
        if state.phase != ConsensusPhase::Prepare
            || state.locked.is_some()
            || state.proposal != Some(vote.block_hash)
            || state.height != vote.height
            || state.view != vote.view
        {
            return Err("fase distinta".into());
        }
    }
    checked_certificate(consensus, vote, VotePhase::Prepare)
}

#[cfg(test)]
fn accept_precommit_quorum(
    consensus: &mut ConsensusEngine,
    vote: &Vote,
) -> Result<QuorumCertificate, String> {
    let event = consensus
        .receive_vote(vote.clone())
        .map_err(|err| err.to_string())?;
    if event != ConsensusEvent::QuorumReached(VotePhase::PreCommit) {
        return Err("quorum distinto".into());
    }
    {
        let state = consensus.state();
        if state.phase != ConsensusPhase::PreCommit
            || state.locked != Some(vote.block_hash)
            || state.proposal != Some(vote.block_hash)
            || state.height != vote.height
            || state.view != vote.view
        {
            return Err("fase distinta".into());
        }
    }
    checked_certificate(consensus, vote, VotePhase::PreCommit)
}

#[cfg(test)]
fn accept_commit(consensus: &mut ConsensusEngine, vote: &Vote) -> Result<FinalityProof, String> {
    let event = consensus
        .receive_vote(vote.clone())
        .map_err(|err| err.to_string())?;
    let ConsensusEvent::BlockFinalized(proof) = event else {
        return Err("finality distinta".into());
    };
    {
        let state = consensus.state();
        if state.phase != ConsensusPhase::Decide
            || state.locked != Some(vote.block_hash)
            || state.proposal != Some(vote.block_hash)
            || state.height != vote.height
            || state.view != vote.view
        {
            return Err("fase distinta".into());
        }
    }
    checked_certificate(consensus, vote, VotePhase::Commit)?;
    rsc_consensus::verify_commit_chain(&proof, &consensus.state().committee)
        .map_err(|err| err.to_string())?;
    if proof.block_hash != vote.block_hash
        || proof.height != vote.height
        || proof.view != vote.view
        || proof.commit.phase != VotePhase::Commit
    {
        return Err("finality distinta".into());
    }
    Ok(proof)
}

fn apply_finalized(
    state: &State,
    store: &RocksDbChainStore,
    consensus: &mut ConsensusEngine,
    proof: &FinalityProof,
) -> Result<(), String> {
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    if proof.block_hash != tip {
        return Err("finality distinta".into());
    }
    let block = store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    if block.header.height.0 != proof.height {
        return Err("altura distinta".into());
    }
    let root = state.state_root().map_err(|err| err.to_string())?;
    if block.header.state_root != Hash(*root.as_bytes()) {
        return Err("state root distinto".into());
    }
    let ledger_root = rebuild_ledger(store)?.root();
    let next = proof.height.checked_add(1).ok_or("altura distinta")?;
    let event = consensus
        .new_height(None, Hash::ZERO)
        .map_err(|err| err.to_string())?;
    if !matches!(
        event,
        ConsensusEvent::EpochChanged { .. } | ConsensusEvent::ViewChanged { .. }
    ) {
        return Err("altura distinta".into());
    }
    let engine = consensus.state();
    if engine.height != next
        || engine.phase != ConsensusPhase::NewView
        || engine.view != 0
        || engine.proposal.is_some()
        || engine.locked.is_some()
    {
        return Err("fase distinta".into());
    }
    if store.get_canonical_tip().map_err(|err| err.to_string())? != Some(tip) {
        return Err("tip distinto".into());
    }
    if state.state_root().map_err(|err| err.to_string())? != root {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    store_finality(store, proof)?;
    Ok(())
}

fn store_finality(store: &RocksDbChainStore, proof: &FinalityProof) -> Result<(), String> {
    store
        .database()
        .put(ColumnFamily::Default, FINALITY_KEY, &encode_proof(proof)?)
        .map_err(|err| err.to_string())
}

fn load_finality(
    store: &RocksDbChainStore,
    committee: &rsc_consensus::Committee,
) -> Result<Option<RpcFinality>, ServiceError> {
    let stored = store
        .database()
        .get(ColumnFamily::Default, FINALITY_KEY)
        .map_err(|_| ServiceError::Internal)?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let proof = decode_proof(stored.as_bytes()).map_err(|_| ServiceError::Internal)?;
    rsc_consensus::verify_commit_chain(&proof, committee).map_err(|_| ServiceError::Internal)?;
    Ok(Some(RpcFinality {
        finalized_height: proof.height,
        finalized_hash: encode_hex(&proof.block_hash.0 .0),
        epoch: proof.prepare.epoch,
        view: proof.view,
        prepare: encode_hex(&encode_qc(&proof.prepare).map_err(|_| ServiceError::Internal)?),
        precommit: encode_hex(&encode_qc(&proof.precommit).map_err(|_| ServiceError::Internal)?),
        commit: encode_hex(&encode_qc(&proof.commit).map_err(|_| ServiceError::Internal)?),
    }))
}

fn encode_proof(proof: &FinalityProof) -> Result<Vec<u8>, String> {
    let mut out = encode_qc(&proof.prepare)?;
    out.extend(encode_qc(&proof.precommit)?);
    out.extend(encode_qc(&proof.commit)?);
    Ok(out)
}

fn encode_qc(qc: &QuorumCertificate) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    body.extend_from_slice(&qc.block_hash.0 .0);
    body.extend_from_slice(&qc.height.to_le_bytes());
    body.extend_from_slice(&qc.view.to_le_bytes());
    body.extend_from_slice(&qc.epoch.to_le_bytes());
    body.push(match qc.phase {
        VotePhase::Prepare => 0,
        VotePhase::PreCommit => 1,
        VotePhase::Commit => 2,
    });
    body.extend_from_slice(&qc.voting_power.to_le_bytes());
    let voters = u32::try_from(qc.voters.len()).map_err(|_| "invalid finality")?;
    body.extend_from_slice(&voters.to_le_bytes());
    for (id, power) in &qc.voters {
        body.extend_from_slice(&id.0);
        body.extend_from_slice(&power.to_le_bytes());
    }
    let signatures = qc.signatures.to_bytes();
    let sig_len = u32::try_from(signatures.len()).map_err(|_| "invalid finality")?;
    body.extend_from_slice(&sig_len.to_le_bytes());
    body.extend_from_slice(&signatures);
    let len = u32::try_from(body.len()).map_err(|_| "invalid finality")?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

fn decode_proof(bytes: &[u8]) -> Result<FinalityProof, String> {
    let mut cursor = bytes;
    let prepare = decode_qc(&mut cursor)?;
    let precommit = decode_qc(&mut cursor)?;
    let commit = decode_qc(&mut cursor)?;
    if !cursor.is_empty() {
        return Err("invalid finality".into());
    }
    Ok(FinalityProof {
        block_hash: prepare.block_hash,
        height: prepare.height,
        view: prepare.view,
        prepare,
        precommit,
        commit,
    })
}

fn decode_qc(bytes: &mut &[u8]) -> Result<QuorumCertificate, String> {
    let len = u32::from_le_bytes(read_array(bytes)?) as usize;
    if bytes.len() < len {
        return Err("invalid finality".into());
    }
    let (body, rest) = bytes.split_at(len);
    *bytes = rest;
    let mut body = body;
    let block_hash = BlockHash(Hash(read_array(&mut body)?));
    let height = u64::from_le_bytes(read_array(&mut body)?);
    let view = u64::from_le_bytes(read_array(&mut body)?);
    let epoch = u64::from_le_bytes(read_array(&mut body)?);
    let phase = match read_array::<1>(&mut body)?[0] {
        0 => VotePhase::Prepare,
        1 => VotePhase::PreCommit,
        2 => VotePhase::Commit,
        _ => return Err("invalid finality".into()),
    };
    let voting_power = u128::from_le_bytes(read_array(&mut body)?);
    let voters_n = u32::from_le_bytes(read_array(&mut body)?) as usize;
    let mut voters = Vec::with_capacity(voters_n);
    for _ in 0..voters_n {
        let id = AccountId(read_array(&mut body)?);
        let power = u128::from_le_bytes(read_array(&mut body)?);
        voters.push((id, power));
    }
    let sig_len = u32::from_le_bytes(read_array(&mut body)?) as usize;
    if body.len() != sig_len {
        return Err("invalid finality".into());
    }
    let signatures =
        rsc_crypto::SignatureBundle::from_bytes(body).map_err(|err| err.to_string())?;
    Ok(QuorumCertificate {
        block_hash,
        height,
        view,
        phase,
        epoch,
        voters,
        voting_power,
        signatures,
    })
}

fn read_array<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], String> {
    if bytes.len() < N {
        return Err("invalid finality".into());
    }
    let (head, tail) = bytes.split_at(N);
    *bytes = tail;
    head.try_into().map_err(|_| "invalid finality".into())
}

#[cfg(test)]
fn checked_certificate(
    consensus: &ConsensusEngine,
    vote: &Vote,
    phase: VotePhase,
) -> Result<QuorumCertificate, String> {
    let state = consensus.state();
    let (certificate, equivocation) =
        rsc_consensus::finality::aggregate_qc(std::slice::from_ref(vote), &state.committee, phase)
            .map_err(|err| err.to_string())?;
    if equivocation.is_some() {
        return Err("equivocación".into());
    }
    let certificate = certificate.ok_or("falta qc")?;
    rsc_consensus::verify_qc(&certificate, &state.committee).map_err(|err| err.to_string())?;
    if certificate.block_hash != vote.block_hash
        || certificate.phase != phase
        || certificate.height != vote.height
        || certificate.view != vote.view
        || certificate.epoch != vote.epoch
    {
        return Err("qc distinto".into());
    }
    Ok(certificate)
}

struct ChainBody {
    state: State,
    store: RocksDbChainStore,
    consensus: Option<ConsensusEngine>,
}

struct NodeRpc {
    network_id: String,
    chain_id: u32,
    chain: Arc<Mutex<ChainBody>>,
    pool: Arc<Mempool>,
    wallets: Arc<Mutex<VecDeque<WalletOpening>>>,
    #[allow(dead_code)]
    rpc_endpoints: Vec<RpcEndpoint>,
    names: Arc<names::NameBook>,
    outbound: Arc<Mutex<Option<NetworkHandle>>>,
    #[allow(dead_code)]
    committee: bool,
    operator_path: PathBuf,
    operator: Mutex<Option<rsc_wallet::operator::OperatorProof>>,
    social: Arc<social::SocialBook>,
    account_txs: account_tx::AccountTxBook,
}

#[cfg(test)]
fn rpc_context(
    config: &Config,
    state: State,
    store: RocksDbChainStore,
    consensus: ConsensusEngine,
    pool: Arc<Mempool>,
) -> RpcContext {
    let social = Arc::new(social::SocialBook::open(&config.data_dir));
    replay_social(&social, &store);
    shared_chain(
        config,
        state,
        store,
        Some(consensus),
        pool,
        Arc::new(Mutex::new(None)),
        true,
        None,
        social,
    )
    .0
}

fn shared_chain(
    config: &Config,
    state: State,
    store: RocksDbChainStore,
    consensus: Option<ConsensusEngine>,
    pool: Arc<Mempool>,
    outbound: Arc<Mutex<Option<NetworkHandle>>>,
    committee: bool,
    operator: Option<rsc_wallet::operator::OperatorProof>,
    social: Arc<social::SocialBook>,
) -> (
    RpcContext,
    Arc<Mutex<ChainBody>>,
    Arc<Mutex<VecDeque<WalletOpening>>>,
    Arc<names::NameBook>,
) {
    let names = Arc::new(names::NameBook::open(
        PathBuf::from(&config.data_dir).join("wallet-names.json"),
    ));
    replay_names(&names, &store);
    let account_txs = account_tx::AccountTxBook::default();
    if let Err(err) = account_txs.catch_up(&store) {
        eprintln!("historial de cuentas: {err}");
    }
    let chain = Arc::new(Mutex::new(ChainBody {
        state,
        store,
        consensus,
    }));
    let wallets = Arc::new(Mutex::new(VecDeque::new()));
    let rpc_endpoints = build_rpc_directory(config);
    if let Some(proof) = operator.as_ref() {
        names::ensure_public_name(
            &names,
            "reeskova",
            proof.address(),
            &proof.account_id_hex(),
            &proof.public_key_hex(),
        );
    }
    let node = Arc::new(NodeRpc {
        network_id: config.network_id.clone(),
        chain_id: config.chain_id,
        chain: Arc::clone(&chain),
        pool,
        wallets: Arc::clone(&wallets),
        rpc_endpoints,
        names: Arc::clone(&names),
        outbound,
        committee,
        operator_path: operator_path(&config.data_dir),
        operator: Mutex::new(operator),
        social: Arc::clone(&social),
        account_txs,
    });
    let context = RpcContext::new(
        Arc::clone(&node) as Arc<dyn NodeService>,
        Arc::clone(&node) as Arc<dyn ChainService>,
        Arc::clone(&node) as Arc<dyn TransactionService>,
        Arc::clone(&node) as Arc<dyn StateService>,
        Arc::clone(&node) as Arc<dyn ConsensusService>,
    )
    .with_amm(Arc::clone(&node) as Arc<dyn AmmService>)
    .with_social(Arc::clone(&node) as Arc<dyn SocialService>)
    .with_contracts(Arc::clone(&node) as Arc<dyn rsc_rpc::ContractService>);
    #[cfg(feature = "amm-admin-rpc")]
    let context = match &config.amm_admin_token {
        Some(token) => context.with_amm_admin_token(token.clone()),
        None => context,
    };
    #[cfg(not(feature = "amm-admin-rpc"))]
    let _ = &config.amm_admin_token;
    (context, chain, wallets, names)
}

fn default_p2p_listen() -> Result<rsc_p2p::Multiaddr, String> {
    #[cfg(test)]
    let raw = "/ip4/127.0.0.1/tcp/0";
    #[cfg(not(test))]
    let raw = "/ip4/0.0.0.0/tcp/9000";
    raw.parse().map_err(|_| "escucha p2p inválida".to_string())
}

fn p2p_config(config: &Config) -> Result<NetworkConfig, String> {
    let peers = bootstrap_peers(config)?;
    let mut network = NetworkConfig {
        network_id: config.network_id.clone(),
        chain_id: rsc_core::ChainId(config.chain_id),
        listen_addresses: vec![config
            .p2p_listen
            .as_deref()
            .map(|raw| raw.parse().map_err(|_| "escucha p2p inválida".to_string()))
            .transpose()?
            .unwrap_or(default_p2p_listen()?)],
        bootstrap_peers: peers.clone(),
        discovery: DiscoveryConfig::for_network(&config.network_id, peers)
            .map_err(|err| err.to_string())?,
        ..NetworkConfig::default()
    };
    apply_public_relay(&mut network)?;
    network.validate().map_err(|err| err.to_string())?;
    Ok(network)
}

#[cfg(not(test))]
fn apply_public_relay(network: &mut NetworkConfig) -> Result<(), String> {
    if let Ok(relay) = std::env::var("RSC_P2P_RELAY") {
        let relay = relay.trim();
        if !relay.is_empty() {
            let addr: rsc_p2p::Multiaddr = relay
                .parse()
                .map_err(|_| "RSC_P2P_RELAY inválida".to_string())?;
            if rsc_p2p::discovery::peer_id_from_multiaddr(&addr).is_none() {
                return Err("RSC_P2P_RELAY necesita /p2p/<id>".into());
            }
            network.relay_client = Some(addr);
        }
    }
    if let Ok(alts) = std::env::var("RSC_P2P_RELAY_ALT") {
        for part in alts.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let addr: rsc_p2p::Multiaddr = part
                .parse()
                .map_err(|_| "RSC_P2P_RELAY_ALT inválida".to_string())?;
            if rsc_p2p::discovery::peer_id_from_multiaddr(&addr).is_none() {
                return Err("RSC_P2P_RELAY_ALT necesita /p2p/<id>".into());
            }
            network.relay_fallbacks.push(addr);
        }
    }
    Ok(())
}

#[cfg(test)]
fn apply_public_relay(_network: &mut NetworkConfig) -> Result<(), String> {
    Ok(())
}

fn known_peer_addrs(config: &Config) -> Vec<String> {
    peers_of(&config.data_dir, &config.p2p_peers)
}

fn peers_of(data_dir: &str, extra: &[String]) -> Vec<String> {
    let mut peers = extra.to_vec();
    let path = std::path::Path::new(data_dir).join("peers.txt");
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines() {
            let line = line.split('\t').next().unwrap_or("").trim();
            if !line.is_empty() && !peers.iter().any(|known| known == line) {
                peers.push(line.to_string());
            }
        }
    }
    #[cfg(not(test))]
    if let Ok(bootstrap) = std::env::var("RSC_P2P_BOOTSTRAP") {
        for part in bootstrap.split(',') {
            let part = part.trim();
            if !part.is_empty() && !peers.iter().any(|known| known == part) {
                peers.push(part.to_string());
            }
        }
    }
    peers
}

fn alternate_peers() -> Vec<String> {
    let mut peers = Vec::new();
    #[cfg(not(test))]
    if let Ok(bootstrap) = std::env::var("RSC_P2P_BOOTSTRAP_ALT") {
        for part in bootstrap.split(',') {
            let part = part.trim();
            if !part.is_empty() && !peers.iter().any(|known| known == part) {
                peers.push(part.to_string());
            }
        }
    }
    peers
}

fn genesis_announcement(path: Option<&str>) -> String {
    let Some(path) = path else {
        return String::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(genesis) = serde_json::from_str::<Genesis>(&text) else {
        return String::new();
    };
    match genesis.genesis_hash() {
        Ok(hash) => encode_hex(hash.0.as_bytes()),
        Err(_) => String::new(),
    }
}

fn load_optional_genesis(config: &Config) -> Option<Genesis> {
    let path = config.genesis.as_deref()?;
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn bootstrap_peers(config: &Config) -> Result<Vec<rsc_p2p::BootstrapPeer>, String> {
    bootstrap_peers_from(&known_peer_addrs(config))
}

fn bootstrap_peers_from(addrs: &[String]) -> Result<Vec<rsc_p2p::BootstrapPeer>, String> {
    let mut peers = Vec::new();
    for raw in addrs {
        let addr: rsc_p2p::Multiaddr = raw.parse().map_err(|_| format!("par inválido {raw}"))?;
        let peer_id = rsc_p2p::discovery::peer_id_from_multiaddr(&addr)
            .ok_or_else(|| format!("el par necesita /p2p/<id>: {raw}"))?;
        peers
            .push(rsc_p2p::BootstrapPeer::new(peer_id, vec![addr]).map_err(|err| err.to_string())?);
    }
    Ok(peers)
}

#[cfg_attr(not(test), allow(dead_code))]
fn remember_peer(data_dir: &str, addr: &rsc_p2p::Multiaddr) {
    if !matches!(
        rsc_p2p::presence::classify(addr),
        rsc_p2p::presence::AddrClass::Global | rsc_p2p::presence::AddrClass::Private
    ) {
        return;
    }
    let text = addr.to_string();
    let path = std::path::Path::new(data_dir).join("peers.txt");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == text) {
        return;
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(&text);
    next.push('\n');
    let _ = std::fs::write(path, next);
}

fn reachable_listen(addr: &rsc_p2p::Multiaddr, peer: rsc_p2p::PeerId) -> String {
    let with_peer = if rsc_p2p::discovery::peer_id_from_multiaddr(addr).is_some() {
        addr.to_string()
    } else {
        format!("{addr}/p2p/{peer}")
    };
    if let Some(ip) = public_ipv4() {
        if let Some(start) = with_peer.find("/ip4/") {
            let rest = &with_peer[start + 5..];
            if let Some(end) = rest.find('/') {
                return format!(
                    "{}/ip4/{ip}{}",
                    &with_peer[..start],
                    &rest[end..]
                );
            }
        }
    }
    match local_ipv4().map(|ip| ip.to_string()) {
        Some(ip) if with_peer.contains("/ip4/0.0.0.0/") => {
            with_peer.replace("/ip4/0.0.0.0/", &format!("/ip4/{ip}/"))
        }
        _ => with_peer,
    }
}

/// `RSC_PUBLIC_IP` es la IPv4 del droplet. Dentro de Docker la IP local es la
/// del contenedor y los demás nodos no pueden marcarla.
fn public_ipv4() -> Option<String> {
    let raw = std::env::var("RSC_PUBLIC_IP").ok()?;
    let raw = raw.trim();
    raw.parse::<std::net::Ipv4Addr>().ok()?;
    Some(raw.to_string())
}

fn local_ipv4() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

#[cfg(test)]
async fn start_p2p(config: NetworkConfig) -> Result<RscNetwork, String> {
    let (_, keypair) = LocalPeerIdentity::generate();
    start_p2p_with_key(config, keypair).await
}

async fn start_p2p_with_key(
    config: NetworkConfig,
    keypair: rsc_p2p::Keypair,
) -> Result<RscNetwork, String> {
    let mut network = RscNetwork::start(config, keypair)
        .await
        .map_err(|err| err.to_string())?;
    let mut listening = false;
    let mut bound = false;
    while !listening || !bound {
        match network.next_event().await {
            Some(NetworkEvent::ListeningStarted) => listening = true,
            Some(NetworkEvent::ListeningAddressAdded(addr)) => {
                bound = true;
                let announced = reachable_listen(&addr, network.local_peer_id());
                println!("nodo en la red {announced}");
                if let Ok(path) = std::env::var("RSC_PEER_FILE") {
                    let _ = std::fs::write(path, format!("{announced}\n"));
                }
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            Some(_) => {}
            None => return Err("p2p cerrado antes de escuchar".into()),
        }
    }
    Ok(network)
}

async fn stop_p2p(network: &mut RscNetwork) -> Result<(), String> {
    network.handle().shutdown().map_err(|err| err.to_string())?;
    while network.next_event().await.is_some() {}
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn observe_gossip(
    pool: &Mempool,
    handle: &NetworkHandle,
    chain: &Mutex<ChainBody>,
    committee: bool,
    topic: GossipTopic,
    data: &[u8],
    message_id: Vec<u8>,
) {
    match classify_ingress(topic, committee) {
        Ingress::OfferTransaction => match pool.insert(data.to_vec()) {
            Ok(_) | Err(MempoolError::AlreadyKnown) => {
                let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Accept);
            }
            Err(err) => {
                eprintln!("tx rechazada: {err}");
                let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Reject);
            }
        },
        Ingress::HoldBlock => {
            match held_block(chain, data) {
                Ok(()) => {
                    eprintln!("bloque no persistido: falta autorización verificable")
                }
                Err(err) => eprintln!("bloque rechazado: {err}"),
            }
            let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Reject);
        }
        Ingress::HoldConsensus => {
            eprintln!("voto no aplicado: el nodo observador no fabrica votos ni pruebas");
            let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Reject);
        }
        Ingress::HoldEvidence => {
            eprintln!("evidencia no persistida");
            let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Reject);
        }
        Ingress::Reject(reason) => {
            eprintln!("{reason}");
            let _ = handle.report_gossip_validation(message_id, GossipAcceptance::Reject);
        }
    }
}

fn held_block(chain: &Mutex<ChainBody>, data: &[u8]) -> Result<(), String> {
    let block = rsc_chain::decode_block(data).map_err(|err| err.to_string())?;
    let body = chain.lock().map_err(|err| err.to_string())?;
    let tip = body
        .store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let parent = body
        .store
        .get_block(&tip)
        .map_err(|err| err.to_string())?
        .ok_or("bloque ausente")?;
    let limits = load_network_parameters(body.store.database().as_ref())?;
    rsc_chain::validate_block(
        &block,
        &rsc_chain::ChainValidationContext {
            expected_chain_id: parent.header.chain_id,
            expected_protocol_version: parent.header.version,
            max_block_size: limits.max_block_size as usize,
            max_transactions_per_block: limits.max_transactions_per_block as usize,
            parent: Some(parent.header.clone()),
        },
    )
    .map_err(|err| err.to_string())?;
    if let Some(engine) = body.consensus.as_ref() {
        let authorized = engine
            .state()
            .committee
            .members
            .iter()
            .any(|member| member.validator_id == block.header.proposer);
        if !authorized {
            return Err("proposer no autorizado".into());
        }
    }
    Ok(())
}

/// `0.0.0.0` / `::` no aceptan un connect de prueba. Se sondea loopback en el mismo puerto.
fn rpc_probe_addr(bind: SocketAddr) -> SocketAddr {
    match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bind.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bind.port())
        }
        _ => bind,
    }
}

fn ensure_local_port_free(bind: SocketAddr) -> Result<(), String> {
    match std::net::TcpListener::bind(bind) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(err) => Err(format!(
            "{bind} ya está en uso ({err}). Esta computadora ya tiene un nodo abierto. Para probar rsc-node, ábrelo en otra computadora."
        )),
    }
}

async fn wait_rpc(
    rpc: &mut tokio::task::JoinHandle<Result<(), String>>,
    bind: SocketAddr,
) -> Result<(), String> {
    let probe = rpc_probe_addr(bind);
    loop {
        if tokio::net::TcpStream::connect(probe).await.is_ok() && !rpc.is_finished() {
            return Ok(());
        }
        if rpc.is_finished() {
            return match rpc.await {
                Ok(Ok(())) => Err("rpc cerrado antes de escuchar".into()),
                Ok(Err(err)) => Err(err),
                Err(err) => Err(err.to_string()),
            };
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn process_shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

fn health_probe(bind: SocketAddr) -> String {
    format!("http://{}/health", rpc_probe_addr(bind))
}

fn registry_endpoint(flag: Option<&str>) -> Option<String> {
    if std::env::var("RSC_REGISTRY_DISABLE").ok().as_deref() == Some("1") {
        return None;
    }
    if let Some(url) = flag {
        return Some(url.to_string());
    }
    if let Ok(url) = std::env::var("RSC_REGISTRY_URL") {
        if !url.is_empty() {
            return Some(url);
        }
    }
    Some("http://127.0.0.1:8550".to_string())
}

fn spawn_node_announcer(
    identity: &[u8],
    peer_id: String,
    network_id: &str,
    chain_id: u32,
    registry_flag: Option<&str>,
    rpc_public_url: Option<String>,
    probe: String,
    data_dir: &str,
    genesis_hash: String,
) -> Option<rsc_registry::AnnouncerHandle> {
    let Some(registry_url) = registry_endpoint(registry_flag) else {
        eprintln!("anuncio desactivado");
        return None;
    };
    if identity.is_empty() {
        eprintln!("anuncio omitido: identidad");
        return None;
    }
    let config = rsc_registry::AnnouncerConfig {
        identity_protobuf: identity.to_vec(),
        peer_id,
        network_id: network_id.to_string(),
        chain_id,
        node_type: rsc_registry::NodeType::Full,
        registry_url,
        rpc_public_url,
        service_url: None,
        probe_health_url: Some(probe),
        software_version: "0.1.0".into(),
        sequence_path: std::path::Path::new(data_dir).join("announce.seq"),
        heartbeat_secs: 15,
        ttl_secs: 45,
        host_allowlist: rsc_registry::validate::host_allowlist_from_env(),
        genesis_hash,
        block_height: 0,
        finalized_height: 0,
    };
    match rsc_registry::spawn_announcer(config) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("anuncio: {err}");
            None
        }
    }
}

fn release_announcer(announcer: &mut Option<rsc_registry::AnnouncerHandle>) {
    if let Some(handle) = announcer.take() {
        handle.shutdown();
    }
}

fn serve_rpc(
    config: &Config,
    state: State,
    store: RocksDbChainStore,
    consensus: Option<ConsensusEngine>,
    pool: Arc<Mempool>,
) -> Result<(), String> {
    let genesis = load_optional_genesis(config);
    let social = Arc::new(social::SocialBook::open(&config.data_dir));
    replay_social(&social, &store);
    let mut mesh = mesh::Mesh::open(
        &config.data_dir,
        known_peer_addrs(config),
        alternate_peers(),
        genesis,
        Arc::clone(&social),
    );
    let mut p2p = p2p_config(config)?;
    let ordered = bootstrap_peers_from(&mesh.dial_targets())?;
    p2p.discovery = rsc_p2p::DiscoveryConfig::for_network(&p2p.network_id, ordered.clone())
        .map_err(|err| err.to_string())?;
    p2p.bootstrap_peers = ordered;
    p2p.validate().map_err(|err| err.to_string())?;
    let rpc_config = RpcConfig {
        bind_address: config.rpc_bind,
        allowed_origins: config.rpc_cors.clone(),
        ..RpcConfig::default()
    };
    let bind = rpc_config.bind_address;
    ensure_local_port_free(bind)?;
    if config.p2p_listen.is_none() {
        ensure_local_port_free("0.0.0.0:9000".parse().map_err(|_| "puerto p2p inválido")?)?;
    }
    let outbound = Arc::new(Mutex::new(None));
    let committee = consensus.is_some();
    let operator_file = operator_path(&config.data_dir);
    let mut operator = load_operator(&operator_file)?;
    let saved_phrase = std::path::Path::new(&config.data_dir).join("frase.txt");
    if saved_phrase.exists() {
        restrict_secret_file(&saved_phrase)?;
    }
    let mut first_opening = None;
    if config.join_public && operator.is_none() {
        let (wallet, proof) = rsc_wallet::operator::OperatorProof::create()
            .map_err(|err| err.to_string())?;
        save_operator(&operator_file, &proof)?;
        let phrase_path = std::path::Path::new(&config.data_dir).join("frase.txt");
        write_secret_file(&phrase_path, wallet.seed_phrase().as_bytes())?;
        println!("wallet {}", proof.address());
        println!("frase {}", wallet.seed_phrase());
        println!("guardada en {}", phrase_path.display());
        let _ = std::io::Write::flush(&mut std::io::stdout());
        if let Ok(opening) = creation_transaction(&wallet) {
            first_opening = Some(opening);
        }
        operator = Some(proof);
    }
    let (context, chain, wallets, names) = shared_chain(
        config,
        state,
        store,
        consensus,
        Arc::clone(&pool),
        Arc::clone(&outbound),
        committee,
        operator,
        Arc::clone(&social),
    );
    if let Some(opening) = first_opening {
        if let Ok(mut queue) = wallets.lock() {
            queue.push_back(opening);
        }
    }
    if keeper::enabled() && !committee {
        mesh.follow_public_chain(Some(Arc::clone(&names)));
    }
    let server = RpcServer::new(context, rpc_config);
    let data_dir = config.data_dir.clone();
    let registry_flag = config.registry_url.clone();
    let network_id = config.network_id.clone();
    let chain_id = config.chain_id;
    let rpc_public_url = config.rpc_public_url.clone();
    let rpc_seeds = keeper::remote_seeds(&config.rpc_seeds, config.rpc_public_url.as_deref());
    let announced_genesis = genesis_announcement(config.genesis.as_deref());
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?
        .block_on(async move {
            let mut rpc =
                tokio::spawn(async move { server.run().await.map_err(|err| err.to_string()) });
            wait_rpc(&mut rpc, bind).await?;
            eprintln!("rpc bind {bind} GET /health GET /swap POST /rpc");
            let peer_file = std::path::Path::new(&data_dir).join("peer.txt");
            std::env::set_var("RSC_PEER_FILE", &peer_file);
            let key_path = std::path::Path::new(&data_dir).join("p2p.key");
            let (_, keypair) = match LocalPeerIdentity::load_or_create(&key_path) {
                Ok(loaded) => loaded,
                Err(err) => return Err(format!("{err}: no se sobrescribe")),
            };
            let identity_protobuf = std::fs::read(&key_path).unwrap_or_default();
            let mut network = match start_p2p_with_key(p2p, keypair).await {
                Ok(network) => network,
                Err(err) => {
                    rpc.abort();
                    return Err(err);
                }
            };
            if let Ok(mut slot) = outbound.lock() {
                *slot = Some(network.handle().clone());
            }
            let genesis_hash = announced_genesis;
            let mut announcer = spawn_node_announcer(
                &identity_protobuf,
                network.local_peer_id().to_string(),
                &network_id,
                chain_id,
                registry_flag.as_deref(),
                rpc_public_url,
                health_probe(bind),
                &data_dir,
                genesis_hash.clone(),
            );
            let produce = std::env::var("RSC_BLOCK_PRODUCER").ok().as_deref() == Some("1");
            let keep_network = keeper::enabled() && !committee;
            let public_view = Arc::new(Mutex::new(keeper::PublicView::default()));
            let mut seal_clock = keeper::SealClock::new();
            let mut keeper_seal = None;
            if keep_network {
                let own = load_or_create_validator_key(&data_dir)
                    .map(|key| validator_account(&key))
                    .unwrap_or(AccountId::ZERO);
                keeper_seal = Some((own, keeper_offset(&data_dir)));
                tokio::spawn(keeper::watch_public(
                    Arc::clone(&chain),
                    Arc::clone(&pool),
                    Arc::clone(&social),
                    Arc::clone(&names),
                    rpc_seeds,
                    Arc::clone(&public_view),
                ));
            }
            let wallets = Arc::clone(&wallets);
            let mut tick =
                tokio::time::interval(std::time::Duration::from_secs(BLOCK_INTERVAL_SECS));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    result = &mut rpc => {
                        let rpc_result = join_rpc(result);
                        release_announcer(&mut announcer);
                        stop_p2p(&mut network).await?;
                        return rpc_result;
                    }
                    _ = process_shutdown() => {
                        release_announcer(&mut announcer);
                        stop_p2p(&mut network).await?;
                        return join_rpc(rpc.await);
                    }
                    event = network.next_event() => {
                        match event {
                            Some(NetworkEvent::Presence(note)) => {
                                if let Some(handle) = announcer.as_ref() {
                                    if note == "presence private" || note == "presence unknown" {
                                        handle.set_p2p_addr(None);
                                    } else if let Some(addr) = note
                                        .strip_prefix("presence public ")
                                        .or_else(|| note.strip_prefix("presence relay "))
                                    {
                                        handle.set_p2p_addr(Some(addr.trim().to_string()));
                                    }
                                }
                            }
                            Some(event) => {
                                mesh.handle(&pool, network.handle(), &chain, committee, event);
                            }
                            None => {
                                release_announcer(&mut announcer);
                                return Err("p2p cerrado".into());
                            }
                        }
                    }
                    _ = tick.tick() => {
                        let mut body = match chain.lock() {
                            Ok(body) => body,
                            Err(err) => return Err(err.to_string()),
                        };
                        if let Some(handle) = announcer.as_ref() {
                            let height = tip_block(&body.store)
                                .map(|block| block.header.height.0)
                                .unwrap_or(0);
                            let finalized = match body.consensus.as_ref() {
                                Some(engine) => {
                                    let committee = engine.state().committee.clone();
                                    load_finality(&body.store, &committee)
                                        .ok()
                                        .flatten()
                                        .map(|proof| proof.finalized_height)
                                        .unwrap_or(0)
                                }
                                None => 0,
                            };
                            handle.set_progress(&genesis_hash, height, finalized);
                        }
                        let _ = refresh_security_roster(&body.store, &data_dir);
                        if produce {
                            if let Err(err) =
                                credit_mobile_rewards(&body.state, &body.store, &data_dir)
                            {
                                eprintln!("recompensa móvil: {err}");
                            }
                        }
                        let height_before = tip_block(&body.store)
                            .map(|block| block.header.height.0)
                            .unwrap_or(0);
                        let relieve = match (keeper_seal, tip_block(&body.store)) {
                            (Some((own, offset)), Ok(tip)) => {
                                if let Ok(hash) = tip.block_hash() {
                                    seal_clock.observe(hash);
                                }
                                let height = tip.header.height.0;
                                let public_clear = public_view.lock().is_ok_and(|view| {
                                    view.checked
                                        && match view.height {
                                            Some(public) => public <= height,
                                            None => mesh.has_sync_peer(),
                                        }
                                });
                                public_clear
                                    && mesh.ready_to_seal(height)
                                    && keeper::state_matches_tip(&body)
                                    && seal_clock.due(
                                        &tip,
                                        own != AccountId::ZERO && tip.header.proposer == own,
                                        offset,
                                        unix_now(),
                                    )
                            }
                            _ => false,
                        };
                        if produce || relieve {
                            if let Err(err) = extend_linked_chain(
                                &body.state,
                                &body.store,
                                &pool,
                                &wallets,
                                &data_dir,
                                &social,
                                &names,
                            ) {
                                eprintln!("sello: {err}");
                            }
                            if produce {
                                let ChainBody {
                                    state,
                                    store,
                                    consensus,
                                } = &mut *body;
                                if let Some(engine) = consensus.as_mut() {
                                    if let Err(err) =
                                        certify_producer_tip(state, store, engine, &data_dir)
                                    {
                                        eprintln!("finalidad: {err}");
                                    }
                                }
                            }
                        }
                        let height_after = tip_block(&body.store)
                            .map(|block| block.header.height.0)
                            .unwrap_or(0);
                        if height_after > height_before {
                            if let Ok(block) = tip_block(&body.store) {
                                if let Ok(bytes) = encode_block(&block) {
                                    let _ = network.handle().publish(GossipTopic::Blocks, bytes);
                                }
                            }
                        }
                        drop(body);
                        if keep_network {
                            mesh.catch_up(network.handle(), &chain);
                        }
                    }
                }
            }
        })
}

fn join_rpc(result: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    match result {
        Ok(result) => result,
        Err(err) => Err(err.to_string()),
    }
}

fn ready<T>(value: T) -> ServiceFut<'static, T>
where
    T: Send + 'static,
{
    Box::pin(async move { Ok(value) })
}

fn failed<T>(err: ServiceError) -> ServiceFut<'static, T>
where
    T: Send + 'static,
{
    Box::pin(async move { Err(err) })
}

fn tip_block(store: &RocksDbChainStore) -> Result<Block, ServiceError> {
    let tip = store
        .get_canonical_tip()
        .map_err(|_| ServiceError::Internal)?
        .ok_or(ServiceError::Unavailable)?;
    store
        .get_block(&tip)
        .map_err(|_| ServiceError::Internal)?
        .ok_or(ServiceError::NotFound)
}

fn hash_hex(hash: &BlockHash) -> String {
    encode_hex(&hash.0 .0)
}

fn rpc_block(block: &Block) -> Result<RpcBlock, ServiceError> {
    let hash = block.block_hash().map_err(|_| ServiceError::Internal)?;
    let mut transactions = Vec::with_capacity(block.transactions.len());
    for raw in &block.transactions {
        if rsc_ledger::is_social_envelope(&raw.0) {
            let id = social::envelope_id(&raw.0).ok_or(ServiceError::Internal)?;
            transactions.push(id);
            continue;
        }
        if rsc_ledger::is_wallet_name_envelope(&raw.0) || rsc_ledger::is_payout_note(&raw.0) {
            transactions.push(encode_hex(&rsc_crypto::hash(&raw.0).to_bytes()));
            continue;
        }
        let transaction =
            Transaction::from_canonical_bytes(&raw.0).map_err(|_| ServiceError::Internal)?;
        transactions.push(encode_hex(transaction.id().0.as_bytes()));
    }
    Ok(RpcBlock {
        hash: hash_hex(&hash),
        height: block.header.height.0,
        parent_hash: hash_hex(&block.header.previous_block_hash),
        timestamp: block.header.timestamp.0,
        transaction_root: encode_hex(&block.header.transactions_root.0),
        transactions,
    })
}

impl NodeRpc {
    fn lock_chain(&self) -> Result<std::sync::MutexGuard<'_, ChainBody>, ServiceError> {
        self.chain.lock().map_err(|_| ServiceError::Internal)
    }

    /// Emite (`issue`) o retira saldo de un activo en la wallet.
    ///
    /// La emisión la firma el operador ligado a este nodo. El retiro lo firma la
    /// propia cuenta. `reference` queda guardada: la misma referencia no mueve saldo dos veces.
    fn settle_pay_asset(
        &self,
        issue: bool,
        account: &str,
        asset: &str,
        amount: &str,
        reference: &str,
        public_key: &str,
        signature: &str,
    ) -> ServiceFut<'_, &'static str> {
        let account_id = match parse_account_id(account) {
            Ok(account_id) => account_id,
            Err(err) => return failed(err),
        };
        let asset_id = match parse_amm_asset_id(asset) {
            Ok(asset_id) => asset_id,
            Err(err) => return failed(err),
        };
        let amount = match amount.parse::<u128>() {
            Ok(amount) if amount > 0 => amount,
            _ => return failed(ServiceError::InvalidState),
        };
        if !pay_reference_ok(reference) {
            return failed(ServiceError::InvalidState);
        }
        let key_bytes = match decode_hex(public_key) {
            Ok(bytes) => bytes,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let public_key = match rsc_crypto::PublicKey::from_bytes(&key_bytes) {
            Ok(key) => key,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let signature_bytes = match decode_hex(signature) {
            Ok(bytes) => bytes,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let signature = match rsc_crypto::Signature::from_bytes(&signature_bytes) {
            Ok(signature) => signature,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let kind = if issue { "ISSUE" } else { "REDEEM" };
        let message = format!(
            "RSC/PAY-{kind}/V1\n{}\n{}\n{amount}\n{reference}",
            hex_lower(&account_id.0),
            hex_lower(&asset_id.0 .0),
        );
        if rsc_crypto::verify(
            &public_key,
            rsc_crypto::CryptoDomain::AccountIdentity,
            message.as_bytes(),
            &signature,
        )
        .is_err()
        {
            return failed(ServiceError::InvalidState);
        }
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let db = chain.store.database();
        let state = match State::open(Arc::clone(&db)) {
            Ok(state) => state,
            Err(_) => return failed(ServiceError::Internal),
        };
        let stored = match state.get_account(&account_id.into()) {
            Ok(Some(stored)) => stored,
            Ok(None) => return failed(ServiceError::NotFound),
            Err(_) => return failed(ServiceError::Internal),
        };
        if issue {
            let operator = match self.operator.lock() {
                Ok(operator) => operator,
                Err(_) => return failed(ServiceError::Internal),
            };
            let Some(proof) = operator.as_ref() else {
                return failed(ServiceError::Unavailable);
            };
            if proof.public_key() != public_key.to_bytes() {
                return failed(ServiceError::InvalidState);
            }
        } else if stored.owner_key_id() != public_key.key_id()
            || account_id_from_public(&public_key) != account_id.0
        {
            return failed(ServiceError::InvalidState);
        }
        let runtime = AmmRuntime::new(Arc::clone(&db), state);
        let assets = match runtime.load_assets() {
            Ok(assets) => assets,
            Err(_) => return failed(ServiceError::Internal),
        };
        if !assets.is_registered(&rsc_amm::native::assets_asset_id(asset_id)) {
            return failed(ServiceError::InvalidState);
        }
        let slot = format!("pay-ref:{reference}");
        let record = format!(
            "{}:{}:{}:{amount}",
            if issue { "issue" } else { "redeem" },
            hex_lower(&account_id.0),
            hex_lower(&asset_id.0 .0),
        );
        match db.get(ColumnFamily::Default, slot.as_bytes()) {
            Ok(Some(previous)) if previous.as_bytes() == record.as_bytes() => {
                return ready("already");
            }
            Ok(Some(_)) => return failed(ServiceError::InvalidState),
            Ok(None) => {}
            Err(_) => return failed(ServiceError::Internal),
        }
        let moved = if issue {
            runtime.credit_asset(account_id, asset_id, rsc_core::Amount(amount))
        } else {
            runtime.debit_asset(account_id, asset_id, rsc_core::Amount(amount))
        };
        if let Err(err) = moved {
            return failed(map_native_amm_err(err));
        }
        if db
            .put(ColumnFamily::Default, slot.as_bytes(), record.as_bytes())
            .is_err()
        {
            let undone = if issue {
                runtime.debit_asset(account_id, asset_id, rsc_core::Amount(amount))
            } else {
                runtime.credit_asset(account_id, asset_id, rsc_core::Amount(amount))
            };
            let _ = undone;
            return failed(ServiceError::Internal);
        }
        ready(if issue { "credited" } else { "redeemed" })
    }

    fn open_amm_runtime(
        &self,
    ) -> Result<(std::sync::MutexGuard<'_, ChainBody>, AmmRuntime), ServiceError> {
        let chain = self.lock_chain()?;
        let db = chain.store.database();
        let state = State::open(Arc::clone(&db)).map_err(|_| ServiceError::Internal)?;
        let runtime = AmmRuntime::new(db, state);
        Ok((chain, runtime))
    }

    fn read_assets(&self) -> Result<Vec<RpcAsset>, ServiceError> {
        let (_chain, runtime) = self.open_amm_runtime()?;
        let ledger = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        Ok(ledger
            .registered_assets()
            .map(|(id, meta)| {
                // Cadenas ya iniciadas pueden tener guardado el símbolo anterior.
                let native = id.0 == rsc_genesis::typed_native_asset_id();
                let symbol = if native {
                    rsc_rpc::NATIVE_CURRENCY_SYMBOL.to_string()
                } else {
                    asset_symbol(&meta.symbol)
                };
                let logo = if symbol == rsc_rpc::NATIVE_CURRENCY_SYMBOL {
                    Some(rsc_rpc::NATIVE_CURRENCY_LOGO.into())
                } else {
                    None
                };
                RpcAsset {
                    asset_id: encode_hex(id.as_bytes()),
                    decimals: meta.decimals,
                    symbol,
                    logo,
                }
            })
            .collect())
    }

    fn read_asset_balance(&self, account: &str, asset_id: &str) -> Result<String, ServiceError> {
        let account = parse_account_id(account)?;
        let asset = parse_assets_asset_id(asset_id)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        let ledger = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        if !ledger.is_registered(&asset) {
            return Err(ServiceError::InvalidState);
        }
        Ok(ledger.balance_of(&account, &asset).0.to_string())
    }

    fn read_asset_balances(
        &self,
        account: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, ServiceError> {
        let account = parse_account_id(account)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        let ledger = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        let mut out = std::collections::BTreeMap::new();
        for (id, _) in ledger.registered_assets() {
            let bal = ledger.balance_of(&account, &id);
            out.insert(encode_hex(id.as_bytes()), bal.0.to_string());
        }
        Ok(out)
    }

    fn read_pools(&self) -> Result<Vec<RpcPool>, ServiceError> {
        let (_chain, runtime) = self.open_amm_runtime()?;
        let store = runtime.load_store().map_err(|_| ServiceError::Internal)?;
        let assets = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        let mut out = Vec::new();
        for pool_id in store.pools.list_pools() {
            let pool = store.pools.get_pool(&pool_id).map_err(map_amm_read_err)?;
            out.push(rpc_pool_from(pool, &assets)?);
        }
        Ok(out)
    }

    fn read_pool(&self, pool_id: &str) -> Result<RpcPool, ServiceError> {
        let pool_id = parse_pool_id(pool_id)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        let store = runtime.load_store().map_err(|_| ServiceError::Internal)?;
        let assets = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        let pool = store.pools.get_pool(&pool_id).map_err(map_amm_read_err)?;
        rpc_pool_from(pool, &assets)
    }

    fn read_quote_swap(
        &self,
        pool_id: &str,
        token_in: &str,
        token_out: &str,
        amount_in: Option<&str>,
        amount_out: Option<&str>,
    ) -> Result<RpcSwapQuote, ServiceError> {
        let pool_id = parse_pool_id(pool_id)?;
        let token_in = parse_amm_asset_id(token_in)?;
        let token_out = parse_amm_asset_id(token_out)?;
        let (chain, runtime) = self.open_amm_runtime()?;
        let tip = tip_block(&chain.store)?;
        let quote_block = tip.header.height;
        let store = runtime.load_store().map_err(|_| ServiceError::Internal)?;
        let quote = match (amount_in, amount_out) {
            (Some(amount_in), None) => {
                let amount_in = parse_amount(amount_in)?;
                rsc_amm::get_quote(
                    &store.pools,
                    pool_id,
                    token_in,
                    token_out,
                    amount_in,
                    quote_block,
                    None,
                )
            }
            (None, Some(amount_out)) => {
                let amount_out = parse_amount(amount_out)?;
                rsc_amm::get_quote_exact_out(
                    &store.pools,
                    pool_id,
                    token_in,
                    token_out,
                    amount_out,
                    quote_block,
                    None,
                )
            }
            _ => return Err(ServiceError::InvalidState),
        }
        .map_err(map_amm_read_err)?;
        let assets = runtime.load_assets().map_err(|_| ServiceError::Internal)?;
        let decimals_in = assets
            .decimals(&rsc_amm::native::assets_asset_id(token_in))
            .map_err(|_| ServiceError::InvalidState)?;
        let decimals_out = assets
            .decimals(&rsc_amm::native::assets_asset_id(token_out))
            .map_err(|_| ServiceError::InvalidState)?;
        let pool = store.pools.get_pool(&pool_id).map_err(map_amm_read_err)?;
        let path = rsc_amm::resolve_path(pool, token_in, token_out).map_err(map_amm_read_err)?;
        let spot_price_normalized = rsc_amm::calculate_spot_price_normalized(
            path.reserve_in,
            path.reserve_out,
            decimals_in,
            decimals_out,
        )
        .map_err(map_amm_read_err)?;
        Ok(RpcSwapQuote {
            pool_id: encode_hex(&quote.pool_id.0 .0),
            token_in: encode_hex(&quote.token_in.0 .0),
            token_out: encode_hex(&quote.token_out.0 .0),
            amount_in: quote.amount_in.0.to_string(),
            amount_out: quote.amount_out.0.to_string(),
            fee_amount: quote.fee_amount.0.to_string(),
            execution_price: quote.execution_price.to_string(),
            spot_price: quote.spot_price.to_string(),
            spot_price_normalized: spot_price_normalized.to_string(),
            price_impact_bps: quote.price_impact_bps.to_string(),
            decimals_in,
            decimals_out,
            quote_block: quote.quote_block.0,
        })
    }

    fn read_quote_add_liquidity(
        &self,
        pool_id: &str,
        max_amount_a: &str,
        max_amount_b: &str,
    ) -> Result<RpcAddLiquidityQuote, ServiceError> {
        let pool_id = parse_pool_id(pool_id)?;
        let max_a = parse_amount(max_amount_a)?;
        let max_b = parse_amount(max_amount_b)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        let store = runtime.load_store().map_err(|_| ServiceError::Internal)?;
        store
            .pools
            .ensure_mint_allowed(&pool_id)
            .map_err(map_amm_read_err)?;
        let pool = store.pools.get_pool(&pool_id).map_err(map_amm_read_err)?;
        let (amount_a, amount_b) = rsc_amm::quote_balanced_deposit(max_a, max_b, pool.reserves)
            .map_err(map_amm_read_err)?;
        Ok(RpcAddLiquidityQuote {
            pool_id: encode_hex(&pool_id.0 .0),
            amount_a: amount_a.0.to_string(),
            amount_b: amount_b.0.to_string(),
        })
    }

    fn read_lp_position(
        &self,
        pool_id: &str,
        account: &str,
    ) -> Result<RpcLpPosition, ServiceError> {
        let pool_id = parse_pool_id(pool_id)?;
        let account = parse_account_id(account)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        let store = runtime.load_store().map_err(|_| ServiceError::Internal)?;
        // Pool inexistente → -32000; saldo cero en pool existente es válido.
        store.pools.get_pool(&pool_id).map_err(map_amm_read_err)?;
        let lp = rsc_amm::get_user_lp_balance(&store.accounting, pool_id, account);
        Ok(RpcLpPosition {
            pool_id: encode_hex(&pool_id.0 .0),
            account: encode_hex(&account.0),
            lp_shares: lp.0.to_string(),
        })
    }

    fn host_register_asset(
        &self,
        asset_id: &str,
        decimals: u8,
        symbol: &str,
    ) -> Result<(), ServiceError> {
        let asset = parse_amm_asset_id(asset_id)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        runtime
            .register_asset(asset, decimals, symbol)
            .map_err(map_native_amm_err)
    }

    fn host_credit_asset(
        &self,
        account: &str,
        asset_id: &str,
        amount: &str,
    ) -> Result<(), ServiceError> {
        let account = parse_account_id(account)?;
        let asset = parse_amm_asset_id(asset_id)?;
        let amount = amount
            .parse::<u128>()
            .map_err(|_| ServiceError::InvalidState)
            .map(rsc_core::Amount)?;
        let (_chain, runtime) = self.open_amm_runtime()?;
        runtime
            .credit_asset(account, asset, amount)
            .map_err(map_native_amm_err)
    }
}

fn asset_symbol(raw: &[u8; 8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(8);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn pay_reference_used(
    db: &RscDatabase,
    reference: &[u8; 32],
) -> Result<bool, MempoolValidationError> {
    let mut slot = b"pay-ref:".to_vec();
    slot.extend_from_slice(reference);
    db.get(ColumnFamily::Default, &slot)
        .map(|value| value.is_some())
        .map_err(|_| MempoolValidationError::ValidationUnavailable)
}

fn pay_reference_ok(reference: &str) -> bool {
    let len = reference.len();
    (1..=128).contains(&len)
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn parse_account_id(hex: &str) -> Result<AccountId, ServiceError> {
    let bytes = decode_hex(hex).map_err(|_| ServiceError::InvalidState)?;
    let raw = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ServiceError::InvalidState)?;
    Ok(AccountId(raw))
}

fn parse_amm_asset_id(hex: &str) -> Result<rsc_amm::AssetId, ServiceError> {
    let bytes = decode_hex(hex).map_err(|_| ServiceError::InvalidState)?;
    let raw = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ServiceError::InvalidState)?;
    Ok(rsc_amm::AssetId(Hash(raw)))
}

fn parse_assets_asset_id(hex: &str) -> Result<rsc_assets::AssetId, ServiceError> {
    let bytes = decode_hex(hex).map_err(|_| ServiceError::InvalidState)?;
    rsc_assets::AssetId::from_slice(&bytes).map_err(|_| ServiceError::InvalidState)
}

fn parse_pool_id(hex: &str) -> Result<rsc_amm::PoolId, ServiceError> {
    let bytes = decode_hex(hex).map_err(|_| ServiceError::InvalidState)?;
    let raw = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ServiceError::InvalidState)?;
    Ok(rsc_amm::PoolId(Hash(raw)))
}

fn parse_amount(s: &str) -> Result<rsc_core::Amount, ServiceError> {
    s.parse::<u128>()
        .map_err(|_| ServiceError::InvalidState)
        .map(rsc_core::Amount)
}

const PAY_USDT_CEILING_MAX: u128 = 1_000_000_000;
const BASE_USDT: &str = "0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2";
const PAY_SUPABASE: &str = "https://iblwrzeujxvymteqjdsu.supabase.co";
const PAY_ANON_KEY: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJzdXBhYmFzZSIsInJlZiI6ImlibHdyemV1anh2eW10ZXFqZHN1Iiwicm9sZSI6ImFub24iLCJpYXQiOjE3OTIwMDY2MDcsImV4cCI6MjEwNzU4MjYwN30.hggumNGDKTaK-7m7cVXevO-zt-9CvaHNnKX11lgkOvM";

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct PayLink {
    account: String,
    amount: String,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct PayBook {
    #[serde(default)]
    links: BTreeMap<String, PayLink>,
}

fn account_id_from_public(key: &rsc_crypto::PublicKey) -> [u8; 32] {
    let key_id = key.key_id();
    let mut builder = rsc_crypto::HashBuilder::new();
    builder.update(b"RSC/STATE/ACCOUNT-ID/V1");
    builder.update(key_id.as_bytes());
    builder.finalize().to_bytes()
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn parse_base_address(value: &str) -> Result<String, ServiceError> {
    let text = value.trim().to_ascii_lowercase();
    let bare = text.strip_prefix("0x").unwrap_or(text.as_str());
    if bare.len() != 40 || !bare.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ServiceError::InvalidState);
    }
    Ok(format!("0x{bare}"))
}

fn read_pay_book(path: &Path) -> Result<PayBook, ()> {
    if !path.exists() {
        return Ok(PayBook::default());
    }
    let text = std::fs::read_to_string(path).map_err(|_| ())?;
    serde_json::from_str(&text).map_err(|_| ())
}

fn write_pay_book(path: &Path, book: &PayBook) -> Result<(), ()> {
    let text = serde_json::to_string(book).map_err(|_| ())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|_| ())?;
    std::fs::rename(&tmp, path).map_err(|_| ())
}

fn pay_access_token(value: &str) -> Result<&str, ServiceError> {
    let token = value.trim();
    if token.len() < 20 || token.len() > 4096 {
        return Err(ServiceError::InvalidState);
    }
    if !token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(ServiceError::InvalidState);
    }
    Ok(token)
}

fn pay_move_key(account_hex: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("s{}{nanos:016x}", &account_hex[..8])
}

fn pay_client() -> Result<reqwest::Client, ()> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|_| ())
}

async fn pay_rpc(
    client: &reqwest::Client,
    token: &str,
    function: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, ()> {
    let response = client
        .post(format!("{PAY_SUPABASE}/rest/v1/rpc/{function}"))
        .header("apikey", PAY_ANON_KEY)
        .header("authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    response.json().await.map_err(|_| ())
}

fn json_u128(value: &serde_json::Value) -> Result<u128, ()> {
    if let Some(number) = value.as_u64() {
        return Ok(u128::from(number));
    }
    if let Some(number) = value.as_i64() {
        if number < 0 {
            return Err(());
        }
        return Ok(u128::from(number as u64));
    }
    let text = value.as_str().ok_or(())?;
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    text.parse().map_err(|_| ())
}

async fn pay_usdt_balance(token: &str, account_hex: &str) -> Result<u128, ()> {
    let client = pay_client()?;
    let linked = pay_rpc(&client, token, "get_my_rsc_wallet", serde_json::json!({})).await?;
    let row = linked.as_array().and_then(|rows| rows.first()).ok_or(())?;
    let linked_account = row.get("account_id").and_then(|value| value.as_str()).ok_or(())?;
    if linked_account != account_hex {
        return Err(());
    }
    let wallet = pay_rpc(&client, token, "get_my_wallet", serde_json::json!({})).await?;
    let rows = wallet.get("crypto").and_then(|value| value.as_array()).ok_or(())?;
    for row in rows {
        if row.get("asset").and_then(|value| value.as_str()) != Some("USDT") {
            continue;
        }
        if json_u128(row.get("decimals").ok_or(())?)? != 6 {
            return Err(());
        }
        return json_u128(row.get("available_minor").ok_or(())?);
    }
    Ok(0)
}

async fn pay_spend_usdt(token: &str, account_hex: &str, amount: u128, key: &str) -> Result<(), ()> {
    let amount = i64::try_from(amount).map_err(|_| ())?;
    let client = pay_client()?;
    let spent = pay_rpc(
        &client,
        token,
        "spend_my_usdt_for_rsc",
        serde_json::json!({
            "p_amount_minor": amount,
            "p_account_id": account_hex,
            "p_key": key,
        }),
    )
    .await?;
    if spent.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(())
    }
}

async fn pay_restore_usdt(token: &str, account_hex: &str, amount: u128, key: &str) -> Result<(), ()> {
    let amount = i64::try_from(amount).map_err(|_| ())?;
    let client = pay_client()?;
    let restored = pay_rpc(
        &client,
        token,
        "restore_my_usdt_from_rsc",
        serde_json::json!({
            "p_amount_minor": amount,
            "p_account_id": account_hex,
            "p_key": key,
        }),
    )
    .await?;
    if restored.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(())
    }
}

async fn base_usdt_balance(address: &str) -> Result<u128, ()> {
    let data = format!(
        "0x70a08231{}",
        format!("{:0>64}", address.trim_start_matches("0x"))
    );
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_call",
        "params": [{"to": BASE_USDT, "data": data}, "latest"]
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|_| ())?;
    let right_body = body.clone();
    let (left, right) = tokio::join!(
        base_quantity(&client, "https://mainnet.base.org", &body),
        base_quantity(&client, "https://base-rpc.publicnode.com", &right_body),
    );
    let left = left?;
    let right = right?;
    if left != right {
        return Err(());
    }
    Ok(left)
}

fn parse_eth_quantity(text: &str) -> Result<u128, ()> {
    let bare = text.trim().trim_start_matches("0x").trim_start_matches('0');
    if bare.is_empty() {
        return Ok(0);
    }
    if bare.len() > 32 || !bare.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(());
    }
    u128::from_str_radix(bare, 16).map_err(|_| ())
}

async fn base_quantity(client: &reqwest::Client, url: &str, body: &serde_json::Value) -> Result<u128, ()> {
    let response = client.post(url).json(body).send().await.map_err(|_| ())?;
    let payload: serde_json::Value = response.json().await.map_err(|_| ())?;
    let text = payload.get("result").and_then(|value| value.as_str()).ok_or(())?;
    parse_eth_quantity(text)
}

#[cfg(test)]
mod base_quantity_parse {
    use super::parse_eth_quantity;

    #[test]
    fn padded_usdt_word() {
        let word = "0x0000000000000000000000000000000000000000000000000000000386c8e2eb";
        assert_eq!(parse_eth_quantity(word), Ok(0x386c8e2eb));
    }

    #[test]
    fn zero_word() {
        let word = "0x0000000000000000000000000000000000000000000000000000000000000000";
        assert_eq!(parse_eth_quantity(word), Ok(0));
    }

    #[test]
    fn wider_than_u128() {
        let word = format!("0x1{}", "0".repeat(32));
        assert!(parse_eth_quantity(&word).is_err());
    }
}

fn pool_status_str(status: rsc_amm::PoolStatus) -> &'static str {
    match status {
        rsc_amm::PoolStatus::Created => "created",
        rsc_amm::PoolStatus::Active => "active",
        rsc_amm::PoolStatus::Paused => "paused",
    }
}

fn rpc_pool_from(
    pool: &rsc_amm::LiquidityPool,
    assets: &rsc_assets::AssetLedger,
) -> Result<RpcPool, ServiceError> {
    let asset_a = rsc_amm::native::assets_asset_id(pool.identity.asset_a);
    let asset_b = rsc_amm::native::assets_asset_id(pool.identity.asset_b);
    let decimals_a = assets
        .decimals(&asset_a)
        .map_err(|_| ServiceError::InvalidState)?;
    let decimals_b = assets
        .decimals(&asset_b)
        .map_err(|_| ServiceError::InvalidState)?;
    Ok(RpcPool {
        pool_id: encode_hex(&pool.pool_id.0 .0),
        asset_a: encode_hex(&pool.identity.asset_a.0 .0),
        asset_b: encode_hex(&pool.identity.asset_b.0 .0),
        fee_bps: pool.identity.fee_bps.get(),
        status: pool_status_str(pool.status).to_owned(),
        reserve_a: pool.reserves.reserve_a.0.to_string(),
        reserve_b: pool.reserves.reserve_b.0.to_string(),
        total_supply: pool.total_supply.0.to_string(),
        locked_supply: pool.locked_supply.0.to_string(),
        decimals_a,
        decimals_b,
    })
}

fn map_amm_read_err(err: rsc_amm::AmmError) -> ServiceError {
    match err {
        rsc_amm::AmmError::PoolNotFound => ServiceError::NotFound,
        rsc_amm::AmmError::SwapNotPermitted
        | rsc_amm::AmmError::MintNotPermitted
        | rsc_amm::AmmError::BurnNotPermitted
        | rsc_amm::AmmError::InvalidPoolStatus
        | rsc_amm::AmmError::InvalidReserves
        | rsc_amm::AmmError::InsufficientLiquidity
        | rsc_amm::AmmError::ZeroAmount
        | rsc_amm::AmmError::InvalidPair
        | rsc_amm::AmmError::UnbalancedDeposit
        | rsc_amm::AmmError::AssetNotRegistered
        | rsc_amm::AmmError::ZeroSupply
        | rsc_amm::AmmError::Overflow
        | rsc_amm::AmmError::Underflow
        | rsc_amm::AmmError::DivisionByZero
        | rsc_amm::AmmError::ConversionFailed
        | rsc_amm::AmmError::InvariantViolation
        | rsc_amm::AmmError::QuoteExpired
        | rsc_amm::AmmError::InvalidFee
        | rsc_amm::AmmError::InvalidEncoding => ServiceError::InvalidState,
        _ => ServiceError::Internal,
    }
}

fn map_native_amm_err(err: rsc_amm::NativeAmmError) -> ServiceError {
    match err {
        rsc_amm::NativeAmmError::Amm(inner) => map_amm_read_err(inner),
        rsc_amm::NativeAmmError::Storage | rsc_amm::NativeAmmError::State(_) => {
            ServiceError::Internal
        }
        _ => ServiceError::Internal,
    }
}

impl NodeService for NodeRpc {
    fn chain_id(&self) -> ServiceFut<'_, String> {
        ready(self.chain_id.to_string())
    }

    fn node_info(&self) -> ServiceFut<'_, RpcNodeInfo> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let block = match tip_block(&chain.store) {
            Ok(block) => block,
            Err(err) => return failed(err),
        };
        let hash = match block.block_hash() {
            Ok(hash) => hash,
            Err(_) => return failed(ServiceError::Internal),
        };
        ready(RpcNodeInfo {
            node_id: "rsc-node".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            network_id: self.network_id.clone(),
            chain_id: self.chain_id.to_string(),
            protocol_version: block.header.version.to_string(),
            sync_status: if keeper::enabled()
                && (block.header.height.0 == 0 || !keeper::state_matches_tip(&chain))
            {
                "syncing".into()
            } else {
                "synced".into()
            },
            latest_height: block.header.height.0,
            latest_block_hash: hash_hex(&hash),
            currency_name: rsc_rpc::NATIVE_CURRENCY_NAME.into(),
            currency_symbol: rsc_rpc::NATIVE_CURRENCY_SYMBOL.into(),
            currency_decimals: rsc_rpc::NATIVE_CURRENCY_DECIMALS,
            currency_logo: rsc_rpc::NATIVE_CURRENCY_LOGO.into(),
        })
    }

    fn rpc_endpoints(&self) -> ServiceFut<'_, Vec<RpcEndpoint>> {
        ready(Vec::new())
    }

    fn status(&self) -> ServiceFut<'_, RpcStatus> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let block = match tip_block(&chain.store) {
            Ok(block) => block,
            Err(err) => return failed(err),
        };
        let hash = match block.block_hash() {
            Ok(hash) => hash,
            Err(_) => return failed(ServiceError::Internal),
        };
        let (epoch, finalized_height) = match chain.consensus.as_ref() {
            Some(engine) => {
                let epoch = engine.state().epoch;
                let finalized_height = match load_finality(&chain.store, &engine.state().committee)
                {
                    Ok(Some(finality)) => finality.finalized_height,
                    Ok(None) => 0,
                    Err(err) => return failed(err),
                };
                (epoch, finalized_height)
            }
            None => (0, 0),
        };
        ready(RpcStatus {
            syncing: false,
            latest_height: block.header.height.0,
            latest_block_hash: hash_hex(&hash),
            epoch,
            finalized_height,
        })
    }

    fn create_wallet(
        &self,
        public_key: &str,
        signed_transaction: &str,
    ) -> ServiceFut<'_, RpcWalletCreated> {
        let opening = match opening_from_client(public_key, signed_transaction) {
            Ok(opening) => opening,
            Err(err) => return failed(err),
        };
        let response = created_wallet(&opening);
        if let Err(err) = queue_opening(&self.wallets, opening) {
            return failed(err);
        }
        ready(response)
    }

    fn node_link(&self) -> ServiceFut<'_, RpcNodeLink> {
        let guard = match self.operator.lock() {
            Ok(guard) => guard,
            Err(_) => return failed(ServiceError::Internal),
        };
        ready(link_response(guard.as_ref(), ""))
    }

    fn create_node_link(&self) -> ServiceFut<'_, RpcNodeLink> {
        let mut guard = match self.operator.lock() {
            Ok(guard) => guard,
            Err(_) => return failed(ServiceError::Internal),
        };
        if guard.is_some() {
            return failed(ServiceError::InvalidState);
        }
        let (wallet, proof) = match rsc_wallet::operator::OperatorProof::create() {
            Ok(pair) => pair,
            Err(_) => return failed(ServiceError::Internal),
        };
        if save_operator(&self.operator_path, &proof).is_err() {
            return failed(ServiceError::Internal);
        }
        names::ensure_public_name(
            &self.names,
            "reeskova",
            proof.address(),
            &proof.account_id_hex(),
            &proof.public_key_hex(),
        );
        let phrase = wallet.seed_phrase().to_string();
        if let Ok(opening) = creation_transaction(&wallet) {
            offer_account(self, opening);
        }
        let response = link_response(Some(&proof), &phrase);
        *guard = Some(proof);
        ready(response)
    }

    fn link_node_phrase(&self, phrase: &str) -> ServiceFut<'_, RpcNodeLink> {
        let mut guard = match self.operator.lock() {
            Ok(guard) => guard,
            Err(_) => return failed(ServiceError::Internal),
        };
        let (wallet, proof) = match rsc_wallet::operator::OperatorProof::from_phrase(phrase) {
            Ok(pair) => pair,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        if let Some(existing) = guard.as_ref() {
            if existing.address() == proof.address() {
                return ready(link_response(Some(existing), ""));
            }
            return failed(ServiceError::InvalidState);
        }
        if save_operator(&self.operator_path, &proof).is_err() {
            return failed(ServiceError::Internal);
        }
        names::ensure_public_name(
            &self.names,
            "reeskova",
            proof.address(),
            &proof.account_id_hex(),
            &proof.public_key_hex(),
        );
        if let Ok(opening) = creation_transaction(&wallet) {
            offer_account(self, opening);
        }
        let response = link_response(Some(&proof), "");
        *guard = Some(proof);
        ready(response)
    }

    fn link_node_proof(
        &self,
        address: &str,
        public_key: &str,
        signature: &str,
    ) -> ServiceFut<'_, RpcNodeLink> {
        let mut guard = match self.operator.lock() {
            Ok(guard) => guard,
            Err(_) => return failed(ServiceError::Internal),
        };
        let proof =
            match rsc_wallet::operator::OperatorProof::verify_hex(address, public_key, signature) {
                Ok(proof) => proof,
                Err(_) => return failed(ServiceError::InvalidState),
            };
        if let Some(existing) = guard.as_ref() {
            if existing.address() == proof.address() {
                return ready(link_response(Some(existing), ""));
            }
            return failed(ServiceError::InvalidState);
        }
        if save_operator(&self.operator_path, &proof).is_err() {
            return failed(ServiceError::Internal);
        }
        names::ensure_public_name(
            &self.names,
            "reeskova",
            proof.address(),
            &proof.account_id_hex(),
            &proof.public_key_hex(),
        );
        let response = link_response(Some(&proof), "");
        *guard = Some(proof);
        ready(response)
    }

    fn register_named_wallet(
        &self,
        name: &str,
        password: &str,
        public_key: &str,
        signed_transaction: &str,
        name_claim: &str,
    ) -> ServiceFut<'_, RpcWalletCreated> {
        let (_, display) = match names::normalize(name) {
            Ok(pair) => pair,
            Err(()) => return failed(ServiceError::InvalidState),
        };
        let opening = match opening_from_client(public_key, signed_transaction) {
            Ok(opening) => opening,
            Err(err) => return failed(err),
        };
        let wire = match decode_hex(name_claim) {
            Ok(wire) => wire,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let claim = match names::read_signed_claim(&wire) {
            Ok(claim) => claim,
            Err(()) => return failed(ServiceError::InvalidState),
        };
        let created = created_wallet(&opening);
        if claim.name != display
            || claim.public_key != created.public_key
            || claim.account_id != created.account_id
            || claim.address != created.address
        {
            return failed(ServiceError::InvalidState);
        }
        if self.names.lookup(&display).is_ok() {
            return failed(ServiceError::NameTaken);
        }
        let (password_salt, password_hash) = match names::seal_password(password) {
            Ok(sealed) => sealed,
            Err(err) => return failed(password_error(err)),
        };
        let record = names::NameRecord {
            name: display,
            address: created.address.clone(),
            account_id: created.account_id.clone(),
            public_key: created.public_key.clone(),
            password_salt,
            password_hash,
        };
        if self.names.insert(record).is_err() {
            return failed(ServiceError::NameTaken);
        }
        if self.names.queue_wire(wire).is_err() {
            return failed(ServiceError::NameTaken);
        }
        if let Err(err) = queue_opening(&self.wallets, opening) {
            return failed(err);
        }
        ready(created)
    }

    fn open_named_wallet(
        &self,
        name: &str,
        phrase: &str,
        password: &str,
    ) -> ServiceFut<'_, rsc_rpc::RpcWallet> {
        let record = match self.names.lookup(name) {
            Ok(record) => record,
            Err(()) => return failed(ServiceError::NotFound),
        };
        let password_ok = if record.password_hash.is_empty() {
            true
        } else {
            match names::password_matches(&record, password) {
                Ok(ok) => ok,
                Err(err) => return failed(password_error(err)),
            }
        };
        if !password_ok {
            return failed(ServiceError::InvalidState);
        }
        let wallet = match rsc_wallet::Wallet::from_phrase(phrase) {
            Ok(wallet) => wallet,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        if wallet.account_id_hex() != record.account_id || wallet.address() != record.address {
            return failed(ServiceError::InvalidState);
        }
        if names::needs_rehash(&record) {
            if let Ok((salt, hash)) = names::seal_password(password) {
                let _ = self
                    .names
                    .replace_password(name, &record.account_id, salt, hash);
            }
        }
        ready(wallet_response(&wallet))
    }

    fn reset_named_password(
        &self,
        name: &str,
        phrase: &str,
        password: &str,
    ) -> ServiceFut<'_, rsc_rpc::RpcWallet> {
        let record = match self.names.lookup(name) {
            Ok(record) => record,
            Err(()) => return failed(ServiceError::NotFound),
        };
        let wallet = match rsc_wallet::Wallet::from_phrase(phrase) {
            Ok(wallet) => wallet,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        if wallet.account_id_hex() != record.account_id || wallet.address() != record.address {
            return failed(ServiceError::InvalidState);
        }
        let (password_salt, password_hash) = match names::seal_password(password) {
            Ok(sealed) => sealed,
            Err(err) => return failed(password_error(err)),
        };
        if self
            .names
            .replace_password(name, &record.account_id, password_salt, password_hash)
            .is_err()
        {
            return failed(ServiceError::Internal);
        }
        ready(wallet_response(&wallet))
    }

    fn issue_pay_asset(
        &self,
        account: &str,
        asset: &str,
        amount: &str,
        reference: &str,
        public_key: &str,
        signature: &str,
    ) -> ServiceFut<'_, &'static str> {
        let _ = (account, asset, amount, reference, public_key, signature);
        // La emisión entra en un bloque firmada por el operador. No se acredita fuera de la cadena.
        failed(ServiceError::Unavailable)
    }

    fn redeem_pay_asset(
        &self,
        account: &str,
        asset: &str,
        amount: &str,
        reference: &str,
        public_key: &str,
        signature: &str,
    ) -> ServiceFut<'_, &'static str> {
        let _ = (account, asset, amount, reference, public_key, signature);
        // El retiro entra en un bloque firmado por la cuenta. No se debita fuera de la cadena.
        failed(ServiceError::Unavailable)
    }

    fn claim_pay_deposit(
        &self,
        _account: &str,
        _public_key: &str,
        _signature: &str,
        _base_address: &str,
        _access_token: &str,
    ) -> ServiceFut<'_, &'static str> {
        // El saldo ya no se lee de un servicio externo. La emisión la firma el operador.
        failed(ServiceError::Unavailable)
    }

    fn lookup_name(&self, name: &str) -> ServiceFut<'_, rsc_rpc::RpcNameRecord> {
        match self.names.lookup(name) {
            Ok(record) => ready(rsc_rpc::RpcNameRecord {
                name: record.name,
                address: record.address,
                account_id: record.account_id,
                public_key: record.public_key,
            }),
            Err(()) => failed(ServiceError::NotFound),
        }
    }
}

fn wallet_response(wallet: &rsc_wallet::Wallet) -> rsc_rpc::RpcWallet {
    rsc_rpc::RpcWallet {
        address: wallet.address().to_string(),
        account_id: wallet.account_id_hex(),
        public_key: wallet.public_key_hex(),
        signing_key: wallet.signing_key_hex(),
        seed_phrase: wallet.seed_phrase().to_string(),
    }
}

impl ChainService for NodeRpc {
    fn block_by_hash(&self, block_hash: &str) -> ServiceFut<'_, RpcBlock> {
        let bytes = match decode_hex(block_hash) {
            Ok(bytes) => bytes,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let hash = match <[u8; 32]>::try_from(bytes.as_slice()) {
            Ok(bytes) => BlockHash(Hash(bytes)),
            Err(_) => return failed(ServiceError::InvalidState),
        };
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let block = match chain.store.get_block(&hash) {
            Ok(Some(block)) => block,
            Ok(None) => return failed(ServiceError::NotFound),
            Err(_) => return failed(ServiceError::Internal),
        };
        match rpc_block(&block) {
            Ok(block) => ready(block),
            Err(err) => failed(err),
        }
    }

    fn block_by_height(&self, height: u64) -> ServiceFut<'_, RpcBlock> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let hash = match chain.store.get_block_by_height(BlockHeight(height)) {
            Ok(Some(hash)) => hash,
            Ok(None) => return failed(ServiceError::NotFound),
            Err(_) => return failed(ServiceError::Internal),
        };
        let block = match chain.store.get_block(&hash) {
            Ok(Some(block)) => block,
            Ok(None) => return failed(ServiceError::NotFound),
            Err(_) => return failed(ServiceError::Internal),
        };
        match rpc_block(&block) {
            Ok(block) => ready(block),
            Err(err) => failed(err),
        }
    }

    fn raw_block_range(&self, start: u64, end: u64) -> ServiceFut<'_, Vec<String>> {
        if end < start || end.saturating_sub(start) >= keeper::RANGE_BLOCKS {
            return failed(ServiceError::InvalidState);
        }
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let mut blocks = Vec::new();
        let mut bytes = 0usize;
        for height in start..=end {
            let hash = match chain.store.get_block_by_height(BlockHeight(height)) {
                Ok(Some(hash)) => hash,
                Ok(None) => break,
                Err(_) => return failed(ServiceError::Internal),
            };
            let block = match chain.store.get_block(&hash) {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(_) => return failed(ServiceError::Internal),
            };
            let encoded = match encode_block(&block) {
                Ok(encoded) => encoded,
                Err(_) => return failed(ServiceError::Internal),
            };
            if !blocks.is_empty() && bytes.saturating_add(encoded.len()) > 900_000 {
                break;
            }
            bytes = bytes.saturating_add(encoded.len());
            blocks.push(encode_hex(&encoded));
        }
        if blocks.is_empty() {
            failed(ServiceError::NotFound)
        } else {
            ready(blocks)
        }
    }

    fn state_snapshot(&self) -> ServiceFut<'_, String> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        match keeper::export_snapshot(&chain) {
            Ok(bytes) => ready(encode_hex(&bytes)),
            Err(_) => failed(ServiceError::Unavailable),
        }
    }

    fn transaction(&self, tx_hash: &str) -> ServiceFut<'_, RpcTransaction> {
        match self.find_transaction(tx_hash) {
            Ok(tx) => ready(tx),
            Err(err) => failed(err),
        }
    }

    fn account_transactions(
        &self,
        account: &str,
        limit: usize,
        before: Option<u64>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.account_history(account, limit, before) {
            Ok(page) => ready(page),
            Err(err) => failed(err),
        }
    }
}

impl TransactionService for NodeRpc {
    fn submit_signed(&self, signed_tx: &[u8]) -> ServiceFut<'_, RpcSubmitResult> {
        if social::is_social_payload(signed_tx) {
            return match self.social.apply_local(signed_tx, unix_now()) {
                Ok(hash) => {
                    if let Some(wire) = self.social.wire_of(&hash) {
                        self.publish_gossip(wire);
                    }
                    ready(RpcSubmitResult {
                        transaction_hash: hash,
                    })
                }
                Err(err) => failed(map_social(err)),
            };
        }
        match self.pool.insert(signed_tx.to_vec()) {
            Ok(hash) => {
                self.publish_gossip(signed_tx.to_vec());
                ready(RpcSubmitResult {
                    transaction_hash: encode_hex(&hash.0 .0),
                })
            }
            Err(_) => failed(ServiceError::InvalidTransaction),
        }
    }
}

impl SocialService for NodeRpc {
    fn social_profile(&self, account: &str) -> ServiceFut<'_, serde_json::Value> {
        match self.social.profile(account) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_profile_by_handle(&self, handle: &str) -> ServiceFut<'_, serde_json::Value> {
        match self.social.profile_by_handle(handle) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_feed(
        &self,
        account: &str,
        tab: &str,
        after: Option<String>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.social.feed(account, tab, after.as_deref()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_post(&self, post_hash: &str) -> ServiceFut<'_, serde_json::Value> {
        match self.social.post(post_hash) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_follows(&self, account: &str) -> ServiceFut<'_, serde_json::Value> {
        match self.social.follows(account) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_profile_posts(
        &self,
        account: &str,
        viewer: &str,
        after: Option<String>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.social.profile_posts(account, viewer, after.as_deref()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_stories(&self, account: &str) -> ServiceFut<'_, serde_json::Value> {
        match self.social.stories(account, unix_now()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_followers(
        &self,
        account: &str,
        after: Option<String>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.social.followers(account, after.as_deref()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_notices(
        &self,
        account: &str,
        after: Option<String>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.social.notices(account, after.as_deref()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_mailbox(
        &self,
        account: &str,
        after: Option<String>,
    ) -> ServiceFut<'_, serde_json::Value> {
        match self.social.mailbox(account, after.as_deref()) {
            Ok(value) => ready(value),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_put_mail(
        &self,
        signed_transaction: &str,
        ciphertext: &str,
    ) -> ServiceFut<'_, serde_json::Value> {
        let raw = match decode_hex(signed_transaction) {
            Ok(raw) => raw,
            Err(_) => return failed(ServiceError::InvalidState),
        };
        match self.social.put_mail(&raw, ciphertext, unix_now()) {
            Ok(hash) => {
                if let Some(wire) = self.social.wire_of(&hash) {
                    self.publish_gossip(wire);
                }
                if let Some(frame) = self.social.mailbox_frame(&hash) {
                    self.publish_gossip(frame);
                }
                ready(serde_json::json!({
                    "transaction_hash": hash,
                    "mail_hash": hash
                }))
            }
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_put_media(&self, data: &str) -> ServiceFut<'_, serde_json::Value> {
        let bytes = match social_b64(data) {
            Ok(bytes) => bytes,
            Err(err) => return failed(err),
        };
        match self.social.put_media(&bytes) {
            Ok(hash) => ready(serde_json::json!({ "hash": hash })),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_put_media_bytes(&self, bytes: Vec<u8>) -> ServiceFut<'_, serde_json::Value> {
        match self.social.put_large_media(&bytes) {
            Ok(hash) => ready(serde_json::json!({ "hash": hash, "url": format!("/media/{hash}") })),
            Err(err) => failed(map_social(err)),
        }
    }

    fn social_get_media(&self, hash: &str) -> ServiceFut<'_, serde_json::Value> {
        if let Ok((size, head)) = self.social.media_head(hash) {
            if size > social::MAX_MEDIA as u64 {
                let video = (head.len() >= 8 && &head[4..8] == b"ftyp")
                    || head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]);
                return ready(serde_json::json!({
                    "hash": hash,
                    "size": size,
                    "kind": if video { "video" } else { "image" },
                    "url": format!("/media/{hash}")
                }));
            }
        }
        match self.social.get_media(hash) {
            Ok(bytes) => ready(serde_json::json!({
                "hash": hash,
                "data": social::encode_b64(&bytes)
            })),
            Err(err) => failed(map_social(err)),
        }
    }
}

impl StateService for NodeRpc {
    fn account(&self, account: &str) -> ServiceFut<'_, RpcAccount> {
        match self.read_account(account) {
            Ok((balance, nonce)) => ready(RpcAccount {
                account: account.to_string(),
                balance: balance.to_string(),
                nonce,
            }),
            Err(err) => failed(err),
        }
    }

    fn balance(&self, account: &str) -> ServiceFut<'_, RpcBalance> {
        match self.read_account(account) {
            Ok((balance, _)) => ready(RpcBalance {
                account: account.to_string(),
                balance: balance.to_string(),
            }),
            Err(err) => failed(err),
        }
    }
}

impl AmmService for NodeRpc {
    fn assets(&self) -> ServiceFut<'_, Vec<RpcAsset>> {
        match self.read_assets() {
            Ok(assets) => ready(assets),
            Err(err) => failed(err),
        }
    }

    fn asset_balance(&self, account: &str, asset_id: &str) -> ServiceFut<'_, RpcAssetBalance> {
        match self.read_asset_balance(account, asset_id) {
            Ok(balance) => ready(RpcAssetBalance { balance }),
            Err(err) => failed(err),
        }
    }

    fn asset_balances(
        &self,
        account: &str,
    ) -> ServiceFut<'_, std::collections::BTreeMap<String, String>> {
        match self.read_asset_balances(account) {
            Ok(map) => ready(map),
            Err(err) => failed(err),
        }
    }

    fn pools(&self) -> ServiceFut<'_, Vec<RpcPool>> {
        match self.read_pools() {
            Ok(pools) => ready(pools),
            Err(err) => failed(err),
        }
    }

    fn pool(&self, pool_id: &str) -> ServiceFut<'_, RpcPool> {
        match self.read_pool(pool_id) {
            Ok(pool) => ready(pool),
            Err(err) => failed(err),
        }
    }

    fn quote_swap(
        &self,
        pool_id: &str,
        token_in: &str,
        token_out: &str,
        amount_in: Option<&str>,
        amount_out: Option<&str>,
    ) -> ServiceFut<'_, RpcSwapQuote> {
        match self.read_quote_swap(pool_id, token_in, token_out, amount_in, amount_out) {
            Ok(quote) => ready(quote),
            Err(err) => failed(err),
        }
    }

    fn quote_add_liquidity(
        &self,
        pool_id: &str,
        max_amount_a: &str,
        max_amount_b: &str,
    ) -> ServiceFut<'_, RpcAddLiquidityQuote> {
        match self.read_quote_add_liquidity(pool_id, max_amount_a, max_amount_b) {
            Ok(quote) => ready(quote),
            Err(err) => failed(err),
        }
    }

    fn lp_position(&self, pool_id: &str, account: &str) -> ServiceFut<'_, RpcLpPosition> {
        match self.read_lp_position(pool_id, account) {
            Ok(pos) => ready(pos),
            Err(err) => failed(err),
        }
    }

    fn admin_register_asset(
        &self,
        asset_id: &str,
        decimals: u8,
        symbol: &str,
    ) -> ServiceFut<'_, ()> {
        match self.host_register_asset(asset_id, decimals, symbol) {
            Ok(()) => ready(()),
            Err(err) => failed(err),
        }
    }

    fn admin_credit_asset(
        &self,
        account: &str,
        asset_id: &str,
        amount: &str,
    ) -> ServiceFut<'_, ()> {
        match self.host_credit_asset(account, asset_id, amount) {
            Ok(()) => ready(()),
            Err(err) => failed(err),
        }
    }
}

impl ConsensusService for NodeRpc {
    fn validators(&self) -> ServiceFut<'_, Vec<RpcValidator>> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let members = chain
            .consensus
            .as_ref()
            .map(|engine| engine.state().committee.members.clone())
            .unwrap_or_default();
        let mut validators = Vec::new();
        for member in &members {
            let Ok(voting_power) = u64::try_from(member.voting_power) else {
                return failed(ServiceError::Internal);
            };
            validators.push(RpcValidator {
                validator_id: encode_hex(&member.validator_id.0),
                public_key: encode_hex(&member.public_key.to_bytes()),
                voting_power,
                status: "eligible".into(),
            });
        }
        ready(validators)
    }

    fn finality(&self) -> ServiceFut<'_, RpcFinality> {
        let chain = match self.lock_chain() {
            Ok(chain) => chain,
            Err(err) => return failed(err),
        };
        let Some(engine) = chain.consensus.as_ref() else {
            return failed(ServiceError::ConsensusUnavailable);
        };
        match load_finality(&chain.store, &engine.state().committee) {
            Ok(Some(finality)) => ready(finality),
            Ok(None) => failed(ServiceError::ConsensusUnavailable),
            Err(err) => failed(err),
        }
    }
}

impl NodeRpc {
    fn publish_gossip(&self, bytes: Vec<u8>) {
        if let Ok(slot) = self.outbound.lock() {
            if let Some(handle) = slot.as_ref() {
                let _ = handle.publish(GossipTopic::Transactions, bytes);
            }
        }
    }

    fn read_account(&self, account: &str) -> Result<(u128, u64), ServiceError> {
        let bytes = decode_hex(account).map_err(|_| ServiceError::InvalidState)?;
        let raw = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ServiceError::InvalidState)?;
        let chain = self.lock_chain()?;
        let account = chain
            .state
            .get_account(&AccountId(raw).into())
            .map_err(|_| ServiceError::Internal)?
            .ok_or(ServiceError::NotFound)?;
        Ok((account.native_balance(), account.nonce()))
    }

    fn account_history(
        &self,
        account: &str,
        limit: usize,
        before: Option<u64>,
    ) -> Result<serde_json::Value, ServiceError> {
        let bytes = decode_hex(account).map_err(|_| ServiceError::InvalidState)?;
        let raw = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| ServiceError::InvalidState)?;
        {
            let chain = self.lock_chain()?;
            self.account_txs
                .catch_up(&chain.store)
                .map_err(|_| ServiceError::Internal)?;
        }
        self.account_txs
            .page(&raw, limit, before)
            .map_err(|_| ServiceError::Internal)
    }

    fn find_transaction(&self, tx_hash: &str) -> Result<RpcTransaction, ServiceError> {
        let bytes = decode_hex(tx_hash).map_err(|_| ServiceError::InvalidState)?;
        if bytes.len() != 32 {
            return Err(ServiceError::InvalidState);
        }
        let chain = self.lock_chain()?;
        let blocks = canonical_blocks(&chain.store).map_err(|_| ServiceError::Internal)?;
        let mut index = 0u64;
        for block in &blocks {
            let block_hash = block.block_hash().map_err(|_| ServiceError::Internal)?;
            for raw in &block.transactions {
                if rsc_ledger::is_wallet_name_envelope(&raw.0) || rsc_ledger::is_payout_note(&raw.0) {
                    let id = encode_hex(&rsc_crypto::hash(&raw.0).to_bytes());
                    if id == tx_hash {
                        return Ok(RpcTransaction {
                            hash: tx_hash.to_string(),
                            raw: encode_hex(&raw.0),
                            status: "included".into(),
                            block_height: Some(block.header.height.0),
                            block_hash: Some(hash_hex(&block_hash)),
                            index: Some(index),
                        });
                    }
                    index = index.checked_add(1).ok_or(ServiceError::Internal)?;
                    continue;
                }
                if rsc_ledger::is_social_envelope(&raw.0) {
                    if social::envelope_id(&raw.0).as_deref() == Some(tx_hash) {
                        return Ok(RpcTransaction {
                            hash: tx_hash.to_string(),
                            raw: encode_hex(&raw.0),
                            status: "included".into(),
                            block_height: Some(block.header.height.0),
                            block_hash: Some(hash_hex(&block_hash)),
                            index: Some(index),
                        });
                    }
                    index = index.checked_add(1).ok_or(ServiceError::Internal)?;
                    continue;
                }
                let transaction = Transaction::from_canonical_bytes(&raw.0)
                    .map_err(|_| ServiceError::Internal)?;
                let id = encode_hex(transaction.id().0.as_bytes());
                if id == tx_hash {
                    return Ok(RpcTransaction {
                        hash: id,
                        raw: encode_hex(&raw.0),
                        status: "included".into(),
                        block_height: Some(block.header.height.0),
                        block_hash: Some(hash_hex(&block_hash)),
                        index: Some(index),
                    });
                }
                index = index.checked_add(1).ok_or(ServiceError::Internal)?;
            }
        }
        Err(ServiceError::NotFound)
    }
}

fn replay_names(book: &names::NameBook, store: &RocksDbChainStore) {
    let Ok(hashes) = canonical_hashes(store) else {
        return;
    };
    for hash in hashes {
        let Ok(Some(block)) = store.get_block(&hash) else {
            break;
        };
        for raw in &block.transactions {
            if rsc_ledger::is_wallet_name_envelope(&raw.0) {
                book.ingest_included(&raw.0);
            }
        }
    }
}

fn replay_social(book: &social::SocialBook, store: &RocksDbChainStore) {
    let Ok(hashes) = canonical_hashes(store) else {
        return;
    };
    for hash in hashes {
        let Ok(Some(block)) = store.get_block(&hash) else {
            break;
        };
        let block_hash = encode_hex(&hash.0 .0);
        for raw in &block.transactions {
            if rsc_ledger::is_social_envelope(&raw.0) {
                let _ = book.ingest_included(
                    &raw.0,
                    &block_hash,
                    block.header.height.0,
                    block.header.timestamp.0,
                );
            }
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn map_social(err: social::SocialError) -> ServiceError {
    match err {
        social::SocialError::NotFound => ServiceError::NotFound,
        social::SocialError::Rejected => ServiceError::InvalidTransaction,
        social::SocialError::Invalid => ServiceError::InvalidState,
        social::SocialError::Internal => ServiceError::Internal,
    }
}

fn social_b64(data: &str) -> Result<Vec<u8>, ServiceError> {
    social::bytes_from_b64(data).map_err(map_social)
}

fn block_ids(block: &Block) -> Result<Vec<rsc_ledger::TransactionId>, String> {
    let mut ids = Vec::new();
    for raw in &block.transactions {
        if rsc_ledger::is_block_note(&raw.0) {
            continue;
        }
        let transaction =
            Transaction::from_canonical_bytes(&raw.0).map_err(|err| err.to_string())?;
        ids.push(transaction.id());
    }
    Ok(ids)
}

/// Último ledger calculado por base. Solo se leen los bloques nuevos.
static LEDGER_CACHE: Mutex<BTreeMap<PathBuf, (BlockHash, u64, Ledger)>> =
    Mutex::new(BTreeMap::new());

fn rebuild_ledger(store: &RocksDbChainStore) -> Result<Ledger, String> {
    let tip = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let key = store.database().path().to_path_buf();
    let cached = LEDGER_CACHE
        .lock()
        .map_err(|err| err.to_string())?
        .get(&key)
        .cloned();
    let mut fresh = Vec::new();
    let mut current = tip;
    let mut base = None;
    let mut expected: Option<u64> = None;
    let mut top: Option<u64> = None;
    loop {
        if let Some((hash, height, ledger)) = cached.as_ref() {
            if *hash == current && expected.is_none_or(|want| want == *height) {
                base = Some(ledger.clone());
                break;
            }
        }
        let block = store
            .get_block(&current)
            .map_err(|err| err.to_string())?
            .ok_or("bloque ausente")?;
        if block.block_hash().map_err(|err| err.to_string())? != current {
            return Err("hash de bloque distinto".into());
        }
        let height = block.header.height.0;
        if expected.is_some_and(|want| want != height) {
            return Err("altura inconsistente".into());
        }
        top.get_or_insert(height);
        let parent = block.header.previous_block_hash;
        let ids = block_ids(&block)?;
        if !ids.is_empty() {
            fresh.push(ids);
        }
        if height == 0 {
            if parent != BlockHash::ZERO {
                return Err("genesis inconsistente".into());
            }
            break;
        }
        expected = Some(height - 1);
        current = parent;
    }
    let mut ledger = base.unwrap_or_default();
    let height = top
        .or_else(|| cached.as_ref().map(|(_, height, _)| *height))
        .unwrap_or(0);
    for ids in fresh.into_iter().rev() {
        for id in ids {
            ledger.append(id).map_err(|err| err.to_string())?;
        }
    }
    let mut cache = LEDGER_CACHE.lock().map_err(|err| err.to_string())?;
    if cache.len() > 16 && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, (tip, height, ledger.clone()));
    Ok(ledger)
}

fn canonical_hashes(store: &RocksDbChainStore) -> Result<Vec<BlockHash>, String> {
    let mut current = store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        .ok_or("falta tip")?;
    let mut toward_genesis = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current) {
            return Err("ciclo en la cadena".into());
        }
        let block = store
            .get_block(&current)
            .map_err(|err| err.to_string())?
            .ok_or("bloque ausente")?;
        let hash = block.block_hash().map_err(|err| err.to_string())?;
        if hash != current {
            return Err("hash de bloque distinto".into());
        }
        let parent = block.header.previous_block_hash;
        let is_genesis = block.header.height == BlockHeight::GENESIS;
        toward_genesis.push((hash, block.header.height, parent));
        if is_genesis {
            if parent != BlockHash::ZERO {
                return Err("genesis inconsistente".into());
            }
            break;
        }
        current = parent;
    }
    toward_genesis.reverse();
    for (index, (_, height, parent)) in toward_genesis.iter().enumerate() {
        let expected = u64::try_from(index).map_err(|_| "altura inconsistente")?;
        if *height != BlockHeight(expected) {
            return Err("altura inconsistente".into());
        }
        if index == 0 && *parent != BlockHash::ZERO {
            return Err("genesis inconsistente".into());
        }
        if index > 0 && *parent != toward_genesis[index - 1].0 {
            return Err("padre distinto".into());
        }
    }
    Ok(toward_genesis.into_iter().map(|(hash, _, _)| hash).collect())
}

fn canonical_blocks(store: &RocksDbChainStore) -> Result<Vec<Block>, String> {
    let hashes = canonical_hashes(store)?;
    let mut blocks = Vec::with_capacity(hashes.len());
    for hash in hashes {
        blocks.push(
            store
                .get_block(&hash)
                .map_err(|err| err.to_string())?
                .ok_or("bloque ausente")?,
        );
    }
    Ok(blocks)
}

fn share_database(db: Arc<RscDatabase>) -> Result<(State, RocksDbChainStore), StateError> {
    let state = State::open(Arc::clone(&db))?;
    let store = RocksDbChainStore::from_shared(db);
    Ok((state, store))
}

fn open_database(config: &Config) -> Result<RscDatabase, StorageError> {
    RscDatabase::open(
        &config.data_dir,
        DatabaseConfig {
            max_value_size: MAX_VALUE_SIZE,
            network_id: config.network_id.clone(),
            chain_id: config.chain_id.to_string(),
        },
    )
}

fn default_rpc_bind() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 8545))
}

fn parse_rpc_bind(value: &str) -> Result<SocketAddr, String> {
    value
        .parse::<SocketAddr>()
        .map_err(|_| "rpc-bind inválido".to_string())
}

fn parse_cors_origin(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("rpc-cors vacío".into());
    }
    if value.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
        return Err("rpc-cors inválido".into());
    }
    Ok(value.to_string())
}

/// Flags: `--data-dir`, `--network-id`, `--chain-id`, `--genesis`,
/// `--amm-admin-token`, `--rpc-bind <ip:port>`, `--rpc-cors <origin>` (repetible),
/// `--rpc-public-url <url>`, `--rpc-seed <url>` (repetible).
/// `RSC_RPC_BIND` / `RSC_RPC_PUBLIC_URL` / `RSC_RPC_SEEDS` (CSV) como respaldo.
/// Sin `--rpc-bind`, el bind es `127.0.0.1:8545`.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let from_env = env::var("RSC_RPC_BIND").ok();
    parse_args_with_rpc_env(args, from_env.as_deref())
}

fn parse_args_with_rpc_env(
    args: impl IntoIterator<Item = String>,
    rpc_bind_env: Option<&str>,
) -> Result<Config, String> {
    let mut data_dir = None;
    let mut network_id = None;
    let mut chain_id = None;
    let mut genesis = None;
    let mut amm_admin_token = None;
    let mut rpc_bind = None;
    let mut rpc_cors = Vec::new();
    let mut rpc_public_url = None;
    let mut rpc_seeds = Vec::new();
    let mut p2p_peers = Vec::new();
    let mut p2p_listen = None;
    let mut registry_url = None;
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("falta el valor de {flag}"))?;
        match flag.as_str() {
            "--data-dir" => set(&mut data_dir, value, "data-dir")?,
            "--network-id" => set(&mut network_id, value, "network-id")?,
            "--genesis" => set(&mut genesis, value, "genesis")?,
            "--amm-admin-token" => set(&mut amm_admin_token, value, "amm-admin-token")?,
            "--rpc-bind" => {
                if rpc_bind.is_some() {
                    return Err("rpc-bind repetido".into());
                }
                if value.is_empty() {
                    return Err("rpc-bind vacío".into());
                }
                rpc_bind = Some(parse_rpc_bind(&value)?);
            }
            "--rpc-cors" => rpc_cors.push(parse_cors_origin(&value)?),
            "--rpc-public-url" => {
                let url = normalize_rpc_url(&value).ok_or("rpc-public-url inválida")?;
                set(&mut rpc_public_url, url, "rpc-public-url")?;
            }
            "--rpc-seed" => {
                let url = normalize_rpc_url(&value).ok_or("rpc-seed inválida")?;
                rpc_seeds.push(url);
            }
            "--peer" => {
                if value.is_empty() || !value.contains("/p2p/") {
                    return Err("el par necesita /p2p/<id>".into());
                }
                p2p_peers.push(value);
            }
            "--listen" => {
                if value.is_empty() || p2p_listen.is_some() {
                    return Err("listen inválida".into());
                }
                p2p_listen = Some(value);
            }
            "--registry-url" => {
                let url = value.trim().trim_end_matches('/').to_string();
                let lower = url.to_ascii_lowercase();
                if url.is_empty()
                    || url.contains(' ')
                    || url.contains('@')
                    || !(lower.starts_with("http://") || lower.starts_with("https://"))
                {
                    return Err("registry-url inválida".into());
                }
                set(&mut registry_url, url, "registry-url")?;
            }
            "--chain-id" => {
                if chain_id.is_some() {
                    return Err("chain-id repetido".into());
                }
                chain_id = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| "chain-id no es u32".to_string())?,
                );
            }
            other => return Err(format!("argumento desconocido {other}")),
        }
    }
    if amm_admin_token.is_none() {
        if let Ok(from_env) = env::var("AMM_ADMIN_TOKEN") {
            if !from_env.is_empty() {
                amm_admin_token = Some(from_env);
            }
        }
    }
    if rpc_public_url.is_none() {
        if let Ok(from_env) = env::var("RSC_RPC_PUBLIC_URL") {
            if !from_env.is_empty() {
                rpc_public_url =
                    Some(normalize_rpc_url(&from_env).ok_or("RSC_RPC_PUBLIC_URL inválida")?);
            }
        }
    }
    if rpc_seeds.is_empty() {
        if let Ok(from_env) = env::var("RSC_RPC_SEEDS") {
            for part in from_env.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                rpc_seeds.push(normalize_rpc_url(part).ok_or("RSC_RPC_SEEDS inválida")?);
            }
        }
    }
    let bind_was_set = rpc_bind.is_some()
        || rpc_bind_env
            .map(|value| !value.is_empty())
            .unwrap_or(false);
    let mut rpc_bind = match rpc_bind {
        Some(addr) => addr,
        None => match rpc_bind_env.filter(|value| !value.is_empty()) {
            Some(value) => parse_rpc_bind(value)?,
            None => default_rpc_bind(),
        },
    };
    let join_public =
        data_dir.is_none() && network_id.is_none() && chain_id.is_none() && genesis.is_none();
    if join_public {
        data_dir = Some(if std::env::var("RSC_KEEP_NETWORK").ok().as_deref() == Some("1") {
            keeper_data_dir()?
        } else {
            default_data_dir()?
        });
        network_id = Some("rsc-public".into());
        chain_id = Some(3);
        if !bind_was_set {
            rpc_bind = "0.0.0.0:8545"
                .parse()
                .map_err(|_| "puerto de las apps inválido".to_string())?;
        }
        if rpc_seeds.is_empty() {
            rpc_seeds.push(PUBLIC_RPC.into());
        }
        if rpc_cors.is_empty() {
            rpc_cors.push(PUBLIC_ORIGIN.into());
        }
    }
    Ok(Config {
        data_dir: data_dir.ok_or("falta data-dir")?,
        network_id: network_id.ok_or("falta network-id")?,
        chain_id: chain_id.ok_or("falta chain-id")?,
        genesis,
        amm_admin_token,
        rpc_bind,
        rpc_cors,
        rpc_public_url,
        rpc_seeds,
        p2p_peers,
        p2p_listen,
        registry_url,
        join_public,
    })
}

fn keeper_data_dir() -> Result<String, String> {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map_err(|_| "falta el directorio del usuario".to_string())?;
    Ok(std::path::Path::new(&home)
        .join(".rsc-chain")
        .join("red")
        .to_string_lossy()
        .into_owned())
}

fn keeper_offset(data_dir: &str) -> u64 {
    let label = load_operator(&operator_path(data_dir))
        .ok()
        .flatten()
        .map(|proof| proof.address().to_string())
        .unwrap_or_default();
    let mut hash = 0u32;
    for byte in label.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
    }
    u64::from(hash % 16)
}

fn default_data_dir() -> Result<String, String> {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map_err(|_| "falta el directorio del usuario".to_string())?;
    Ok(std::path::Path::new(&home)
        .join(".rsc-chain")
        .join("data")
        .to_string_lossy()
        .into_owned())
}

/// Génesis de la red pública y, si responde, la dirección del primer nodo.
fn prepare_public_join(config: &mut Config) -> Result<(), String> {
    std::fs::create_dir_all(&config.data_dir).map_err(|err| err.to_string())?;
    let genesis_path = std::path::Path::new(&config.data_dir).join("genesis.json");
    if !genesis_path.exists() {
        std::fs::write(&genesis_path, EMBEDDED_GENESIS).map_err(|err| err.to_string())?;
    }
    config.genesis = Some(genesis_path.to_string_lossy().into_owned());
    if let Some(ip) = public_ipv4().or_else(|| local_ipv4().map(|ip| ip.to_string())) {
        let own = format!("http://{ip}:{}/rpc", config.rpc_bind.port());
        config.rpc_public_url = Some(own.clone());
        if !config.rpc_seeds.iter().any(|seed| seed == &own) {
            config.rpc_seeds.insert(0, own);
        }
    }
    if config.p2p_peers.is_empty() {
        if let Some(peer) = fetch_public_peer() {
            eprintln!("primer nodo {peer}");
            config.p2p_peers.push(peer);
        } else {
            eprintln!("el primer nodo todavía no responde en {PUBLIC_PEER_URL}");
        }
    }
    Ok(())
}

fn fetch_public_peer() -> Option<String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let address = (PUBLIC_HOST, 80u16).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = format!("GET /peer HTTP/1.0\r\nHost: {PUBLIC_HOST}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).ok()?;
    let body = buf.split("\r\n\r\n").nth(1)?.trim();
    let line = body.lines().next()?.trim();
    if line.contains("/ip4/") && line.contains("/p2p/") {
        Some(line.to_string())
    } else {
        None
    }
}

/// Arma el directorio RPC: public-url + seeds CLI/env + `data_dir/rpc-seeds.json`.
fn build_rpc_directory(config: &Config) -> Vec<RpcEndpoint> {
    let network_id = config.network_id.clone();
    let chain_id = config.chain_id.to_string();
    let mut entries = Vec::new();
    if let Some(url) = config.rpc_public_url.as_ref() {
        entries.push(RpcEndpoint {
            url: url.clone(),
            network_id: network_id.clone(),
            chain_id: chain_id.clone(),
            source: "self".into(),
        });
    }
    for url in &config.rpc_seeds {
        entries.push(RpcEndpoint {
            url: url.clone(),
            network_id: network_id.clone(),
            chain_id: chain_id.clone(),
            source: "seed".into(),
        });
    }
    let file_path = std::path::Path::new(&config.data_dir).join("rpc-seeds.json");
    if let Ok(text) = std::fs::read_to_string(&file_path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let list = value
                .get("endpoints")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str());
            for raw in list {
                if let Some(url) = normalize_rpc_url(raw) {
                    entries.push(RpcEndpoint {
                        url,
                        network_id: network_id.clone(),
                        chain_id: chain_id.clone(),
                        source: "file".into(),
                    });
                }
            }
        }
    }
    merge_rpc_endpoints(entries)
}

fn set(slot: &mut Option<String>, value: String, name: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{name} repetido"));
    }
    if value.is_empty() {
        return Err(format!("{name} vacío"));
    }
    *slot = Some(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use super::{
        open_database, parse_args, parse_args_with_rpc_env, rpc_probe_addr, share_database,
    };

    fn no_wallets() -> std::sync::Mutex<VecDeque<super::WalletOpening>> {
        std::sync::Mutex::new(VecDeque::new())
    }

    fn ledger_transactions(block: &Block) -> usize {
        block
            .transactions
            .iter()
            .filter(|raw| !rsc_ledger::is_payout_note(&raw.0))
            .count()
    }
    use rsc_amm::native::AmmRuntime;
    use rsc_chain::{
        validate_block, Block, BlockHeader, ChainStore, ChainValidationContext, RawTransaction,
        RocksDbChainStore,
    };
    use rsc_consensus::ConsensusPhase;
    use rsc_core::{AccountId, BlockHeight, Hash};
    use rsc_execution::EXECUTION_ENVIRONMENT_ID;
    use rsc_ledger::transaction::TRANSACTION_VERSION_V2;
    use rsc_ledger::{Ledger, Transaction, TransactionPayload};
    use rsc_mempool::{MempoolStatus, TransactionQueueState};
    use rsc_state::State;
    use rsc_storage::StorageError;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn accepts_the_three_flags() {
        let config = parse_args(args(&[
            "--data-dir",
            "/tmp/rsc",
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
        ]))
        .unwrap();
        assert_eq!(config.data_dir, "/tmp/rsc");
        assert_eq!(config.network_id, "devnet");
        assert_eq!(config.chain_id, 3);
        assert_eq!(
            config.rpc_bind,
            "127.0.0.1:8545".parse::<std::net::SocketAddr>().unwrap()
        );
        assert!(config.rpc_cors.is_empty());
    }

    fn base_flags() -> Vec<&'static str> {
        vec![
            "--data-dir",
            "/tmp/rsc",
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
        ]
    }

    #[test]
    fn parses_rpc_bind_flag_env_and_cors() {
        let mut with_flag = base_flags();
        with_flag.extend([
            "--rpc-bind",
            "0.0.0.0:8545",
            "--rpc-cors",
            "https://app.example",
            "--rpc-cors",
            "http://localhost:3000",
        ]);
        let config = parse_args_with_rpc_env(args(&with_flag), Some("127.0.0.1:9999")).unwrap();
        assert_eq!(
            config.rpc_bind,
            "0.0.0.0:8545".parse::<std::net::SocketAddr>().unwrap()
        );
        assert_eq!(
            config.rpc_cors,
            vec![
                "https://app.example".to_string(),
                "http://localhost:3000".to_string()
            ]
        );

        let from_env =
            parse_args_with_rpc_env(args(&base_flags()), Some("192.168.1.12:8545")).unwrap();
        assert_eq!(
            from_env.rpc_bind,
            "192.168.1.12:8545".parse::<std::net::SocketAddr>().unwrap()
        );

        let missing = parse_args_with_rpc_env(args(&base_flags()), None).unwrap();
        assert_eq!(
            missing.rpc_bind,
            "127.0.0.1:8545".parse::<std::net::SocketAddr>().unwrap()
        );

        let err = parse_args_with_rpc_env(
            args(&[
                "--data-dir",
                "/tmp/rsc",
                "--network-id",
                "devnet",
                "--chain-id",
                "3",
                "--rpc-bind",
                "8545",
            ]),
            None,
        )
        .unwrap_err();
        assert_eq!(err, "rpc-bind inválido");

        let err = parse_args_with_rpc_env(args(&base_flags()), Some("no-es-addr")).unwrap_err();
        assert_eq!(err, "rpc-bind inválido");

        let wildcard: std::net::SocketAddr = "0.0.0.0:8545".parse().unwrap();
        assert_eq!(
            rpc_probe_addr(wildcard),
            "127.0.0.1:8545".parse::<std::net::SocketAddr>().unwrap()
        );
        let specific: std::net::SocketAddr = "192.168.1.12:8545".parse().unwrap();
        assert_eq!(rpc_probe_addr(specific), specific);
    }

    #[test]
    fn parses_rpc_public_url_and_seeds_builds_directory() {
        let mut flags = base_flags();
        flags.extend([
            "--rpc-public-url",
            "http://127.0.0.1:8545",
            "--rpc-seed",
            "https://peer-a.example/rpc",
            "--rpc-seed",
            "https://peer-b.example",
        ]);
        let config = parse_args_with_rpc_env(args(&flags), None).unwrap();
        assert_eq!(
            config.rpc_public_url.as_deref(),
            Some("http://127.0.0.1:8545/rpc")
        );
        assert_eq!(config.rpc_seeds.len(), 2);
        let dir = super::build_rpc_directory(&config);
        assert_eq!(dir.len(), 3);
        assert_eq!(dir[0].source, "self");
        assert_eq!(dir[1].url, "https://peer-a.example/rpc");
        assert_eq!(dir[2].source, "seed");
    }

    #[test]
    fn rejects_a_missing_flag() {
        let err =
            parse_args(args(&["--data-dir", "/tmp/rsc", "--network-id", "devnet"])).unwrap_err();
        assert_eq!(err, "falta chain-id");
    }

    #[test]
    fn rejects_an_empty_value() {
        let err = parse_args(args(&[
            "--data-dir",
            "/tmp/rsc",
            "--network-id",
            "",
            "--chain-id",
            "3",
        ]))
        .unwrap_err();
        assert_eq!(err, "network-id vacío");
    }

    #[test]
    fn rejects_a_chain_id_that_is_not_u32() {
        let err = parse_args(args(&[
            "--data-dir",
            "/tmp/rsc",
            "--network-id",
            "devnet",
            "--chain-id",
            "devnet",
        ]))
        .unwrap_err();
        assert_eq!(err, "chain-id no es u32");
    }

    #[test]
    fn rejects_an_unknown_flag() {
        let err = parse_args(args(&[
            "--data-dir",
            "/tmp/rsc",
            "--nope",
            "1",
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
        ]))
        .unwrap_err();
        assert_eq!(err, "argumento desconocido --nope");
    }

    fn config_at(path: &str, network_id: &str, chain_id: u32) -> super::Config {
        super::Config {
            data_dir: path.to_string(),
            network_id: network_id.to_string(),
            chain_id,
            genesis: None,
            amm_admin_token: None,
            rpc_bind: "127.0.0.1:8545".parse().unwrap(),
            rpc_cors: Vec::new(),
            rpc_public_url: None,
            rpc_seeds: Vec::new(),
            p2p_peers: Vec::new(),
            p2p_listen: None,
            registry_url: None,
            join_public: false,
        }
    }

    #[test]
    fn opens_and_reopens_the_same_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let config = config_at(path, "devnet", 3);
        drop(open_database(&config).unwrap());
        open_database(&config).unwrap();
    }

    #[test]
    fn rejects_a_different_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        drop(open_database(&config_at(path, "devnet", 3)).unwrap());
        match open_database(&config_at(path, "other", 3)) {
            Err(StorageError::NetworkMismatch) => {}
            Ok(_) => panic!("foreign network opened"),
            Err(err) => panic!("unexpected {err}"),
        }
    }

    #[test]
    fn rejects_a_different_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        drop(open_database(&config_at(path, "devnet", 3)).unwrap());
        match open_database(&config_at(path, "devnet", 9)) {
            Err(StorageError::ChainMismatch) => {}
            Ok(_) => panic!("foreign chain opened"),
            Err(err) => panic!("unexpected {err}"),
        }
    }

    #[test]
    fn state_and_chain_store_share_one_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let db = Arc::new(open_database(&config_at(path, "devnet", 3)).unwrap());
        assert_eq!(Arc::strong_count(&db), 1);
        let state = State::open(Arc::clone(&db)).unwrap();
        assert_eq!(Arc::strong_count(&db), 2);
        let store = RocksDbChainStore::from_shared(Arc::clone(&db));
        assert!(Arc::ptr_eq(&store.database(), &db));
        assert_eq!(Arc::strong_count(&db), 3);
        drop(state);
        drop(store);
        assert_eq!(Arc::strong_count(&db), 1);
        share_database(Arc::clone(&db)).unwrap();
    }

    fn fixture_parameters() -> rsc_genesis::NetworkParameters {
        rsc_genesis::NetworkParameters {
            amount_scale: 1_000_000,
            max_block_size: 1_048_576,
            max_transactions_per_block: 1_000,
            max_transaction_bytes: 128 * 1024,
            minimum_fee: 0,
            committee_size: 8,
            epoch_length: 32,
            min_validator_weight: 1,
            max_validator_weight: 1_000,
            min_validators_for_distributed: 8,
            consensus_randomness_seed: rsc_core::Hash([0xA5; 32]),
        }
    }

    fn write_genesis(
        dir: &std::path::Path,
        chain_id: u32,
        account_id: rsc_core::AccountId,
    ) -> String {
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
            .unwrap()
            .public_key()
            .key_id();
        let genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(chain_id),
            1_700_000_000,
            fixture_parameters(),
            vec![rsc_genesis::GenesisAccount {
                account_id,
                owner_key_id: key,
                native_balance: 500,
                allocation: rsc_genesis::GenesisAllocationCategory::Community,
            }],
            Vec::new(),
        );
        let path = dir.join("genesis.json");
        std::fs::write(&path, serde_json::to_vec(&genesis).unwrap()).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn derived_account() -> rsc_core::AccountId {
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
            .unwrap()
            .public_key()
            .key_id();
        rsc_state::GenesisAccount::new(key, 500).account_id().into()
    }

    #[test]
    fn writes_block_zero_when_there_is_no_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let block = store.get_block(&tip).unwrap().unwrap();
        assert!(block.header.is_genesis());
        assert_eq!(block.header.chain_id, rsc_core::ChainId(3));
        let account = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        assert_eq!(account.native_balance(), 500);
        config.genesis = Some("/no/such/genesis.json".into());
        super::ensure_tip(&state, &store, &config).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
    }

    #[test]
    fn amm_genesis_funds_assets_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let account = derived_account();
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
            .unwrap()
            .public_key()
            .key_id();
        let asset_a = rsc_core::Hash([0xaa; 32]);
        let asset_b = rsc_core::Hash([0xbb; 32]);
        let mut genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(3),
            1_700_000_000,
            fixture_parameters(),
            vec![rsc_genesis::GenesisAccount {
                account_id: account,
                owner_key_id: key,
                native_balance: 500,
                allocation: rsc_genesis::GenesisAllocationCategory::Community,
            }],
            Vec::new(),
        );
        genesis.amm_assets = vec![
            rsc_genesis::GenesisAmmAsset {
                asset_id: asset_a,
                decimals: 18,
                symbol: "tREESK".into(),
            },
            rsc_genesis::GenesisAmmAsset {
                asset_id: asset_b,
                decimals: 6,
                symbol: "tUSDC".into(),
            },
        ];
        genesis.amm_balances = vec![
            rsc_genesis::GenesisAmmBalance {
                account_id: account,
                asset_id: asset_a,
                amount: 10_000,
            },
            rsc_genesis::GenesisAmmBalance {
                account_id: account,
                asset_id: asset_b,
                amount: 20_000,
            },
        ];
        genesis.amm_governors = vec![account];
        let genesis_path = dir.path().join("genesis.json");
        std::fs::write(&genesis_path, serde_json::to_vec(&genesis).unwrap()).unwrap();
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis_path.to_str().unwrap().to_string());
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();

        let runtime = AmmRuntime::new(Arc::clone(&db), State::open(Arc::clone(&db)).unwrap());
        let assets = runtime.load_assets().unwrap();
        let id_a = rsc_amm::AssetId(asset_a);
        let id_b = rsc_amm::AssetId(asset_b);
        assert_eq!(
            assets
                .balance_of(&account, &rsc_amm::native::assets_asset_id(id_a))
                .0,
            10_000
        );
        assert_eq!(
            assets
                .balance_of(&account, &rsc_amm::native::assets_asset_id(id_b))
                .0,
            20_000
        );
        assert_eq!(runtime.load_store().unwrap().governors, vec![account]);
        let first_bytes = assets.to_canonical_bytes();
        drop(runtime);
        drop(assets);
        // Tip ya existe → ensure_tip no re-credita.
        super::ensure_tip(&state, &store, &config).unwrap();
        drop(state);
        drop(store);
        drop(db);

        let reopened = Arc::new(open_database(&config).unwrap());
        let runtime2 = AmmRuntime::new(
            Arc::clone(&reopened),
            State::open(Arc::clone(&reopened)).unwrap(),
        );
        let assets2 = runtime2.load_assets().unwrap();
        assert_eq!(assets2.to_canonical_bytes(), first_bytes);
        assert_eq!(
            assets2
                .balance_of(&account, &rsc_amm::native::assets_asset_id(id_a))
                .0,
            10_000
        );
        assert_eq!(runtime2.load_store().unwrap().governors, vec![account]);
        assert!(
            runtime2
                .load_store()
                .unwrap()
                .pools
                .policy()
                .permissionless_creation
        );
    }

    #[test]
    fn usdt_pool_opens_on_the_existing_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(write_genesis(dir.path(), 3, derived_account()));
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        super::ensure_usdt_pool(&store, &config).unwrap();
        super::ensure_usdt_pool(&store, &config).unwrap();
        let runtime = AmmRuntime::new(Arc::clone(&db), State::open(Arc::clone(&db)).unwrap());
        let reesk = rsc_amm::AssetId(rsc_genesis::typed_native_asset_id());
        let usdt = rsc_amm::AssetId(rsc_genesis::usdt_asset_id());
        let fee = rsc_amm::FeeBps::new(30).unwrap();
        let pool = runtime
            .load_store()
            .unwrap()
            .pools
            .get_pool_by_pair(reesk, usdt, fee)
            .unwrap()
            .clone();
        assert_eq!(pool.status, rsc_amm::PoolStatus::Active);
        let (reserve_reesk, reserve_usdt) = if pool.identity.asset_a == reesk {
            (pool.reserves.reserve_a, pool.reserves.reserve_b)
        } else {
            (pool.reserves.reserve_b, pool.reserves.reserve_a)
        };
        assert_eq!(reserve_reesk.0, super::COLLATERAL_REESK);
        assert_eq!(reserve_usdt.0, super::COLLATERAL_USDT);
    }

    /// Génesis con governor + assets + policy cerrada; cuenta outsider sin poder de create.
    fn opened_amm_closed_policy() -> (
        tempfile::TempDir,
        State,
        RocksDbChainStore,
        rsc_core::AccountId,
        rsc_core::AccountId,
        rsc_core::Hash,
        rsc_core::Hash,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let gov_key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let out_key = rsc_crypto::PrivateKey::from_bytes(&[0x22; 32]).unwrap();
        let gov_id = rsc_core::AccountId::from(
            rsc_state::GenesisAccount::new(gov_key.public_key().key_id(), 500).account_id(),
        );
        let out_id = rsc_core::AccountId::from(
            rsc_state::GenesisAccount::new(out_key.public_key().key_id(), 100).account_id(),
        );
        let asset_a = rsc_core::Hash([0xaa; 32]);
        let asset_b = rsc_core::Hash([0xbb; 32]);
        let mut genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(3),
            1_700_000_000,
            fixture_parameters(),
            vec![
                rsc_genesis::GenesisAccount {
                    account_id: gov_id,
                    owner_key_id: gov_key.public_key().key_id(),
                    native_balance: 500,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
                rsc_genesis::GenesisAccount {
                    account_id: out_id,
                    owner_key_id: out_key.public_key().key_id(),
                    native_balance: 100,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
            ],
            Vec::new(),
        );
        genesis.amm_assets = vec![
            rsc_genesis::GenesisAmmAsset {
                asset_id: asset_a,
                decimals: 18,
                symbol: "tREESK".into(),
            },
            rsc_genesis::GenesisAmmAsset {
                asset_id: asset_b,
                decimals: 6,
                symbol: "tUSDC".into(),
            },
        ];
        genesis.amm_balances = vec![
            rsc_genesis::GenesisAmmBalance {
                account_id: gov_id,
                asset_id: asset_a,
                amount: 10_000,
            },
            rsc_genesis::GenesisAmmBalance {
                account_id: gov_id,
                asset_id: asset_b,
                amount: 20_000,
            },
            rsc_genesis::GenesisAmmBalance {
                account_id: out_id,
                asset_id: asset_a,
                amount: 5_000,
            },
            rsc_genesis::GenesisAmmBalance {
                account_id: out_id,
                asset_id: asset_b,
                amount: 5_000,
            },
        ];
        genesis.amm_governors = vec![gov_id];
        genesis.amm_permissionless_creation = false;
        let genesis_path = dir.path().join("genesis.json");
        std::fs::write(&genesis_path, serde_json::to_vec(&genesis).unwrap()).unwrap();
        let mut config = config_at(&path, "devnet", 3);
        config.genesis = Some(genesis_path.to_str().unwrap().to_string());
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        (dir, state, store, gov_id, out_id, asset_a, asset_b, path)
    }

    #[test]
    fn amm_governor_create_pool_ok_outsider_rejected_survives_restart() {
        let (dir, state, store, gov_id, out_id, asset_a, asset_b, path) =
            opened_amm_closed_policy();
        let runtime = AmmRuntime::new(store.database(), State::open(store.database()).unwrap());
        let loaded = runtime.load_store().unwrap();
        assert_eq!(loaded.governors, vec![gov_id]);
        assert!(!loaded.pools.policy().permissionless_creation);

        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);

        let fee = rsc_amm::FeeBps::new(30).unwrap();
        let create = rsc_amm::native::AmmInstruction::CreatePool {
            asset_left: rsc_amm::AssetId(asset_a),
            asset_right: rsc_amm::AssetId(asset_b),
            fee_bps: fee,
        };
        let gov_sk = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let out_sk = rsc_crypto::PrivateKey::from_bytes(&[0x22; 32]).unwrap();

        let outsider_tx = rsc_amm::native::sign_amm_tx(out_id, 0, &create, &out_sk).unwrap();
        let bad = pool
            .insert(
                outsider_tx
                    .canonical_bytes_with_key(&out_sk.public_key())
                    .unwrap(),
            )
            .unwrap();
        let err = super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap_err();
        assert!(
            err.contains("permissionless") || err.contains("disabled"),
            "unexpected reject: {err}"
        );
        assert!(runtime.load_store().unwrap().pools.list_pools().is_empty());
        // Quitar la tx fallida del mempool (sigue Ready; commit no la removió).
        pool.remove(&bad);

        let gov_tx = rsc_amm::native::sign_amm_tx(gov_id, 0, &create, &gov_sk).unwrap();
        pool.insert(
            gov_tx
                .canonical_bytes_with_key(&gov_sk.public_key())
                .unwrap(),
        )
        .unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        let pool_id =
            rsc_amm::PoolIdentity::new(rsc_amm::AssetId(asset_a), rsc_amm::AssetId(asset_b), fee)
                .unwrap()
                .pool_id();
        assert_eq!(
            runtime.load_store().unwrap().pools.list_pools(),
            vec![pool_id]
        );

        drop(runtime);
        drop(pool);
        drop(consensus);
        drop(state);
        drop(store);

        let mut config = config_at(&path, "devnet", 3);
        config.genesis = Some(
            dir.path()
                .join("genesis.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let reopened = Arc::new(open_database(&config).unwrap());
        let (state2, store2) = share_database(Arc::clone(&reopened)).unwrap();
        super::ensure_tip(&state2, &store2, &config).unwrap();
        let runtime2 = AmmRuntime::new(
            Arc::clone(&reopened),
            State::open(Arc::clone(&reopened)).unwrap(),
        );
        let store_amm = runtime2.load_store().unwrap();
        assert_eq!(store_amm.governors, vec![gov_id]);
        assert!(!store_amm.pools.policy().permissionless_creation);
        assert_eq!(store_amm.pools.list_pools(), vec![pool_id]);
    }

    #[test]
    fn rpc_get_pool_matches_store_and_quote_does_not_mutate() {
        let (dir, state, store, gov_id, _out_id, asset_a, asset_b, path) =
            opened_amm_closed_policy();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);

        let fee = rsc_amm::FeeBps::new(30).unwrap();
        let gov_sk = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let create = rsc_amm::native::AmmInstruction::CreatePool {
            asset_left: rsc_amm::AssetId(asset_a),
            asset_right: rsc_amm::AssetId(asset_b),
            fee_bps: fee,
        };
        let pool_id =
            rsc_amm::PoolIdentity::new(rsc_amm::AssetId(asset_a), rsc_amm::AssetId(asset_b), fee)
                .unwrap()
                .pool_id();
        pool.insert(
            rsc_amm::native::sign_amm_tx(gov_id, 0, &create, &gov_sk)
                .unwrap()
                .canonical_bytes_with_key(&gov_sk.public_key())
                .unwrap(),
        )
        .unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();

        let mut config = config_at(&path, "devnet", 3);
        config.genesis = Some(
            dir.path()
                .join("genesis.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let rpc_state = State::open(store.database()).unwrap();
        let rpc_store = RocksDbChainStore::from_shared(store.database());
        let (_extra_pool, _extra_execution, rpc_consensus) =
            super::open_services(&rpc_store).unwrap();
        let ctx = super::rpc_context(
            &config,
            rpc_state,
            rpc_store,
            rpc_consensus,
            Arc::clone(&pool),
        );
        let runtime = AmmRuntime::new(store.database(), State::open(store.database()).unwrap());
        let pool_hex = rsc_rpc::encode_hex(&pool_id.0 .0);
        let token_in = rsc_rpc::encode_hex(&asset_a.0);
        let token_out = rsc_rpc::encode_hex(&asset_b.0);

        let empty_root = state.state_root().unwrap();
        let empty_bytes = runtime.load_store().unwrap().pools.to_canonical_bytes();
        let empty_swap = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_quoteSwap",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "token_in": token_in,
                "token_out": token_out,
                "amount_in": "100",
            })),
        ))
        .unwrap_err();
        assert_eq!(empty_swap, rsc_rpc::RpcError::InvalidParams);
        let empty_add = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_quoteAddLiquidity",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "max_amount_a": "1000",
                "max_amount_b": "1000",
            })),
        ))
        .unwrap_err();
        assert_eq!(empty_add, rsc_rpc::RpcError::InvalidParams);
        assert_eq!(state.state_root().unwrap(), empty_root);
        assert_eq!(
            runtime.load_store().unwrap().pools.to_canonical_bytes(),
            empty_bytes
        );
        let missing = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getPool",
            Some(&serde_json::json!({ "pool_id": "ab".repeat(32) })),
        ))
        .unwrap_err();
        assert_eq!(missing.code(), -32000);

        let add = rsc_amm::native::AmmInstruction::AddLiquidity {
            pool_id,
            max_amount_a: rsc_core::Amount(5_000),
            max_amount_b: rsc_core::Amount(10_000),
            min_lp_shares: rsc_amm::LpShares(0),
            deadline: u64::MAX,
        };
        pool.insert(
            rsc_amm::native::sign_amm_tx(gov_id, 1, &add, &gov_sk)
                .unwrap()
                .canonical_bytes_with_key(&gov_sk.public_key())
                .unwrap(),
        )
        .unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();

        let activate = rsc_amm::native::AmmInstruction::ActivatePool { pool_id };
        pool.insert(
            rsc_amm::native::sign_amm_tx(gov_id, 2, &activate, &gov_sk)
                .unwrap()
                .canonical_bytes_with_key(&gov_sk.public_key())
                .unwrap(),
        )
        .unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();

        let amm_store = runtime.load_store().unwrap();
        let on_chain = amm_store.pools.get_pool(&pool_id).unwrap();
        let seen = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getPool",
            Some(&serde_json::json!({ "pool_id": pool_hex })),
        ))
        .unwrap();
        assert_eq!(seen["pool_id"], serde_json::json!(pool_hex));
        assert_eq!(seen["status"], serde_json::json!("active"));
        assert_eq!(
            seen["reserve_a"],
            serde_json::json!(on_chain.reserves.reserve_a.0.to_string())
        );
        assert_eq!(
            seen["reserve_b"],
            serde_json::json!(on_chain.reserves.reserve_b.0.to_string())
        );
        assert_eq!(
            seen["total_supply"],
            serde_json::json!(on_chain.total_supply.0.to_string())
        );
        assert_eq!(seen["fee_bps"], serde_json::json!(30));
        assert_eq!(seen["decimals_a"], serde_json::json!(18));
        assert_eq!(seen["decimals_b"], serde_json::json!(6));

        let root_before = state.state_root().unwrap();
        let reserves_before = on_chain.reserves;
        let pools_bytes_before = amm_store.pools.to_canonical_bytes();
        let quote = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_quoteSwap",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "token_in": token_in,
                "token_out": token_out,
                "amount_in": "100",
            })),
        ))
        .unwrap();
        assert!(
            quote["amount_out"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap()
                > 0
        );
        assert_eq!(quote["decimals_in"], serde_json::json!(18));
        assert_eq!(quote["decimals_out"], serde_json::json!(6));
        assert_ne!(quote["spot_price"], quote["spot_price_normalized"]);

        let added = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_quoteAddLiquidity",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "max_amount_a": "1000",
                "max_amount_b": "4000",
            })),
        ))
        .unwrap();
        assert!(added["amount_a"].as_str().unwrap().parse::<u128>().unwrap() > 0);

        let amm_after = runtime.load_store().unwrap();
        assert_eq!(state.state_root().unwrap(), root_before);
        assert_eq!(
            amm_after.pools.get_pool(&pool_id).unwrap().reserves,
            reserves_before
        );
        assert_eq!(amm_after.pools.to_canonical_bytes(), pools_bytes_before);

        let listed = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getPools",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["pool_id"], serde_json::json!(pool_hex));

        let lp = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getLpPosition",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "account": rsc_rpc::encode_hex(&gov_id.0),
            })),
        ))
        .unwrap();
        assert!(lp["lp_shares"].as_str().unwrap().parse::<u128>().unwrap() > 0);

        let pause = rsc_amm::native::AmmInstruction::PausePool { pool_id };
        pool.insert(
            rsc_amm::native::sign_amm_tx(gov_id, 3, &pause, &gov_sk)
                .unwrap()
                .canonical_bytes_with_key(&gov_sk.public_key())
                .unwrap(),
        )
        .unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        let paused_root = state.state_root().unwrap();
        let paused_bytes = runtime.load_store().unwrap().pools.to_canonical_bytes();
        let paused = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_quoteSwap",
            Some(&serde_json::json!({
                "pool_id": pool_hex,
                "token_in": token_in,
                "token_out": token_out,
                "amount_out": "10",
            })),
        ))
        .unwrap_err();
        assert_eq!(paused, rsc_rpc::RpcError::InvalidParams);
        assert_eq!(state.state_root().unwrap(), paused_root);
        assert_eq!(
            runtime.load_store().unwrap().pools.to_canonical_bytes(),
            paused_bytes
        );
    }

    #[test]
    fn rejects_genesis_for_another_chain_without_writing_a_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 1, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        let err = super::ensure_tip(&state, &store, &config).unwrap_err();
        assert_eq!(err, "chain-id del genesis distinto");
        assert!(store.get_canonical_tip().unwrap().is_none());
    }

    #[test]
    fn rejects_an_account_id_that_is_not_derived() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, rsc_core::AccountId::ZERO);
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        let err = super::ensure_tip(&state, &store, &config).unwrap_err();
        assert_eq!(err, "genesis account id distinto");
        assert!(store.get_canonical_tip().unwrap().is_none());
    }

    #[test]
    fn missing_genesis_leaves_the_database_without_a_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let config = config_at(path, "devnet", 3);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        let err = super::ensure_tip(&state, &store, &config).unwrap_err();
        assert_eq!(err, "falta genesis");
        assert!(store.get_canonical_tip().unwrap().is_none());
    }

    fn opened() -> (tempfile::TempDir, State, RocksDbChainStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        (dir, state, store)
    }

    fn write_pair_genesis(dir: &std::path::Path) -> (String, rsc_core::AccountId) {
        let sender_key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
            .unwrap()
            .public_key()
            .key_id();
        let peer_key = rsc_crypto::PrivateKey::from_bytes(&[0x22; 32])
            .unwrap()
            .public_key()
            .key_id();
        let peer_id =
            rsc_core::AccountId::from(rsc_state::GenesisAccount::new(peer_key, 100).account_id());
        let genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(3),
            1_700_000_000,
            fixture_parameters(),
            vec![
                rsc_genesis::GenesisAccount {
                    account_id: derived_account(),
                    owner_key_id: sender_key,
                    native_balance: 500,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
                rsc_genesis::GenesisAccount {
                    account_id: peer_id,
                    owner_key_id: peer_key,
                    native_balance: 100,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
            ],
            Vec::new(),
        );
        let file = dir.join("genesis.json");
        std::fs::write(&file, serde_json::to_vec(&genesis).unwrap()).unwrap();
        (file.to_str().unwrap().to_string(), peer_id)
    }

    fn opened_pair() -> (
        tempfile::TempDir,
        State,
        RocksDbChainStore,
        rsc_core::AccountId,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let (genesis, peer_id) = write_pair_genesis(dir.path());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        (dir, state, store, peer_id)
    }

    fn reach_new_view(
        state: &State,
        store: &RocksDbChainStore,
        consensus: &mut rsc_consensus::ConsensusEngine,
    ) {
        super::propose_tip(store, consensus).unwrap();
        let prepare =
            super::cast_local_vote(store, consensus, rsc_consensus::VotePhase::Prepare).unwrap();
        super::accept_prepare_quorum(consensus, &prepare).unwrap();
        let precommit =
            super::cast_local_vote(store, consensus, rsc_consensus::VotePhase::PreCommit).unwrap();
        super::accept_precommit_quorum(consensus, &precommit).unwrap();
        let commit =
            super::cast_local_vote(store, consensus, rsc_consensus::VotePhase::Commit).unwrap();
        let proof = super::accept_commit(consensus, &commit).unwrap();
        super::apply_finalized(state, store, consensus, &proof).unwrap();
    }

    fn transfer(nonce: u64, amount: u128) -> Transaction {
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x21; 32]).unwrap();
        let mut transaction = Transaction {
            version: TRANSACTION_VERSION_V2,
            sender: AccountId([0x11; 32]),
            nonce,
            payload: TransactionPayload::Transfer {
                recipient: AccountId([0x22; 32]),
                amount,
            },
            signature: rsc_crypto::Signature::from_bytes(&[0u8; 64]).unwrap(),
        };
        transaction.sign(&key).unwrap();
        transaction
    }

    fn signed_genesis_transfer(nonce: u64, amount: u128) -> Transaction {
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let mut transaction = Transaction {
            version: TRANSACTION_VERSION_V2,
            sender: derived_account(),
            nonce,
            payload: TransactionPayload::Transfer {
                recipient: AccountId([0x22; 32]),
                amount,
            },
            signature: rsc_crypto::Signature::from_bytes(&[0u8; 64]).unwrap(),
        };
        transaction.sign(&key).unwrap();
        transaction
    }

    /// Cable v2 (`cuerpo || clave || firma`) de una transacción ya firmada.
    fn v2_wire(transaction: &Transaction, key_byte: u8) -> Vec<u8> {
        let key = rsc_crypto::PrivateKey::from_bytes(&[key_byte; 32]).unwrap();
        transaction
            .canonical_bytes_with_key(&key.public_key())
            .unwrap()
    }

    fn signed_to(recipient: AccountId, nonce: u64, amount: u128) -> Transaction {
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let mut transaction = Transaction {
            version: TRANSACTION_VERSION_V2,
            sender: derived_account(),
            nonce,
            payload: TransactionPayload::Transfer { recipient, amount },
            signature: rsc_crypto::Signature::from_bytes(&[0u8; 64]).unwrap(),
        };
        transaction.sign(&key).unwrap();
        transaction
    }

    fn append_block(store: &RocksDbChainStore, parent: &Block, raw: Vec<Vec<u8>>) -> Block {
        let mut block = Block {
            header: BlockHeader {
                version: parent.header.version,
                chain_id: parent.header.chain_id,
                height: parent.header.height.checked_next().unwrap(),
                previous_block_hash: parent.block_hash().unwrap(),
                timestamp: parent.header.timestamp,
                transactions_root: Hash::ZERO,
                state_root: parent.header.state_root,
                proposer: AccountId::ZERO,
            },
            transactions: raw.into_iter().map(RawTransaction).collect(),
        };
        block.header.transactions_root = block.compute_transaction_root();
        validate_block(
            &block,
            &ChainValidationContext {
                expected_chain_id: parent.header.chain_id,
                expected_protocol_version: parent.header.version,
                max_block_size: 1_048_576,
                max_transactions_per_block: 1_000,
                parent: Some(parent.header.clone()),
            },
        )
        .unwrap();
        store.put_block(&block).unwrap();
        store
            .set_canonical_tip(&block.block_hash().unwrap())
            .unwrap();
        block
    }

    fn tip_block(store: &RocksDbChainStore) -> Block {
        let tip = store.get_canonical_tip().unwrap().unwrap();
        store.get_block(&tip).unwrap().unwrap()
    }

    #[test]
    fn block_zero_rebuilds_an_empty_ledger() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        assert!(ledger.is_empty());
        assert_eq!(ledger.root(), Ledger::new().root());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn rebuild_keeps_canonical_transaction_order() {
        let (_dir, state, store) = opened();
        let root = state.state_root().unwrap();
        let first = transfer(0, 10);
        let second = transfer(1, 20);
        let genesis = tip_block(&store);
        let child = append_block(
            &store,
            &genesis,
            vec![v2_wire(&first, 0x21), v2_wire(&second, 0x21)],
        );
        let later = append_block(&store, &child, vec![v2_wire(&transfer(2, 30), 0x21)]);
        let tip = store.get_canonical_tip().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        assert_eq!(ledger.len(), 3);
        assert_eq!(ledger.get(0).unwrap().transaction_id, first.id());
        assert_eq!(ledger.get(1).unwrap().transaction_id, second.id());
        assert_eq!(ledger.get(2).unwrap().transaction_id, transfer(2, 30).id());
        let mut expected = Ledger::new();
        expected.append(first.id()).unwrap();
        expected.append(second.id()).unwrap();
        expected.append(transfer(2, 30).id()).unwrap();
        assert_eq!(ledger.root(), expected.root());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(
            store
                .get_block(&later.block_hash().unwrap())
                .unwrap()
                .unwrap(),
            later
        );
        assert_eq!(state.state_root().unwrap(), root);
    }

    #[test]
    fn reversed_transaction_order_changes_the_root() {
        let (_dir, _state, store) = opened();
        let first = transfer(0, 10);
        let second = transfer(1, 20);
        let genesis = tip_block(&store);
        append_block(
            &store,
            &genesis,
            vec![v2_wire(&second, 0x21), v2_wire(&first, 0x21)],
        );
        let ledger = super::rebuild_ledger(&store).unwrap();
        assert_eq!(ledger.get(0).unwrap().transaction_id, second.id());
        assert_eq!(ledger.get(1).unwrap().transaction_id, first.id());
        let mut forward = Ledger::new();
        forward.append(first.id()).unwrap();
        forward.append(second.id()).unwrap();
        assert_ne!(ledger.root(), forward.root());
    }

    #[test]
    fn a_keeper_copies_the_producer_chain_and_recovers_its_state() {
        let (_pdir, pstate, pstore) = opened();
        let (_fdir, fstate, fstore) = opened();
        let (pool, _) = super::open_pool(&fstore).unwrap();
        let social = super::social::SocialBook::memory();
        let books = super::keeper::Books {
            pool: &pool,
            social: &social,
            names: None,
        };
        let mut follower = super::ChainBody {
            state: fstate,
            store: fstore,
            consensus: None,
        };
        let account = super::state_id(derived_account()).unwrap();
        let proposer = derived_account();

        // Un pago anotado viaja en el bloque y el guardián lo repite.
        super::apply_mobile_payout(&pstate, &pstore, 7, vec![(account, 7)]).unwrap();
        super::seal_empty_with(&pstate, &pstore, proposer, &[]).unwrap();
        let (wallet, _) = rsc_wallet::operator::OperatorProof::create().unwrap();
        let opening = super::creation_transaction(&wallet).unwrap();
        super::commit_created(&pstate, &pstore, &opening, proposer, &[]).unwrap();
        let blocks = super::canonical_blocks(&pstore).unwrap();
        assert_eq!(
            super::keeper::follow_blocks(&mut follower, &books, &blocks[1..]).unwrap(),
            2
        );
        assert_eq!(follower.state.state_root().unwrap(), pstate.state_root().unwrap());

        // Un pago histórico sin anotar deja el estado atrás hasta la copia.
        super::apply_mobile_payout(&pstate, &pstore, 5, vec![(account, 5)]).unwrap();
        pstore
            .database()
            .delete(super::ColumnFamily::Default, b"RSC/KEEPER/V1/PAYOUTS")
            .unwrap();
        super::seal_empty_with(&pstate, &pstore, proposer, &[]).unwrap();
        let producer = super::ChainBody {
            state: pstate,
            store: pstore,
            consensus: None,
        };
        let snapshot = super::keeper::export_snapshot(&producer).unwrap();
        super::seal_empty_with(&producer.state, &producer.store, proposer, &[]).unwrap();
        let blocks = super::canonical_blocks(&producer.store).unwrap();
        super::keeper::follow_blocks(&mut follower, &books, &blocks[3..]).unwrap();
        assert!(!super::keeper::state_matches_tip(&follower));
        assert!(super::keeper::export_snapshot(&follower).is_err());

        let mut broken = snapshot.clone();
        // Cabecera: 16 + 8 + 32 + 8, luego cuenta de filas, largo y clave de cuenta.
        let at = 64 + 4 + 4 + 21 + 32 + 4 + 80;
        broken[at] ^= 0xff;
        assert!(super::keeper::import_snapshot(&mut follower, &books, &broken).is_err());

        super::keeper::import_snapshot(&mut follower, &books, &snapshot).unwrap();
        assert!(super::keeper::state_matches_tip(&follower));
        follower.state.verify_integrity().unwrap();
        assert_eq!(
            follower.store.get_canonical_tip().unwrap(),
            producer.store.get_canonical_tip().unwrap()
        );
    }

    #[test]
    fn duplicate_transaction_stops_the_rebuild() {
        let (_dir, _state, store) = opened();
        let tx = transfer(0, 10);
        let genesis = tip_block(&store);
        let child = append_block(&store, &genesis, vec![v2_wire(&tx, 0x21)]);
        append_block(&store, &child, vec![v2_wire(&tx, 0x21)]);
        let tip = store.get_canonical_tip().unwrap();
        let err = super::rebuild_ledger(&store).unwrap_err();
        assert_eq!(err, "duplicate transaction");
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
    }

    #[test]
    fn missing_parent_stops_the_rebuild() {
        let (_dir, _state, store) = opened();
        let genesis = tip_block(&store);
        let mut orphan = genesis.clone();
        orphan.header.height = BlockHeight(1);
        orphan.header.previous_block_hash = rsc_core::BlockHash(Hash([9u8; 32]));
        orphan.header.transactions_root = orphan.compute_transaction_root();
        store.put_block(&orphan).unwrap();
        store
            .set_canonical_tip(&orphan.block_hash().unwrap())
            .unwrap();
        let tip = store.get_canonical_tip().unwrap();
        let err = super::rebuild_ledger(&store).unwrap_err();
        assert_eq!(err, "bloque ausente");
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(tip_block(&store), orphan);
    }

    #[test]
    fn services_start_on_the_genesis_tip() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, consensus) = super::open_services(&store).unwrap();
        assert!(pool.is_empty());
        assert_eq!(pool.status(), MempoolStatus::Empty);
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(consensus.state().height, 0);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn genesis_tip_becomes_the_proposal() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        assert_eq!(consensus.state().phase, ConsensusPhase::Propose);
        assert_eq!(consensus.state().proposal, tip);
        assert_eq!(consensus.state().height, 0);
        assert_eq!(consensus.state().view, 0);
        assert!(consensus.state().locked.is_none());
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn local_prepare_vote_matches_the_tip() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let vote =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        assert_eq!(vote.block_hash, tip.unwrap());
        assert_eq!(vote.validator, AccountId::ZERO);
        assert_eq!(vote.phase, rsc_consensus::VotePhase::Prepare);
        assert_eq!(vote.epoch, consensus.state().epoch);
        assert_eq!(vote.height, 0);
        assert_eq!(vote.view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::Propose);
        assert!(consensus.state().locked.is_none());
        let mut altered = vote;
        altered.signature.0[0] ^= 0xff;
        let err = consensus.receive_vote(altered).unwrap_err();
        assert_eq!(err.to_string(), "invalid signature");
        assert_eq!(consensus.state().phase, ConsensusPhase::Propose);
        assert_eq!(consensus.state().proposal, tip);
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn prepare_quorum_verifies_the_certificate() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let vote =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        let certificate = super::accept_prepare_quorum(&mut consensus, &vote).unwrap();
        assert_eq!(certificate.block_hash, tip.unwrap());
        assert_eq!(certificate.phase, rsc_consensus::VotePhase::Prepare);
        assert_eq!(certificate.height, 0);
        assert_eq!(certificate.view, 0);
        assert_eq!(certificate.epoch, vote.epoch);
        assert_eq!(consensus.state().phase, ConsensusPhase::Prepare);
        assert!(consensus.state().locked.is_none());
        assert_eq!(consensus.state().height, 0);
        assert_eq!(consensus.state().proposal, tip);
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn precommit_quorum_locks_the_same_tip() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let prepare =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        super::accept_prepare_quorum(&mut consensus, &prepare).unwrap();
        let precommit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::PreCommit)
                .unwrap();
        let certificate = super::accept_precommit_quorum(&mut consensus, &precommit).unwrap();
        assert_eq!(precommit.block_hash, tip.unwrap());
        assert_eq!(precommit.phase, rsc_consensus::VotePhase::PreCommit);
        assert_eq!(certificate.block_hash, tip.unwrap());
        assert_eq!(certificate.phase, rsc_consensus::VotePhase::PreCommit);
        assert_eq!(certificate.height, 0);
        assert_eq!(certificate.view, 0);
        assert_eq!(certificate.epoch, precommit.epoch);
        assert_eq!(consensus.state().phase, ConsensusPhase::PreCommit);
        assert_eq!(consensus.state().locked, tip);
        assert_eq!(consensus.state().height, 0);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().proposal, tip);
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn commit_proof_finalizes_the_same_tip() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let prepare =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        super::accept_prepare_quorum(&mut consensus, &prepare).unwrap();
        let precommit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::PreCommit)
                .unwrap();
        super::accept_precommit_quorum(&mut consensus, &precommit).unwrap();
        let commit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Commit)
                .unwrap();
        let proof = super::accept_commit(&mut consensus, &commit).unwrap();
        assert_eq!(commit.phase, rsc_consensus::VotePhase::Commit);
        assert_eq!(proof.block_hash, tip.unwrap());
        assert_eq!(proof.height, 0);
        assert_eq!(proof.view, 0);
        assert_eq!(proof.commit.phase, rsc_consensus::VotePhase::Commit);
        assert_eq!(consensus.state().phase, ConsensusPhase::Decide);
        assert_eq!(consensus.state().locked, tip);
        assert_eq!(consensus.state().height, 0);
        assert_eq!(consensus.state().proposal, tip);
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn finalized_tip_advances_the_engine_without_a_new_block() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let prepare =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        super::accept_prepare_quorum(&mut consensus, &prepare).unwrap();
        let precommit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::PreCommit)
                .unwrap();
        super::accept_precommit_quorum(&mut consensus, &precommit).unwrap();
        let commit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Commit)
                .unwrap();
        let proof = super::accept_commit(&mut consensus, &commit).unwrap();
        super::apply_finalized(&state, &store, &mut consensus, &proof).unwrap();
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().epoch, 1);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        assert!(pool.is_empty());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn a_signed_transfer_is_ready_at_the_new_height() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::propose_tip(&store, &mut consensus).unwrap();
        let prepare =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Prepare)
                .unwrap();
        super::accept_prepare_quorum(&mut consensus, &prepare).unwrap();
        let precommit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::PreCommit)
                .unwrap();
        super::accept_precommit_quorum(&mut consensus, &precommit).unwrap();
        let commit =
            super::cast_local_vote(&store, &mut consensus, rsc_consensus::VotePhase::Commit)
                .unwrap();
        let proof = super::accept_commit(&mut consensus, &commit).unwrap();
        super::apply_finalized(&state, &store, &mut consensus, &proof).unwrap();
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(pool.is_empty());

        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let signed = signed_genesis_transfer(0, 7);
        signed.validate(&key.public_key()).unwrap();
        let hash = pool.insert(v2_wire(&signed, 0x11)).unwrap();
        assert_eq!(pool.queue_state(&hash), Some(TransactionQueueState::Ready));
        assert_eq!(pool.info().ready_count, 1);
        assert_eq!(pool.status(), MempoolStatus::NonEmpty);
        assert_eq!(
            pool.insert(vec![0x00]).unwrap_err().to_string(),
            "transaction is invalid"
        );
        assert_eq!(
            pool.insert(v2_wire(&signed_genesis_transfer(0, 0), 0x11))
                .unwrap_err()
                .to_string(),
            "transaction validation failed"
        );
        assert_eq!(
            pool.insert(v2_wire(&transfer(0, 1), 0x21))
                .unwrap_err()
                .to_string(),
            "transaction validation failed"
        );
        assert_eq!(pool.info().ready_count, 1);
        assert_eq!(pool.len(), 1);
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn a_ready_transfer_without_a_recipient_does_not_write() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        let signed = signed_genesis_transfer(0, 7);
        let hash = pool.insert(v2_wire(&signed, 0x11)).unwrap();
        let err = super::prepare_ready(&state, &pool).unwrap_err();
        assert_eq!(err, "account not found");
        assert_eq!(pool.queue_state(&hash), Some(TransactionQueueState::Ready));
        assert_eq!(pool.info().ready_count, 1);
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn a_ready_transfer_applies_the_state_transition() {
        let (_dir, state, store, peer) = opened_pair();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        let too_much = signed_to(peer, 0, 501);
        assert_eq!(
            pool.insert(v2_wire(&too_much, 0x11)),
            Err(rsc_mempool::MempoolError::ValidationFailed)
        );
        assert_eq!(pool.len(), 0);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);

        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let signed = signed_to(peer, 0, 7);
        signed.validate(&key.public_key()).unwrap();
        let hash = pool.insert(v2_wire(&signed, 0x11)).unwrap();
        assert_eq!(pool.queue_state(&hash), Some(TransactionQueueState::Ready));
        super::prepare_ready(&state, &pool).unwrap();
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), 493);
        assert_eq!(sender.nonce(), 1);
        assert_eq!(receiver.native_balance(), 107);
        assert_eq!(receiver.nonce(), 0);
        assert_eq!(state.version().unwrap(), version + 1);
        assert_ne!(state.state_root().unwrap(), root);
        assert_eq!(
            pool.queue_state(&hash),
            Some(TransactionQueueState::Pending)
        );
        assert_eq!(pool.info().ready_count, 0);
        assert_eq!(pool.len(), 1);
        super::prepare_ready(&state, &pool).unwrap();
        assert_eq!(state.version().unwrap(), version + 1);
        let stored = store.get_block(&tip.unwrap()).unwrap().unwrap();
        assert!(stored.transactions.is_empty());
        assert_eq!(stored.header.state_root, Hash(*root.as_bytes()));
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
    }

    #[test]
    fn a_rejected_transfer_does_not_commit_a_block() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        let hash = pool
            .insert(v2_wire(&signed_genesis_transfer(0, 7), 0x11))
            .unwrap();
        assert_eq!(
            super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap_err(),
            "account not found"
        );
        assert_eq!(pool.queue_state(&hash), Some(TransactionQueueState::Ready));
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert!(store.get_children(&tip.unwrap()).unwrap().is_empty());
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger.root());
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
    }

    #[test]
    fn a_ready_transfer_commits_the_block_and_reopens() {
        let (dir, state, store, peer) = opened_pair();
        let path = dir.path().to_path_buf();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        let genesis_tip = store.get_canonical_tip().unwrap().unwrap();
        let previous_root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let signed = signed_to(peer, 0, 7);
        signed.validate(&key.public_key()).unwrap();
        pool.insert(v2_wire(&signed, 0x11)).unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let block = store.get_block(&tip).unwrap().unwrap();
        let ledger_root = super::rebuild_ledger(&store).unwrap().root();
        assert_ne!(tip, genesis_tip);
        assert_eq!(block.header.height, BlockHeight(1));
        assert_eq!(block.header.previous_block_hash, genesis_tip);
        assert_eq!(block.transactions.len(), 1);
        assert_eq!(
            block.header.state_root,
            Hash(*state.state_root().unwrap().as_bytes())
        );
        assert_ne!(state.state_root().unwrap(), previous_root);
        assert_eq!(state.version().unwrap(), version + 1);
        assert_eq!(store.get_children(&genesis_tip).unwrap(), vec![tip]);
        assert!(pool.is_empty());
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert_eq!(state.version().unwrap(), version + 1);
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        drop(pool);
        drop(execution);
        drop(consensus);
        drop(state);
        drop(store);
        let config = config_at(path.to_str().unwrap(), "devnet", 3);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert_eq!(
            store.get_block_by_height(BlockHeight(0)).unwrap(),
            Some(genesis_tip)
        );
        assert_eq!(
            store.get_block_by_height(BlockHeight(1)).unwrap(),
            Some(tip)
        );
        let block = store.get_block(&tip).unwrap().unwrap();
        assert_eq!(block.header.height, BlockHeight(1));
        assert_eq!(block.transactions.len(), 1);
        let transaction = Transaction::from_canonical_bytes(&block.transactions[0].0).unwrap();
        assert_eq!(transaction.sender, derived_account());
        assert_eq!(transaction.nonce, 0);
        assert_eq!(
            Hash(*state.state_root().unwrap().as_bytes()),
            block.header.state_root
        );
        assert_eq!(state.version().unwrap(), version + 1);
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), 493);
        assert_eq!(sender.nonce(), 1);
        assert_eq!(receiver.native_balance(), 107);
        assert_eq!(receiver.nonce(), 0);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger_root);
        assert_eq!(store.get_children(&genesis_tip).unwrap(), vec![tip]);
    }

    #[test]
    fn the_engine_advances_past_the_committed_tip() {
        let (_dir, state, store, peer) = opened_pair();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        super::align_engine(&state, &store, &mut consensus).unwrap();
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger = super::rebuild_ledger(&store).unwrap();
        let signed = signed_to(peer, 0, 7);
        pool.insert(v2_wire(&signed, 0x11)).unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let committed_root = state.state_root().unwrap();
        let committed_version = state.version().unwrap();
        let committed_ledger = super::rebuild_ledger(&store).unwrap().root();
        assert_eq!(
            store.get_block(&tip).unwrap().unwrap().header.height,
            BlockHeight(1)
        );
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        let err = consensus.new_height(None, Hash::ZERO).unwrap_err();
        assert_eq!(err.to_string(), "invalid phase");
        assert_eq!(consensus.state().height, 1);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        super::align_engine(&state, &store, &mut consensus).unwrap();
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().epoch, 2);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert!(store.get_block_by_height(BlockHeight(2)).unwrap().is_none());
        assert!(store.get_children(&tip).unwrap().is_empty());
        assert_eq!(state.state_root().unwrap(), committed_root);
        assert_ne!(committed_root, root);
        assert_eq!(state.version().unwrap(), committed_version);
        assert_eq!(committed_version, version + 1);
        assert_eq!(
            super::rebuild_ledger(&store).unwrap().root(),
            committed_ledger
        );
        assert_ne!(committed_ledger, ledger.root());
        super::align_engine(&state, &store, &mut consensus).unwrap();
        assert_eq!(consensus.state().height, 2);
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
    }

    #[test]
    fn a_restart_rebuilds_the_committed_chain_without_rewriting_it() {
        let (dir, state, store, peer) = opened_pair();
        let path = dir.path().to_path_buf();
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        reach_new_view(&state, &store, &mut consensus);
        let signed = signed_to(peer, 0, 7);
        let transaction_id = signed.id();
        pool.insert(v2_wire(&signed, 0x11)).unwrap();
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        super::align_engine(&state, &store, &mut consensus).unwrap();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let block_bytes =
            rsc_chain::encode_block(&store.get_block(&tip).unwrap().unwrap()).unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger_root = super::rebuild_ledger(&store).unwrap().root();
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        let sender_balance = sender.native_balance();
        let sender_nonce = sender.nonce();
        let receiver_balance = receiver.native_balance();
        let receiver_nonce = receiver.nonce();
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().epoch, 2);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        drop(pool);
        drop(execution);
        drop(consensus);
        drop(state);
        drop(store);

        let path_str = path.to_str().unwrap();
        assert!(matches!(
            open_database(&config_at(path_str, "other", 3)),
            Err(StorageError::NetworkMismatch)
        ));
        assert!(matches!(
            open_database(&config_at(path_str, "devnet", 4)),
            Err(StorageError::ChainMismatch)
        ));
        let config = config_at(path_str, "devnet", 3);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert_eq!(
            rsc_chain::encode_block(&store.get_block(&tip).unwrap().unwrap()).unwrap(),
            block_bytes
        );
        let stored = Transaction::from_canonical_bytes(
            &store.get_block(&tip).unwrap().unwrap().transactions[0].0,
        )
        .unwrap();
        assert_eq!(stored.id(), transaction_id);
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger_root);
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), sender_balance);
        assert_eq!(sender.nonce(), sender_nonce);
        assert_eq!(receiver.native_balance(), receiver_balance);
        assert_eq!(receiver.nonce(), receiver_nonce);
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        assert!(pool.is_empty());
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Bootstrap
        );
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert_eq!(
            rsc_chain::encode_block(&store.get_block(&tip).unwrap().unwrap()).unwrap(),
            block_bytes
        );
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger_root);
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), sender_balance);
        assert_eq!(sender.nonce(), sender_nonce);
        assert_eq!(receiver.native_balance(), receiver_balance);
        assert_eq!(receiver.nonce(), receiver_nonce);
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().epoch, 2);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        assert!(pool.is_empty());
        assert!(store.get_block_by_height(BlockHeight(2)).unwrap().is_none());
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
    }

    #[test]
    fn the_operator_process_commits_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let (genesis, peer) = write_pair_genesis(dir.path());
        let path = dir.path().to_str().unwrap().to_string();
        let config = parse_args(args(&[
            "--data-dir",
            &path,
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
            "--genesis",
            &genesis,
        ]))
        .unwrap();
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        assert_eq!(
            super::rebuild_ledger(&store).unwrap().root(),
            Ledger::new().root()
        );
        let (pool, execution, mut consensus) = super::open_services(&store).unwrap();
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        assert_eq!(
            store
                .get_block(&store.get_canonical_tip().unwrap().unwrap())
                .unwrap()
                .unwrap()
                .header
                .height,
            BlockHeight::GENESIS
        );
        assert_eq!(consensus.state().height, 1);
        assert!(pool.is_empty());

        let key = rsc_crypto::PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let signed = signed_to(peer, 0, 7);
        signed.validate(&key.public_key()).unwrap();
        let tx_hex = rsc_rpc::encode_hex(&v2_wire(&signed, 0x11));
        let tx_id = rsc_rpc::encode_hex(signed.id().0.as_bytes());
        let rpc_state = State::open(store.database()).unwrap();
        let rpc_store = RocksDbChainStore::from_shared(store.database());
        let (extra_pool, extra_execution, rpc_consensus) =
            super::open_services(&rpc_store).unwrap();
        let ctx = super::rpc_context(
            &config,
            rpc_state,
            rpc_store,
            rpc_consensus,
            Arc::clone(&pool),
        );
        let rejected = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_sendTransaction",
            Some(&serde_json::json!({ "signed_transaction": "00" })),
        ))
        .unwrap_err();
        assert_eq!(rejected, rsc_rpc::RpcError::TransactionRejected);
        let accepted = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_sendTransaction",
            Some(&serde_json::json!({ "signed_transaction": tx_hex })),
        ))
        .unwrap();
        assert_eq!(accepted["transaction_hash"], serde_json::json!(tx_id));
        assert_eq!(pool.info().ready_count, 1);
        super::commit_ready(&state, &store, &pool, AccountId::ZERO).unwrap();
        super::align_engine(&state, &store, &mut consensus).unwrap();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let block = store.get_block(&tip).unwrap().unwrap();
        let block_bytes = rsc_chain::encode_block(&block).unwrap();
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let ledger_root = super::rebuild_ledger(&store).unwrap().root();
        assert_eq!(block.header.height, BlockHeight(1));
        assert_eq!(block.header.state_root, Hash(*root.as_bytes()));
        assert_eq!(block.transactions.len(), 1);
        assert!(pool.is_empty());
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().epoch, 2);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), 493);
        assert_eq!(sender.nonce(), 1);
        assert_eq!(receiver.native_balance(), 107);
        assert_eq!(receiver.nonce(), 0);
        let seen = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getBlockByHeight",
            Some(&serde_json::json!({ "height": 1 })),
        ))
        .unwrap();
        assert_eq!(seen["transactions"], serde_json::json!([tx_id]));
        let account = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getAccount",
            Some(&serde_json::json!({
                "account": rsc_rpc::encode_hex(&derived_account().0)
            })),
        ))
        .unwrap();
        assert_eq!(account["balance"], serde_json::json!("493"));
        assert_eq!(account["nonce"], serde_json::json!(1));
        let finality = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getFinality",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(finality["finalized_height"], serde_json::json!(1));
        assert_eq!(
            finality["finalized_hash"],
            serde_json::json!(rsc_rpc::encode_hex(&tip.0 .0))
        );
        assert_eq!(finality["view"], serde_json::json!(0));
        let status = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getStatus",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(status["latest_height"], serde_json::json!(1));
        assert_eq!(status["finalized_height"], serde_json::json!(1));
        let p2p = super::p2p_config(&config).unwrap();
        let server = rsc_rpc::RpcServer::new(ctx.clone(), rsc_rpc::RpcConfig::default());
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let task = tokio::spawn(async move {
                    let _ = server.run().await;
                });
                let mut connected = false;
                for _ in 0..50 {
                    if std::net::TcpStream::connect("127.0.0.1:8545").is_ok() {
                        connected = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                assert!(connected);
                let mut stream = std::net::TcpStream::connect("127.0.0.1:8545").unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                std::io::Write::write_all(
                    &mut stream,
                    b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:8545\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
                std::io::Write::flush(&mut stream).unwrap();
                let mut body = Vec::new();
                std::io::Read::read_to_end(&mut stream, &mut body).unwrap();
                assert!(body.windows(15).any(|chunk| chunk == br#"{"status":"ok"}"#));
                let mut network = super::start_p2p(p2p).await.unwrap();
                super::stop_p2p(&mut network).await.unwrap();
                task.abort();
            });
        assert_eq!(
            execution.config().environment_id(),
            EXECUTION_ENVIRONMENT_ID
        );
        drop(ctx);
        drop(extra_pool);
        drop(extra_execution);
        drop(pool);
        drop(execution);
        drop(consensus);
        drop(state);
        drop(store);

        let recovered = parse_args(args(&[
            "--data-dir",
            &path,
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
        ]))
        .unwrap();
        let db = Arc::new(open_database(&recovered).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &recovered).unwrap();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        assert!(pool.is_empty());
        assert_eq!(consensus.state().height, 1);
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        assert_eq!(store.get_canonical_tip().unwrap().unwrap(), tip);
        assert_eq!(
            rsc_chain::encode_block(&store.get_block(&tip).unwrap().unwrap()).unwrap(),
            block_bytes
        );
        assert_eq!(state.state_root().unwrap(), root);
        assert_eq!(state.version().unwrap(), version);
        assert_eq!(super::rebuild_ledger(&store).unwrap().root(), ledger_root);
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        let receiver = state.get_account(&peer.into()).unwrap().unwrap();
        assert_eq!(sender.native_balance(), 493);
        assert_eq!(sender.nonce(), 1);
        assert_eq!(receiver.native_balance(), 107);
        assert_eq!(receiver.nonce(), 0);
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().epoch, 2);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(consensus.state().locked.is_none());
        assert_eq!(
            consensus.network_mode(),
            rsc_consensus::NetworkMode::Distributed
        );
        assert!(pool.is_empty());
        assert!(store.get_block_by_height(BlockHeight(2)).unwrap().is_none());
    }

    #[test]
    fn a_foreign_proposer_does_not_move_the_engine() {
        let (_dir, _state, store) = opened();
        let mut foreign = tip_block(&store);
        foreign.header.proposer = AccountId([1; 32]);
        let hash = foreign.block_hash().unwrap();
        store.put_block(&foreign).unwrap();
        store.set_canonical_tip(&hash).unwrap();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        let err = super::propose_tip(&store, &mut consensus).unwrap_err();
        assert_eq!(err, "invalid proposer");
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);
        assert!(consensus.state().proposal.is_none());
        assert!(pool.is_empty());
        assert_eq!(store.get_canonical_tip().unwrap(), Some(hash));
    }

    #[test]
    fn consensus_height_follows_the_tip() {
        let (_dir, state, store) = opened();
        let genesis = tip_block(&store);
        append_block(&store, &genesis, Vec::new());
        let tip = store.get_canonical_tip().unwrap();
        let root = state.state_root().unwrap();
        let (_pool, _execution, consensus) = super::open_services(&store).unwrap();
        assert_eq!(consensus.state().height, 1);
        assert_eq!(consensus.state().view, 0);
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
        assert_eq!(state.state_root().unwrap(), root);
    }

    fn wait<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn post_rpc(addr: &str, method: &str, params: &str) -> serde_json::Value {
        use std::io::{Read, Write};
        let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#);
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        write!(
            stream,
            "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).unwrap();
        let json = buf.split("\r\n\r\n").nth(1).unwrap();
        serde_json::from_str(json).unwrap()
    }

    fn serve_rpc_at(ctx: rsc_rpc::RpcContext, port: u16) {
        let router = rsc_rpc::RpcServer::new(ctx, rsc_rpc::RpcConfig::default()).router();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
                        .await
                        .unwrap();
                    axum::serve(listener, router).await.unwrap();
                });
        });
    }

    fn commit_held(
        node: &(
            tempfile::TempDir,
            State,
            RocksDbChainStore,
            Arc<rsc_mempool::Mempool>,
            rsc_consensus::ConsensusEngine,
            AccountId,
        ),
    ) {
        super::commit_ready(&node.1, &node.2, &node.3, AccountId::ZERO).unwrap();
    }

    fn align_held(
        node: &mut (
            tempfile::TempDir,
            State,
            RocksDbChainStore,
            Arc<rsc_mempool::Mempool>,
            rsc_consensus::ConsensusEngine,
            AccountId,
        ),
    ) {
        // `align_engine` solo finaliza el bloque a la altura del motor; el
        // motor abierto en génesis no ve el bloque que dejó `commit_held`.
        node.4 = super::open_services(&node.2).unwrap().2;
        super::align_engine(&node.1, &node.2, &mut node.4).unwrap();
    }

    fn wait_port(addr: &str) {
        for _ in 0..50 {
            if std::net::TcpStream::connect(addr).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("rpc no abrió {addr}");
    }

    #[test]
    fn two_independent_rpcs_query_and_include_only_after_commit() {
        let ports = [18771u16, 18772];
        let mut nodes = Vec::new();
        for port in ports {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().to_str().unwrap().to_string();
            let (genesis, peer) = write_pair_genesis(dir.path());
            let mut config = config_at(&path, "rsc-public", 3);
            config.genesis = Some(genesis);
            config.rpc_bind = format!("127.0.0.1:{port}").parse().unwrap();
            let db = Arc::new(open_database(&config).unwrap());
            let (state, store) = share_database(db).unwrap();
            super::ensure_tip(&state, &store, &config).unwrap();
            let (pool, _execution, consensus) = super::open_services(&store).unwrap();
            let rpc_state = State::open(store.database()).unwrap();
            let rpc_store = RocksDbChainStore::from_shared(store.database());
            let (_pool, _execution, rpc_consensus) = super::open_services(&rpc_store).unwrap();
            let ctx = super::rpc_context(
                &config,
                rpc_state,
                rpc_store,
                rpc_consensus,
                Arc::clone(&pool),
            );
            serve_rpc_at(ctx, port);
            nodes.push((dir, state, store, pool, consensus, peer));
        }
        for port in ports {
            wait_port(&format!("127.0.0.1:{port}"));
        }
        let account = rsc_rpc::encode_hex(&derived_account().0);
        for port in ports {
            let addr = format!("127.0.0.1:{port}");
            assert_eq!(post_rpc(&addr, "rsc_chainId", "{}")["result"], "3");
            let info = &post_rpc(&addr, "rsc_getNodeInfo", "{}")["result"];
            assert_eq!(info["network_id"], "rsc-public");
            assert_eq!(info["chain_id"], "3");
            let status = &post_rpc(&addr, "rsc_getStatus", "{}")["result"];
            assert!(status["latest_height"].is_u64());
            assert!(status["finalized_height"].is_u64());
            assert_eq!(
                post_rpc(&addr, "rsc_getBlockByHeight", r#"{"height":0}"#)["result"]["height"],
                0
            );
            let read = post_rpc(
                &addr,
                "rsc_getAccount",
                &format!(r#"{{"account":"{account}"}}"#),
            );
            assert_eq!(read["result"]["account"], account);
            assert!(read["result"]["balance"].is_string());
            assert!(post_rpc(
                &addr,
                "rsc_getBalance",
                &format!(r#"{{"account":"{account}"}}"#)
            )["result"]["balance"]
                .is_string());
            assert!(post_rpc(&addr, "rsc_getValidators", "{}")["result"].is_array());
            let finality = post_rpc(&addr, "rsc_getFinality", "{}");
            assert!(finality.get("result").is_none());
            assert_eq!(finality["error"]["code"], -32005);
        }
        let peer = nodes[0].5;
        let signed = signed_to(peer, 0, 7);
        let tx_hex = rsc_rpc::encode_hex(&v2_wire(&signed, 0x11));
        let tx_id = rsc_rpc::encode_hex(signed.id().0.as_bytes());
        for port in ports {
            let addr = format!("127.0.0.1:{port}");
            let sent = post_rpc(
                &addr,
                "rsc_sendTransaction",
                &format!(r#"{{"signed_transaction":"{tx_hex}"}}"#),
            );
            assert_eq!(sent["result"]["transaction_hash"], tx_id);
            let seen = post_rpc(
                &addr,
                "rsc_getTransaction",
                &format!(r#"{{"transaction_hash":"{tx_id}"}}"#),
            );
            assert!(seen.get("result").is_none());
            assert_eq!(seen["error"]["code"], -32000);
        }
        let history = |addr: &str, who: &str| {
            post_rpc(
                addr,
                "rsc_getAccountTransactions",
                &format!(r#"{{"account":"{who}"}}"#),
            )["result"]
                .clone()
        };
        let peer_hex = rsc_rpc::encode_hex(&peer.0);
        assert_eq!(history("127.0.0.1:18771", &account)["transactions"], serde_json::json!([]));
        commit_held(&nodes[0]);
        let included = post_rpc(
            "127.0.0.1:18771",
            "rsc_getTransaction",
            &format!(r#"{{"transaction_hash":"{tx_id}"}}"#),
        );
        assert_eq!(included["result"]["status"], "included");
        let sent = history("127.0.0.1:18771", &account);
        assert_eq!(sent["next"], serde_json::Value::Null);
        let sent = &sent["transactions"][0];
        assert_eq!(sent["hash"], tx_id);
        assert_eq!(sent["direction"], "out");
        assert_eq!(sent["kind"], "transfer");
        assert_eq!(sent["to"], peer_hex);
        assert_eq!(sent["amount"], "7");
        assert_eq!(sent["block_height"], included["result"]["block_height"]);
        let received = &history("127.0.0.1:18771", &peer_hex)["transactions"];
        assert_eq!(received[0]["hash"], tx_id);
        assert_eq!(received[0]["direction"], "in");
        assert_eq!(received[0]["from"], account);
        assert_eq!(history("127.0.0.1:18772", &peer_hex)["transactions"], serde_json::json!([]));
        let other = post_rpc(
            "127.0.0.1:18772",
            "rsc_getTransaction",
            &format!(r#"{{"transaction_hash":"{tx_id}"}}"#),
        );
        assert_eq!(other["error"]["code"], -32000);
        commit_held(&nodes[1]);
        assert_eq!(
            post_rpc(
                "127.0.0.1:18772",
                "rsc_getTransaction",
                &format!(r#"{{"transaction_hash":"{tx_id}"}}"#),
            )["result"]["status"],
            "included"
        );
        assert!(post_rpc("127.0.0.1:18771", "rsc_getFinality", "{}")
            .get("result")
            .is_none());
        align_held(&mut nodes[0]);
        let finality = post_rpc("127.0.0.1:18771", "rsc_getFinality", "{}");
        let proof = finality["result"].clone();
        assert!(proof.is_object(), "{finality}");
        assert!(!proof["prepare"].as_str().unwrap().is_empty());
        assert!(!proof["precommit"].as_str().unwrap().is_empty());
        assert!(!proof["commit"].as_str().unwrap().is_empty());
        let height = proof["finalized_height"].as_u64().unwrap();
        let block = post_rpc(
            "127.0.0.1:18771",
            "rsc_getBlockByHeight",
            &format!(r#"{{"height":{height}}}"#),
        );
        assert_eq!(block["result"]["hash"], proof["finalized_hash"]);
        assert!(post_rpc("127.0.0.1:18772", "rsc_getFinality", "{}")
            .get("result")
            .is_none());
    }

    #[test]
    fn rpc_reads_genesis_and_answers_health() {
        let (_dir, state, store) = opened();
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let tip_hex = rsc_rpc::encode_hex(&tip.0 .0);
        let account = rsc_rpc::encode_hex(&derived_account().0);
        let (pool, _execution, consensus) = super::open_services(&store).unwrap();
        let ctx = super::rpc_context(
            &config_at("unused", "devnet", 3),
            state,
            store,
            consensus,
            pool,
        );
        let chain_id = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_chainId",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(chain_id, serde_json::json!("3"));
        let status = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getStatus",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(status["syncing"], serde_json::json!(false));
        assert_eq!(status["latest_height"], serde_json::json!(0));
        assert_eq!(status["latest_block_hash"], serde_json::json!(tip_hex));
        assert_eq!(status["finalized_height"], serde_json::json!(0));
        let block = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getBlockByHeight",
            Some(&serde_json::json!({ "height": 0 })),
        ))
        .unwrap();
        assert_eq!(block["hash"], serde_json::json!(tip_hex));
        assert_eq!(block["transactions"], serde_json::json!([]));
        let account_view = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getAccount",
            Some(&serde_json::json!({ "account": account })),
        ))
        .unwrap();
        assert_eq!(account_view["balance"], serde_json::json!("500"));
        assert_eq!(account_view["nonce"], serde_json::json!(0));
        let missing = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getTransaction",
            Some(&serde_json::json!({ "transaction_hash": rsc_rpc::encode_hex(&[1u8; 32]) })),
        ))
        .unwrap_err();
        assert_eq!(missing, rsc_rpc::RpcError::NotFound);
        let finality = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getFinality",
            Some(&serde_json::json!({})),
        ))
        .unwrap_err();
        assert_eq!(finality, rsc_rpc::RpcError::ServiceUnavailable);
        let rejected = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_sendTransaction",
            Some(&serde_json::json!({ "signed_transaction": "00" })),
        ))
        .unwrap_err();
        assert_eq!(rejected, rsc_rpc::RpcError::TransactionRejected);
        let response = wait(tower::ServiceExt::oneshot(
            rsc_rpc::RpcServer::new(ctx, rsc_rpc::RpcConfig::default()).router(),
            axum::http::Request::builder()
                .uri("/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = wait(axum::body::to_bytes(response.into_body(), 1024)).unwrap();
        assert_eq!(bytes.as_ref(), br#"{"status":"ok"}"#);
    }

    #[test]
    fn the_node_seals_empty_blocks_and_keeps_going() {
        let (_dir, state, store) = opened();
        let version = state.version().unwrap();
        let balance = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap()
            .native_balance();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        assert_eq!(
            store
                .get_block(&store.get_canonical_tip().unwrap().unwrap())
                .unwrap()
                .unwrap()
                .header
                .height,
            BlockHeight::GENESIS
        );

        let first =
            super::produce_block(&state, &store, &pool, &mut consensus, &no_wallets()).unwrap();
        assert_eq!(first, 1);
        let block = store
            .get_block(&store.get_canonical_tip().unwrap().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(ledger_transactions(&block), 0);
        assert_eq!(block.header.height, BlockHeight(1));
        assert!(block.header.timestamp.0 >= 1_700_000_000);
        let settled_root = state.state_root().unwrap();
        let settled_version = state.version().unwrap();
        assert_eq!(settled_version, version);
        assert_eq!(block.header.state_root, Hash(*settled_root.as_bytes()));
        assert_eq!(
            state
                .get_account(&derived_account().into())
                .unwrap()
                .unwrap()
                .native_balance(),
            balance
        );
        let vault = rsc_state::derive_account_id(&rsc_monetary::security_vault_key_id());
        assert!(state.get_account(&vault).unwrap().is_none());
        let runtime = super::load_monetary_runtime(store.database().as_ref()).unwrap();
        assert!(runtime.security_armed);
        assert!(runtime.settled_days >= 1);
        assert_eq!(
            runtime
                .supply
                .remaining_budget(rsc_monetary::EmissionCategory::Mining)
                .unwrap()
                .0,
            rsc_monetary::MINING_BUDGET
        );
        assert_eq!(consensus.state().height, 2);
        assert_eq!(consensus.state().phase, ConsensusPhase::NewView);

        let second =
            super::produce_block(&state, &store, &pool, &mut consensus, &no_wallets()).unwrap();
        assert_eq!(second, 2);
        let later = store
            .get_block(&store.get_canonical_tip().unwrap().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(ledger_transactions(&later), 0);
        assert_eq!(
            later.header.previous_block_hash,
            block.block_hash().unwrap()
        );
        assert_eq!(state.state_root().unwrap(), settled_root);
        assert_eq!(state.version().unwrap(), settled_version);
        assert_eq!(consensus.state().height, 3);
        assert!(pool.is_empty());
        let tip = store.get_canonical_tip().unwrap().unwrap();
        let ctx = super::rpc_context(
            &config_at("unused", "devnet", 3),
            state,
            store,
            consensus,
            pool,
        );
        let finality = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getFinality",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(finality["finalized_height"], serde_json::json!(2));
        assert_eq!(
            finality["finalized_hash"],
            serde_json::json!(rsc_rpc::encode_hex(&tip.0 .0))
        );
        let status = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getStatus",
            Some(&serde_json::json!({})),
        ))
        .unwrap();
        assert_eq!(status["latest_height"], serde_json::json!(2));
        assert_eq!(status["finalized_height"], serde_json::json!(2));
    }

    #[test]
    fn produce_block_includes_a_ready_transfer_then_seals_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (genesis, peer) = write_pair_genesis(dir.path());
        let path = dir.path().to_str().unwrap().to_string();
        let config = parse_args(args(&[
            "--data-dir",
            &path,
            "--network-id",
            "devnet",
            "--chain-id",
            "3",
            "--genesis",
            &genesis,
        ]))
        .unwrap();
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(db).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        let signed = signed_to(peer, 0, 7);
        pool.insert(v2_wire(&signed, 0x11)).unwrap();
        let height =
            super::produce_block(&state, &store, &pool, &mut consensus, &no_wallets()).unwrap();
        assert_eq!(height, 1);
        let block = store
            .get_block(&store.get_canonical_tip().unwrap().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(ledger_transactions(&block), 1);
        assert!(pool.is_empty());
        let sender = state
            .get_account(&derived_account().into())
            .unwrap()
            .unwrap();
        assert_eq!(sender.native_balance(), 493);
        assert_eq!(sender.nonce(), 1);
        let empty =
            super::produce_block(&state, &store, &pool, &mut consensus, &no_wallets()).unwrap();
        assert_eq!(empty, 2);
        let later = store
            .get_block(&store.get_canonical_tip().unwrap().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(ledger_transactions(&later), 0);
        assert_eq!(
            state
                .get_account(&derived_account().into())
                .unwrap()
                .unwrap()
                .native_balance(),
            493
        );
        assert_eq!(consensus.state().height, 3);
    }

    #[test]
    fn an_operator_file_reloads_only_a_valid_proof() {
        let dir = tempfile::tempdir().unwrap();
        let (wallet, proof) = rsc_wallet::operator::OperatorProof::create().unwrap();
        let path = dir.path().join("operator.json");
        super::save_operator(&path, &proof).unwrap();
        let loaded = super::load_operator(&path).unwrap().unwrap();
        assert_eq!(loaded.address(), wallet.address());
        assert!(
            super::load_operator(dir.path().join("missing.json").as_path())
                .unwrap()
                .is_none()
        );
        std::fs::write(
            &path,
            r#"{"address":"rsc00","public_key":"aa","signature":"bb"}"#,
        )
        .unwrap();
        assert!(super::load_operator(&path).is_err());
    }

    #[test]
    fn the_chain_generates_a_wallet_and_opens_the_account() {
        let (_dir, state, store) = opened();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        let (ctx, chain, wallets, _names) = super::shared_chain(
            &config_at("unused", "devnet", 3),
            state,
            store,
            Some(consensus),
            Arc::clone(&pool),
            Arc::new(std::sync::Mutex::new(None)),
            true,
            None,
            std::sync::Arc::new(super::social::SocialBook::memory()),
        );
        let wallet = rsc_wallet::Wallet::generate().unwrap();
        let opening = super::creation_transaction(&wallet).unwrap();
        let created = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_createWallet",
            Some(&serde_json::json!({
                "public_key": wallet.public_key_hex(),
                "signed_transaction": rsc_rpc::encode_hex(&opening.raw),
            })),
        ))
        .unwrap();
        let address = created["address"].as_str().unwrap();
        let account_id = created["account_id"].as_str().unwrap();
        assert!(address.starts_with("rsc"));
        assert_ne!(address, "rsc000000000");
        assert_eq!(address, format!("rsc{account_id}"));
        assert_eq!(created["public_key"].as_str().unwrap().len(), 64);
        assert!(created.get("signing_key").is_none());
        assert!(created.get("seed_phrase").is_none());
        assert!(wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_createWallet",
            Some(&serde_json::json!({})),
        ))
        .is_err());
        assert_eq!(wallets.lock().unwrap().len(), 1);
        {
            let mut body = chain.lock().unwrap();
            let super::ChainBody {
                state,
                store,
                consensus,
            } = &mut *body;
            let height =
                super::produce_block(state, store, &pool, consensus.as_mut().unwrap(), &wallets)
                    .unwrap();
            assert_eq!(height, 1);
        }
        assert!(wallets.lock().unwrap().is_empty());
        let account = wait(rsc_rpc::methods::dispatch(
            &ctx,
            "rsc_getAccount",
            Some(&serde_json::json!({ "account": account_id })),
        ))
        .unwrap();
        assert_eq!(account["balance"], serde_json::json!("0"));
        assert_eq!(account["nonce"], serde_json::json!(0));
        let block = {
            let body = chain.lock().unwrap();
            body.store
                .get_block(&body.store.get_canonical_tip().unwrap().unwrap())
                .unwrap()
                .unwrap()
        };
        assert_eq!(ledger_transactions(&block), 1);
    }

    #[test]
    fn a_client_signed_opening_matches_the_rust_wallet() {
        let phrase = "stadium also tuna stove mixture timber bachelor sudden cradle deer health retreat";
        let wallet = rsc_wallet::Wallet::from_phrase(phrase).unwrap();
        let opening = super::creation_transaction(&wallet).unwrap();
        assert_eq!(
            wallet.address(),
            "rsc1199ca5c6dcd92d2ddba24447915e1aeade9c41758e8acbb46cf8ae00530f562"
        );
        assert_eq!(
            wallet.public_key_hex(),
            "f654d10c482f6ec8443af817ce3e7874a66857f812bd43d34c31c407ef998dde"
        );
        assert_eq!(
            rsc_rpc::encode_hex(&opening.raw),
            "000000011199ca5c6dcd92d2ddba24447915e1aeade9c41758e8acbb46cf8ae00530f562000000000000000001c0aed6ac734a5b1ec68b60056c5e03a751ce625ac7eea3eae93f8cfd77ee95ece30f329f2fcc13af053118a50d99578faff6a75dd53f5a90136f5f8257cb9c6c7f7f4415f27e57e52f4f4d6165c9c3ea327073937772544d78dbbc474d1eb504"
        );
        let claim = rsc_rpc::decode_hex("5253432f57414c4c45542d4e414d452f56310a4dcbd1750de08298b8da79bde69848f7171fbb298cc7f104df772b3e5979096baa19e1170bb992ac3f6c6941868d6507e4677c526535f582263b7d11841b1605f654d10c482f6ec8443af817ce3e7874a66857f812bd43d34c31c407ef998dde5253432f57414c4c45545f4e414d452f56310a727363313139396361356336646364393264326464626132343434373931356531616561646539633431373538653861636262343663663861653030353330663536320a416e6120436f737461").unwrap();
        let view = super::names::read_signed_claim(&claim).unwrap();
        assert_eq!(view.name, "Ana Costa");
        assert_eq!(view.address, wallet.address());
    }

    #[test]
    fn p2p_listens_and_shuts_down() {
        let config = super::p2p_config(&config_at("unused", "devnet", 3)).unwrap();
        assert_eq!(config.network_id, "devnet");
        assert_eq!(config.chain_id, rsc_core::ChainId(3));
        assert!(super::p2p_config(&config_at("unused", "DEVNET", 3)).is_err());
        wait(async move {
            let mut network = super::start_p2p(config).await.unwrap();
            let peer = network.local_peer_id();
            assert_eq!(network.handle().local_peer_id(), peer);
            super::stop_p2p(&mut network).await.unwrap();
        });
    }

    fn tip_height(store: &super::RocksDbChainStore) -> u64 {
        let tip = store.get_canonical_tip().unwrap().unwrap();
        store.get_block(&tip).unwrap().unwrap().header.height.0
    }

    #[test]
    fn empty_genesis_does_not_open_a_committee_or_raise_height() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let engine = super::open_observer(&store, &config).unwrap();
        assert!(engine.is_none());
        super::note_local_chain(&store, false).unwrap();
        assert_eq!(tip_height(&store), 0);
        assert!(dir.path().exists());
    }

    #[test]
    fn prior_height_without_a_committee_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let (pool, _execution, mut consensus) = super::open_services(&store).unwrap();
        super::resume(&state, &store, &pool, &mut consensus).unwrap();
        super::produce_block(&state, &store, &pool, &mut consensus, &no_wallets()).unwrap();
        let height = tip_height(&store);
        assert!(height > 0);
        assert_eq!(
            super::extension_warning(height, false),
            Some(
                "cadena local por encima del génesis sin comité autorizado; no se extiende ni se borra"
            )
        );
        let tip = store.get_canonical_tip().unwrap();
        assert!(dir.path().exists());
        assert_eq!(store.get_canonical_tip().unwrap(), tip);
    }

    #[test]
    fn unauthorized_block_does_not_move_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let chain = std::sync::Mutex::new(super::ChainBody {
            state,
            store,
            consensus: None,
        });
        let before = chain.lock().unwrap().store.get_canonical_tip().unwrap();
        assert!(super::held_block(&chain, b"not-a-block").is_err());
        assert_eq!(
            rsc_p2p::classify_ingress(rsc_p2p::GossipTopic::Blocks, false),
            rsc_p2p::Ingress::Reject("bloque sin comité")
        );
        assert_eq!(
            chain.lock().unwrap().store.get_canonical_tip().unwrap(),
            before
        );
        assert_eq!(tip_height(&chain.lock().unwrap().store), 0);
    }

    #[test]
    fn real_committee_does_not_grant_the_observer_a_vote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let secret = rsc_crypto::PrivateKey::from_bytes(&[0x22; 32]).unwrap();
        let owner_public_key = secret.public_key();
        let owner_key_id = owner_public_key.key_id();
        let validator = rsc_genesis::GenesisValidator {
            account_id: rsc_core::AccountId::from(rsc_state::derive_account_id(&owner_key_id)),
            owner_key_id,
            owner_public_key,
            voting_power: 1,
            eligible: true,
        };
        let genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(3),
            1_700_000_000,
            fixture_parameters(),
            vec![rsc_genesis::GenesisAccount {
                account_id: derived_account(),
                owner_key_id: rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
                    .unwrap()
                    .public_key()
                    .key_id(),
                native_balance: 500,
                allocation: rsc_genesis::GenesisAllocationCategory::Community,
            }],
            vec![validator],
        );
        let file = dir.path().join("genesis.json");
        std::fs::write(&file, serde_json::to_vec(&genesis).unwrap()).unwrap();
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(file.to_str().unwrap().to_string());
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let engine = super::open_observer(&store, &config).unwrap().unwrap();
        assert!(engine
            .state()
            .committee
            .members
            .iter()
            .all(|member| member.validator_id != rsc_core::AccountId::ZERO));
        assert_eq!(tip_height(&store), 0);
    }

    #[test]
    fn empty_committee_propagates_a_transaction_without_a_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let genesis = write_genesis(dir.path(), 3, derived_account());
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(genesis);
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let (pool, _execution) = super::open_pool(&store).unwrap();
        let chain = std::sync::Mutex::new(super::ChainBody {
            state,
            store,
            consensus: None,
        });
        let network = super::p2p_config(&config).unwrap();
        wait(async move {
            let mut left =
                rsc_p2p::RscNetwork::start(network.clone(), rsc_p2p::Keypair::generate_ed25519())
                    .await
                    .unwrap();
            let mut right =
                rsc_p2p::RscNetwork::start(network, rsc_p2p::Keypair::generate_ed25519())
                    .await
                    .unwrap();
            let addr = wait_listen(&mut left).await;
            let _ = wait_listen(&mut right).await;
            let dial = format!("{addr}/p2p/{}", left.local_peer_id());
            right.handle().dial(dial.parse().unwrap()).unwrap();
            wait_match(&mut left, |event| {
                matches!(event, super::NetworkEvent::HandshakeAccepted(_))
            })
            .await;
            wait_match(&mut right, |event| {
                matches!(event, super::NetworkEvent::HandshakeAccepted(_))
            })
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            left.handle()
                .publish(rsc_p2p::GossipTopic::Transactions, b"tx-bytes".to_vec())
                .unwrap();
            let event = wait_match(&mut right, |event| {
                matches!(
                    event,
                    super::NetworkEvent::GossipMessageReceived {
                        topic: rsc_p2p::GossipTopic::Transactions,
                        ..
                    }
                )
            })
            .await;
            if let super::NetworkEvent::GossipMessageReceived {
                topic,
                data,
                message_id,
                ..
            } = event
            {
                super::observe_gossip(
                    &pool,
                    right.handle(),
                    &chain,
                    false,
                    topic,
                    &data,
                    message_id,
                );
            }
            left.handle()
                .publish(rsc_p2p::GossipTopic::Blocks, b"block-bytes".to_vec())
                .unwrap();
            let event = wait_match(&mut right, |event| {
                matches!(
                    event,
                    super::NetworkEvent::GossipMessageReceived {
                        topic: rsc_p2p::GossipTopic::Blocks,
                        ..
                    }
                )
            })
            .await;
            if let super::NetworkEvent::GossipMessageReceived {
                topic,
                data,
                message_id,
                ..
            } = event
            {
                super::observe_gossip(
                    &pool,
                    right.handle(),
                    &chain,
                    false,
                    topic,
                    &data,
                    message_id,
                );
            }
            assert_eq!(tip_height(&chain.lock().unwrap().store), 0);
            left.handle().shutdown().unwrap();
            right.handle().shutdown().unwrap();
        });
    }

    async fn wait_listen(network: &mut rsc_p2p::RscNetwork) -> rsc_p2p::Multiaddr {
        loop {
            match network.next_event().await {
                Some(super::NetworkEvent::ListeningAddressAdded(addr)) => return addr,
                Some(_) => {}
                None => panic!("p2p cerrado"),
            }
        }
    }

    async fn wait_match(
        network: &mut rsc_p2p::RscNetwork,
        pred: impl Fn(&super::NetworkEvent) -> bool,
    ) -> super::NetworkEvent {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let event = tokio::time::timeout_at(deadline, network.next_event())
                .await
                .expect("tiempo de red")
                .expect("p2p cerrado");
            if pred(&event) {
                return event;
            }
        }
    }

    fn empty_on(parent: &Block) -> Block {
        let mut block = Block {
            header: BlockHeader {
                version: parent.header.version,
                chain_id: parent.header.chain_id,
                height: parent.header.height.checked_next().unwrap(),
                previous_block_hash: parent.block_hash().unwrap(),
                timestamp: parent.header.timestamp,
                transactions_root: Hash::ZERO,
                state_root: parent.header.state_root,
                proposer: AccountId::ZERO,
            },
            transactions: Vec::new(),
        };
        block.header.transactions_root = block.compute_transaction_root();
        block
    }

    fn deliver(
        mesh: &mut super::mesh::Mesh,
        pool: &rsc_mempool::Mempool,
        handle: &rsc_p2p::NetworkHandle,
        chain: &std::sync::Mutex<super::ChainBody>,
        topic: rsc_p2p::GossipTopic,
        data: Vec<u8>,
    ) {
        mesh.handle(
            pool,
            handle,
            chain,
            true,
            super::NetworkEvent::GossipMessageReceived {
                peer: rsc_p2p::PeerId::random(),
                topic,
                data,
                message_id: vec![1, 2, 3, 4],
            },
        );
    }

    #[test]
    fn a_gossip_block_finalizes_only_after_commit_and_a_transfer_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let secret = rsc_crypto::PrivateKey::from_bytes(&[0x22; 32]).unwrap();
        let owner_public_key = secret.public_key();
        let owner_key_id = owner_public_key.key_id();
        let validator_id = rsc_core::AccountId::from(rsc_state::derive_account_id(&owner_key_id));
        let validator = rsc_genesis::GenesisValidator {
            account_id: validator_id,
            owner_key_id,
            owner_public_key,
            voting_power: 1,
            eligible: true,
        };
        // El estado solo mueve fondos entre cuentas que ya existen.
        let recipient_key = rsc_crypto::PrivateKey::from_bytes(&[0x44; 32])
            .unwrap()
            .public_key()
            .key_id();
        let recipient = rsc_core::AccountId::from(rsc_state::derive_account_id(&recipient_key));
        let genesis = rsc_genesis::Genesis::new(
            rsc_genesis::GENESIS_VERSION_V1,
            rsc_core::ChainId(3),
            1_700_000_000,
            fixture_parameters(),
            vec![
                rsc_genesis::GenesisAccount {
                    account_id: derived_account(),
                    owner_key_id: rsc_crypto::PrivateKey::from_bytes(&[0x11; 32])
                        .unwrap()
                        .public_key()
                        .key_id(),
                    native_balance: 500,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
                rsc_genesis::GenesisAccount {
                    account_id: recipient,
                    owner_key_id: recipient_key,
                    native_balance: 1,
                    allocation: rsc_genesis::GenesisAllocationCategory::Community,
                },
            ],
            vec![validator],
        );
        let file = dir.path().join("genesis.json");
        std::fs::write(&file, serde_json::to_vec(&genesis).unwrap()).unwrap();
        let mut config = config_at(path, "devnet", 3);
        config.genesis = Some(file.to_str().unwrap().to_string());
        let db = Arc::new(open_database(&config).unwrap());
        let (state, store) = share_database(Arc::clone(&db)).unwrap();
        super::ensure_tip(&state, &store, &config).unwrap();
        let engine = super::open_observer(&store, &config).unwrap().unwrap();
        let (pool, _execution) = super::open_pool(&store).unwrap();
        let set = genesis.validator_set().unwrap();
        let consensus_config = genesis.parameters.clone().consensus_config().unwrap();
        let seed = genesis.parameters.consensus_randomness_seed;
        let mut voter =
            rsc_consensus::ConsensusEngine::new(consensus_config, set, seed, validator_id, 1)
                .unwrap();
        let proposer = voter.proposer().unwrap();
        let parent = tip_block(&store);
        let transfer = signed_to(recipient, 0, 7);
        let raw = v2_wire(&transfer, 0x11);
        let root = state.state_root().unwrap();
        let version = state.version().unwrap();
        let mut transition = rsc_state::StateTransition::new(root, version);
        super::push_transfer_operation(
            &mut transition,
            transfer.sender,
            recipient,
            7,
            0,
            0,
        )
        .unwrap();
        let mut scratch = rsc_storage::StorageBatch::new();
        let commitment = state
            .stage_transition(&mut scratch, &transition, version + 1)
            .unwrap();
        drop(scratch);
        let mut block = Block {
            header: BlockHeader {
                version: parent.header.version,
                chain_id: parent.header.chain_id,
                height: parent.header.height.checked_next().unwrap(),
                previous_block_hash: parent.block_hash().unwrap(),
                timestamp: parent.header.timestamp,
                transactions_root: Hash::ZERO,
                state_root: Hash(*commitment.new_root().as_bytes()),
                proposer,
            },
            transactions: vec![RawTransaction(raw.clone())],
        };
        block.header.transactions_root = block.compute_transaction_root();
        voter.receive_proposal(&block, None).unwrap();
        let votes: Vec<Vec<u8>> = [
            rsc_consensus::VotePhase::Prepare,
            rsc_consensus::VotePhase::PreCommit,
            rsc_consensus::VotePhase::Commit,
        ]
        .into_iter()
        .map(|phase| {
            let vote = voter.create_vote(phase, &secret).unwrap();
            rsc_p2p::encode_vote_frame(&vote)
        })
        .collect();
        let block_bytes = rsc_chain::encode_block(&block).unwrap();
        let chain = std::sync::Mutex::new(super::ChainBody {
            state,
            store,
            consensus: Some(engine),
        });
        let mut mesh = super::mesh::Mesh::open(
            path,
            Vec::new(),
            Vec::new(),
            Some(genesis),
            std::sync::Arc::new(super::social::SocialBook::memory()),
        );
        assert_eq!(tip_height(&chain.lock().unwrap().store), 0);
        wait(async move {
            let mut network = super::start_p2p(super::p2p_config(&config).unwrap())
                .await
                .unwrap();
            let handle = network.handle().clone();
            deliver(
                &mut mesh,
                &pool,
                &handle,
                &chain,
                rsc_p2p::GossipTopic::Transactions,
                raw.clone(),
            );
            assert!(!pool.is_empty());
            assert_eq!(
                chain
                    .lock()
                    .unwrap()
                    .state
                    .get_account(&derived_account().into())
                    .unwrap()
                    .unwrap()
                    .native_balance(),
                500
            );
            deliver(
                &mut mesh,
                &pool,
                &handle,
                &chain,
                rsc_p2p::GossipTopic::Blocks,
                block_bytes.clone(),
            );
            assert_eq!(tip_height(&chain.lock().unwrap().store), 0);
            for vote in votes {
                deliver(
                    &mut mesh,
                    &pool,
                    &handle,
                    &chain,
                    rsc_p2p::GossipTopic::Consensus,
                    vote,
                );
            }
            assert_eq!(tip_height(&chain.lock().unwrap().store), 1);
            let sender = chain
                .lock()
                .unwrap()
                .state
                .get_account(&derived_account().into())
                .unwrap()
                .unwrap();
            assert_eq!(sender.native_balance(), 493);
            assert_eq!(sender.nonce(), 1);
            assert!(pool.is_empty());
            deliver(
                &mut mesh,
                &pool,
                &handle,
                &chain,
                rsc_p2p::GossipTopic::Transactions,
                raw,
            );
            deliver(
                &mut mesh,
                &pool,
                &handle,
                &chain,
                rsc_p2p::GossipTopic::Blocks,
                block_bytes,
            );
            assert_eq!(tip_height(&chain.lock().unwrap().store), 1);
            assert_eq!(
                chain
                    .lock()
                    .unwrap()
                    .state
                    .get_account(&derived_account().into())
                    .unwrap()
                    .unwrap()
                    .native_balance(),
                493
            );
            let payloads = {
                let store = &chain.lock().unwrap().store;
                let parent = tip_block(store);
                let second = empty_on(&parent);
                let third = empty_on(&second);
                vec![
                    rsc_chain::encode_block(&second).unwrap(),
                    rsc_chain::encode_block(&third).unwrap(),
                ]
            };
            mesh.handle(
                &pool,
                &handle,
                &chain,
                true,
                super::NetworkEvent::ResponseReceived {
                    peer: rsc_p2p::PeerId::random(),
                    request_id: rsc_p2p::RscRequestId(1),
                    response: rsc_p2p::RscResponse::Blocks { payloads },
                },
            );
            assert_eq!(tip_height(&chain.lock().unwrap().store), 3);
            assert_eq!(
                chain
                    .lock()
                    .unwrap()
                    .state
                    .get_account(&derived_account().into())
                    .unwrap()
                    .unwrap()
                    .native_balance(),
                493
            );
            let body = chain.lock().unwrap();
            let committee = body.consensus.as_ref().unwrap().state().committee.clone();
            let finality = super::load_finality(&body.store, &committee)
                .unwrap()
                .unwrap();
            assert_eq!(finality.finalized_height, 1);
            super::stop_p2p(&mut network).await.unwrap();
        });
    }
}
