use std::collections::BTreeSet;

use cosmwasm_std::{
    to_json_binary, Addr, Api, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult,
    Uint128,
};

use crate::error::TokenError;
use crate::msg::{
    AllowanceResponse, BalanceResponse, ExecuteMsg, InstantiateMsg, MinterResponse, QueryMsg,
    TokenInfoResponse,
};
use crate::state::{
    allowance, balance, load_info, save_info, set_allowance, set_balance, TokenInfo,
};

pub const MAX_INITIAL_BALANCES: usize = 100;

fn validate_metadata(msg: &InstantiateMsg) -> Result<(), TokenError> {
    let name_ok = (3..=50).contains(&msg.name.len())
        && msg.name.bytes().all(|b| (0x20..0x7f).contains(&b))
        && msg.name.trim() == msg.name;
    if !name_ok {
        return Err(TokenError::InvalidName);
    }
    let symbol_ok = (3..=12).contains(&msg.symbol.len())
        && msg
            .symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !symbol_ok {
        return Err(TokenError::InvalidSymbol);
    }
    if msg.decimals > 18 {
        return Err(TokenError::InvalidDecimals);
    }
    Ok(())
}

fn nonpayable(info: &MessageInfo) -> Result<(), TokenError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(TokenError::FundsNotAccepted)
    }
}

fn positive(amount: Uint128) -> Result<u128, TokenError> {
    if amount.is_zero() {
        Err(TokenError::ZeroAmount)
    } else {
        Ok(amount.u128())
    }
}

fn recipient(api: &dyn Api, env: &Env, raw: &str) -> Result<Addr, TokenError> {
    let addr = api.addr_validate(raw)?;
    if addr == env.contract.address {
        return Err(TokenError::SelfRecipient);
    }
    Ok(addr)
}

pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, TokenError> {
    nonpayable(&info)?;
    validate_metadata(&msg)?;
    if msg.initial_balances.len() > MAX_INITIAL_BALANCES {
        return Err(TokenError::TooManyInitialBalances(MAX_INITIAL_BALANCES));
    }

    let mut seen = BTreeSet::new();
    let mut total: u128 = 0;
    for entry in &msg.initial_balances {
        let owner = recipient(deps.api, &env, &entry.address)?;
        if !seen.insert(owner.clone()) {
            return Err(TokenError::DuplicateInitialBalance(owner.to_string()));
        }
        let amount = positive(entry.amount)?;
        total = total.checked_add(amount).ok_or(TokenError::Overflow)?;
        set_balance(deps.storage, &owner, amount);
    }

    let (minter, cap) = match &msg.mint {
        None => (None, None),
        Some(mint) => {
            let minter = deps.api.addr_validate(&mint.minter)?;
            if let Some(cap) = mint.cap {
                if cap.u128() < total {
                    return Err(TokenError::CapExceeded);
                }
            }
            (Some(minter), mint.cap)
        }
    };

    save_info(
        deps.storage,
        &TokenInfo {
            name: msg.name.clone(),
            symbol: msg.symbol.clone(),
            decimals: msg.decimals,
            total_supply: Uint128::new(total),
            minter,
            cap,
        },
    )?;

    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("symbol", msg.symbol)
        .add_attribute("total_supply", total.to_string()))
}

pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, TokenError> {
    nonpayable(&info)?;
    match msg {
        ExecuteMsg::Transfer {
            recipient: to,
            amount,
        } => {
            let to = recipient(deps.api, &env, &to)?;
            move_tokens(deps, &info.sender, &to, positive(amount)?)?;
            Ok(Response::new()
                .add_attribute("action", "transfer")
                .add_attribute("from", info.sender)
                .add_attribute("to", to)
                .add_attribute("amount", amount))
        }
        ExecuteMsg::Burn { amount } => {
            burn(deps, &info.sender, positive(amount)?)?;
            Ok(Response::new()
                .add_attribute("action", "burn")
                .add_attribute("from", info.sender)
                .add_attribute("amount", amount))
        }
        ExecuteMsg::IncreaseAllowance { spender, amount } => {
            let spender = deps.api.addr_validate(&spender)?;
            let amount = positive(amount)?;
            let current = allowance(deps.storage, &info.sender, &spender)?;
            let next = current.checked_add(amount).ok_or(TokenError::Overflow)?;
            set_allowance(deps.storage, &info.sender, &spender, next);
            Ok(Response::new()
                .add_attribute("action", "increase_allowance")
                .add_attribute("owner", info.sender)
                .add_attribute("spender", spender)
                .add_attribute("allowance", next.to_string()))
        }
        ExecuteMsg::DecreaseAllowance { spender, amount } => {
            let spender = deps.api.addr_validate(&spender)?;
            let amount = positive(amount)?;
            let current = allowance(deps.storage, &info.sender, &spender)?;
            let next = current.saturating_sub(amount);
            set_allowance(deps.storage, &info.sender, &spender, next);
            Ok(Response::new()
                .add_attribute("action", "decrease_allowance")
                .add_attribute("owner", info.sender)
                .add_attribute("spender", spender)
                .add_attribute("allowance", next.to_string()))
        }
        ExecuteMsg::TransferFrom {
            owner,
            recipient: to,
            amount,
        } => {
            let owner = deps.api.addr_validate(&owner)?;
            let to = recipient(deps.api, &env, &to)?;
            let amount = positive(amount)?;
            spend_allowance(deps.storage, &owner, &info.sender, amount)?;
            move_tokens(deps, &owner, &to, amount)?;
            Ok(Response::new()
                .add_attribute("action", "transfer_from")
                .add_attribute("from", owner)
                .add_attribute("to", to)
                .add_attribute("by", info.sender)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::BurnFrom { owner, amount } => {
            let owner = deps.api.addr_validate(&owner)?;
            let amount = positive(amount)?;
            spend_allowance(deps.storage, &owner, &info.sender, amount)?;
            burn(deps, &owner, amount)?;
            Ok(Response::new()
                .add_attribute("action", "burn_from")
                .add_attribute("from", owner)
                .add_attribute("by", info.sender)
                .add_attribute("amount", amount.to_string()))
        }
        ExecuteMsg::Mint {
            recipient: to,
            amount,
        } => {
            let mut token = load_info(deps.storage)?;
            match &token.minter {
                None => return Err(TokenError::MintDisabled),
                Some(minter) if *minter != info.sender => return Err(TokenError::Unauthorized),
                Some(_) => {}
            }
            let to = recipient(deps.api, &env, &to)?;
            let amount = positive(amount)?;
            let supply = token
                .total_supply
                .u128()
                .checked_add(amount)
                .ok_or(TokenError::Overflow)?;
            if let Some(cap) = token.cap {
                if supply > cap.u128() {
                    return Err(TokenError::CapExceeded);
                }
            }
            token.total_supply = Uint128::new(supply);
            save_info(deps.storage, &token)?;
            let new_balance = balance(deps.storage, &to)?
                .checked_add(amount)
                .ok_or(TokenError::Overflow)?;
            set_balance(deps.storage, &to, new_balance);
            Ok(Response::new()
                .add_attribute("action", "mint")
                .add_attribute("to", to)
                .add_attribute("amount", amount.to_string()))
        }
    }
}

fn move_tokens(deps: DepsMut, from: &Addr, to: &Addr, amount: u128) -> Result<(), TokenError> {
    let from_balance = balance(deps.storage, from)?
        .checked_sub(amount)
        .ok_or(TokenError::InsufficientBalance)?;
    set_balance(deps.storage, from, from_balance);
    // Se lee después de escribir: una transferencia a uno mismo no crea valor.
    let to_balance = balance(deps.storage, to)?
        .checked_add(amount)
        .ok_or(TokenError::Overflow)?;
    set_balance(deps.storage, to, to_balance);
    Ok(())
}

fn burn(deps: DepsMut, from: &Addr, amount: u128) -> Result<(), TokenError> {
    let from_balance = balance(deps.storage, from)?
        .checked_sub(amount)
        .ok_or(TokenError::InsufficientBalance)?;
    set_balance(deps.storage, from, from_balance);
    let mut token = load_info(deps.storage)?;
    token.total_supply = Uint128::new(
        token
            .total_supply
            .u128()
            .checked_sub(amount)
            .ok_or(TokenError::Overflow)?,
    );
    save_info(deps.storage, &token)?;
    Ok(())
}

fn spend_allowance(
    storage: &mut dyn cosmwasm_std::Storage,
    owner: &Addr,
    spender: &Addr,
    amount: u128,
) -> Result<(), TokenError> {
    let left = allowance(storage, owner, spender)?
        .checked_sub(amount)
        .ok_or(TokenError::InsufficientAllowance)?;
    set_allowance(storage, owner, spender, left);
    Ok(())
}

pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Balance { address } => {
            let address = deps.api.addr_validate(&address)?;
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
            let owner = deps.api.addr_validate(&owner)?;
            let spender = deps.api.addr_validate(&spender)?;
            to_json_binary(&AllowanceResponse {
                allowance: Uint128::new(allowance(deps.storage, &owner, &spender)?),
            })
        }
        QueryMsg::Minter {} => {
            let token = load_info(deps.storage)?;
            to_json_binary(&MinterResponse {
                minter: token.minter.map(|m| m.to_string()),
                cap: token.cap,
            })
        }
    }
}
