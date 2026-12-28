use cosmwasm_std::{from_json, to_json_vec, Addr, Order, StdError, StdResult, Storage, Uint128};
use serde::{Deserialize, Serialize};

use crate::msg::{TokenKind, TokenMetadata};

const CONFIG_KEY: &[u8] = b"cfg";
const TOKEN_PREFIX: &[u8] = b"t/";
const ADDRESS_PREFIX: &[u8] = b"ta/";
const SYMBOL_PREFIX: &[u8] = b"ts/";
const CREATOR_PREFIX: &[u8] = b"tc/";

/// `rsc-state` rechaza valores vacíos: los marcadores de índice usan 1 byte.
const MARKER: &[u8] = &[1u8];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    pub token_code_id: u64,
    pub nft_code_id: Option<u64>,
    pub rwa_code_id: Option<u64>,
    pub creation_fee: Uint128,
    pub treasury: Option<Addr>,
    pub token_count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokenRecord {
    pub id: u64,
    pub kind: TokenKind,
    pub address: Addr,
    pub creator: Addr,
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    pub metadata: TokenMetadata,
    pub created_height: u64,
    pub created_time: u64,
}

pub fn save_config(storage: &mut dyn Storage, config: &Config) -> StdResult<()> {
    storage.set(CONFIG_KEY, &to_json_vec(config)?);
    Ok(())
}

pub fn load_config(storage: &dyn Storage) -> StdResult<Config> {
    let bytes = storage
        .get(CONFIG_KEY)
        .ok_or_else(|| StdError::msg("config missing"))?;
    from_json(bytes)
}

fn id_key(prefix: &[u8], id: u64) -> Vec<u8> {
    [prefix, &id.to_be_bytes()].concat()
}

fn creator_prefix(creator: &Addr) -> Vec<u8> {
    [CREATOR_PREFIX, creator.as_str().as_bytes(), b"/"].concat()
}

/// Los símbolos se comparan sin mayúsculas: `abc` y `ABC` son el mismo.
pub fn symbol_key(symbol: &str) -> Vec<u8> {
    [SYMBOL_PREFIX, symbol.to_ascii_uppercase().as_bytes()].concat()
}

fn read_id(bytes: Vec<u8>) -> StdResult<u64> {
    let array: [u8; 8] = bytes
        .try_into()
        .map_err(|_| StdError::msg("corrupt index"))?;
    Ok(u64::from_be_bytes(array))
}

pub fn symbol_taken(storage: &dyn Storage, symbol: &str) -> bool {
    storage.get(&symbol_key(symbol)).is_some()
}

pub fn save_token(storage: &mut dyn Storage, token: &TokenRecord) -> StdResult<()> {
    storage.set(&id_key(TOKEN_PREFIX, token.id), &to_json_vec(token)?);
    storage.set(
        &[ADDRESS_PREFIX, token.address.as_str().as_bytes()].concat(),
        &token.id.to_be_bytes(),
    );
    storage.set(&symbol_key(&token.symbol), &token.id.to_be_bytes());
    storage.set(
        &[creator_prefix(&token.creator), token.id.to_be_bytes().to_vec()].concat(),
        MARKER,
    );
    Ok(())
}

pub fn load_token(storage: &dyn Storage, id: u64) -> StdResult<TokenRecord> {
    let bytes = storage
        .get(&id_key(TOKEN_PREFIX, id))
        .ok_or_else(|| StdError::msg("token not found"))?;
    from_json(bytes)
}

pub fn token_by_address(storage: &dyn Storage, address: &Addr) -> StdResult<TokenRecord> {
    let id = storage
        .get(&[ADDRESS_PREFIX, address.as_str().as_bytes()].concat())
        .ok_or_else(|| StdError::msg("token not found"))?;
    load_token(storage, read_id(id)?)
}

pub fn token_by_symbol(storage: &dyn Storage, symbol: &str) -> StdResult<TokenRecord> {
    let id = storage
        .get(&symbol_key(symbol))
        .ok_or_else(|| StdError::msg("token not found"))?;
    load_token(storage, read_id(id)?)
}

fn upper_bound(prefix: &[u8]) -> Vec<u8> {
    let mut upper = prefix.to_vec();
    for byte in upper.iter_mut().rev() {
        if *byte < u8::MAX {
            *byte += 1;
            return upper;
        }
    }
    upper.push(0);
    upper
}

/// IDs ascendentes bajo `prefix` (que termina justo antes del id de 8 bytes).
fn ids_after(
    storage: &dyn Storage,
    prefix: &[u8],
    start_after: Option<u64>,
    limit: usize,
) -> StdResult<Vec<u64>> {
    let lower = match start_after {
        Some(u64::MAX) => return Ok(Vec::new()),
        Some(after) => id_key(prefix, after + 1),
        None => prefix.to_vec(),
    };
    storage
        .range(Some(&lower), Some(&upper_bound(prefix)), Order::Ascending)
        .take(limit)
        .map(|(key, _)| {
            let tail = key
                .len()
                .checked_sub(8)
                .ok_or_else(|| StdError::msg("corrupt index"))?;
            read_id(key[tail..].to_vec())
        })
        .collect()
}

pub fn list_tokens(
    storage: &dyn Storage,
    start_after: Option<u64>,
    limit: usize,
) -> StdResult<Vec<TokenRecord>> {
    ids_after(storage, TOKEN_PREFIX, start_after, limit)?
        .into_iter()
        .map(|id| load_token(storage, id))
        .collect()
}

pub fn list_by_creator(
    storage: &dyn Storage,
    creator: &Addr,
    start_after: Option<u64>,
    limit: usize,
) -> StdResult<Vec<TokenRecord>> {
    ids_after(storage, &creator_prefix(creator), start_after, limit)?
        .into_iter()
        .map(|id| load_token(storage, id))
        .collect()
}
