//! Smart contracts de RSC Chain sobre CosmWasm.
//!
//! La máquina virtual es `cosmwasm-vm` (Wasmer singlepass, gas determinista).
//! Este crate la conecta con `rsc-state`:
//!
//! - El código WASM, los metadatos de cada contrato y su storage viven en
//!   registros de datos de `rsc-state`, así que entran en el `StateRoot`. Un
//!   byte alterado en cualquier nodo cambia la raíz y el bloque se rechaza.
//! - La ejecución no escribe nada. Devuelve una lista de
//!   [`rsc_state::StateOperation`] que el nodo aplica en la misma transición
//!   que el cobro de la comisión. Si la ejecución falla, solo se cobra la
//!   comisión y se consume el nonce.
//! - Los contratos son inmutables: no hay `migrate` ni administrador con poder
//!   sobre el código.
//!
//! El gas se mide en "gas RSC". Una unidad equivale a [`GAS_MULTIPLIER`] de
//! gas CosmWasm, la misma escala que usa `wasmd` para el gas del SDK.

#![deny(unsafe_code)]

mod address;
mod backend;
mod call;
mod engine;
mod overlay;
mod probestack;
mod registry;

pub use address::{contract_address, format_address, format_hex, parse_address, REGISTRY_SPACE};
pub use call::{decode_wasm, ContractCall, ContractCallKind};
pub use engine::{
    BlockEnv, ContractEngine, ContractEvent, ContractOutcome, ContractReceipt, ContractTx,
};
pub use registry::{CodeInfo, ContractInfo};

/// Denominación de la moneda nativa dentro de los contratos: la unidad mínima de REESK.
pub const NATIVE_DENOM: &str = "areesk";

/// Gas CosmWasm por unidad de gas RSC.
///
/// CosmWasm calibra `10^12` unidades de gas VM ≈ 1 s de CPU. Con `140_000`,
/// el tope [`MAX_TX_GAS`] equivale a ~1,4 Teragas (~1,4 s en el peor bucle
/// infinito), por debajo del intervalo de bloque de 4 s.
pub const GAS_MULTIPLIER: u64 = 140_000;

/// Precio fijo en unidades mínimas por unidad de gas RSC.
pub const GAS_PRICE: u128 = 10_000_000;

/// Gas que cobra toda transacción de contrato antes de ejecutar nada.
pub const TX_BASE_GAS: u64 = 50_000;

/// Límite de gas de una transacción (~1,4 s máximo de CPU en Wasmer).
pub const MAX_TX_GAS: u64 = 10_000_000;

/// Límite de gas de una consulta de solo lectura (~0,4 s máximo de CPU).
pub const QUERY_GAS_LIMIT: u64 = 3_000_000;

/// Tamaño máximo de un módulo WASM ya descomprimido.
pub const MAX_WASM_SIZE: usize = 1024 * 1024;

/// Profundidad máxima de llamadas entre contratos (mensajes y consultas).
pub const MAX_CALL_DEPTH: u32 = 16;

/// Longitud máxima de la etiqueta de un contrato.
pub const MAX_LABEL_LEN: usize = 128;

/// Bytes máximos de eventos por transacción.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

/// Fallo que impide incluir la transacción. Distinto de una ejecución fallida,
/// que sí se incluye y cobra comisión.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    /// El cuerpo de la llamada no sigue el encoding canónico.
    #[error("malformed contract call")]
    Malformed,
    /// Límite de gas fuera de `[TX_BASE_GAS, MAX_TX_GAS]`.
    #[error("invalid gas limit")]
    InvalidGasLimit,
    /// El emisor no existe en el estado.
    #[error("sender not found")]
    SenderNotFound,
    /// El nonce no es el actual del emisor.
    #[error("nonce mismatch")]
    NonceMismatch,
    /// El saldo no cubre la comisión máxima.
    #[error("insufficient balance for fee")]
    InsufficientFee,
    /// El contrato consultado no existe.
    #[error("contract not found")]
    ContractNotFound,
    /// La consulta falló dentro del contrato o de la VM.
    #[error("query failed: {0}")]
    QueryFailed(String),
    /// Fallo local (disco, caché, candado). No depende de la transacción.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Comisión máxima que puede costar una llamada: la base de red más todo el gas.
pub fn max_fee(gas_limit: u64, minimum_fee: u128) -> Option<u128> {
    u128::from(gas_limit)
        .checked_mul(GAS_PRICE)?
        .checked_add(minimum_fee)
}

/// Comisión por el gas usado.
pub fn fee_for_gas(gas_used: u64, minimum_fee: u128) -> Option<u128> {
    max_fee(gas_used, minimum_fee)
}
