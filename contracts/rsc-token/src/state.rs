use cosmwasm_std::{from_json, to_json_vec, Addr, StdError, StdResult, Storage, Uint128};
use serde::{Deserialize, Serialize};

const INFO_KEY: &[u8] = b"info";
const BALANCE_PREFIX: &[u8] = b"b/";
const ALLOWANCE_PREFIX: &[u8] = b"a/";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokenInfo {
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    pub total_supply: Uint128,
    pub minter: Option<Addr>,
    pub cap: Option<Uint128>,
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

fn balance_key(owner: &Addr) -> Vec<u8> {
    [BALANCE_PREFIX, owner.as_str().as_bytes()].concat()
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

pub fn balance(storage: &dyn Storage, owner: &Addr) -> StdResult<u128> {
    read_u128(storage, &balance_key(owner))
}

pub fn set_balance(storage: &mut dyn Storage, owner: &Addr, value: u128) {
    write_u128(storage, &balance_key(owner), value)
}

pub fn allowance(storage: &dyn Storage, owner: &Addr, spender: &Addr) -> StdResult<u128> {
    read_u128(storage, &allowance_key(owner, spender))
}

pub fn set_allowance(storage: &mut dyn Storage, owner: &Addr, spender: &Addr, value: u128) {
    write_u128(storage, &allowance_key(owner, spender), value)
}
