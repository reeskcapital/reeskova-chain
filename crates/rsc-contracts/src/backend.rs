//! Puente entre la VM de CosmWasm y el estado de RSC.
//!
//! Cada operación de storage cobra gas con la tabla del SDK de Cosmos,
//! multiplicada por [`GAS_MULTIPLIER`]. Los errores de lectura de la base no
//! son culpa del contrato: marcan la sesión como fatal y la transacción entera
//! se aborta sin incluirse, en lugar de producir un resultado que otro nodo
//! con disco sano no reproduciría.

use crate::address::{format_address, parse_address, REGISTRY_SPACE};
use crate::engine::{Core, QueryFailure};
use crate::overlay::Overlay;
use crate::registry::{load_code, load_contract};
use crate::{GAS_MULTIPLIER, MAX_CALL_DEPTH, NATIVE_DENOM};
use cosmwasm_std::{
    to_json_binary, Addr, BalanceResponse, BankQuery, Binary, Checksum, CodeInfoResponse, Coin,
    ContractInfoResponse, ContractResult, Empty, Order, QueryRequest, Record, SystemError,
    SystemResult, WasmQuery,
};
use cosmwasm_vm::{BackendApi, BackendError, BackendResult, GasInfo, Querier, Storage};
use rsc_state::{AccountId, State, StateError, DATA_KEY_MAX_LEN, DATA_VALUE_MAX_LEN};
use std::sync::{Arc, Mutex, MutexGuard};

const READ_FLAT: u64 = 1_000;
const READ_PER_BYTE: u64 = 3;
const WRITE_FLAT: u64 = 2_000;
const WRITE_PER_BYTE: u64 = 30;
const DELETE_FLAT: u64 = 1_000;
const ITER_NEXT_FLAT: u64 = 30;
const ADDR_CANONICALIZE: u64 = 4;
const ADDR_HUMANIZE: u64 = 5;
const MAX_ITERATORS: usize = 4_096;

/// Gas CosmWasm de un coste expresado en gas RSC.
pub(crate) fn cw_gas(rsc_gas: u64) -> u64 {
    rsc_gas.saturating_mul(GAS_MULTIPLIER)
}

pub(crate) fn read_cost(bytes: usize) -> u64 {
    cw_gas(READ_FLAT.saturating_add(READ_PER_BYTE.saturating_mul(bytes as u64)))
}

pub(crate) fn write_cost(bytes: usize) -> u64 {
    cw_gas(WRITE_FLAT.saturating_add(WRITE_PER_BYTE.saturating_mul(bytes as u64)))
}

/// Contexto de bloque y transacción visible para los contratos.
#[derive(Clone, Debug)]
pub(crate) struct TxContext {
    pub height: u64,
    pub time_nanos: u64,
    pub chain_id: String,
    pub tx_hash: Option<[u8; 32]>,
}

/// Estado compartido de una ejecución: base, cambios pendientes y fallo fatal.
pub(crate) struct Session {
    pub state: State,
    pub overlay: Overlay,
    pub context: TxContext,
    pub fatal: Option<String>,
}

pub(crate) type SharedSession = Arc<Mutex<Session>>;

pub(crate) fn lock(session: &SharedSession) -> MutexGuard<'_, Session> {
    match session.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.fatal.get_or_insert_with(|| "session lock poisoned".into());
            guard
        }
    }
}

impl Session {
    /// Registra un error de estado y devuelve el error de backend que aborta la VM.
    pub(crate) fn fail(&mut self, err: &StateError) -> BackendError {
        self.fatal.get_or_insert_with(|| err.to_string());
        BackendError::unknown("state unavailable")
    }

    pub(crate) fn read_registry(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        self.overlay.get(&self.state, REGISTRY_SPACE.get(), key)
    }
}

struct IteratorState {
    lower: Option<Vec<u8>>,
    upper: Option<Vec<u8>>,
    reverse: bool,
    cursor: Option<Vec<u8>>,
    done: bool,
}

/// Storage de un contrato: su espacio de datos dentro del estado.
pub(crate) struct RscStorage {
    session: SharedSession,
    space: [u8; 32],
    iterators: Vec<IteratorState>,
}

impl RscStorage {
    pub(crate) fn new(session: SharedSession, space: [u8; 32]) -> Self {
        Self {
            session,
            space,
            iterators: Vec::new(),
        }
    }
}

impl Storage for RscStorage {
    fn get(&self, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        if key.len() > DATA_KEY_MAX_LEN {
            return (Err(BackendError::user_err("key too long")), GasInfo::free());
        }
        let mut session = lock(&self.session);
        let session = &mut *session;
        match session.overlay.get(&session.state, &self.space, key) {
            Ok(value) => {
                let bytes = key.len() + value.as_ref().map_or(0, Vec::len);
                (Ok(value), GasInfo::with_cost(read_cost(bytes)))
            }
            Err(err) => (Err(session.fail(&err)), GasInfo::free()),
        }
    }

    fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> BackendResult<u32> {
        let gas = GasInfo::with_cost(read_cost(0));
        if self.iterators.len() >= MAX_ITERATORS {
            return (Err(BackendError::user_err("too many iterators")), gas);
        }
        let id = self.iterators.len() as u32;
        self.iterators.push(IteratorState {
            lower: start.map(<[u8]>::to_vec),
            upper: end.map(<[u8]>::to_vec),
            reverse: matches!(order, Order::Descending),
            cursor: None,
            done: false,
        });
        (Ok(id), gas)
    }

    fn next(&mut self, iterator_id: u32) -> BackendResult<Option<Record>> {
        let flat = GasInfo::with_cost(cw_gas(ITER_NEXT_FLAT));
        let Some(iterator) = self.iterators.get_mut(iterator_id as usize) else {
            return (
                Err(BackendError::iterator_does_not_exist(iterator_id)),
                GasInfo::free(),
            );
        };
        if iterator.done {
            return (Ok(None), flat);
        }
        let mut session = lock(&self.session);
        let session = &mut *session;
        let found = session.overlay.next(
            &session.state,
            &self.space,
            iterator.lower.as_deref(),
            iterator.upper.as_deref(),
            iterator.cursor.as_deref(),
            iterator.reverse,
        );
        match found {
            Err(err) => (Err(session.fail(&err)), GasInfo::free()),
            Ok((record, skipped)) => {
                let steps = skipped.saturating_add(1);
                let mut cost = cw_gas(ITER_NEXT_FLAT.saturating_mul(steps));
                match &record {
                    None => iterator.done = true,
                    Some((key, value)) => {
                        cost = cost.saturating_add(cw_gas(
                            READ_PER_BYTE.saturating_mul((key.len() + value.len()) as u64),
                        ));
                        iterator.cursor = Some(key.clone());
                    }
                }
                (Ok(record), GasInfo::with_cost(cost))
            }
        }
    }

    fn set(&mut self, key: &[u8], value: &[u8]) -> BackendResult<()> {
        let gas = GasInfo::with_cost(write_cost(key.len() + value.len()));
        if value.is_empty() {
            return (Err(BackendError::user_err("empty value")), gas);
        }
        if key.len() > DATA_KEY_MAX_LEN || value.len() > DATA_VALUE_MAX_LEN {
            return (Err(BackendError::user_err("record too large")), gas);
        }
        lock(&self.session)
            .overlay
            .set(self.space, key.to_vec(), value.to_vec());
        (Ok(()), gas)
    }

    fn remove(&mut self, key: &[u8]) -> BackendResult<()> {
        let gas = GasInfo::with_cost(cw_gas(DELETE_FLAT));
        if key.len() > DATA_KEY_MAX_LEN {
            return (Err(BackendError::user_err("key too long")), gas);
        }
        lock(&self.session).overlay.remove(self.space, key.to_vec());
        (Ok(()), gas)
    }
}

/// Direcciones: 64 caracteres hexadecimales en minúscula ↔ 32 bytes.
#[derive(Clone, Copy, Default)]
pub(crate) struct RscApi;

impl BackendApi for RscApi {
    fn addr_validate(&self, input: &str) -> BackendResult<()> {
        let gas = GasInfo::with_cost(cw_gas(ADDR_CANONICALIZE + ADDR_HUMANIZE));
        match parse_address(input) {
            Some(_) => (Ok(()), gas),
            None => (Err(BackendError::user_err("invalid address")), gas),
        }
    }

    fn addr_canonicalize(&self, human: &str) -> BackendResult<Vec<u8>> {
        let gas = GasInfo::with_cost(cw_gas(ADDR_CANONICALIZE));
        match parse_address(human) {
            Some(bytes) => (Ok(bytes.to_vec()), gas),
            None => (Err(BackendError::user_err("invalid address")), gas),
        }
    }

    fn addr_humanize(&self, canonical: &[u8]) -> BackendResult<String> {
        let gas = GasInfo::with_cost(cw_gas(ADDR_HUMANIZE));
        match <[u8; 32]>::try_from(canonical) {
            Ok(bytes) => (Ok(format_address(&bytes)), gas),
            Err(_) => (Err(BackendError::user_err("invalid address length")), gas),
        }
    }
}

/// Consultas de un contrato hacia el banco nativo y otros contratos.
pub(crate) struct RscQuerier {
    core: Arc<Core>,
    session: SharedSession,
    depth: u32,
}

impl RscQuerier {
    pub(crate) fn new(core: Arc<Core>, session: SharedSession, depth: u32) -> Self {
        Self {
            core,
            session,
            depth,
        }
    }
}

type QueryOutcome = SystemResult<ContractResult<Binary>>;

fn ok_json<T: serde::Serialize>(value: &T) -> QueryOutcome {
    match to_json_binary(value) {
        Ok(bytes) => SystemResult::Ok(ContractResult::Ok(bytes)),
        Err(_) => SystemResult::Err(SystemError::Unknown {}),
    }
}

fn invalid(request: &[u8], error: &str) -> QueryOutcome {
    SystemResult::Err(SystemError::InvalidRequest {
        error: error.to_string(),
        request: Binary::from(request),
    })
}

impl Querier for RscQuerier {
    fn query_raw(&self, request: &[u8], gas_limit: u64) -> BackendResult<QueryOutcome> {
        let base = read_cost(request.len());
        let parsed: QueryRequest<Empty> = match cosmwasm_std::from_json(request) {
            Ok(parsed) => parsed,
            Err(_) => {
                return (
                    Ok(invalid(request, "unparsable query")),
                    GasInfo::with_cost(base),
                )
            }
        };
        match parsed {
            QueryRequest::Bank(BankQuery::Balance { address, denom }) => {
                let Some(account) = parse_address(&address) else {
                    return (Ok(invalid(request, "invalid address")), GasInfo::with_cost(base));
                };
                let mut session = lock(&self.session);
                let session = &mut *session;
                let balance = if denom == NATIVE_DENOM {
                    match session
                        .overlay
                        .balance(&session.state, &AccountId::from_bytes(&account).expect("32"))
                    {
                        Ok(found) => found.unwrap_or(0),
                        Err(err) => return (Err(session.fail(&err)), GasInfo::with_cost(base)),
                    }
                } else {
                    0
                };
                (
                    Ok(ok_json(&BalanceResponse::new(Coin::new(balance, denom)))),
                    GasInfo::with_cost(base),
                )
            }
            QueryRequest::Wasm(WasmQuery::Smart { contract_addr, msg }) => {
                let Some(contract) = parse_address(&contract_addr) else {
                    return (Ok(invalid(request, "invalid address")), GasInfo::with_cost(base));
                };
                if self.depth >= MAX_CALL_DEPTH {
                    return (
                        Ok(SystemResult::Ok(ContractResult::Err(
                            "max call depth exceeded".into(),
                        ))),
                        GasInfo::with_cost(base),
                    );
                }
                let budget = gas_limit.saturating_sub(base);
                let (result, used) = self.core.run_query(
                    &self.session,
                    AccountId::from_bytes(&contract).expect("32"),
                    msg.as_slice(),
                    budget,
                    self.depth + 1,
                );
                let gas = GasInfo::with_cost(base.saturating_add(used));
                match result {
                    Ok(answer) => (Ok(SystemResult::Ok(answer)), gas),
                    Err(QueryFailure::NoSuchContract) => (
                        Ok(SystemResult::Err(SystemError::NoSuchContract {
                            addr: contract_addr,
                        })),
                        gas,
                    ),
                    Err(QueryFailure::OutOfGas) => (Err(BackendError::out_of_gas()), gas),
                    Err(QueryFailure::Fatal) => (Err(BackendError::unknown("state unavailable")), gas),
                }
            }
            QueryRequest::Wasm(WasmQuery::Raw { contract_addr, key }) => {
                let Some(contract) = parse_address(&contract_addr) else {
                    return (Ok(invalid(request, "invalid address")), GasInfo::with_cost(base));
                };
                let address = AccountId::from_bytes(&contract).expect("32");
                let mut session = lock(&self.session);
                let session = &mut *session;
                let read = |space: &[u8; 32], key: &[u8]| session.overlay.get(&session.state, space, key);
                let found = load_contract(&read, REGISTRY_SPACE.get(), &address).and_then(|info| {
                    match info {
                        None => Ok(None),
                        Some(_) if key.len() > DATA_KEY_MAX_LEN => Ok(Some(None)),
                        Some(_) => read(&contract, key.as_slice()).map(Some),
                    }
                });
                match found {
                    Err(err) => (Err(session.fail(&err)), GasInfo::with_cost(base)),
                    Ok(None) => (
                        Ok(SystemResult::Err(SystemError::NoSuchContract {
                            addr: contract_addr,
                        })),
                        GasInfo::with_cost(base),
                    ),
                    Ok(Some(value)) => {
                        let value = value.unwrap_or_default();
                        let gas = GasInfo::with_cost(base.saturating_add(read_cost(value.len())));
                        (
                            Ok(SystemResult::Ok(ContractResult::Ok(Binary::from(value)))),
                            gas,
                        )
                    }
                }
            }
            QueryRequest::Wasm(WasmQuery::ContractInfo { contract_addr }) => {
                let Some(contract) = parse_address(&contract_addr) else {
                    return (Ok(invalid(request, "invalid address")), GasInfo::with_cost(base));
                };
                let gas = GasInfo::with_cost(base.saturating_add(read_cost(0)));
                let mut session = lock(&self.session);
                let session = &mut *session;
                let read = |space: &[u8; 32], key: &[u8]| session.overlay.get(&session.state, space, key);
                let address = AccountId::from_bytes(&contract).expect("32");
                match load_contract(&read, REGISTRY_SPACE.get(), &address) {
                    Err(err) => (Err(session.fail(&err)), gas),
                    Ok(None) => (
                        Ok(SystemResult::Err(SystemError::NoSuchContract {
                            addr: contract_addr,
                        })),
                        gas,
                    ),
                    Ok(Some(info)) => (
                        Ok(ok_json(&ContractInfoResponse::new(
                            info.code_id,
                            Addr::unchecked(format_address(info.creator.as_bytes())),
                            info.admin
                                .map(|admin| Addr::unchecked(format_address(admin.as_bytes()))),
                            false,
                            None,
                            None,
                        ))),
                        gas,
                    ),
                }
            }
            QueryRequest::Wasm(WasmQuery::CodeInfo { code_id }) => {
                let gas = GasInfo::with_cost(base.saturating_add(read_cost(0)));
                let mut session = lock(&self.session);
                let session = &mut *session;
                let read = |space: &[u8; 32], key: &[u8]| session.overlay.get(&session.state, space, key);
                match load_code(&read, REGISTRY_SPACE.get(), code_id) {
                    Err(err) => (Err(session.fail(&err)), gas),
                    Ok(None) => (
                        Ok(SystemResult::Err(SystemError::NoSuchCode { code_id })),
                        gas,
                    ),
                    Ok(Some(info)) => (
                        Ok(ok_json(&CodeInfoResponse::new(
                            code_id,
                            Addr::unchecked(format_address(info.creator.as_bytes())),
                            Checksum::from(info.checksum),
                        ))),
                        gas,
                    ),
                }
            }
            _ => (
                Ok(SystemResult::Err(SystemError::UnsupportedRequest {
                    kind: "query".into(),
                })),
                GasInfo::with_cost(base),
            ),
        }
    }
}
