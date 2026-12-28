//! Ejecución de transacciones de contrato.
//!
//! Una transacción produce siempre el mismo resultado en todos los nodos:
//! las entradas son el estado comprometido, la transacción firmada y el
//! contexto del bloque; la VM mide el gas de forma determinista; el orden de
//! las escrituras lo fija el overlay. La caché de módulos compilados es solo
//! una aceleración local: si falta o está dañada se reconstruye desde el WASM
//! guardado en el estado, cuya suma SHA-256 está comprometida en la raíz.

use crate::address::{contract_key_id, format_address, format_hex, parse_address, REGISTRY_SPACE};
use crate::backend::{
    cw_gas, lock, read_cost, write_cost, RscApi, RscQuerier, RscStorage, Session, SharedSession,
    TxContext,
};
use crate::call::{decode_wasm, ContractCall, ContractCallKind};
use crate::overlay::{MoveError, Overlay};
use crate::registry::{
    code_key, contract_key, decode_seq, encode_seq, load_code, load_contract, wasm_key, CodeInfo,
    ContractInfo, CODE_SEQ_KEY, INSTANCE_SEQ_KEY,
};
use crate::{
    fee_for_gas, max_fee, ContractError, GAS_MULTIPLIER, MAX_CALL_DEPTH, MAX_EVENT_BYTES,
    MAX_LABEL_LEN, MAX_TX_GAS, NATIVE_DENOM, QUERY_GAS_LIMIT, TX_BASE_GAS,
};
use cosmwasm_std::{
    Addr, Binary, BlockInfo, Checksum, Coin, CosmosMsg, Empty, Env, Event, MessageInfo,
    MsgResponse, Reply, ReplyOn, Response, SubMsg, SubMsgResponse, SubMsgResult, Timestamp,
    TransactionInfo, Uint128, WasmMsg,
};
use cosmwasm_vm::{
    call_execute, call_instantiate, call_query, call_reply, Backend, Cache, CacheOptions,
    Instance, InstanceOptions, Size, VmError,
};
use rsc_state::{AccountId, State, StateError, StateOperation, StateRoot};
use rsc_storage::RscDatabase;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

const INSTANCE_GAS: u64 = 60_000;
const COMPILE_GAS_PER_BYTE: u64 = 3;
const CODE_STORAGE_GAS_PER_BYTE: u64 = 10;
const EVENT_GAS_PER_BYTE: u64 = 10;
const EVENT_GAS_PER_ATTRIBUTE: u64 = 100;
const MAX_ERROR_LEN: usize = 1_024;
const MAX_CONTRACT_DATA: usize = 128 * 1024;
const INSTANCE_MEMORY_MIB: u32 = 32;
const MODULE_CACHE_MIB: u32 = 256;

/// Funciones de CosmWasm que la cadena ofrece. Fijas: cambiarlas cambia qué
/// código se acepta, y eso es una regla de consenso.
const CAPABILITIES: &[&str] = &[
    "iterator",
    "cosmwasm_1_1",
    "cosmwasm_1_2",
    "cosmwasm_1_3",
    "cosmwasm_1_4",
    "cosmwasm_2_0",
    "cosmwasm_2_1",
    "cosmwasm_2_2",
    "cosmwasm_3_0",
];

const MSG_SEND_RESPONSE: &str = "/cosmos.bank.v1beta1.MsgSendResponse";
const MSG_EXECUTE_RESPONSE: &str = "/cosmwasm.wasm.v1.MsgExecuteContractResponse";
const MSG_INSTANTIATE_RESPONSE: &str = "/cosmwasm.wasm.v1.MsgInstantiateContractResponse";

/// Contexto del bloque en que se ejecuta la transacción.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEnv {
    /// Altura del bloque que se está construyendo o importando.
    pub height: u64,
    /// Marca de tiempo del bloque en nanosegundos desde 1970.
    pub time_nanos: u64,
    /// Identificador de la red.
    pub chain_id: String,
}

/// Transacción de contrato ya autenticada por firma.
#[derive(Clone, Debug)]
pub struct ContractTx {
    /// Cuenta firmante.
    pub sender: AccountId,
    /// Nonce firmado.
    pub nonce: u64,
    /// Hash de la transacción.
    pub tx_hash: [u8; 32],
    /// Cuerpo canónico de la llamada.
    pub call: Vec<u8>,
    /// Comisión mínima de red, que se suma al gas.
    pub minimum_fee: u128,
}

/// Evento emitido por un contrato.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractEvent {
    /// Tipo del evento.
    pub kind: String,
    /// Pares clave-valor.
    pub attributes: Vec<(String, String)>,
}

/// Resultado legible de una transacción de contrato. No entra en la raíz.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractReceipt {
    /// Hash de la transacción.
    pub tx_hash: String,
    /// `true` si la ejecución terminó y sus cambios se aplicaron.
    pub success: bool,
    /// Motivo del fallo.
    pub error: Option<String>,
    /// Gas RSC consumido.
    pub gas_used: u64,
    /// Gas RSC autorizado.
    pub gas_limit: u64,
    /// Comisión total cobrada.
    pub fee: String,
    /// `code_id` asignado por `StoreCode`.
    pub code_id: Option<u64>,
    /// Dirección creada por `Instantiate`.
    pub contract: Option<String>,
    /// Datos devueltos por el contrato, en hexadecimal.
    pub data: Option<String>,
    /// Eventos en orden de emisión.
    pub events: Vec<ContractEvent>,
}

/// Todo lo que el nodo necesita para comprometer la transacción.
#[derive(Clone, Debug)]
pub struct ContractOutcome {
    /// Raíz sobre la que se ejecutó. La transición debe anclarse aquí.
    pub previous_root: StateRoot,
    /// Versión sobre la que se ejecutó.
    pub previous_version: u64,
    /// Comisión total: base de red más gas usado.
    pub fee: u128,
    /// Gas RSC consumido.
    pub gas_used: u64,
    /// Cambios a aplicar después del cobro. Vacío si la ejecución falló.
    pub operations: Vec<StateOperation>,
    /// Resumen para RPC.
    pub receipt: ContractReceipt,
}

/// Motor de contratos. Uno por nodo; seguro entre hilos.
pub struct ContractEngine {
    core: Arc<Core>,
}

pub(crate) struct Core {
    cache: Cache<RscApi, RscStorage, RscQuerier>,
}

pub(crate) enum QueryFailure {
    NoSuchContract,
    OutOfGas,
    Fatal,
}

enum ExecError {
    /// Fallo del contrato o del mensaje. Se puede capturar en un submensaje.
    Failed(String),
    /// Se agotó el gas de la transacción. No se puede capturar.
    OutOfGas,
    /// Fallo local; la transacción no se incluye.
    Fatal(String),
}

struct CallOutput {
    data: Option<Binary>,
    events: Vec<Event>,
    address: Option<AccountId>,
}

struct MsgOutput {
    data: Option<Binary>,
    events: Vec<Event>,
    responses: Vec<MsgResponse>,
}

enum Target {
    Instantiate {
        code_id: u64,
        label: String,
        admin: Option<AccountId>,
    },
    Execute {
        contract: AccountId,
    },
}

impl ContractEngine {
    /// Abre o crea la caché de módulos compilados en `cache_dir`.
    pub fn open(cache_dir: &Path) -> Result<Self, ContractError> {
        let capabilities: HashSet<String> = CAPABILITIES.iter().map(|c| c.to_string()).collect();
        let options = CacheOptions::new(
            cache_dir,
            capabilities,
            Size::mebi(MODULE_CACHE_MIB as usize),
            Size::mebi(INSTANCE_MEMORY_MIB as usize),
        );
        // SAFETY: el directorio pertenece al nodo y nadie más escribe en él.
        // Aun si alguien alterara un módulo en disco, la caché solo se usa
        // para un checksum cuyo WASM está comprometido en el StateRoot, y un
        // fallo de carga reconstruye el módulo desde ese WASM.
        #[allow(unsafe_code)]
        let cache = unsafe { Cache::new(options) }
            .map_err(|err| ContractError::Internal(err.to_string()))?;
        Ok(Self {
            core: Arc::new(Core { cache }),
        })
    }

    /// Comisión máxima de una llamada, para la admisión al mempool.
    pub fn max_fee_for(call: &[u8], minimum_fee: u128) -> Result<(u128, u128), ContractError> {
        let call = ContractCall::decode(call)?;
        check_gas_limit(call.gas_limit)?;
        let fee = max_fee(call.gas_limit, minimum_fee).ok_or(ContractError::InvalidGasLimit)?;
        Ok((fee, call.funds()))
    }

    /// Ejecuta una transacción sin escribir. El nodo aplica
    /// `ChargeFee(outcome.fee)` seguido de `outcome.operations`.
    pub fn execute(
        &self,
        db: &Arc<RscDatabase>,
        block: &BlockEnv,
        tx: &ContractTx,
    ) -> Result<ContractOutcome, ContractError> {
        let call = ContractCall::decode(&tx.call)?;
        check_gas_limit(call.gas_limit)?;
        let reserved =
            max_fee(call.gas_limit, tx.minimum_fee).ok_or(ContractError::InvalidGasLimit)?;
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let previous_root = state.state_root().map_err(internal)?;
        let previous_version = state.version().map_err(internal)?;
        let account = state
            .get_account(&tx.sender)
            .map_err(internal)?
            .ok_or(ContractError::SenderNotFound)?;
        if account.nonce() != tx.nonce {
            return Err(ContractError::NonceMismatch);
        }
        if account.native_balance() < reserved {
            return Err(ContractError::InsufficientFee);
        }

        let session: SharedSession = Arc::new(Mutex::new(Session {
            state,
            overlay: Overlay::new(tx.sender, reserved),
            context: TxContext {
                height: block.height,
                time_nanos: block.time_nanos,
                chain_id: block.chain_id.clone(),
                tx_hash: Some(tx.tx_hash),
            },
            fatal: None,
        }));
        let mut exec = Exec {
            core: Arc::clone(&self.core),
            session: Arc::clone(&session),
            limit: cw_gas(call.gas_limit),
            used: 0,
            caps: Vec::new(),
            event_bytes: 0,
        };
        let result = exec.charge(cw_gas(TX_BASE_GAS)).and_then(|()| exec.run(tx.sender, call.kind.clone()));
        if let Some(reason) = lock(&session).fatal.clone() {
            return Err(ContractError::Internal(reason));
        }
        let gas_used = exec.used.div_ceil(GAS_MULTIPLIER).min(call.gas_limit);
        let fee = fee_for_gas(gas_used, tx.minimum_fee).ok_or(ContractError::InvalidGasLimit)?;
        drop(exec);
        let session = Arc::try_unwrap(session)
            .map_err(|_| ContractError::Internal("session still shared".into()))?
            .into_inner()
            .map_err(|_| ContractError::Internal("session lock poisoned".into()))?;

        let mut receipt = ContractReceipt {
            tx_hash: format_address(&tx.tx_hash),
            success: false,
            error: None,
            gas_used,
            gas_limit: call.gas_limit,
            fee: fee.to_string(),
            code_id: None,
            contract: None,
            data: None,
            events: Vec::new(),
        };
        let operations = match result {
            Ok(output) => {
                receipt.success = true;
                receipt.code_id = output.code_id;
                receipt.contract = output.address.map(|a| format_address(a.as_bytes()));
                receipt.data = output.data.map(|d| format_hex(d.as_slice()));
                receipt.events = output.events.into_iter().map(to_receipt_event).collect();
                session.overlay.into_operations()
            }
            Err(ExecError::Failed(reason)) => {
                receipt.error = Some(reason);
                Vec::new()
            }
            Err(ExecError::OutOfGas) => {
                receipt.error = Some("out of gas".into());
                Vec::new()
            }
            Err(ExecError::Fatal(reason)) => return Err(ContractError::Internal(reason)),
        };
        Ok(ContractOutcome {
            previous_root,
            previous_version,
            fee,
            gas_used,
            operations,
            receipt,
        })
    }

    /// Consulta `query` de un contrato sobre el estado comprometido.
    pub fn query_smart(
        &self,
        db: &Arc<RscDatabase>,
        block: &BlockEnv,
        contract: &AccountId,
        msg: &[u8],
    ) -> Result<Vec<u8>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let session: SharedSession = Arc::new(Mutex::new(Session {
            state,
            overlay: Overlay::new(AccountId::from_bytes(&[0; 32]).expect("32"), 0),
            context: TxContext {
                height: block.height,
                time_nanos: block.time_nanos,
                chain_id: block.chain_id.clone(),
                tx_hash: None,
            },
            fatal: None,
        }));
        let (result, _) = self
            .core
            .run_query(&session, *contract, msg, cw_gas(QUERY_GAS_LIMIT), 0);
        if let Some(reason) = lock(&session).fatal.clone() {
            return Err(ContractError::Internal(reason));
        }
        match result {
            Ok(cosmwasm_std::ContractResult::Ok(bytes)) => Ok(bytes.to_vec()),
            Ok(cosmwasm_std::ContractResult::Err(reason)) => Err(ContractError::QueryFailed(reason)),
            Err(QueryFailure::NoSuchContract) => Err(ContractError::ContractNotFound),
            Err(QueryFailure::OutOfGas) => Err(ContractError::QueryFailed("out of gas".into())),
            Err(QueryFailure::Fatal) => Err(ContractError::Internal("state unavailable".into())),
        }
    }

    /// Metadatos de un contrato comprometido.
    pub fn contract_info(
        db: &Arc<RscDatabase>,
        contract: &AccountId,
    ) -> Result<Option<ContractInfo>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let read = |space: &[u8; 32], key: &[u8]| state.get_data(space, key);
        load_contract(&read, REGISTRY_SPACE.get(), contract).map_err(internal)
    }

    /// Metadatos de un código comprometido.
    pub fn code_info(db: &Arc<RscDatabase>, code_id: u64) -> Result<Option<CodeInfo>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let read = |space: &[u8; 32], key: &[u8]| state.get_data(space, key);
        load_code(&read, REGISTRY_SPACE.get(), code_id).map_err(internal)
    }

    /// Valor crudo del storage de un contrato.
    pub fn raw_storage(
        db: &Arc<RscDatabase>,
        contract: &AccountId,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        state.get_data(contract.as_bytes(), key).map_err(internal)
    }

    /// Instancias con etiqueta exactamente `label` cuyo código tiene `checksum`,
    /// de la más antigua a la más nueva. La etiqueta la elige cualquiera; el
    /// checksum del código no se puede falsificar.
    pub fn contracts_with_code(
        db: &Arc<RscDatabase>,
        label: &str,
        checksum: &[u8; 32],
    ) -> Result<Vec<ContractInfo>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let space = REGISTRY_SPACE.get();
        let seq = crate::registry::decode_seq(
            state.get_data(space, crate::registry::INSTANCE_SEQ_KEY).map_err(internal)?,
        )
        .map_err(internal)?;
        let read = |sp: &[u8; 32], key: &[u8]| state.get_data(sp, key);
        let mut matches = Vec::new();
        let mut code_matches = std::collections::BTreeMap::new();
        for instance in 1..=seq {
            let address = crate::address::contract_address(instance);
            let Some(info) = load_contract(&read, space, &address).map_err(internal)? else {
                continue;
            };
            if info.label != label {
                continue;
            }
            let same_code = match code_matches.get(&info.code_id) {
                Some(&same) => same,
                None => {
                    let same = load_code(&read, space, info.code_id)
                        .map_err(internal)?
                        .is_some_and(|code| code.checksum == *checksum);
                    code_matches.insert(info.code_id, same);
                    same
                }
            };
            if same_code {
                matches.push(info);
            }
        }
        Ok(matches)
    }

    /// Busca la instancia más reciente cuya etiqueta coincide con `label` (o empieza con `{label}-`).
    pub fn latest_contract_by_label(
        db: &Arc<RscDatabase>,
        label: &str,
    ) -> Result<Option<ContractInfo>, ContractError> {
        let state = State::open(Arc::clone(db)).map_err(internal)?;
        let space = REGISTRY_SPACE.get();
        let seq = crate::registry::decode_seq(
            state.get_data(space, crate::registry::INSTANCE_SEQ_KEY).map_err(internal)?,
        )
        .map_err(internal)?;
        let prefix = format!("{label}-");
        let read = |sp: &[u8; 32], key: &[u8]| state.get_data(sp, key);
        for instance in (1..=seq).rev() {
            let address = crate::address::contract_address(instance);
            if let Some(info) = load_contract(&read, space, &address).map_err(internal)? {
                if info.label == label || info.label.starts_with(&prefix) {
                    return Ok(Some(info));
                }
            }
        }
        Ok(None)
    }
}

fn internal(err: StateError) -> ContractError {
    ContractError::Internal(err.to_string())
}

fn check_gas_limit(gas_limit: u64) -> Result<(), ContractError> {
    if (TX_BASE_GAS..=MAX_TX_GAS).contains(&gas_limit) {
        Ok(())
    } else {
        Err(ContractError::InvalidGasLimit)
    }
}

fn to_receipt_event(event: Event) -> ContractEvent {
    ContractEvent {
        kind: event.ty,
        attributes: event
            .attributes
            .into_iter()
            .map(|a| (a.key, a.value))
            .collect(),
    }
}

fn addr(id: &AccountId) -> Addr {
    Addr::unchecked(format_address(id.as_bytes()))
}

fn parse_account(text: &str) -> Option<AccountId> {
    parse_address(text).map(|bytes| AccountId::from_bytes(&bytes).expect("32"))
}

/// Texto de error fijo por tipo. Los mensajes internos de la VM pueden
/// variar entre plataformas; el texto que entra en `reply` no.
fn vm_error_kind(err: &VmError) -> &'static str {
    match err {
        VmError::GasDepletion { .. } => "out of gas",
        VmError::Aborted { .. } => "contract aborted",
        VmError::BackendErr { .. } => "backend error",
        VmError::CommunicationErr { .. } => "communication error",
        VmError::ConversionErr { .. } => "conversion error",
        VmError::CryptoErr { .. } => "crypto error",
        VmError::DeserializationLimitExceeded { .. } => "deserialization limit exceeded",
        VmError::ParseErr { .. } => "parse error",
        VmError::SerializeErr { .. } => "serialize error",
        VmError::ResolveErr { .. } => "missing entry point",
        VmError::RuntimeErr { .. } => "runtime error",
        VmError::WriteAccessDenied { .. } => "write access denied",
        VmError::MaxCallDepthExceeded { .. } => "max call depth exceeded",
        _ => "vm error",
    }
}

fn truncate(mut text: String) -> String {
    if text.len() > MAX_ERROR_LEN {
        let mut cut = MAX_ERROR_LEN;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    text
}

fn native_amount(coins: &[Coin]) -> Result<u128, ExecError> {
    let mut total = 0u128;
    for coin in coins {
        if coin.denom != NATIVE_DENOM {
            return Err(ExecError::Failed(format!("unsupported denom {}", coin.denom)));
        }
        let amount = Uint128::try_from(coin.amount)
            .map_err(|_| ExecError::Failed("amount overflow".into()))?
            .u128();
        if amount == 0 {
            return Err(ExecError::Failed("zero coin amount".into()));
        }
        total = total
            .checked_add(amount)
            .ok_or_else(|| ExecError::Failed("amount overflow".into()))?;
    }
    Ok(total)
}

fn proto_field(out: &mut Vec<u8>, field: u8, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    out.push((field << 3) | 2);
    let mut len = bytes.len() as u64;
    loop {
        let byte = (len & 0x7f) as u8;
        len >>= 7;
        if len == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out.extend_from_slice(bytes);
}

struct RunOutput {
    data: Option<Binary>,
    events: Vec<Event>,
    code_id: Option<u64>,
    address: Option<AccountId>,
}

struct Exec {
    core: Arc<Core>,
    session: SharedSession,
    limit: u64,
    used: u64,
    caps: Vec<u64>,
    event_bytes: usize,
}

impl Exec {
    fn ceiling(&self) -> u64 {
        self.caps.last().copied().unwrap_or(self.limit).min(self.limit)
    }

    fn charge(&mut self, gas: u64) -> Result<(), ExecError> {
        self.used = self.used.saturating_add(gas);
        self.check_gas()
    }

    fn check_gas(&mut self) -> Result<(), ExecError> {
        if self.used > self.limit {
            self.used = self.limit;
            return Err(ExecError::OutOfGas);
        }
        let ceiling = self.ceiling();
        if self.used > ceiling {
            self.used = ceiling;
            return Err(ExecError::Failed("out of gas".into()));
        }
        Ok(())
    }

    fn out_of_gas(&self) -> ExecError {
        if self.ceiling() >= self.limit {
            ExecError::OutOfGas
        } else {
            ExecError::Failed("out of gas".into())
        }
    }

    fn fatal_if_set(&self) -> Result<(), ExecError> {
        match lock(&self.session).fatal.clone() {
            Some(reason) => Err(ExecError::Fatal(reason)),
            None => Ok(()),
        }
    }

    fn state_err(&self, err: StateError) -> ExecError {
        let reason = err.to_string();
        lock(&self.session).fatal.get_or_insert_with(|| reason.clone());
        ExecError::Fatal(reason)
    }

    fn run(&mut self, sender: AccountId, kind: ContractCallKind) -> Result<RunOutput, ExecError> {
        match kind {
            ContractCallKind::StoreCode { wasm } => {
                let code_id = self.store_code(sender, &wasm)?;
                Ok(RunOutput {
                    data: None,
                    events: vec![Event::new("store_code")
                        .add_attribute("code_id", code_id.to_string())],
                    code_id: Some(code_id),
                    address: None,
                })
            }
            ContractCallKind::Instantiate {
                code_id,
                funds,
                label,
                msg,
            } => {
                let output = self.call_contract(
                    sender,
                    Target::Instantiate {
                        code_id,
                        label,
                        admin: None,
                    },
                    funds,
                    &msg,
                    0,
                )?;
                Ok(RunOutput {
                    data: output.data,
                    events: output.events,
                    code_id: None,
                    address: output.address,
                })
            }
            ContractCallKind::Execute {
                contract,
                funds,
                msg,
            } => {
                let contract = AccountId::from_bytes(&contract).expect("32");
                let output =
                    self.call_contract(sender, Target::Execute { contract }, funds, &msg, 0)?;
                Ok(RunOutput {
                    data: output.data,
                    events: output.events,
                    code_id: None,
                    address: None,
                })
            }
        }
    }

    fn store_code(&mut self, sender: AccountId, raw: &[u8]) -> Result<u64, ExecError> {
        let wasm = decode_wasm(raw).map_err(|_| ExecError::Failed("invalid wasm".into()))?;
        // Compilar y guardar el módulo cuesta por byte. El almacenamiento del código
        // se cobra a una tarifa propia: un módulo CosmWasm típico pesa 250-300 KB.
        self.charge(cw_gas(COMPILE_GAS_PER_BYTE.saturating_mul(wasm.len() as u64)))?;
        self.charge(write_cost(0).saturating_add(cw_gas(
            CODE_STORAGE_GAS_PER_BYTE.saturating_mul(wasm.len() as u64),
        )))?;
        let checksum_obj = Checksum::generate(&wasm);
        let persist = self.core.cache.load_wasm(&checksum_obj).is_err();
        match self.core.cache.store_code(&wasm, true, persist) {
            Ok(_) => {}
            Err(VmError::StaticValidationErr { msg, .. }) => {
                return Err(ExecError::Failed(format!("wasm validation failed: {msg}")))
            }
            Err(VmError::CompileErr { .. }) => {
                return Err(ExecError::Failed("wasm compilation failed".into()))
            }
            Err(VmError::CacheErr { .. }) => {
                // En Windows un módulo ya mapeado en memoria (os error 1224) impide
                // reescribir el archivo de caché; validamos y compilamos en memoria
                // porque el estado comprometido es la fuente de verdad.
                match self.core.cache.store_code(&wasm, true, false) {
                    Ok(_) => {}
                    Err(VmError::StaticValidationErr { msg, .. }) => {
                        return Err(ExecError::Failed(format!("wasm validation failed: {msg}")))
                    }
                    Err(VmError::CompileErr { .. }) => {
                        return Err(ExecError::Failed("wasm compilation failed".into()))
                    }
                    Err(err) => return Err(ExecError::Fatal(err.to_string())),
                }
            }
            Err(err) => return Err(ExecError::Fatal(err.to_string())),
        }
        let checksum: [u8; 32] = *AsRef::<[u8; 32]>::as_ref(&checksum_obj);
        let code_id = self.next_seq(CODE_SEQ_KEY)?;
        let info = CodeInfo {
            code_id,
            checksum,
            creator: sender,
            wasm_len: wasm.len() as u32,
        };
        self.write_registry(code_key(code_id), info.encode())?;
        // Ya cobrado arriba por byte; la escritura no vuelve a cobrar.
        lock(&self.session)
            .overlay
            .set(*REGISTRY_SPACE.get(), wasm_key(code_id), wasm);
        Ok(code_id)
    }

    fn next_seq(&mut self, key: &[u8]) -> Result<u64, ExecError> {
        self.charge(read_cost(key.len() + 8))?;
        let current = {
            let session = lock(&self.session);
            session.read_registry(key)
        };
        let current = current
            .and_then(decode_seq)
            .map_err(|err| self.state_err(err))?;
        let next = current
            .checked_add(1)
            .ok_or_else(|| ExecError::Failed("sequence exhausted".into()))?;
        self.write_registry(key.to_vec(), encode_seq(next))?;
        Ok(next)
    }

    fn write_registry(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), ExecError> {
        self.charge(write_cost(key.len() + value.len()))?;
        lock(&self.session)
            .overlay
            .set(*REGISTRY_SPACE.get(), key, value);
        Ok(())
    }

    fn read_with<T>(
        &self,
        f: impl FnOnce(&crate::registry::Reader<'_>) -> Result<T, StateError>,
    ) -> Result<T, ExecError> {
        let result = {
            let session = lock(&self.session);
            let read =
                |space: &[u8; 32], key: &[u8]| session.overlay.get(&session.state, space, key);
            f(&read)
        };
        result.map_err(|err| self.state_err(err))
    }

    fn move_funds(&mut self, from: AccountId, to: AccountId, amount: u128) -> Result<(), ExecError> {
        let result = {
            let mut session = lock(&self.session);
            let session = &mut *session;
            session.overlay.move_native(&session.state, from, to, amount)
        };
        match result {
            Ok(()) => Ok(()),
            Err(MoveError::AccountNotFound) => Err(ExecError::Failed("account not found".into())),
            Err(MoveError::InsufficientFunds) => {
                Err(ExecError::Failed("insufficient funds".into()))
            }
            Err(MoveError::State(err)) => Err(self.state_err(err)),
        }
    }

    fn env(&self, contract: &AccountId) -> Env {
        let context = lock(&self.session).context.clone();
        Env {
            block: BlockInfo {
                height: context.height,
                time: Timestamp::from_nanos(context.time_nanos),
                chain_id: context.chain_id,
            },
            transaction: context
                .tx_hash
                .map(|hash| TransactionInfo::new(0, Binary::from(hash.to_vec()))),
            contract: cosmwasm_std::ContractInfo {
                address: addr(contract),
            },
        }
    }

    fn call_contract(
        &mut self,
        sender: AccountId,
        target: Target,
        funds: u128,
        msg: &[u8],
        depth: u32,
    ) -> Result<CallOutput, ExecError> {
        if depth > MAX_CALL_DEPTH {
            return Err(ExecError::Failed("max call depth exceeded".into()));
        }
        let space = *REGISTRY_SPACE.get();
        let (contract, code_id, created, mut events) = match target {
            Target::Instantiate {
                code_id,
                label,
                admin,
            } => {
                self.charge(read_cost(16))?;
                if self.read_with(|read| load_code(read, &space, code_id))?.is_none() {
                    return Err(ExecError::Failed(format!("no such code: {code_id}")));
                }
                let instance = self.next_seq(INSTANCE_SEQ_KEY)?;
                let created = {
                    let mut session = lock(&self.session);
                    let session = &mut *session;
                    session
                        .overlay
                        .create_account(&session.state, contract_key_id(instance))
                };
                let contract = match created {
                    Ok(Some(contract)) => contract,
                    Ok(None) => return Err(ExecError::Failed("contract address collision".into())),
                    Err(err) => return Err(self.state_err(err)),
                };
                let height = lock(&self.session).context.height;
                let info = ContractInfo {
                    address: contract,
                    code_id,
                    creator: sender,
                    admin,
                    created_height: height,
                    label,
                };
                self.write_registry(contract_key(&contract), info.encode())?;
                let event = Event::new("instantiate")
                    .add_attribute("_contract_address", format_address(contract.as_bytes()))
                    .add_attribute("code_id", code_id.to_string());
                (contract, code_id, true, vec![event])
            }
            Target::Execute { contract } => {
                self.charge(read_cost(41))?;
                let info = self
                    .read_with(|read| load_contract(read, &space, &contract))?
                    .ok_or_else(|| {
                        ExecError::Failed(format!(
                            "no such contract: {}",
                            format_address(contract.as_bytes())
                        ))
                    })?;
                let event = Event::new("execute")
                    .add_attribute("_contract_address", format_address(contract.as_bytes()));
                (contract, info.code_id, false, vec![event])
            }
        };
        self.move_funds(sender, contract, funds)?;
        let checksum = self
            .read_with(|read| load_code(read, &space, code_id))?
            .ok_or_else(|| ExecError::Fatal(format!("code {code_id} missing")))?
            .checksum;
        let env = self.env(&contract);
        let info = MessageInfo {
            sender: addr(&sender),
            funds: if funds == 0 {
                Vec::new()
            } else {
                vec![Coin::new(funds, NATIVE_DENOM)]
            },
        };
        let response = self.run_instance(contract, code_id, checksum, depth, |instance| {
            if created {
                call_instantiate::<_, _, _, Empty>(instance, &env, &info, msg)
            } else {
                call_execute::<_, _, _, Empty>(instance, &env, &info, msg)
            }
        })?;
        let (data, more) = self.handle_response(contract, response, depth)?;
        events.extend(more);
        Ok(CallOutput {
            data,
            events,
            address: Some(contract),
        })
    }

    fn run_instance(
        &mut self,
        contract: AccountId,
        code_id: u64,
        checksum: [u8; 32],
        depth: u32,
        call: impl FnOnce(
            &mut Instance<RscApi, RscStorage, RscQuerier>,
        ) -> cosmwasm_vm::VmResult<cosmwasm_std::ContractResult<Response<Empty>>>,
    ) -> Result<Response<Empty>, ExecError> {
        self.charge(cw_gas(INSTANCE_GAS))?;
        let available = self.ceiling().saturating_sub(self.used);
        let mut instance = self
            .core
            .instance(&self.session, contract, code_id, checksum, available, depth)
            .map_err(ExecError::Fatal)?;
        let result = call(&mut instance);
        let report = instance.create_gas_report();
        drop(instance);
        self.used = self
            .used
            .saturating_add(report.limit.saturating_sub(report.remaining));
        self.fatal_if_set()?;
        match result {
            Err(VmError::GasDepletion { .. }) => {
                self.used = self.used.max(self.ceiling());
                Err(self.out_of_gas())
            }
            Err(err) => {
                self.check_gas()?;
                Err(ExecError::Failed(vm_error_kind(&err).into()))
            }
            Ok(cosmwasm_std::ContractResult::Err(reason)) => {
                self.check_gas()?;
                Err(ExecError::Failed(truncate(reason)))
            }
            Ok(cosmwasm_std::ContractResult::Ok(response)) => {
                self.check_gas()?;
                Ok(response)
            }
        }
    }

    fn handle_response(
        &mut self,
        contract: AccountId,
        response: Response<Empty>,
        depth: u32,
    ) -> Result<(Option<Binary>, Vec<Event>), ExecError> {
        if response
            .data
            .as_ref()
            .is_some_and(|data| data.len() > MAX_CONTRACT_DATA)
        {
            return Err(ExecError::Failed("response data too large".into()));
        }
        let mut events = self.contract_events(&contract, &response)?;
        let mut data = response.data;
        for submsg in response.messages {
            let (reply_data, more) = self.dispatch_submsg(contract, submsg, depth)?;
            events.extend(more);
            if reply_data.is_some() {
                data = reply_data;
            }
        }
        Ok((data, events))
    }

    fn contract_events(
        &mut self,
        contract: &AccountId,
        response: &Response<Empty>,
    ) -> Result<Vec<Event>, ExecError> {
        let address = format_address(contract.as_bytes());
        let mut out = Vec::new();
        let mut cost = 0u64;
        let mut bytes = 0usize;
        let mut check = |key: &str, value: &str| -> Result<(), ExecError> {
            if key.trim().is_empty() || key.starts_with('_') {
                return Err(ExecError::Failed("invalid event attribute key".into()));
            }
            bytes = bytes.saturating_add(key.len() + value.len());
            cost = cost.saturating_add(
                EVENT_GAS_PER_ATTRIBUTE
                    .saturating_add(EVENT_GAS_PER_BYTE.saturating_mul((key.len() + value.len()) as u64)),
            );
            Ok(())
        };
        if !response.attributes.is_empty() {
            let mut event = Event::new("wasm").add_attribute("_contract_address", address.clone());
            for attribute in &response.attributes {
                check(&attribute.key, &attribute.value)?;
                event = event.add_attribute(attribute.key.clone(), attribute.value.clone());
            }
            out.push(event);
        }
        for custom in &response.events {
            if custom.ty.trim().len() < 2 {
                return Err(ExecError::Failed("invalid event type".into()));
            }
            let mut event = Event::new(format!("wasm-{}", custom.ty))
                .add_attribute("_contract_address", address.clone());
            for attribute in &custom.attributes {
                check(&attribute.key, &attribute.value)?;
                event = event.add_attribute(attribute.key.clone(), attribute.value.clone());
            }
            out.push(event);
        }
        self.event_bytes = self.event_bytes.saturating_add(bytes);
        if self.event_bytes > MAX_EVENT_BYTES {
            return Err(ExecError::Failed("too many event bytes".into()));
        }
        self.charge(cw_gas(cost))?;
        Ok(out)
    }

    fn dispatch_submsg(
        &mut self,
        contract: AccountId,
        submsg: SubMsg<Empty>,
        depth: u32,
    ) -> Result<(Option<Binary>, Vec<Event>), ExecError> {
        let checkpoint = lock(&self.session).overlay.clone();
        let events_checkpoint = self.event_bytes;
        let before = self.used;
        if let Some(limit) = submsg.gas_limit {
            let cap = self.used.saturating_add(cw_gas(limit)).min(self.ceiling());
            self.caps.push(cap);
        }
        let result = self.dispatch_msg(contract, submsg.msg, depth + 1);
        if submsg.gas_limit.is_some() {
            self.caps.pop();
        }
        let gas_used = self.used.saturating_sub(before).div_ceil(GAS_MULTIPLIER);
        let reply_result = match result {
            Err(ExecError::Fatal(reason)) => return Err(ExecError::Fatal(reason)),
            Err(ExecError::OutOfGas) => return Err(ExecError::OutOfGas),
            Err(ExecError::Failed(reason)) => {
                lock(&self.session).overlay = checkpoint;
                self.event_bytes = events_checkpoint;
                match submsg.reply_on {
                    ReplyOn::Error | ReplyOn::Always => SubMsgResult::Err(reason),
                    ReplyOn::Success | ReplyOn::Never => return Err(ExecError::Failed(reason)),
                }
            }
            Ok(output) => match submsg.reply_on {
                ReplyOn::Success | ReplyOn::Always => {
                    #[allow(deprecated)]
                    let response = SubMsgResponse {
                        events: output.events.clone(),
                        data: output.data,
                        msg_responses: output.responses,
                    };
                    let (data, events) =
                        self.reply(contract, submsg.id, submsg.payload, gas_used, SubMsgResult::Ok(response), depth)?;
                    let mut all = output.events;
                    all.extend(events);
                    return Ok((data, all));
                }
                ReplyOn::Error | ReplyOn::Never => return Ok((None, output.events)),
            },
        };
        self.reply(contract, submsg.id, submsg.payload, gas_used, reply_result, depth)
    }

    fn reply(
        &mut self,
        contract: AccountId,
        id: u64,
        payload: Binary,
        gas_used: u64,
        result: SubMsgResult,
        depth: u32,
    ) -> Result<(Option<Binary>, Vec<Event>), ExecError> {
        let space = *REGISTRY_SPACE.get();
        let info = self
            .read_with(|read| load_contract(read, &space, &contract))?
            .ok_or_else(|| ExecError::Fatal("replying contract missing".into()))?;
        let checksum = self
            .read_with(|read| load_code(read, &space, info.code_id))?
            .ok_or_else(|| ExecError::Fatal("code missing".into()))?
            .checksum;
        let env = self.env(&contract);
        let reply = Reply {
            id,
            payload,
            gas_used,
            result,
        };
        let response = self.run_instance(contract, info.code_id, checksum, depth, |instance| {
            call_reply::<_, _, _, Empty>(instance, &env, &reply)
        })?;
        let mut events = vec![Event::new("reply")
            .add_attribute("_contract_address", format_address(contract.as_bytes()))];
        let (data, more) = self.handle_response(contract, response, depth)?;
        events.extend(more);
        Ok((data, events))
    }

    fn dispatch_msg(
        &mut self,
        contract: AccountId,
        msg: CosmosMsg<Empty>,
        depth: u32,
    ) -> Result<MsgOutput, ExecError> {
        match msg {
            CosmosMsg::Bank(cosmwasm_std::BankMsg::Send { to_address, amount }) => {
                let to = parse_account(&to_address)
                    .ok_or_else(|| ExecError::Failed("invalid recipient".into()))?;
                let amount = native_amount(&amount)?;
                self.charge(write_cost(64))?;
                self.move_funds(contract, to, amount)?;
                Ok(MsgOutput {
                    data: None,
                    events: Vec::new(),
                    responses: vec![MsgResponse {
                        type_url: MSG_SEND_RESPONSE.into(),
                        value: Binary::default(),
                    }],
                })
            }
            CosmosMsg::Wasm(WasmMsg::Execute {
                contract_addr,
                msg,
                funds,
            }) => {
                let target = parse_account(&contract_addr)
                    .ok_or_else(|| ExecError::Failed("invalid contract address".into()))?;
                let funds = native_amount(&funds)?;
                let output = self.call_contract(
                    contract,
                    Target::Execute { contract: target },
                    funds,
                    msg.as_slice(),
                    depth,
                )?;
                let mut value = Vec::new();
                proto_field(&mut value, 1, output.data.as_ref().map_or(&[], |d| d.as_slice()));
                Ok(MsgOutput {
                    data: output.data,
                    events: output.events,
                    responses: vec![MsgResponse {
                        type_url: MSG_EXECUTE_RESPONSE.into(),
                        value: Binary::from(value),
                    }],
                })
            }
            CosmosMsg::Wasm(WasmMsg::Instantiate {
                admin,
                code_id,
                msg,
                funds,
                label,
            }) => {
                if label.is_empty() || label.len() > MAX_LABEL_LEN || label.trim() != label {
                    return Err(ExecError::Failed("invalid label".into()));
                }
                let admin = match admin {
                    None => None,
                    Some(text) => Some(
                        parse_account(&text)
                            .ok_or_else(|| ExecError::Failed("invalid admin".into()))?,
                    ),
                };
                let funds = native_amount(&funds)?;
                let output = self.call_contract(
                    contract,
                    Target::Instantiate {
                        code_id,
                        label,
                        admin,
                    },
                    funds,
                    msg.as_slice(),
                    depth,
                )?;
                let address = output
                    .address
                    .map(|a| format_address(a.as_bytes()))
                    .unwrap_or_default();
                let mut value = Vec::new();
                proto_field(&mut value, 1, address.as_bytes());
                proto_field(&mut value, 2, output.data.as_ref().map_or(&[], |d| d.as_slice()));
                Ok(MsgOutput {
                    data: output.data,
                    events: output.events,
                    responses: vec![MsgResponse {
                        type_url: MSG_INSTANTIATE_RESPONSE.into(),
                        value: Binary::from(value),
                    }],
                })
            }
            _ => Err(ExecError::Failed("unsupported message".into())),
        }
    }
}

impl Core {
    fn backend(
        self: &Arc<Self>,
        session: &SharedSession,
        space: [u8; 32],
        depth: u32,
    ) -> Backend<RscApi, RscStorage, RscQuerier> {
        Backend {
            api: RscApi,
            storage: RscStorage::new(Arc::clone(session), space),
            querier: RscQuerier::new(Arc::clone(self), Arc::clone(session), depth),
        }
    }

    /// Instancia el módulo. Si la caché local no lo tiene o está dañada, lo
    /// recompila desde el WASM del estado, que es la fuente de verdad.
    fn instance(
        self: &Arc<Self>,
        session: &SharedSession,
        contract: AccountId,
        code_id: u64,
        checksum: [u8; 32],
        gas_limit: u64,
        depth: u32,
    ) -> Result<Instance<RscApi, RscStorage, RscQuerier>, String> {
        let checksum = Checksum::from(checksum);
        let options = InstanceOptions { gas_limit };
        let first = self.cache.get_instance(
            &checksum,
            self.backend(session, contract.to_bytes(), depth),
            options,
        );
        if let Ok(instance) = first {
            return Ok(instance);
        }
        let wasm = lock(session)
            .read_registry(&wasm_key(code_id))
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("wasm for code {code_id} missing"))?;
        if Checksum::generate(&wasm) != checksum {
            return Err(format!("wasm for code {code_id} does not match checksum"));
        }
        self.cache
            .store_code(&wasm, false, true)
            .map_err(|err| err.to_string())?;
        self.cache
            .get_instance(
                &checksum,
                self.backend(session, contract.to_bytes(), depth),
                options,
            )
            .map_err(|err| err.to_string())
    }

    /// `query` de solo lectura. Devuelve el gas CosmWasm consumido.
    pub(crate) fn run_query(
        self: &Arc<Self>,
        session: &SharedSession,
        contract: AccountId,
        msg: &[u8],
        gas_limit: u64,
        depth: u32,
    ) -> (Result<cosmwasm_std::ContractResult<Binary>, QueryFailure>, u64) {
        let instance_cost = cw_gas(INSTANCE_GAS).saturating_add(read_cost(48));
        if gas_limit < instance_cost {
            return (Err(QueryFailure::OutOfGas), gas_limit);
        }
        let space = *REGISTRY_SPACE.get();
        let found = {
            let session_guard = lock(session);
            let read = |space: &[u8; 32], key: &[u8]| {
                session_guard.overlay.get(&session_guard.state, space, key)
            };
            load_contract(&read, &space, &contract).and_then(|info| match info {
                None => Ok(None),
                Some(info) => Ok(load_code(&read, &space, info.code_id)?.map(|code| (info, code))),
            })
        };
        let (info, code) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return (Err(QueryFailure::NoSuchContract), instance_cost),
            Err(err) => {
                lock(session).fail(&err);
                return (Err(QueryFailure::Fatal), instance_cost);
            }
        };
        let budget = gas_limit - instance_cost;
        let mut instance = match self.instance(
            session,
            contract,
            info.code_id,
            code.checksum,
            budget,
            depth,
        ) {
            Ok(instance) => instance,
            Err(reason) => {
                lock(session).fatal.get_or_insert(reason);
                return (Err(QueryFailure::Fatal), instance_cost);
            }
        };
        let env = {
            let context = lock(session).context.clone();
            Env {
                block: BlockInfo {
                    height: context.height,
                    time: Timestamp::from_nanos(context.time_nanos),
                    chain_id: context.chain_id,
                },
                transaction: None,
                contract: cosmwasm_std::ContractInfo {
                    address: addr(&contract),
                },
            }
        };
        let result = call_query(&mut instance, &env, msg);
        let report = instance.create_gas_report();
        drop(instance);
        let used = instance_cost.saturating_add(report.limit.saturating_sub(report.remaining));
        if lock(session).fatal.is_some() {
            return (Err(QueryFailure::Fatal), used);
        }
        match result {
            Ok(answer) => (Ok(answer), used),
            Err(VmError::GasDepletion { .. }) => (Err(QueryFailure::OutOfGas), gas_limit),
            Err(err) => (
                Ok(cosmwasm_std::ContractResult::Err(vm_error_kind(&err).into())),
                used,
            ),
        }
    }
}
