use cosmwasm_std::{
    to_json_binary, Addr, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdError, StdResult,
    WasmMsg,
};

use crate::error::NftError;
use crate::msg::{
    AllNftInfoResponse, Approval, ContractInfoResponse, Cw721ReceiveMsg, ExecuteMsg,
    InstantiateMsg, MinterResponse, NftExtension, NftInfoResponse, NumTokensResponse,
    OperatorResponse, OwnerOfResponse, QueryMsg, ReceiverExecuteMsg, TokensResponse,
};
use crate::state::{
    all_tokens, is_operator, load_info, load_nft, remove_nft, save_info, save_nft, set_operator,
    tokens_of, CollectionInfo, Nft,
};

pub const MAX_APPROVALS: usize = 10;
pub const MAX_DESCRIPTION_LEN: usize = 500;
pub const MAX_URI_LEN: usize = 256;
pub const DEFAULT_PAGE_LIMIT: u32 = 25;
pub const MAX_PAGE_LIMIT: u32 = 100;

fn nonpayable(info: &MessageInfo) -> Result<(), NftError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(NftError::FundsNotAccepted)
    }
}

fn valid_token_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn valid_uri(uri: &str) -> bool {
    !uri.is_empty() && uri.len() <= MAX_URI_LEN && !uri.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn validate_extension(ext: &NftExtension) -> Result<(), NftError> {
    if let Some(text) = &ext.description {
        if text.len() > MAX_DESCRIPTION_LEN || text.chars().any(char::is_control) {
            return Err(NftError::InvalidMetadata("description"));
        }
    }
    if let Some(image) = &ext.image {
        if !valid_uri(image) {
            return Err(NftError::InvalidMetadata("image"));
        }
    }
    if let Some(hash) = &ext.document_sha256 {
        let hex = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !hex {
            return Err(NftError::InvalidMetadata("document_sha256"));
        }
    }
    Ok(())
}

/// Dirección canónica: dos formas de escribir la misma cuenta dan la misma clave.
fn normalize(deps: Deps, raw: &str) -> StdResult<Addr> {
    let canonical = deps.api.addr_canonicalize(raw)?;
    deps.api.addr_humanize(&canonical)
}

fn recipient(deps: Deps, env: &Env, raw: &str) -> Result<Addr, NftError> {
    let addr = normalize(deps, raw)?;
    if addr == env.contract.address {
        return Err(NftError::SelfRecipient);
    }
    Ok(addr)
}

fn existing(deps: Deps, token_id: &str) -> Result<Nft, NftError> {
    load_nft(deps.storage, token_id)?.ok_or_else(|| NftError::NotFound(token_id.to_string()))
}

/// Dueño u operador del dueño: puede aprobar, revocar y mover.
fn controls(deps: Deps, nft: &Nft, who: &Addr) -> bool {
    nft.owner == *who || is_operator(deps.storage, &nft.owner, who)
}

/// Además de quien controla, un aprobado para esa pieza puede moverla.
fn can_move(deps: Deps, nft: &Nft, who: &Addr) -> bool {
    controls(deps, nft, who) || nft.approvals.contains(who)
}

pub fn instantiate(
    deps: DepsMut,
    _env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, NftError> {
    nonpayable(&info)?;
    let name_ok = (3..=50).contains(&msg.name.len())
        && msg.name.bytes().all(|b| (0x20..0x7f).contains(&b))
        && msg.name.trim() == msg.name;
    if !name_ok {
        return Err(NftError::InvalidName);
    }
    let symbol_ok = (3..=12).contains(&msg.symbol.len())
        && msg.symbol.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !symbol_ok {
        return Err(NftError::InvalidSymbol);
    }
    let minter = normalize(deps.as_ref(), &msg.minter)?;
    save_info(
        deps.storage,
        &CollectionInfo {
            name: msg.name,
            symbol: msg.symbol.clone(),
            minter: Some(minter.clone()),
            count: 0,
        },
    )?;
    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("symbol", msg.symbol)
        .add_attribute("minter", minter))
}

pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, NftError> {
    nonpayable(&info)?;
    match msg {
        ExecuteMsg::Mint {
            token_id,
            owner,
            token_uri,
            extension,
        } => {
            let mut collection = load_info(deps.storage)?;
            match &collection.minter {
                None => return Err(NftError::MintClosed),
                Some(minter) if *minter != info.sender => return Err(NftError::Unauthorized),
                Some(_) => {}
            }
            if !valid_token_id(&token_id) {
                return Err(NftError::InvalidTokenId);
            }
            if load_nft(deps.storage, &token_id)?.is_some() {
                return Err(NftError::AlreadyExists(token_id));
            }
            if let Some(uri) = &token_uri {
                if !valid_uri(uri) {
                    return Err(NftError::InvalidMetadata("token_uri"));
                }
            }
            let extension = extension.unwrap_or_default();
            validate_extension(&extension)?;
            let owner = recipient(deps.as_ref(), &env, &owner)?;
            let nft = Nft {
                owner: owner.clone(),
                approvals: Vec::new(),
                token_uri,
                extension,
            };
            save_nft(deps.storage, &token_id, &nft, None)?;
            collection.count = collection
                .count
                .checked_add(1)
                .ok_or_else(|| StdError::msg("count overflow"))?;
            save_info(deps.storage, &collection)?;
            Ok(Response::new()
                .add_attribute("action", "mint")
                .add_attribute("token_id", token_id)
                .add_attribute("owner", owner))
        }
        ExecuteMsg::TransferNft {
            recipient: to,
            token_id,
        } => {
            let to = recipient(deps.as_ref(), &env, &to)?;
            let from = move_nft(deps, &info.sender, &to, &token_id)?;
            Ok(Response::new()
                .add_attribute("action", "transfer_nft")
                .add_attribute("token_id", token_id)
                .add_attribute("from", from)
                .add_attribute("to", to)
                .add_attribute("by", info.sender))
        }
        ExecuteMsg::SendNft {
            contract,
            token_id,
            msg,
        } => {
            let to = recipient(deps.as_ref(), &env, &contract)?;
            let from = move_nft(deps, &info.sender, &to, &token_id)?;
            let notify = WasmMsg::Execute {
                contract_addr: to.to_string(),
                msg: to_json_binary(&ReceiverExecuteMsg::ReceiveNft(Cw721ReceiveMsg {
                    sender: info.sender.to_string(),
                    token_id: token_id.clone(),
                    msg,
                }))?,
                funds: Vec::new(),
            };
            Ok(Response::new()
                .add_message(notify)
                .add_attribute("action", "send_nft")
                .add_attribute("token_id", token_id)
                .add_attribute("from", from)
                .add_attribute("to", to))
        }
        ExecuteMsg::Approve { spender, token_id } => {
            let spender = normalize(deps.as_ref(), &spender)?;
            let mut nft = existing(deps.as_ref(), &token_id)?;
            if !controls(deps.as_ref(), &nft, &info.sender) {
                return Err(NftError::Unauthorized);
            }
            if spender == nft.owner {
                return Err(NftError::SelfApproval);
            }
            if !nft.approvals.contains(&spender) {
                if nft.approvals.len() >= MAX_APPROVALS {
                    return Err(NftError::TooManyApprovals(MAX_APPROVALS));
                }
                nft.approvals.push(spender.clone());
            }
            save_nft(deps.storage, &token_id, &nft, None)?;
            Ok(Response::new()
                .add_attribute("action", "approve")
                .add_attribute("token_id", token_id)
                .add_attribute("spender", spender))
        }
        ExecuteMsg::Revoke { spender, token_id } => {
            let spender = normalize(deps.as_ref(), &spender)?;
            let mut nft = existing(deps.as_ref(), &token_id)?;
            if !controls(deps.as_ref(), &nft, &info.sender) {
                return Err(NftError::Unauthorized);
            }
            nft.approvals.retain(|a| *a != spender);
            save_nft(deps.storage, &token_id, &nft, None)?;
            Ok(Response::new()
                .add_attribute("action", "revoke")
                .add_attribute("token_id", token_id)
                .add_attribute("spender", spender))
        }
        ExecuteMsg::ApproveAll { operator } => {
            let operator = normalize(deps.as_ref(), &operator)?;
            if operator == info.sender {
                return Err(NftError::SelfApproval);
            }
            set_operator(deps.storage, &info.sender, &operator, true);
            Ok(Response::new()
                .add_attribute("action", "approve_all")
                .add_attribute("owner", info.sender)
                .add_attribute("operator", operator))
        }
        ExecuteMsg::RevokeAll { operator } => {
            let operator = normalize(deps.as_ref(), &operator)?;
            set_operator(deps.storage, &info.sender, &operator, false);
            Ok(Response::new()
                .add_attribute("action", "revoke_all")
                .add_attribute("owner", info.sender)
                .add_attribute("operator", operator))
        }
        ExecuteMsg::Burn { token_id } => {
            let nft = existing(deps.as_ref(), &token_id)?;
            if !can_move(deps.as_ref(), &nft, &info.sender) {
                return Err(NftError::Unauthorized);
            }
            remove_nft(deps.storage, &token_id, &nft.owner);
            let mut collection = load_info(deps.storage)?;
            collection.count = collection
                .count
                .checked_sub(1)
                .ok_or_else(|| StdError::msg("count underflow"))?;
            save_info(deps.storage, &collection)?;
            Ok(Response::new()
                .add_attribute("action", "burn")
                .add_attribute("token_id", token_id)
                .add_attribute("by", info.sender))
        }
        ExecuteMsg::RenounceMinter {} => {
            let mut collection = load_info(deps.storage)?;
            if collection.minter.as_ref() != Some(&info.sender) {
                return Err(NftError::Unauthorized);
            }
            collection.minter = None;
            save_info(deps.storage, &collection)?;
            Ok(Response::new().add_attribute("action", "renounce_minter"))
        }
    }
}

/// Mueve la pieza, borra sus aprobaciones y devuelve el dueño anterior.
fn move_nft(deps: DepsMut, sender: &Addr, to: &Addr, token_id: &str) -> Result<Addr, NftError> {
    let mut nft = existing(deps.as_ref(), token_id)?;
    if !can_move(deps.as_ref(), &nft, sender) {
        return Err(NftError::Unauthorized);
    }
    let from = nft.owner.clone();
    nft.owner = to.clone();
    nft.approvals.clear();
    save_nft(deps.storage, token_id, &nft, Some(&from))?;
    Ok(from)
}

fn page_limit(limit: Option<u32>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT) as usize
}

fn owner_of(nft: &Nft) -> OwnerOfResponse {
    OwnerOfResponse {
        owner: nft.owner.to_string(),
        approvals: nft
            .approvals
            .iter()
            .map(|a| Approval {
                spender: a.to_string(),
            })
            .collect(),
    }
}

fn found(deps: Deps, token_id: &str) -> StdResult<Nft> {
    load_nft(deps.storage, token_id)?.ok_or_else(|| StdError::msg("token not found"))
}

pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::OwnerOf { token_id } => to_json_binary(&owner_of(&found(deps, &token_id)?)),
        QueryMsg::NftInfo { token_id } => {
            let nft = found(deps, &token_id)?;
            to_json_binary(&NftInfoResponse {
                token_uri: nft.token_uri,
                extension: nft.extension,
            })
        }
        QueryMsg::AllNftInfo { token_id } => {
            let nft = found(deps, &token_id)?;
            to_json_binary(&AllNftInfoResponse {
                access: owner_of(&nft),
                info: NftInfoResponse {
                    token_uri: nft.token_uri,
                    extension: nft.extension,
                },
            })
        }
        QueryMsg::NumTokens {} => to_json_binary(&NumTokensResponse {
            count: load_info(deps.storage)?.count,
        }),
        QueryMsg::ContractInfo {} => {
            let info = load_info(deps.storage)?;
            to_json_binary(&ContractInfoResponse {
                name: info.name,
                symbol: info.symbol,
            })
        }
        QueryMsg::Minter {} => to_json_binary(&MinterResponse {
            minter: load_info(deps.storage)?.minter.map(|m| m.to_string()),
        }),
        QueryMsg::Tokens {
            owner,
            start_after,
            limit,
        } => {
            let owner = normalize(deps, &owner)?;
            to_json_binary(&TokensResponse {
                tokens: tokens_of(deps.storage, &owner, start_after.as_deref(), page_limit(limit))?,
            })
        }
        QueryMsg::AllTokens { start_after, limit } => to_json_binary(&TokensResponse {
            tokens: all_tokens(deps.storage, start_after.as_deref(), page_limit(limit))?,
        }),
        QueryMsg::Operator { owner, operator } => {
            let owner = normalize(deps, &owner)?;
            let operator = normalize(deps, &operator)?;
            to_json_binary(&OperatorResponse {
                approved: is_operator(deps.storage, &owner, &operator),
            })
        }
    }
}
