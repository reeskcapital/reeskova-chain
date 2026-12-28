use std::collections::BTreeSet;

use cosmwasm_std::{
    to_json_binary, Addr, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult, Storage,
    Uint128,
};

use crate::error::RwaError;
use crate::msg::{
    AllowanceResponse, BalanceResponse, CanTransferResponse, ComplianceResponse, ConfigResponse,
    ExecuteMsg, InstantiateMsg, MinterResponse, QueryMsg, TokenInfoResponse,
};
use crate::state::{
    allowance, balance, is_frozen, is_whitelisted, load_info, save_info, set_allowance,
    set_balance, set_frozen, set_whitelisted, TokenInfo,
};

pub const MAX_INITIAL_BALANCES: usize = 100;
pub const MAX_BATCH: usize = 50;
pub const MAX_REASON_LEN: usize = 200;

fn nonpayable(info: &MessageInfo) -> Result<(), RwaError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(RwaError::FundsNotAccepted)
    }
}

fn positive(amount: Uint128) -> Result<u128, RwaError> {
    if amount.is_zero() {
        Err(RwaError::ZeroAmount)
    } else {
        Ok(amount.u128())
    }
}

/// Dirección canónica: dos formas de escribir la misma cuenta dan la misma clave.
fn normalize(deps: Deps, raw: &str) -> StdResult<Addr> {
    let canonical = deps.api.addr_canonicalize(raw)?;
    deps.api.addr_humanize(&canonical)
}

fn recipient(deps: Deps, env: &Env, raw: &str) -> Result<Addr, RwaError> {
    let addr = normalize(deps, raw)?;
    if addr == env.contract.address {
        return Err(RwaError::SelfRecipient);
    }
    Ok(addr)
}

fn reason(text: &str) -> Result<(), RwaError> {
    let ok = !text.trim().is_empty()
        && text.len() <= MAX_REASON_LEN
        && !text.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(RwaError::InvalidReason(MAX_REASON_LEN))
    }
}

fn only_issuer(token: &TokenInfo, sender: &Addr) -> Result<(), RwaError> {
    if token.issuer == *sender {
        Ok(())
    } else {
        Err(RwaError::Unauthorized)
    }
}

/// Cuenta habilitada y no congelada.
fn eligible(storage: &dyn Storage, addr: &Addr) -> Result<(), RwaError> {
    if is_frozen(storage, addr) {
        return Err(RwaError::Frozen(addr.to_string()));
    }
    if !is_whitelisted(storage, addr) {
        return Err(RwaError::NotWhitelisted(addr.to_string()));
    }
    Ok(())
}

/// Reglas de una transferencia voluntaria entre tenedores.
fn transfer_allowed(
    storage: &dyn Storage,
    token: &TokenInfo,
    from: &Addr,
    to: &Addr,
    amount: u128,
) -> Result<(), RwaError> {
    if token.paused {
        return Err(RwaError::Paused);
    }
    eligible(storage, from)?;
    eligible(storage, to)?;
    if balance(storage, from)? < amount {
        return Err(RwaError::InsufficientBalance);
    }
    Ok(())
}

fn validate_metadata(msg: &InstantiateMsg) -> Result<(), RwaError> {
    let name_ok = (3..=50).contains(&msg.name.len())
        && msg.name.bytes().all(|b| (0x20..0x7f).contains(&b))
        && msg.name.trim() == msg.name;
    if !name_ok {
        return Err(RwaError::InvalidName);
    }
    let symbol_ok = (3..=12).contains(&msg.symbol.len())
        && msg.symbol.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !symbol_ok {
        return Err(RwaError::InvalidSymbol);
    }
    if msg.decimals > 18 {
        return Err(RwaError::InvalidDecimals);
    }
    Ok(())
}

pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, RwaError> {
    nonpayable(&info)?;
    validate_metadata(&msg)?;
    if msg.initial_balances.len() > MAX_INITIAL_BALANCES {
        return Err(RwaError::TooManyInitialBalances(MAX_INITIAL_BALANCES));
    }
    let issuer = recipient(deps.as_ref(), &env, &msg.issuer)?;
    set_whitelisted(deps.storage, &issuer, true);

    let mut seen = BTreeSet::new();
    let mut total: u128 = 0;
    for entry in &msg.initial_balances {
        let owner = recipient(deps.as_ref(), &env, &entry.address)?;
        if !seen.insert(owner.clone()) {
            return Err(RwaError::DuplicateInitialBalance(owner.to_string()));
        }
        let amount = positive(entry.amount)?;
        total = total.checked_add(amount).ok_or(RwaError::Overflow)?;
        set_balance(deps.storage, &owner, amount);
        set_whitelisted(deps.storage, &owner, true);
    }
    if let Some(cap) = msg.cap {
        if cap.u128() < total {
            return Err(RwaError::CapExceeded);
        }
    }

    save_info(
        deps.storage,
        &TokenInfo {
            name: msg.name,
            symbol: msg.symbol.clone(),
            decimals: msg.decimals,
            total_supply: Uint128::new(total),
            cap: msg.cap,
            issuer: issuer.clone(),
            pending_issuer: None,
            paused: false,
        },
    )?;
    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("symbol", msg.symbol)
        .add_attribute("issuer", issuer)
        .add_attribute("total_supply", total.to_string()))
}

pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, RwaError> {
    nonpayable(&info)?;
    let mut token = load_info(deps.storage)?;
    match msg {
        ExecuteMsg::Transfer {
            recipient: to,
            amount,
        } => {
            let to = recipient(deps.as_ref(), &env, &to)?;
            let amount = positive(amount)?;
            transfer_allowed(deps.storage, &token, &info.sender, &to, amount)?;
            move_tokens(deps.storage, &info.sender, &to, amount)?;
            Ok(Response::new()
                .add_attribute("action", "transfer")
                .add_attribute("from", info.sender)
                .add_attribute("to", to)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::TransferFrom {
            owner,
            recipient: to,
            amount,
        } => {
            let owner = normalize(deps.as_ref(), &owner)?;
            let to = recipient(deps.as_ref(), &env, &to)?;
            let amount = positive(amount)?;
            if is_frozen(deps.storage, &info.sender) {
                return Err(RwaError::Frozen(info.sender.to_string()));
            }
            transfer_allowed(deps.storage, &token, &owner, &to, amount)?;
            let left = allowance(deps.storage, &owner, &info.sender)?
                .checked_sub(amount)
                .ok_or(RwaError::InsufficientAllowance)?;
            set_allowance(deps.storage, &owner, &info.sender, left);
            move_tokens(deps.storage, &owner, &to, amount)?;
            Ok(Response::new()
                .add_attribute("action", "transfer_from")
                .add_attribute("from", owner)
                .add_attribute("to", to)
                .add_attribute("by", info.sender)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::IncreaseAllowance { spender, amount } => {
            let spender = normalize(deps.as_ref(), &spender)?;
            let amount = positive(amount)?;
            let next = allowance(deps.storage, &info.sender, &spender)?
                .checked_add(amount)
                .ok_or(RwaError::Overflow)?;
            set_allowance(deps.storage, &info.sender, &spender, next);
            Ok(Response::new()
                .add_attribute("action", "increase_allowance")
                .add_attribute("owner", info.sender)
                .add_attribute("spender", spender)
                .add_attribute("allowance", next.to_string()))
        }
        ExecuteMsg::DecreaseAllowance { spender, amount } => {
            let spender = normalize(deps.as_ref(), &spender)?;
            let amount = positive(amount)?;
            let next = allowance(deps.storage, &info.sender, &spender)?.saturating_sub(amount);
            set_allowance(deps.storage, &info.sender, &spender, next);
            Ok(Response::new()
                .add_attribute("action", "decrease_allowance")
                .add_attribute("owner", info.sender)
                .add_attribute("spender", spender)
                .add_attribute("allowance", next.to_string()))
        }
        ExecuteMsg::Burn { amount } => {
            let amount = positive(amount)?;
            if token.paused {
                return Err(RwaError::Paused);
            }
            if is_frozen(deps.storage, &info.sender) {
                return Err(RwaError::Frozen(info.sender.to_string()));
            }
            let left = balance(deps.storage, &info.sender)?
                .checked_sub(amount)
                .ok_or(RwaError::InsufficientBalance)?;
            set_balance(deps.storage, &info.sender, left);
            token.total_supply = token
                .total_supply
                .checked_sub(Uint128::new(amount))
                .map_err(|_| RwaError::Overflow)?;
            save_info(deps.storage, &token)?;
            Ok(Response::new()
                .add_attribute("action", "burn")
                .add_attribute("from", info.sender)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::Mint {
            recipient: to,
            amount,
        } => {
            only_issuer(&token, &info.sender)?;
            let to = recipient(deps.as_ref(), &env, &to)?;
            let amount = positive(amount)?;
            eligible(deps.storage, &to)?;
            let supply = token
                .total_supply
                .u128()
                .checked_add(amount)
                .ok_or(RwaError::Overflow)?;
            if token.cap.is_some_and(|cap| supply > cap.u128()) {
                return Err(RwaError::CapExceeded);
            }
            let next = balance(deps.storage, &to)?
                .checked_add(amount)
                .ok_or(RwaError::Overflow)?;
            set_balance(deps.storage, &to, next);
            token.total_supply = Uint128::new(supply);
            save_info(deps.storage, &token)?;
            Ok(Response::new()
                .add_attribute("action", "mint")
                .add_attribute("to", to)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::SetWhitelist { addresses, allowed } => {
            only_issuer(&token, &info.sender)?;
            if addresses.is_empty() || addresses.len() > MAX_BATCH {
                return Err(RwaError::InvalidBatch(MAX_BATCH));
            }
            let mut response = Response::new()
                .add_attribute("action", "set_whitelist")
                .add_attribute("allowed", allowed.to_string());
            for raw in &addresses {
                let addr = normalize(deps.as_ref(), raw)?;
                set_whitelisted(deps.storage, &addr, allowed);
                response = response.add_attribute("address", addr);
            }
            Ok(response)
        }
        ExecuteMsg::Freeze { address, reason: why } => {
            only_issuer(&token, &info.sender)?;
            reason(&why)?;
            let addr = normalize(deps.as_ref(), &address)?;
            set_frozen(deps.storage, &addr, true);
            Ok(Response::new()
                .add_attribute("action", "freeze")
                .add_attribute("address", addr)
                .add_attribute("reason", why))
        }
        ExecuteMsg::Unfreeze { address } => {
            only_issuer(&token, &info.sender)?;
            let addr = normalize(deps.as_ref(), &address)?;
            set_frozen(deps.storage, &addr, false);
            Ok(Response::new()
                .add_attribute("action", "unfreeze")
                .add_attribute("address", addr))
        }
        ExecuteMsg::ForceTransfer {
            from,
            recipient: to,
            amount,
            reason: why,
        } => {
            only_issuer(&token, &info.sender)?;
            reason(&why)?;
            let from = normalize(deps.as_ref(), &from)?;
            let to = recipient(deps.as_ref(), &env, &to)?;
            let amount = positive(amount)?;
            eligible(deps.storage, &to)?;
            move_tokens(deps.storage, &from, &to, amount)?;
            Ok(Response::new()
                .add_attribute("action", "force_transfer")
                .add_attribute("from", from)
                .add_attribute("to", to)
                .add_attribute("amount", amount.to_string())
                .add_attribute("reason", why))
        }
        ExecuteMsg::Pause {} => {
            only_issuer(&token, &info.sender)?;
            token.paused = true;
            save_info(deps.storage, &token)?;
            Ok(Response::new().add_attribute("action", "pause"))
        }
        ExecuteMsg::Unpause {} => {
            only_issuer(&token, &info.sender)?;
            token.paused = false;
            save_info(deps.storage, &token)?;
            Ok(Response::new().add_attribute("action", "unpause"))
        }
        ExecuteMsg::ProposeIssuer { new_issuer } => {
            only_issuer(&token, &info.sender)?;
            let next = recipient(deps.as_ref(), &env, &new_issuer)?;
            token.pending_issuer = Some(next.clone());
            save_info(deps.storage, &token)?;
            Ok(Response::new()
                .add_attribute("action", "propose_issuer")
                .add_attribute("pending_issuer", next))
        }
        ExecuteMsg::AcceptIssuer {} => {
            if token.pending_issuer.as_ref() != Some(&info.sender) {
                return Err(RwaError::NoPendingIssuer);
            }
            let previous = std::mem::replace(&mut token.issuer, info.sender.clone());
            token.pending_issuer = None;
            set_whitelisted(deps.storage, &info.sender, true);
            save_info(deps.storage, &token)?;
            Ok(Response::new()
                .add_attribute("action", "accept_issuer")
                .add_attribute("previous_issuer", previous)
                .add_attribute("issuer", info.sender))
        }
    }
}

fn move_tokens(storage: &mut dyn Storage, from: &Addr, to: &Addr, amount: u128) -> Result<(), RwaError> {
    let from_balance = balance(storage, from)?
        .checked_sub(amount)
        .ok_or(RwaError::InsufficientBalance)?;
    set_balance(storage, from, from_balance);
    // Se lee después de escribir: una transferencia a uno mismo no crea valor.
    let to_balance = balance(storage, to)?
        .checked_add(amount)
        .ok_or(RwaError::Overflow)?;
    set_balance(storage, to, to_balance);
    Ok(())
}

pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Balance { address } => {
            let address = normalize(deps, &address)?;
            to_json_binary(&BalanceResponse {
                balance: Uint128::new(balance(deps.storage, &address)?),
            })
        }
        QueryMsg::TokenInfo {} => {
            let token = load_info(deps.storage)?;
            to_json_binary(&TokenInfoResponse {
                name: token.name,
                symbol: token.symbol,
                decimals: token.decimals,
                total_supply: token.total_supply,
            })
        }
        QueryMsg::Allowance { owner, spender } => {
            let owner = normalize(deps, &owner)?;
            let spender = normalize(deps, &spender)?;
            to_json_binary(&AllowanceResponse {
                allowance: Uint128::new(allowance(deps.storage, &owner, &spender)?),
            })
        }
        QueryMsg::Minter {} => {
            let token = load_info(deps.storage)?;
            to_json_binary(&MinterResponse {
                minter: Some(token.issuer.to_string()),
                cap: token.cap,
            })
        }
        QueryMsg::Compliance { address } => {
            let address = normalize(deps, &address)?;
            to_json_binary(&ComplianceResponse {
                whitelisted: is_whitelisted(deps.storage, &address),
                frozen: is_frozen(deps.storage, &address),
            })
        }
        QueryMsg::Config {} => {
            let token = load_info(deps.storage)?;
            to_json_binary(&ConfigResponse {
                issuer: token.issuer.to_string(),
                pending_issuer: token.pending_issuer.map(|a| a.to_string()),
                paused: token.paused,
                cap: token.cap,
            })
        }
        QueryMsg::CanTransfer {
            from,
            recipient: to,
            amount,
        } => {
            let from = normalize(deps, &from)?;
            let token = load_info(deps.storage)?;
            let verdict = recipient(deps, &env, &to)
                .and_then(|to| {
                    transfer_allowed(deps.storage, &token, &from, &to, positive(amount)?)
                });
            to_json_binary(&CanTransferResponse {
                allowed: verdict.is_ok(),
                reason: verdict.err().map(|err| err.to_string()),
            })
        }
    }
}
