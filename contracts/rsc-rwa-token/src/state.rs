use cosmwasm_std::{from_json, to_json_vec, Addr, StdError, StdResult, Storage, Uint128};
use serde::{Deserialize, Serialize};

const INFO_KEY: &[u8] = b"info";
const BALANCE_PREFIX: &[u8] = b"b/";
const ALLOWANCE_PREFIX: &[u8] = b"a/";
const WHITELIST_PREFIX: &[u8] = b"w/";
const FROZEN_PREFIX: &[u8] = b"f/";

/// `rsc-state` rechaza valores vacíos: los marcadores usan 1 byte.
const MARKER: &[u8] = &[1u8];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokenInfo {
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    pub total_supply: Uint128,
    pub cap: Option<Uint128>,
    pub issuer: Addr,
    pub pending_issuer: Option<Addr>,
    pub paused: bool,
}

pub fn save_info(storage: &mut dyn Storage, info: &TokenInfo) -> StdResult<()> {
    storage.set(INFO_KEY, &to_json_vec(info)?);
    Ok(())
}

pub fn load_info(storage: &dyn Storage) -> StdResult<TokenInfo> {
    let bytes = storage
        .get(INFO_KEY)
        .ok_or_else(|| StdError::msg("token info missing"))?;
    from_json(bytes)
}

fn addr_key(prefix: &[u8], addr: &Addr) -> Vec<u8> {
    [prefix, addr.as_str().as_bytes()].concat()
}

fn allowance_key(owner: &Addr, spender: &Addr) -> Vec<u8> {
    [
        ALLOWANCE_PREFIX,
        owner.as_str().as_bytes(),
        b"/",
        spender.as_str().as_bytes(),
    ]
    .concat()
}

fn read_u128(storage: &dyn Storage, key: &[u8]) -> StdResult<u128> {
    match storage.get(key) {
        None => Ok(0),
        Some(bytes) => {
            let array: [u8; 16] = bytes
                .try_into()
                .map_err(|_| StdError::msg("corrupt amount"))?;
            Ok(u128::from_be_bytes(array))
        }
    }
}

/// Guarda `value`; un cero borra la clave para que el estado no crezca.
fn write_u128(storage: &mut dyn Storage, key: &[u8], value: u128) {
    if value == 0 {
        storage.remove(key);
    } else {
        storage.set(key, &value.to_be_bytes());
    }
}

fn set_flag(storage: &mut dyn Storage, key: &[u8], on: bool) {
    if on {
        storage.set(key, MARKER);
    } else {
        storage.remove(key);
    }
}

pub fn balance(storage: &dyn Storage, owner: &Addr) -> StdResult<u128> {
    read_u128(storage, &addr_key(BALANCE_PREFIX, owner))
}

pub fn set_balance(storage: &mut dyn Storage, owner: &Addr, value: u128) {
    write_u128(storage, &addr_key(BALANCE_PREFIX, owner), value)
}

pub fn allowance(storage: &dyn Storage, owner: &Addr, spender: &Addr) -> StdResult<u128> {
    read_u128(storage, &allowance_key(owner, spender))
}

pub fn set_allowance(storage: &mut dyn Storage, owner: &Addr, spender: &Addr, value: u128) {
    write_u128(storage, &allowance_key(owner, spender), value)
}

pub fn is_whitelisted(storage: &dyn Storage, addr: &Addr) -> bool {
    storage.get(&addr_key(WHITELIST_PREFIX, addr)).is_some()
}

pub fn set_whitelisted(storage: &mut dyn Storage, addr: &Addr, on: bool) {
    set_flag(storage, &addr_key(WHITELIST_PREFIX, addr), on)
}

pub fn is_frozen(storage: &dyn Storage, addr: &Addr) -> bool {
    storage.get(&addr_key(FROZEN_PREFIX, addr)).is_some()
}

pub fn set_frozen(storage: &mut dyn Storage, addr: &Addr, on: bool) {
    set_flag(storage, &addr_key(FROZEN_PREFIX, addr), on)
}
