use cosmwasm_std::{
    from_json, to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, MessageInfo,
    Reply, Response, StdResult, SubMsg, Uint128, Uint256, WasmMsg,
};
use serde::{Deserialize, Serialize};

use crate::error::FactoryError;
use crate::msg::{
    ConfigResponse, ExecuteMsg, InitialBalance, InstantiateMsg, MinterInit, QueryMsg, TokenKind,
    TokenMetadata, TokensResponse,
};
use crate::state::{
    list_by_creator, list_tokens, load_config, save_config, save_token, symbol_taken,
    token_by_address, token_by_symbol, Config, TokenRecord,
};

pub const NATIVE_DENOM: &str = "areesk";
pub const REPLY_CREATE: u64 = 1;
pub const DEFAULT_PAGE_LIMIT: u32 = 25;
pub const MAX_PAGE_LIMIT: u32 = 50;
pub const MAX_DESCRIPTION_LEN: usize = 500;
pub const MAX_URI_LEN: usize = 256;

const MSG_INSTANTIATE_RESPONSE: &str = "/cosmwasm.wasm.v1.MsgInstantiateContractResponse";

// Los `InstantiateMsg` de los contratos hijos se copian en vez de depender de
// sus crates, para no enlazar sus entry points dentro de este WASM.

#[derive(Serialize)]
struct TokenInstantiate<'a> {
    name: &'a str,
    symbol: &'a str,
    decimals: u8,
    initial_balances: &'a [InitialBalance],
    mint: &'a Option<MinterInit>,
}

#[derive(Serialize)]
struct NftInstantiate<'a> {
    name: &'a str,
    symbol: &'a str,
    minter: &'a str,
}

#[derive(Serialize)]
struct RwaInstantiate<'a> {
    name: &'a str,
    symbol: &'a str,
    decimals: u8,
    issuer: &'a str,
    initial_balances: &'a [InitialBalance],
    cap: &'a Option<Uint128>,
}

/// Viaja en el `payload` del submensaje hasta `reply`.
#[derive(Serialize, Deserialize)]
struct Pending {
    kind: TokenKind,
    creator: Addr,
    name: String,
    symbol: String,
    decimals: u8,
    metadata: TokenMetadata,
}

fn nonpayable(info: &MessageInfo) -> Result<(), FactoryError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(FactoryError::WrongFee("0".into()))
    }
}

fn exact_fee(info: &MessageInfo, fee: Uint128) -> Result<(), FactoryError> {
    if fee.is_zero() {
        return nonpayable(info);
    }
    let paid = match info.funds.as_slice() {
        [coin] => coin.denom == NATIVE_DENOM && coin.amount == Uint256::from(fee.u128()),
        _ => false,
    };
    if paid {
        Ok(())
    } else {
        Err(FactoryError::WrongFee(fee.to_string()))
    }
}

fn valid_symbol(symbol: &str) -> bool {
    (3..=12).contains(&symbol.len())
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn printable(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

fn validate_metadata(meta: &TokenMetadata) -> Result<(), FactoryError> {
    if let Some(text) = &meta.description {
        if text.len() > MAX_DESCRIPTION_LEN || !printable(text) {
            return Err(FactoryError::InvalidMetadata("description"));
        }
    }
    for uri in [&meta.logo_uri, &meta.document_uri].into_iter().flatten() {
        if uri.is_empty() || uri.len() > MAX_URI_LEN || uri.contains(char::is_whitespace) {
            return Err(FactoryError::InvalidMetadata("uri"));
        }
    }
    if let Some(hash) = &meta.document_sha256 {
        let hex = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !hex {
            return Err(FactoryError::InvalidMetadata("document_sha256"));
        }
    }
    Ok(())
}

/// Dirección canónica: dos formas de escribir la misma cuenta dan la misma clave.
fn normalize(deps: Deps, raw: &str) -> StdResult<Addr> {
    let canonical = deps.api.addr_canonicalize(raw)?;
    deps.api.addr_humanize(&canonical)
}

pub fn instantiate(
    deps: DepsMut,
    _env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, FactoryError> {
    nonpayable(&info)?;
    let treasury = match &msg.treasury {
        Some(raw) => Some(normalize(deps.as_ref(), raw)?),
        None if msg.creation_fee.is_zero() => None,
        None => return Err(FactoryError::TreasuryRequired),
    };
    save_config(
        deps.storage,
        &Config {
            token_code_id: msg.token_code_id,
            nft_code_id: msg.nft_code_id,
            rwa_code_id: msg.rwa_code_id,
            creation_fee: msg.creation_fee,
            treasury,
            token_count: 0,
        },
    )?;
    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("token_code_id", msg.token_code_id.to_string())
        .add_attribute("creation_fee", msg.creation_fee))
}

/// Qué se instancia: tipo, `code_id`, mensaje y datos que irán al registro.
struct Creation {
    kind: TokenKind,
    code_id: u64,
    init: Binary,
    name: String,
    symbol: String,
    decimals: u8,
    metadata: TokenMetadata,
}

pub fn execute(
    deps: DepsMut,
    _env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, FactoryError> {
    let config = load_config(deps.storage)?;
    let creation = match msg {
        ExecuteMsg::CreateToken {
            name,
            symbol,
            decimals,
            initial_balances,
            mint,
            metadata,
        } => Creation {
            kind: TokenKind::Fungible,
            code_id: config.token_code_id,
            init: to_json_binary(&TokenInstantiate {
                name: &name,
                symbol: &symbol,
                decimals,
                initial_balances: &initial_balances,
                mint: &mint,
            })?,
            name,
            symbol,
            decimals,
            metadata,
        },
        ExecuteMsg::CreateCollection {
            name,
            symbol,
            metadata,
        } => Creation {
            kind: TokenKind::Nft,
            code_id: config.nft_code_id.ok_or(FactoryError::KindDisabled("nft"))?,
            init: to_json_binary(&NftInstantiate {
                name: &name,
                symbol: &symbol,
                minter: info.sender.as_str(),
            })?,
            name,
            symbol,
            decimals: 0,
            metadata,
        },
        ExecuteMsg::CreateRwaToken {
            name,
            symbol,
            decimals,
            initial_balances,
            cap,
            metadata,
        } => Creation {
            kind: TokenKind::Rwa,
            code_id: config.rwa_code_id.ok_or(FactoryError::KindDisabled("rwa"))?,
            init: to_json_binary(&RwaInstantiate {
                name: &name,
                symbol: &symbol,
                decimals,
                issuer: info.sender.as_str(),
                initial_balances: &initial_balances,
                cap: &cap,
            })?,
            name,
            symbol,
            decimals,
            metadata,
        },
    };
    create(deps, info, config, creation)
}

fn create(
    deps: DepsMut,
    info: MessageInfo,
    config: Config,
    creation: Creation,
) -> Result<Response, FactoryError> {
    exact_fee(&info, config.creation_fee)?;
    if !valid_symbol(&creation.symbol) {
        return Err(FactoryError::InvalidSymbol);
    }
    if symbol_taken(deps.storage, &creation.symbol) {
        return Err(FactoryError::SymbolTaken(creation.symbol));
    }
    validate_metadata(&creation.metadata)?;

    let label = format!("{}:{}", creation.kind.label_prefix(), creation.symbol);
    let payload = to_json_binary(&Pending {
        kind: creation.kind,
        creator: info.sender.clone(),
        name: creation.name,
        symbol: creation.symbol.clone(),
        decimals: creation.decimals,
        metadata: creation.metadata,
    })?;
    let instantiate = SubMsg::reply_on_success(
        WasmMsg::Instantiate {
            admin: None,
            code_id: creation.code_id,
            msg: creation.init,
            funds: Vec::new(),
            label,
        },
        REPLY_CREATE,
    )
    .with_payload(payload);

    let mut response = Response::new()
        .add_submessage(instantiate)
        .add_attribute("action", "create_token")
        .add_attribute("kind", creation.kind.label_prefix())
        .add_attribute("symbol", creation.symbol)
        .add_attribute("creator", info.sender);
    if let Some(treasury) = config.treasury.filter(|_| !config.creation_fee.is_zero()) {
        response = response.add_message(BankMsg::Send {
            to_address: treasury.to_string(),
            amount: vec![Coin::new(config.creation_fee.u128(), NATIVE_DENOM)],
        });
    }
    Ok(response)
}

/// Lee el campo 1 (`address`) de `MsgInstantiateContractResponse` en protobuf.
fn instantiated_address(mut bytes: &[u8]) -> Option<String> {
    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        match tag & 7 {
            0 => {
                varint(&mut bytes)?;
            }
            2 => {
                let len = usize::try_from(varint(&mut bytes)?).ok()?;
                if len > bytes.len() {
                    return None;
                }
                let (field, rest) = bytes.split_at(len);
                if tag >> 3 == 1 {
                    return String::from_utf8(field.to_vec()).ok();
                }
                bytes = rest;
            }
            _ => return None,
        }
    }
    None
}

pub fn reply(deps: DepsMut, env: Env, reply: Reply) -> Result<Response, FactoryError> {
    if reply.id != REPLY_CREATE {
        return Err(FactoryError::UnknownReply(reply.id));
    }
    let response = reply
        .result
        .into_result()
        .map_err(|_| FactoryError::MissingAddress)?;
    let address = response
        .msg_responses
        .iter()
        .find(|item| item.type_url == MSG_INSTANTIATE_RESPONSE)
        .and_then(|item| instantiated_address(item.value.as_slice()))
        .ok_or(FactoryError::MissingAddress)?;
    let address = deps.api.addr_validate(&address)?;
    let pending: Pending = from_json(&reply.payload)?;

    let mut config = load_config(deps.storage)?;
    config.token_count += 1;
    let token = TokenRecord {
        id: config.token_count,
        kind: pending.kind,
        address: address.clone(),
        creator: pending.creator,
        name: pending.name,
        symbol: pending.symbol,
        decimals: pending.decimals,
        metadata: pending.metadata,
        created_height: env.block.height,
        created_time: env.block.time.seconds(),
    };
    save_token(deps.storage, &token)?;
    save_config(deps.storage, &config)?;
    Ok(Response::new()
        .add_attribute("action", "register_token")
        .add_attribute("token_id", token.id.to_string())
        .add_attribute("token_address", address))
}

fn page_limit(limit: Option<u32>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT) as usize
}

pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Config {} => {
            let config = load_config(deps.storage)?;
            to_json_binary(&ConfigResponse {
                token_code_id: config.token_code_id,
                nft_code_id: config.nft_code_id,
                rwa_code_id: config.rwa_code_id,
                creation_fee: config.creation_fee,
                treasury: config.treasury.map(|addr| addr.to_string()),
                token_count: config.token_count,
            })
        }
        QueryMsg::Token { address } => {
            let address = normalize(deps, &address)?;
            to_json_binary(&token_by_address(deps.storage, &address)?)
        }
        QueryMsg::TokenBySymbol { symbol } => {
            to_json_binary(&token_by_symbol(deps.storage, &symbol)?)
        }
        QueryMsg::Tokens { start_after, limit } => to_json_binary(&TokensResponse {
            tokens: list_tokens(deps.storage, start_after, page_limit(limit))?,
        }),
        QueryMsg::TokensByCreator {
            creator,
            start_after,
            limit,
        } => {
            let creator = normalize(deps, &creator)?;
            to_json_binary(&TokensResponse {
                tokens: list_by_creator(deps.storage, &creator, start_after, page_limit(limit))?,
            })
        }
    }
}
