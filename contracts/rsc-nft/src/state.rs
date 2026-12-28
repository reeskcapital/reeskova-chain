use cosmwasm_std::{from_json, to_json_vec, Addr, Order, StdError, StdResult, Storage};
use serde::{Deserialize, Serialize};

use crate::msg::NftExtension;

const INFO_KEY: &[u8] = b"info";
const TOKEN_PREFIX: &[u8] = b"t/";
const OWNER_PREFIX: &[u8] = b"o/";
const OPERATOR_PREFIX: &[u8] = b"op/";

/// `rsc-state` rechaza valores vacíos: los marcadores de índice usan 1 byte.
const MARKER: &[u8] = &[1u8];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CollectionInfo {
    pub name: String,
    pub symbol: String,
    pub minter: Option<Addr>,
    pub count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Nft {
    pub owner: Addr,
    pub approvals: Vec<Addr>,
    pub token_uri: Option<String>,
    pub extension: NftExtension,
}

pub fn save_info(storage: &mut dyn Storage, info: &CollectionInfo) -> StdResult<()> {
    storage.set(INFO_KEY, &to_json_vec(info)?);
    Ok(())
}

pub fn load_info(storage: &dyn Storage) -> StdResult<CollectionInfo> {
    let bytes = storage
        .get(INFO_KEY)
        .ok_or_else(|| StdError::msg("collection info missing"))?;
    from_json(bytes)
}

fn token_key(token_id: &str) -> Vec<u8> {
    [TOKEN_PREFIX, token_id.as_bytes()].concat()
}

fn owner_prefix(owner: &Addr) -> Vec<u8> {
    [OWNER_PREFIX, owner.as_str().as_bytes(), b"/"].concat()
}

fn operator_key(owner: &Addr, operator: &Addr) -> Vec<u8> {
    [
        OPERATOR_PREFIX,
        owner.as_str().as_bytes(),
        b"/",
        operator.as_str().as_bytes(),
    ]
    .concat()
}

pub fn load_nft(storage: &dyn Storage, token_id: &str) -> StdResult<Option<Nft>> {
    storage
        .get(&token_key(token_id))
        .map(|bytes| from_json(bytes))
        .transpose()
}

/// Guarda la pieza y mueve el índice de dueño si cambió.
pub fn save_nft(
    storage: &mut dyn Storage,
    token_id: &str,
    nft: &Nft,
    previous_owner: Option<&Addr>,
) -> StdResult<()> {
    if let Some(previous) = previous_owner {
        storage.remove(&[owner_prefix(previous), token_id.as_bytes().to_vec()].concat());
    }
    storage.set(&token_key(token_id), &to_json_vec(nft)?);
    storage.set(
        &[owner_prefix(&nft.owner), token_id.as_bytes().to_vec()].concat(),
        MARKER,
    );
    Ok(())
}

pub fn remove_nft(storage: &mut dyn Storage, token_id: &str, owner: &Addr) {
    storage.remove(&token_key(token_id));
    storage.remove(&[owner_prefix(owner), token_id.as_bytes().to_vec()].concat());
}

pub fn is_operator(storage: &dyn Storage, owner: &Addr, operator: &Addr) -> bool {
    storage.get(&operator_key(owner, operator)).is_some()
}

pub fn set_operator(storage: &mut dyn Storage, owner: &Addr, operator: &Addr, approved: bool) {
    let key = operator_key(owner, operator);
    if approved {
        storage.set(&key, MARKER);
    } else {
        storage.remove(&key);
    }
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

/// Ids en orden ascendente bajo `prefix`, después de `start_after`.
fn ids_after(
    storage: &dyn Storage,
    prefix: &[u8],
    start_after: Option<&str>,
    limit: usize,
) -> StdResult<Vec<String>> {
    // Un id nunca contiene 0x00: `id || 0x00` es la primera clave posterior a `id`.
    let lower = match start_after {
        Some(after) => [prefix, after.as_bytes(), &[0u8]].concat(),
        None => prefix.to_vec(),
    };
    storage
        .range(Some(&lower), Some(&upper_bound(prefix)), Order::Ascending)
        .take(limit)
        .map(|(key, _)| {
            String::from_utf8(key[prefix.len()..].to_vec())
                .map_err(|_| StdError::msg("corrupt index"))
        })
        .collect()
}

pub fn tokens_of(
    storage: &dyn Storage,
    owner: &Addr,
    start_after: Option<&str>,
    limit: usize,
) -> StdResult<Vec<String>> {
    ids_after(storage, &owner_prefix(owner), start_after, limit)
}

pub fn all_tokens(
    storage: &dyn Storage,
    start_after: Option<&str>,
    limit: usize,
) -> StdResult<Vec<String>> {
    ids_after(storage, TOKEN_PREFIX, start_after, limit)
}
