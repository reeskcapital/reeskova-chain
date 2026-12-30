use cosmwasm_std::{
    to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, Event, MessageInfo, Response,
    StdResult, Uint128, Uint256,
};

use crate::error::EscrowError;
use crate::msg::{
    BuyAdView, BuyAdsResponse, ExecuteMsg, InstantiateMsg, QueryMsg, SellAdView, SellAdsResponse,
    StatsResponse, TradeRoleFilter, TradesResponse,
};
use crate::state::{
    account_trade_prefix, all_buy_ad_prefix, all_sell_ad_prefix, buyer_buy_ad_prefix, load_buy_ad,
    load_config, load_counters, load_quota, load_sell_ad, load_stats, load_trade,
    open_buy_ad_prefix, open_sell_ad_prefix, save_buy_ad, save_config, save_counters, save_quota,
    save_sell_ad, save_stats, save_trade, scan_ids_desc, seller_sell_ad_prefix, AdKind, BuyAd,
    Config, SellAd, Trade, TradeStatus, AREESK_SCALE, BPS_DENOMINATOR, DEFAULT_PAGE_LIMIT,
    MAX_PAGE_LIMIT, NATIVE_DENOM, ROLE_BUYER, ROLE_SELLER,
};

const MIN_PAYMENT_WINDOW_SECS: u64 = 60;
const MAX_PAYMENT_WINDOW_SECS: u64 = 86_400;
const MAX_DISPUTE_AFTER_SECS: u64 = 86_400;
const MAX_TERMS_LEN: usize = 200;
const MAX_NOTE_LEN: usize = 160;
const MAX_METHODS: usize = 8;

pub fn instantiate(
    deps: DepsMut,
    _env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;

    let admin = match msg.admin {
        Some(raw) => deps.api.addr_validate(&raw)?,
        None => info.sender.clone(),
    };
    let arbiter = deps.api.addr_validate(&msg.arbiter)?;
    let treasury = deps.api.addr_validate(&msg.treasury)?;
    let arbiter_enc_pubkey = normalize_enc_pubkey(&msg.arbiter_enc_pubkey)?;

    let cfg = Config {
        admin,
        pending_admin: None,
        arbiter,
        arbiter_enc_pubkey,
        treasury,
        fixed_fee: msg.fixed_fee,
        min_trade: msg.min_trade,
        max_trade: msg.max_trade,
        payment_window_secs: msg.payment_window_secs,
        dispute_after_secs: msg.dispute_after_secs,
        max_open_trades_per_buyer: msg.max_open_trades_per_buyer,
        max_open_ads_per_account: msg.max_open_ads_per_account,
        paused: false,
    };
    validate_config(&cfg)?;

    save_config(deps.storage, &cfg)?;
    save_counters(deps.storage, &Default::default())?;

    Ok(Response::new().add_event(
        Event::new("p2p_instantiated")
            .add_attribute("admin", cfg.admin.as_str())
            .add_attribute("arbiter", cfg.arbiter.as_str())
            .add_attribute("treasury", cfg.treasury.as_str())
            .add_attribute("fixed_fee", cfg.fixed_fee.to_string()),
    ))
}

pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, EscrowError> {
    match msg {
        ExecuteMsg::CreateSellAd {
            seller_enc_pubkey,
            min_take,
            max_take,
            fiat_currency,
            unit_price_minor,
            payment_methods,
            terms,
        } => exec_create_sell_ad(
            deps,
            env,
            info,
            seller_enc_pubkey,
            min_take,
            max_take,
            fiat_currency,
            unit_price_minor,
            payment_methods,
            terms,
        ),
        ExecuteMsg::UpdateSellAd {
            ad_id,
            seller_enc_pubkey,
            min_take,
            max_take,
            unit_price_minor,
            payment_methods,
            terms,
        } => exec_update_sell_ad(
            deps,
            info,
            ad_id,
            seller_enc_pubkey,
            min_take,
            max_take,
            unit_price_minor,
            payment_methods,
            terms,
        ),
        ExecuteMsg::TopUpSellAd { ad_id } => exec_top_up_sell_ad(deps, info, ad_id),
        ExecuteMsg::WithdrawSellAd { ad_id, amount } => {
            exec_withdraw_sell_ad(deps, info, ad_id, amount)
        }
        ExecuteMsg::CloseSellAd { ad_id } => exec_close_sell_ad(deps, info, ad_id),
        ExecuteMsg::CreateBuyAd {
            buyer_enc_pubkey,
            wanted,
            min_take,
            max_take,
            fiat_currency,
            unit_price_minor,
            payment_methods,
            terms,
        } => exec_create_buy_ad(
            deps,
            env,
            info,
            buyer_enc_pubkey,
            wanted,
            min_take,
            max_take,
            fiat_currency,
            unit_price_minor,
            payment_methods,
            terms,
        ),
        ExecuteMsg::UpdateBuyAd {
            ad_id,
            buyer_enc_pubkey,
            wanted,
            min_take,
            max_take,
            unit_price_minor,
            payment_methods,
            terms,
        } => exec_update_buy_ad(
            deps,
            info,
            ad_id,
            buyer_enc_pubkey,
            wanted,
            min_take,
            max_take,
            unit_price_minor,
            payment_methods,
            terms,
        ),
        ExecuteMsg::CloseBuyAd { ad_id } => exec_close_buy_ad(deps, info, ad_id),
        ExecuteMsg::TakeSellAd {
            ad_id,
            amount,
            payment_method,
            buyer_enc_pubkey,
        } => exec_take_sell_ad(deps, env, info, ad_id, amount, payment_method, buyer_enc_pubkey),
        ExecuteMsg::TakeBuyAd {
            ad_id,
            payment_method,
            seller_enc_pubkey,
        } => exec_take_buy_ad(deps, env, info, ad_id, payment_method, seller_enc_pubkey),
        ExecuteMsg::CancelTrade { trade_id } => exec_cancel_trade(deps, env, info, trade_id),
        ExecuteMsg::MarkPaid {
            trade_id,
            payment_ref,
        } => exec_mark_paid(deps, env, info, trade_id, payment_ref),
        ExecuteMsg::Release { trade_id } => exec_release(deps, env, info, trade_id),
        ExecuteMsg::Expire { trade_id } => exec_expire(deps, env, info, trade_id),
        ExecuteMsg::OpenDispute { trade_id, reason } => {
            exec_open_dispute(deps, env, info, trade_id, reason)
        }
        ExecuteMsg::ResolveDispute {
            trade_id,
            buyer_bps,
        } => exec_resolve_dispute(deps, env, info, trade_id, buyer_bps),
        ExecuteMsg::UpdateConfig {
            arbiter,
            arbiter_enc_pubkey,
            treasury,
            fixed_fee,
            min_trade,
            max_trade,
            payment_window_secs,
            dispute_after_secs,
            max_open_trades_per_buyer,
            max_open_ads_per_account,
        } => exec_update_config(
            deps,
            info,
            arbiter,
            arbiter_enc_pubkey,
            treasury,
            fixed_fee,
            min_trade,
            max_trade,
            payment_window_secs,
            dispute_after_secs,
            max_open_trades_per_buyer,
            max_open_ads_per_account,
        ),
        ExecuteMsg::Pause {} => exec_set_paused(deps, info, true),
        ExecuteMsg::Unpause {} => exec_set_paused(deps, info, false),
        ExecuteMsg::ProposeAdmin { new_admin } => exec_propose_admin(deps, info, new_admin),
        ExecuteMsg::AcceptAdmin {} => exec_accept_admin(deps, info),
    }
}

pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Config {} => to_json_binary(&load_config(deps.storage)?),
        QueryMsg::SellAd { ad_id } => {
            let ad = load_sell_ad(deps.storage, ad_id)?
                .ok_or_else(|| cosmwasm_std::StdError::msg("sell ad not found"))?;
            let seller_stats = load_stats(deps.storage, &ad.seller)?;
            to_json_binary(&SellAdView { ad, seller_stats })
        }
        QueryMsg::SellAds {
            fiat_currency,
            payment_method,
            seller,
            include_closed,
            start_after,
            limit,
        } => query_sell_ads(
            deps,
            fiat_currency,
            payment_method,
            seller,
            include_closed.unwrap_or(false),
            start_after,
            limit,
        ),
        QueryMsg::BuyAd { ad_id } => {
            let ad = load_buy_ad(deps.storage, ad_id)?
                .ok_or_else(|| cosmwasm_std::StdError::msg("buy ad not found"))?;
            let buyer_stats = load_stats(deps.storage, &ad.buyer)?;
            to_json_binary(&BuyAdView { ad, buyer_stats })
        }
        QueryMsg::BuyAds {
            fiat_currency,
            payment_method,
            buyer,
            include_closed,
            start_after,
            limit,
        } => query_buy_ads(
            deps,
            fiat_currency,
            payment_method,
            buyer,
            include_closed.unwrap_or(false),
            start_after,
            limit,
        ),
        QueryMsg::Trade { trade_id } => {
            let trade = load_trade(deps.storage, trade_id)?
                .ok_or_else(|| cosmwasm_std::StdError::msg("trade not found"))?;
            to_json_binary(&trade)
        }
        QueryMsg::TradesByAccount {
            account,
            role,
            include_closed,
            start_after,
            limit,
        } => query_trades_by_account(
            deps,
            account,
            role.unwrap_or(TradeRoleFilter::Any),
            include_closed.unwrap_or(true),
            start_after,
            limit,
        ),
        QueryMsg::TraderStats { account } => {
            let addr = deps.api.addr_validate(&account)?;
            to_json_binary(&load_stats(deps.storage, &addr)?)
        }
        QueryMsg::Stats {} => {
            let counters = load_counters(deps.storage)?;
            let total_custody = counters
                .locked_in_ads
                .checked_add(counters.locked_in_trades)?;
            to_json_binary(&StatsResponse {
                total_sell_ads: counters.next_sell_ad_id,
                total_buy_ads: counters.next_buy_ad_id,
                total_trades: counters.next_trade_id,
                open_trades: counters.open_trades,
                locked_in_ads: counters.locked_in_ads,
                locked_in_trades: counters.locked_in_trades,
                total_custody,
                total_fees_collected: counters.total_fees_collected,
            })
        }
        QueryMsg::RecentTrades { limit } => query_recent_released(deps, limit),
    }
}

/// Historial público de operaciones cerradas con liberación al comprador.
/// Solo incluye trades `Released`: el precio es el que realmente se pagó.
fn query_recent_released(deps: Deps, limit: Option<u32>) -> StdResult<Binary> {
    let cap = clamp_limit(limit);
    let counters = load_counters(deps.storage)?;
    let mut trades = Vec::new();
    let mut id = counters.next_trade_id;
    let mut scanned = 0u32;
    while id > 0 && trades.len() < cap && scanned < 400 {
        if let Some(trade) = load_trade(deps.storage, id)? {
            if trade.status == TradeStatus::Released {
                trades.push(trade);
            }
        }
        id -= 1;
        scanned += 1;
    }
    to_json_binary(&TradesResponse { trades })
}

#[allow(clippy::too_many_arguments)]
fn exec_create_sell_ad(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    seller_enc_pubkey: String,
    min_take: Uint128,
    max_take: Uint128,
    fiat_currency: String,
    unit_price_minor: u64,
    payment_methods: Vec<String>,
    terms: String,
) -> Result<Response, EscrowError> {
    let cfg = load_config(deps.storage)?;
    ensure_not_paused(&cfg)?;

    let funded = must_pay_areesk(&info)?;
    let seller_enc_pubkey = normalize_enc_pubkey(&seller_enc_pubkey)?;
    let fiat_currency = normalize_fiat(&fiat_currency)?;
    if unit_price_minor == 0 {
        return Err(EscrowError::InvalidUnitPrice);
    }
    let payment_methods = normalize_methods(&payment_methods)?;
    let terms = normalize_terms(&terms)?;
    validate_ad_bounds(&cfg, min_take, max_take, funded, unit_price_minor)?;

    let mut quota = load_quota(deps.storage, &info.sender)?;
    if quota.open_ads >= cfg.max_open_ads_per_account {
        return Err(EscrowError::TooManyOpenAds);
    }
    quota.open_ads += 1;
    save_quota(deps.storage, &info.sender, &quota)?;

    let mut counters = load_counters(deps.storage)?;
    let id = counters
        .next_sell_ad_id
        .checked_add(1)
        .ok_or(EscrowError::Overflow)?;
    counters.next_sell_ad_id = id;
    counters.locked_in_ads = counters
        .locked_in_ads
        .checked_add(funded)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    let ad = SellAd {
        id,
        seller: info.sender.clone(),
        seller_enc_pubkey,
        available: funded,
        reserved: Uint128::zero(),
        min_take,
        max_take,
        fiat_currency: fiat_currency.clone(),
        unit_price_minor,
        payment_methods,
        terms,
        open: true,
        created_at: env.block.time.seconds(),
    };
    save_sell_ad(deps.storage, &ad)?;

    Ok(Response::new().add_event(
        Event::new("p2p_sell_ad_created")
            .add_attribute("ad_id", id.to_string())
            .add_attribute("seller", info.sender.as_str())
            .add_attribute("available", funded.to_string())
            .add_attribute("fiat_currency", fiat_currency)
            .add_attribute("unit_price_minor", unit_price_minor.to_string()),
    ))
}

#[allow(clippy::too_many_arguments)]
fn exec_update_sell_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
    seller_enc_pubkey: Option<String>,
    min_take: Option<Uint128>,
    max_take: Option<Uint128>,
    unit_price_minor: Option<u64>,
    payment_methods: Option<Vec<String>>,
    terms: Option<String>,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    let mut ad = load_sell_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.seller != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }

    if let Some(pk) = seller_enc_pubkey {
        ad.seller_enc_pubkey = normalize_enc_pubkey(&pk)?;
    }
    if let Some(min_t) = min_take {
        ad.min_take = min_t;
    }
    if let Some(max_t) = max_take {
        ad.max_take = max_t;
    }
    if let Some(price) = unit_price_minor {
        if price == 0 {
            return Err(EscrowError::InvalidUnitPrice);
        }
        ad.unit_price_minor = price;
    }
    if let Some(methods) = payment_methods {
        ad.payment_methods = normalize_methods(&methods)?;
    }
    if let Some(t) = terms {
        ad.terms = normalize_terms(&t)?;
    }

    validate_take_limits(&cfg, ad.min_take, ad.max_take, ad.unit_price_minor)?;
    save_sell_ad(deps.storage, &ad)?;

    Ok(Response::new().add_event(
        Event::new("p2p_sell_ad_updated")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("unit_price_minor", ad.unit_price_minor.to_string()),
    ))
}

fn exec_top_up_sell_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
) -> Result<Response, EscrowError> {
    let cfg = load_config(deps.storage)?;
    ensure_not_paused(&cfg)?;
    let added = must_pay_areesk(&info)?;

    let mut ad = load_sell_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.seller != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }

    ad.available = ad
        .available
        .checked_add(added)
        .map_err(|_| EscrowError::Overflow)?;
    save_sell_ad(deps.storage, &ad)?;

    let mut counters = load_counters(deps.storage)?;
    counters.locked_in_ads = counters
        .locked_in_ads
        .checked_add(added)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    Ok(Response::new().add_event(
        Event::new("p2p_sell_ad_topped_up")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("added", added.to_string())
            .add_attribute("available", ad.available.to_string()),
    ))
}

fn exec_withdraw_sell_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
    amount: Uint128,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    if amount.is_zero() {
        return Err(EscrowError::AmountOutOfBounds);
    }
    let mut ad = load_sell_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.seller != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if ad.available < amount {
        return Err(EscrowError::InsufficientAdLiquidity);
    }

    ad.available = ad
        .available
        .checked_sub(amount)
        .map_err(|_| EscrowError::InsufficientAdLiquidity)?;
    save_sell_ad(deps.storage, &ad)?;

    let mut counters = load_counters(deps.storage)?;
    counters.locked_in_ads = counters
        .locked_in_ads
        .checked_sub(amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    Ok(Response::new()
        .add_message(send_areesk(&ad.seller, amount))
        .add_event(
            Event::new("p2p_sell_ad_withdrawn")
                .add_attribute("ad_id", ad_id.to_string())
                .add_attribute("amount", amount.to_string())
                .add_attribute("available", ad.available.to_string()),
        ))
}

fn exec_close_sell_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut ad = load_sell_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.seller != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }

    let refund = ad.available;
    ad.available = Uint128::zero();
    ad.open = false;
    save_sell_ad(deps.storage, &ad)?;

    let mut quota = load_quota(deps.storage, &info.sender)?;
    quota.open_ads = quota.open_ads.saturating_sub(1);
    save_quota(deps.storage, &info.sender, &quota)?;

    let mut resp = Response::new();
    if !refund.is_zero() {
        let mut counters = load_counters(deps.storage)?;
        counters.locked_in_ads = counters
            .locked_in_ads
            .checked_sub(refund)
            .map_err(|_| EscrowError::Overflow)?;
        save_counters(deps.storage, &counters)?;
        resp = resp.add_message(send_areesk(&ad.seller, refund));
    }

    Ok(resp.add_event(
        Event::new("p2p_sell_ad_closed")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("refunded", refund.to_string()),
    ))
}

#[allow(clippy::too_many_arguments)]
fn exec_create_buy_ad(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    buyer_enc_pubkey: String,
    wanted: Uint128,
    min_take: Uint128,
    max_take: Uint128,
    fiat_currency: String,
    unit_price_minor: u64,
    payment_methods: Vec<String>,
    terms: String,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    ensure_not_paused(&cfg)?;

    let buyer_enc_pubkey = normalize_enc_pubkey(&buyer_enc_pubkey)?;
    let fiat_currency = normalize_fiat(&fiat_currency)?;
    if unit_price_minor == 0 {
        return Err(EscrowError::InvalidUnitPrice);
    }
    let payment_methods = normalize_methods(&payment_methods)?;
    let terms = normalize_terms(&terms)?;
    validate_ad_bounds(&cfg, min_take, max_take, wanted, unit_price_minor)?;

    let mut quota = load_quota(deps.storage, &info.sender)?;
    if quota.open_ads >= cfg.max_open_ads_per_account {
        return Err(EscrowError::TooManyOpenAds);
    }
    quota.open_ads += 1;
    save_quota(deps.storage, &info.sender, &quota)?;

    let mut counters = load_counters(deps.storage)?;
    let id = counters
        .next_buy_ad_id
        .checked_add(1)
        .ok_or(EscrowError::Overflow)?;
    counters.next_buy_ad_id = id;
    save_counters(deps.storage, &counters)?;

    let ad = BuyAd {
        id,
        buyer: info.sender.clone(),
        buyer_enc_pubkey,
        wanted,
        min_take,
        max_take,
        fiat_currency: fiat_currency.clone(),
        unit_price_minor,
        payment_methods,
        terms,
        open: true,
        created_at: env.block.time.seconds(),
    };
    save_buy_ad(deps.storage, &ad)?;

    Ok(Response::new().add_event(
        Event::new("p2p_buy_ad_created")
            .add_attribute("ad_id", id.to_string())
            .add_attribute("buyer", info.sender.as_str())
            .add_attribute("wanted", wanted.to_string())
            .add_attribute("fiat_currency", fiat_currency)
            .add_attribute("unit_price_minor", unit_price_minor.to_string()),
    ))
}

#[allow(clippy::too_many_arguments)]
fn exec_update_buy_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
    buyer_enc_pubkey: Option<String>,
    wanted: Option<Uint128>,
    min_take: Option<Uint128>,
    max_take: Option<Uint128>,
    unit_price_minor: Option<u64>,
    payment_methods: Option<Vec<String>>,
    terms: Option<String>,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    let mut ad = load_buy_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.buyer != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }

    if let Some(pk) = buyer_enc_pubkey {
        ad.buyer_enc_pubkey = normalize_enc_pubkey(&pk)?;
    }
    if let Some(w) = wanted {
        if w.is_zero() {
            return Err(EscrowError::AmountOutOfBounds);
        }
        ad.wanted = w;
    }
    if let Some(min_t) = min_take {
        ad.min_take = min_t;
    }
    if let Some(max_t) = max_take {
        ad.max_take = max_t;
    }
    if let Some(price) = unit_price_minor {
        if price == 0 {
            return Err(EscrowError::InvalidUnitPrice);
        }
        ad.unit_price_minor = price;
    }
    if let Some(methods) = payment_methods {
        ad.payment_methods = normalize_methods(&methods)?;
    }
    if let Some(t) = terms {
        ad.terms = normalize_terms(&t)?;
    }

    validate_take_limits(&cfg, ad.min_take, ad.max_take, ad.unit_price_minor)?;
    save_buy_ad(deps.storage, &ad)?;

    Ok(Response::new().add_event(
        Event::new("p2p_buy_ad_updated")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("wanted", ad.wanted.to_string())
            .add_attribute("unit_price_minor", ad.unit_price_minor.to_string()),
    ))
}

fn exec_close_buy_ad(
    deps: DepsMut,
    info: MessageInfo,
    ad_id: u64,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut ad = load_buy_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if ad.buyer != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }

    ad.wanted = Uint128::zero();
    ad.open = false;
    save_buy_ad(deps.storage, &ad)?;

    let mut quota = load_quota(deps.storage, &info.sender)?;
    quota.open_ads = quota.open_ads.saturating_sub(1);
    save_quota(deps.storage, &info.sender, &quota)?;

    Ok(Response::new()
        .add_event(Event::new("p2p_buy_ad_closed").add_attribute("ad_id", ad_id.to_string())))
}

fn exec_take_sell_ad(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    ad_id: u64,
    amount: Uint128,
    payment_method: String,
    buyer_enc_pubkey: String,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    ensure_not_paused(&cfg)?;

    let mut ad = load_sell_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }
    if ad.seller == info.sender {
        return Err(EscrowError::SelfTrade);
    }
    let method = normalize_single_method(&payment_method)?;
    if !ad.payment_methods.iter().any(|m| m == &method) {
        return Err(EscrowError::UnsupportedPaymentMethod);
    }
    let buyer_enc_pubkey = normalize_enc_pubkey(&buyer_enc_pubkey)?;

    validate_trade_amount(&cfg, amount, ad.min_take, ad.max_take, ad.available)?;
    let fiat_amount_minor = compute_fiat_minor(amount, ad.unit_price_minor)?;

    let mut buyer_quota = load_quota(deps.storage, &info.sender)?;
    if buyer_quota.open_buyer_trades >= cfg.max_open_trades_per_buyer {
        return Err(EscrowError::TooManyOpenTrades);
    }
    buyer_quota.open_buyer_trades += 1;
    save_quota(deps.storage, &info.sender, &buyer_quota)?;

    ad.available = ad
        .available
        .checked_sub(amount)
        .map_err(|_| EscrowError::InsufficientAdLiquidity)?;
    ad.reserved = ad
        .reserved
        .checked_add(amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_sell_ad(deps.storage, &ad)?;

    let mut counters = load_counters(deps.storage)?;
    let trade_id = counters
        .next_trade_id
        .checked_add(1)
        .ok_or(EscrowError::Overflow)?;
    counters.next_trade_id = trade_id;
    counters.open_trades += 1;
    counters.locked_in_ads = counters
        .locked_in_ads
        .checked_sub(amount)
        .map_err(|_| EscrowError::Overflow)?;
    counters.locked_in_trades = counters
        .locked_in_trades
        .checked_add(amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    let now = env.block.time.seconds();
    let pay_deadline = now
        .checked_add(cfg.payment_window_secs)
        .ok_or(EscrowError::Overflow)?;
    let trade = Trade {
        id: trade_id,
        ad_kind: AdKind::SellAd,
        ad_id,
        seller: ad.seller.clone(),
        buyer: info.sender.clone(),
        seller_enc_pubkey: ad.seller_enc_pubkey,
        buyer_enc_pubkey,
        amount,
        fee: cfg.fixed_fee,
        fiat_currency: ad.fiat_currency,
        unit_price_minor: ad.unit_price_minor,
        fiat_amount_minor,
        payment_method: method,
        status: TradeStatus::Funded,
        created_at: now,
        pay_deadline,
        paid_at: None,
        closed_at: None,
        payment_ref: None,
        dispute_reason: None,
    };
    save_trade(deps.storage, &trade)?;

    Ok(Response::new().add_event(
        Event::new("p2p_trade_funded")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("ad_kind", "sell_ad")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("seller", trade.seller.as_str())
            .add_attribute("buyer", trade.buyer.as_str())
            .add_attribute("amount", amount.to_string())
            .add_attribute("fee", trade.fee.to_string())
            .add_attribute("pay_deadline", pay_deadline.to_string()),
    ))
}

fn exec_take_buy_ad(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    ad_id: u64,
    payment_method: String,
    seller_enc_pubkey: String,
) -> Result<Response, EscrowError> {
    let cfg = load_config(deps.storage)?;
    ensure_not_paused(&cfg)?;

    let amount = must_pay_areesk(&info)?;
    let mut ad = load_buy_ad(deps.storage, ad_id)?.ok_or(EscrowError::AdNotFound)?;
    if !ad.open {
        return Err(EscrowError::AdClosed);
    }
    if ad.buyer == info.sender {
        return Err(EscrowError::SelfTrade);
    }
    let method = normalize_single_method(&payment_method)?;
    if !ad.payment_methods.iter().any(|m| m == &method) {
        return Err(EscrowError::UnsupportedPaymentMethod);
    }
    let seller_enc_pubkey = normalize_enc_pubkey(&seller_enc_pubkey)?;

    validate_trade_amount(&cfg, amount, ad.min_take, ad.max_take, ad.wanted)?;
    let fiat_amount_minor = compute_fiat_minor(amount, ad.unit_price_minor)?;

    let mut buyer_quota = load_quota(deps.storage, &ad.buyer)?;
    if buyer_quota.open_buyer_trades >= cfg.max_open_trades_per_buyer {
        return Err(EscrowError::TooManyOpenTrades);
    }
    buyer_quota.open_buyer_trades += 1;
    save_quota(deps.storage, &ad.buyer, &buyer_quota)?;

    ad.wanted = ad
        .wanted
        .checked_sub(amount)
        .map_err(|_| EscrowError::InsufficientAdLiquidity)?;
    save_buy_ad(deps.storage, &ad)?;

    let mut counters = load_counters(deps.storage)?;
    let trade_id = counters
        .next_trade_id
        .checked_add(1)
        .ok_or(EscrowError::Overflow)?;
    counters.next_trade_id = trade_id;
    counters.open_trades += 1;
    counters.locked_in_trades = counters
        .locked_in_trades
        .checked_add(amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    let now = env.block.time.seconds();
    let pay_deadline = now
        .checked_add(cfg.payment_window_secs)
        .ok_or(EscrowError::Overflow)?;
    let trade = Trade {
        id: trade_id,
        ad_kind: AdKind::BuyAd,
        ad_id,
        seller: info.sender.clone(),
        buyer: ad.buyer.clone(),
        seller_enc_pubkey,
        buyer_enc_pubkey: ad.buyer_enc_pubkey,
        amount,
        fee: cfg.fixed_fee,
        fiat_currency: ad.fiat_currency,
        unit_price_minor: ad.unit_price_minor,
        fiat_amount_minor,
        payment_method: method,
        status: TradeStatus::Funded,
        created_at: now,
        pay_deadline,
        paid_at: None,
        closed_at: None,
        payment_ref: None,
        dispute_reason: None,
    };
    save_trade(deps.storage, &trade)?;

    Ok(Response::new().add_event(
        Event::new("p2p_trade_funded")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("ad_kind", "buy_ad")
            .add_attribute("ad_id", ad_id.to_string())
            .add_attribute("seller", trade.seller.as_str())
            .add_attribute("buyer", trade.buyer.as_str())
            .add_attribute("amount", amount.to_string())
            .add_attribute("fee", trade.fee.to_string())
            .add_attribute("pay_deadline", pay_deadline.to_string()),
    ))
}

fn exec_cancel_trade(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    if trade.status != TradeStatus::Funded {
        return Err(EscrowError::InvalidTradeStatus);
    }
    if trade.buyer != info.sender {
        return Err(EscrowError::Unauthorized);
    }

    let resp = return_trade_to_seller_or_ad(
        deps,
        &mut trade,
        TradeStatus::Cancelled,
        env.block.time.seconds(),
    )?;

    Ok(resp.add_event(
        Event::new("p2p_trade_cancelled")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("buyer", info.sender.as_str())
            .add_attribute("amount", trade.amount.to_string()),
    ))
}

fn exec_mark_paid(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
    payment_ref: Option<String>,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    if trade.status != TradeStatus::Funded {
        return Err(EscrowError::InvalidTradeStatus);
    }
    if trade.buyer != info.sender {
        return Err(EscrowError::Unauthorized);
    }
    let now = env.block.time.seconds();
    if now > trade.pay_deadline {
        return Err(EscrowError::PaymentWindowExpired);
    }
    let clean_ref = match payment_ref {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.len() > MAX_NOTE_LEN {
                return Err(EscrowError::NoteTooLong);
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };

    trade.status = TradeStatus::Paid;
    trade.paid_at = Some(now);
    trade.payment_ref = clean_ref;
    save_trade(deps.storage, &trade)?;

    Ok(Response::new().add_event(
        Event::new("p2p_trade_paid")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("buyer", trade.buyer.as_str())
            .add_attribute("paid_at", now.to_string()),
    ))
}

fn exec_release(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    // El REESK sale de custodia solo después de que el comprador marcó el pago
    // y el vendedor confirma que lo recibió.
    if trade.status != TradeStatus::Paid {
        return Err(EscrowError::InvalidTradeStatus);
    }
    if trade.seller != info.sender {
        return Err(EscrowError::Unauthorized);
    }

    let fee = core::cmp::min(trade.fee, trade.amount);
    let buyer_payout = trade
        .amount
        .checked_sub(fee)
        .map_err(|_| EscrowError::Overflow)?;

    release_sell_ad_reservation(deps.storage, &trade)?;
    decrement_buyer_open_trades(deps.storage, &trade.buyer)?;

    let mut counters = load_counters(deps.storage)?;
    counters.open_trades = counters.open_trades.saturating_sub(1);
    counters.locked_in_trades = counters
        .locked_in_trades
        .checked_sub(trade.amount)
        .map_err(|_| EscrowError::Overflow)?;
    counters.total_fees_collected = counters
        .total_fees_collected
        .checked_add(fee)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    let mut seller_stats = load_stats(deps.storage, &trade.seller)?;
    seller_stats.completed_trades += 1;
    seller_stats.volume_areesk = seller_stats
        .volume_areesk
        .checked_add(trade.amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_stats(deps.storage, &trade.seller, &seller_stats)?;

    let mut buyer_stats = load_stats(deps.storage, &trade.buyer)?;
    buyer_stats.completed_trades += 1;
    buyer_stats.volume_areesk = buyer_stats
        .volume_areesk
        .checked_add(trade.amount)
        .map_err(|_| EscrowError::Overflow)?;
    save_stats(deps.storage, &trade.buyer, &buyer_stats)?;

    trade.status = TradeStatus::Released;
    trade.closed_at = Some(env.block.time.seconds());
    save_trade(deps.storage, &trade)?;

    let mut resp = Response::new();
    if !buyer_payout.is_zero() {
        resp = resp.add_message(send_areesk(&trade.buyer, buyer_payout));
    }
    if !fee.is_zero() {
        resp = resp.add_message(send_areesk(&cfg.treasury, fee));
    }

    Ok(resp.add_event(
        Event::new("p2p_trade_released")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("buyer", trade.buyer.as_str())
            .add_attribute("seller", trade.seller.as_str())
            .add_attribute("buyer_payout", buyer_payout.to_string())
            .add_attribute("fee", fee.to_string()),
    ))
}

fn exec_expire(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    // Un trade en `Paid` NUNCA expira: si el comprador marcó pago, solo sale por `Release` o `OpenDispute`.
    if trade.status != TradeStatus::Funded {
        return Err(EscrowError::InvalidTradeStatus);
    }
    let now = env.block.time.seconds();
    if now <= trade.pay_deadline {
        return Err(EscrowError::NotExpiredYet);
    }

    let mut buyer_stats = load_stats(deps.storage, &trade.buyer)?;
    buyer_stats.expired_as_buyer += 1;
    save_stats(deps.storage, &trade.buyer, &buyer_stats)?;

    let resp = return_trade_to_seller_or_ad(deps, &mut trade, TradeStatus::Refunded, now)?;

    Ok(resp.add_event(
        Event::new("p2p_trade_expired")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("triggered_by", info.sender.as_str())
            .add_attribute("amount", trade.amount.to_string()),
    ))
}

fn exec_open_dispute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
    reason: Option<String>,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let cfg = load_config(deps.storage)?;
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    if trade.status != TradeStatus::Paid {
        return Err(EscrowError::InvalidTradeStatus);
    }
    if info.sender != trade.buyer && info.sender != trade.seller {
        return Err(EscrowError::Unauthorized);
    }
    let paid_at = trade.paid_at.unwrap_or(trade.created_at);
    let now = env.block.time.seconds();
    let unlock_at = paid_at
        .checked_add(cfg.dispute_after_secs)
        .ok_or(EscrowError::Overflow)?;
    if now < unlock_at {
        return Err(EscrowError::DisputeCooldownActive);
    }

    let clean_reason = match reason {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.len() > MAX_NOTE_LEN {
                return Err(EscrowError::NoteTooLong);
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };

    trade.status = TradeStatus::Disputed;
    trade.dispute_reason = clean_reason;
    save_trade(deps.storage, &trade)?;

    Ok(Response::new().add_event(
        Event::new("p2p_dispute_opened")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("opened_by", info.sender.as_str()),
    ))
}

fn exec_resolve_dispute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    trade_id: u64,
    buyer_bps: u16,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    if buyer_bps > BPS_DENOMINATOR {
        return Err(EscrowError::InvalidBuyerBps);
    }
    let cfg = load_config(deps.storage)?;
    if info.sender != cfg.arbiter {
        return Err(EscrowError::Unauthorized);
    }
    let mut trade = load_trade(deps.storage, trade_id)?.ok_or(EscrowError::TradeNotFound)?;
    if trade.status != TradeStatus::Disputed {
        return Err(EscrowError::InvalidTradeStatus);
    }

    let buyer_gross_256 = Uint256::from(trade.amount)
        .checked_mul(Uint256::from(buyer_bps))
        .map_err(|_| EscrowError::Overflow)?
        .checked_div(Uint256::from(BPS_DENOMINATOR))
        .map_err(|_| EscrowError::Overflow)?;
    let buyer_gross = Uint128::try_from(buyer_gross_256).map_err(|_| EscrowError::Overflow)?;
    let seller_amount = trade
        .amount
        .checked_sub(buyer_gross)
        .map_err(|_| EscrowError::Overflow)?;
    let fee = if buyer_gross.is_zero() {
        Uint128::zero()
    } else {
        core::cmp::min(trade.fee, buyer_gross)
    };
    let buyer_payout = buyer_gross
        .checked_sub(fee)
        .map_err(|_| EscrowError::Overflow)?;

    release_sell_ad_reservation(deps.storage, &trade)?;
    decrement_buyer_open_trades(deps.storage, &trade.buyer)?;

    let mut counters = load_counters(deps.storage)?;
    counters.open_trades = counters.open_trades.saturating_sub(1);
    counters.locked_in_trades = counters
        .locked_in_trades
        .checked_sub(trade.amount)
        .map_err(|_| EscrowError::Overflow)?;
    counters.total_fees_collected = counters
        .total_fees_collected
        .checked_add(fee)
        .map_err(|_| EscrowError::Overflow)?;
    save_counters(deps.storage, &counters)?;

    let mut seller_stats = load_stats(deps.storage, &trade.seller)?;
    seller_stats.disputed_trades += 1;
    if !buyer_gross.is_zero() {
        seller_stats.completed_trades += 1;
        seller_stats.volume_areesk = seller_stats
            .volume_areesk
            .checked_add(buyer_gross)
            .map_err(|_| EscrowError::Overflow)?;
    }
    save_stats(deps.storage, &trade.seller, &seller_stats)?;

    let mut buyer_stats = load_stats(deps.storage, &trade.buyer)?;
    buyer_stats.disputed_trades += 1;
    if !buyer_gross.is_zero() {
        buyer_stats.completed_trades += 1;
        buyer_stats.volume_areesk = buyer_stats
            .volume_areesk
            .checked_add(buyer_gross)
            .map_err(|_| EscrowError::Overflow)?;
    }
    save_stats(deps.storage, &trade.buyer, &buyer_stats)?;

    trade.status = if buyer_gross.is_zero() {
        TradeStatus::Refunded
    } else {
        TradeStatus::Released
    };
    trade.closed_at = Some(env.block.time.seconds());
    save_trade(deps.storage, &trade)?;

    let mut resp = Response::new();
    if !seller_amount.is_zero() {
        resp = resp.add_message(send_areesk(&trade.seller, seller_amount));
    }
    if !buyer_payout.is_zero() {
        resp = resp.add_message(send_areesk(&trade.buyer, buyer_payout));
    }
    if !fee.is_zero() {
        resp = resp.add_message(send_areesk(&cfg.treasury, fee));
    }

    Ok(resp.add_event(
        Event::new("p2p_dispute_resolved")
            .add_attribute("trade_id", trade_id.to_string())
            .add_attribute("arbiter", info.sender.as_str())
            .add_attribute("buyer_bps", buyer_bps.to_string())
            .add_attribute("buyer_payout", buyer_payout.to_string())
            .add_attribute("seller_amount", seller_amount.to_string())
            .add_attribute("fee", fee.to_string()),
    ))
}

#[allow(clippy::too_many_arguments)]
fn exec_update_config(
    deps: DepsMut,
    info: MessageInfo,
    arbiter: Option<String>,
    arbiter_enc_pubkey: Option<String>,
    treasury: Option<String>,
    fixed_fee: Option<Uint128>,
    min_trade: Option<Uint128>,
    max_trade: Option<Uint128>,
    payment_window_secs: Option<u64>,
    dispute_after_secs: Option<u64>,
    max_open_trades_per_buyer: Option<u32>,
    max_open_ads_per_account: Option<u32>,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut cfg = load_config(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(EscrowError::Unauthorized);
    }
    if let Some(a) = arbiter {
        cfg.arbiter = deps.api.addr_validate(&a)?;
    }
    if let Some(pk) = arbiter_enc_pubkey {
        cfg.arbiter_enc_pubkey = normalize_enc_pubkey(&pk)?;
    }
    if let Some(t) = treasury {
        cfg.treasury = deps.api.addr_validate(&t)?;
    }
    if let Some(f) = fixed_fee {
        cfg.fixed_fee = f;
    }
    if let Some(min_t) = min_trade {
        cfg.min_trade = min_t;
    }
    if let Some(max_t) = max_trade {
        cfg.max_trade = max_t;
    }
    if let Some(pw) = payment_window_secs {
        cfg.payment_window_secs = pw;
    }
    if let Some(da) = dispute_after_secs {
        cfg.dispute_after_secs = da;
    }
    if let Some(mot) = max_open_trades_per_buyer {
        cfg.max_open_trades_per_buyer = mot;
    }
    if let Some(moa) = max_open_ads_per_account {
        cfg.max_open_ads_per_account = moa;
    }
    validate_config(&cfg)?;
    save_config(deps.storage, &cfg)?;

    Ok(Response::new().add_event(
        Event::new("p2p_config_updated")
            .add_attribute("fixed_fee", cfg.fixed_fee.to_string())
            .add_attribute("min_trade", cfg.min_trade.to_string())
            .add_attribute("max_trade", cfg.max_trade.to_string()),
    ))
}

fn exec_set_paused(deps: DepsMut, info: MessageInfo, paused: bool) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut cfg = load_config(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(EscrowError::Unauthorized);
    }
    cfg.paused = paused;
    save_config(deps.storage, &cfg)?;
    Ok(Response::new().add_event(
        Event::new(if paused { "p2p_paused" } else { "p2p_unpaused" })
            .add_attribute("by", info.sender.as_str()),
    ))
}

fn exec_propose_admin(
    deps: DepsMut,
    info: MessageInfo,
    new_admin: String,
) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut cfg = load_config(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(EscrowError::Unauthorized);
    }
    let candidate = deps.api.addr_validate(&new_admin)?;
    cfg.pending_admin = Some(candidate.clone());
    save_config(deps.storage, &cfg)?;
    Ok(Response::new()
        .add_event(Event::new("p2p_admin_proposed").add_attribute("candidate", candidate.as_str())))
}

fn exec_accept_admin(deps: DepsMut, info: MessageInfo) -> Result<Response, EscrowError> {
    must_be_nonpayable(&info)?;
    let mut cfg = load_config(deps.storage)?;
    if cfg.pending_admin.as_ref() != Some(&info.sender) {
        return Err(EscrowError::Unauthorized);
    }
    cfg.admin = info.sender.clone();
    cfg.pending_admin = None;
    save_config(deps.storage, &cfg)?;
    Ok(Response::new()
        .add_event(Event::new("p2p_admin_accepted").add_attribute("admin", cfg.admin.as_str())))
}

fn query_sell_ads(
    deps: Deps,
    fiat_currency: Option<String>,
    payment_method: Option<String>,
    seller: Option<String>,
    include_closed: bool,
    start_after: Option<u64>,
    limit: Option<u32>,
) -> StdResult<Binary> {
    let cap = clamp_limit(limit);
    let fiat_filter = fiat_currency.map(|f| f.trim().to_ascii_uppercase());
    let method_filter = payment_method.map(|m| m.trim().to_ascii_lowercase());
    let seller_addr = match seller {
        Some(raw) => Some(deps.api.addr_validate(&raw)?),
        None => None,
    };

    let seller_pref;
    let prefix: &[u8] = if let Some(addr) = &seller_addr {
        seller_pref = seller_sell_ad_prefix(addr);
        &seller_pref
    } else if include_closed {
        all_sell_ad_prefix()
    } else {
        open_sell_ad_prefix()
    };

    let mut out = Vec::new();
    for item in scan_ids_desc(deps.storage, prefix, start_after) {
        let (ad_id, _) = item?;
        let Some(ad) = load_sell_ad(deps.storage, ad_id)? else {
            continue;
        };
        if !include_closed && !ad.open {
            continue;
        }
        // En el libro general solo mostramos anuncios que se pueden tomar ahora mismo.
        if seller_addr.is_none() && !include_closed && ad.available < ad.min_take {
            continue;
        }
        if let Some(fiat) = &fiat_filter {
            if &ad.fiat_currency != fiat {
                continue;
            }
        }
        if let Some(method) = &method_filter {
            if !ad.payment_methods.iter().any(|m| m == method) {
                continue;
            }
        }
        let seller_stats = load_stats(deps.storage, &ad.seller)?;
        out.push(SellAdView { ad, seller_stats });
        if out.len() >= cap {
            break;
        }
    }
    to_json_binary(&SellAdsResponse { ads: out })
}

fn query_buy_ads(
    deps: Deps,
    fiat_currency: Option<String>,
    payment_method: Option<String>,
    buyer: Option<String>,
    include_closed: bool,
    start_after: Option<u64>,
    limit: Option<u32>,
) -> StdResult<Binary> {
    let cap = clamp_limit(limit);
    let fiat_filter = fiat_currency.map(|f| f.trim().to_ascii_uppercase());
    let method_filter = payment_method.map(|m| m.trim().to_ascii_lowercase());
    let buyer_addr = match buyer {
        Some(raw) => Some(deps.api.addr_validate(&raw)?),
        None => None,
    };

    let buyer_pref;
    let prefix: &[u8] = if let Some(addr) = &buyer_addr {
        buyer_pref = buyer_buy_ad_prefix(addr);
        &buyer_pref
    } else if include_closed {
        all_buy_ad_prefix()
    } else {
        open_buy_ad_prefix()
    };

    let mut out = Vec::new();
    for item in scan_ids_desc(deps.storage, prefix, start_after) {
        let (ad_id, _) = item?;
        let Some(ad) = load_buy_ad(deps.storage, ad_id)? else {
            continue;
        };
        if !include_closed && !ad.open {
            continue;
        }
        if buyer_addr.is_none() && !include_closed && ad.wanted < ad.min_take {
            continue;
        }
        if let Some(fiat) = &fiat_filter {
            if &ad.fiat_currency != fiat {
                continue;
            }
        }
        if let Some(method) = &method_filter {
            if !ad.payment_methods.iter().any(|m| m == method) {
                continue;
            }
        }
        let buyer_stats = load_stats(deps.storage, &ad.buyer)?;
        out.push(BuyAdView { ad, buyer_stats });
        if out.len() >= cap {
            break;
        }
    }
    to_json_binary(&BuyAdsResponse { ads: out })
}

fn query_trades_by_account(
    deps: Deps,
    account: String,
    role: TradeRoleFilter,
    include_closed: bool,
    start_after: Option<u64>,
    limit: Option<u32>,
) -> StdResult<Binary> {
    let addr = deps.api.addr_validate(&account)?;
    let cap = clamp_limit(limit);
    let prefix = account_trade_prefix(&addr);

    let mut out = Vec::new();
    for item in scan_ids_desc(deps.storage, &prefix, start_after) {
        let (trade_id, role_bytes) = item?;
        let role_byte = role_bytes.first().copied().unwrap_or(0);
        match role {
            TradeRoleFilter::Any => {}
            TradeRoleFilter::Seller if role_byte != ROLE_SELLER => continue,
            TradeRoleFilter::Buyer if role_byte != ROLE_BUYER => continue,
            _ => {}
        }
        let Some(trade) = load_trade(deps.storage, trade_id)? else {
            continue;
        };
        if !include_closed && !trade.status.is_open() {
            continue;
        }
        out.push(trade);
        if out.len() >= cap {
            break;
        }
    }
    to_json_binary(&TradesResponse { trades: out })
}

fn return_trade_to_seller_or_ad(
    deps: DepsMut,
    trade: &mut Trade,
    final_status: TradeStatus,
    closed_at: u64,
) -> Result<Response, EscrowError> {
    decrement_buyer_open_trades(deps.storage, &trade.buyer)?;

    let mut counters = load_counters(deps.storage)?;
    counters.open_trades = counters.open_trades.saturating_sub(1);
    counters.locked_in_trades = counters
        .locked_in_trades
        .checked_sub(trade.amount)
        .map_err(|_| EscrowError::Overflow)?;

    let mut resp = Response::new();
    match trade.ad_kind {
        AdKind::SellAd => {
            let mut ad = load_sell_ad(deps.storage, trade.ad_id)?.ok_or(EscrowError::AdNotFound)?;
            ad.reserved = ad
                .reserved
                .checked_sub(trade.amount)
                .map_err(|_| EscrowError::Overflow)?;
            if ad.open {
                ad.available = ad
                    .available
                    .checked_add(trade.amount)
                    .map_err(|_| EscrowError::Overflow)?;
                counters.locked_in_ads = counters
                    .locked_in_ads
                    .checked_add(trade.amount)
                    .map_err(|_| EscrowError::Overflow)?;
            } else {
                resp = resp.add_message(send_areesk(&trade.seller, trade.amount));
            }
            save_sell_ad(deps.storage, &ad)?;
        }
        AdKind::BuyAd => {
            if let Some(mut ad) = load_buy_ad(deps.storage, trade.ad_id)? {
                if ad.open {
                    ad.wanted = ad
                        .wanted
                        .checked_add(trade.amount)
                        .map_err(|_| EscrowError::Overflow)?;
                    save_buy_ad(deps.storage, &ad)?;
                }
            }
            resp = resp.add_message(send_areesk(&trade.seller, trade.amount));
        }
    }

    save_counters(deps.storage, &counters)?;
    trade.status = final_status;
    trade.closed_at = Some(closed_at);
    save_trade(deps.storage, trade)?;
    Ok(resp)
}

fn release_sell_ad_reservation(
    storage: &mut dyn cosmwasm_std::Storage,
    trade: &Trade,
) -> Result<(), EscrowError> {
    if trade.ad_kind == AdKind::SellAd {
        let mut ad = load_sell_ad(storage, trade.ad_id)?.ok_or(EscrowError::AdNotFound)?;
        ad.reserved = ad
            .reserved
            .checked_sub(trade.amount)
            .map_err(|_| EscrowError::Overflow)?;
        save_sell_ad(storage, &ad)?;
    }
    Ok(())
}

fn decrement_buyer_open_trades(
    storage: &mut dyn cosmwasm_std::Storage,
    buyer: &Addr,
) -> Result<(), EscrowError> {
    let mut quota = load_quota(storage, buyer)?;
    quota.open_buyer_trades = quota.open_buyer_trades.saturating_sub(1);
    save_quota(storage, buyer, &quota)?;
    Ok(())
}

fn send_areesk(to: &Addr, amount: Uint128) -> BankMsg {
    BankMsg::Send {
        to_address: to.to_string(),
        amount: vec![Coin::new(amount.u128(), NATIVE_DENOM)],
    }
}

fn ensure_not_paused(cfg: &Config) -> Result<(), EscrowError> {
    if cfg.paused {
        Err(EscrowError::Paused)
    } else {
        Ok(())
    }
}

fn must_pay_areesk(info: &MessageInfo) -> Result<Uint128, EscrowError> {
    if info.funds.len() != 1 {
        return Err(EscrowError::InvalidFunds);
    }
    let coin = &info.funds[0];
    if coin.denom != NATIVE_DENOM || coin.amount.is_zero() {
        return Err(EscrowError::InvalidFunds);
    }
    Uint128::try_from(coin.amount).map_err(|_| EscrowError::Overflow)
}

fn must_be_nonpayable(info: &MessageInfo) -> Result<(), EscrowError> {
    if !info.funds.is_empty() {
        return Err(EscrowError::InvalidFunds);
    }
    Ok(())
}

fn validate_config(cfg: &Config) -> Result<(), EscrowError> {
    if cfg.min_trade.is_zero() || cfg.max_trade < cfg.min_trade {
        return Err(EscrowError::InvalidConfig("invalid trade limits"));
    }
    if !cfg.fixed_fee.is_zero() && cfg.min_trade <= cfg.fixed_fee {
        return Err(EscrowError::InvalidConfig(
            "min_trade must be strictly greater than fixed_fee",
        ));
    }
    if !(MIN_PAYMENT_WINDOW_SECS..=MAX_PAYMENT_WINDOW_SECS).contains(&cfg.payment_window_secs) {
        return Err(EscrowError::InvalidConfig(
            "payment_window_secs out of [60, 86400]",
        ));
    }
    if cfg.dispute_after_secs > MAX_DISPUTE_AFTER_SECS {
        return Err(EscrowError::InvalidConfig(
            "dispute_after_secs exceeds 86400",
        ));
    }
    if cfg.max_open_trades_per_buyer == 0 || cfg.max_open_trades_per_buyer > 100 {
        return Err(EscrowError::InvalidConfig(
            "max_open_trades_per_buyer out of [1, 100]",
        ));
    }
    if cfg.max_open_ads_per_account == 0 || cfg.max_open_ads_per_account > 50 {
        return Err(EscrowError::InvalidConfig(
            "max_open_ads_per_account out of [1, 50]",
        ));
    }
    Ok(())
}

fn validate_ad_bounds(
    cfg: &Config,
    min_take: Uint128,
    max_take: Uint128,
    total_liquidity: Uint128,
    unit_price_minor: u64,
) -> Result<(), EscrowError> {
    validate_take_limits(cfg, min_take, max_take, unit_price_minor)?;
    if total_liquidity < min_take {
        return Err(EscrowError::AmountOutOfBounds);
    }
    Ok(())
}

fn validate_take_limits(
    cfg: &Config,
    min_take: Uint128,
    max_take: Uint128,
    unit_price_minor: u64,
) -> Result<(), EscrowError> {
    if min_take < cfg.min_trade || max_take > cfg.max_trade || min_take > max_take {
        return Err(EscrowError::AmountOutOfBounds);
    }
    if !cfg.fixed_fee.is_zero() && min_take <= cfg.fixed_fee {
        return Err(EscrowError::AmountDoesNotCoverFee);
    }
    compute_fiat_minor(min_take, unit_price_minor)?;
    Ok(())
}

fn validate_trade_amount(
    cfg: &Config,
    amount: Uint128,
    min_take: Uint128,
    max_take: Uint128,
    available: Uint128,
) -> Result<(), EscrowError> {
    if amount > available {
        return Err(EscrowError::InsufficientAdLiquidity);
    }
    if amount < min_take || amount > max_take || amount < cfg.min_trade || amount > cfg.max_trade {
        return Err(EscrowError::AmountOutOfBounds);
    }
    if !cfg.fixed_fee.is_zero() && amount <= cfg.fixed_fee {
        return Err(EscrowError::AmountDoesNotCoverFee);
    }
    Ok(())
}

pub fn compute_fiat_minor(amount_areesk: Uint128, unit_price_minor: u64) -> Result<Uint128, EscrowError> {
    let fiat_256 = Uint256::from(amount_areesk)
        .checked_mul(Uint256::from(unit_price_minor))
        .map_err(|_| EscrowError::Overflow)?
        .checked_div(Uint256::from(AREESK_SCALE))
        .map_err(|_| EscrowError::Overflow)?;
    let fiat = Uint128::try_from(fiat_256).map_err(|_| EscrowError::Overflow)?;
    if fiat.is_zero() {
        return Err(EscrowError::ZeroFiatValue);
    }
    Ok(fiat)
}

fn normalize_enc_pubkey(raw: &str) -> Result<String, EscrowError> {
    let clean = raw.trim().strip_prefix("0x").unwrap_or(raw.trim());
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EscrowError::InvalidEncPubkey);
    }
    Ok(clean.to_ascii_lowercase())
}

fn normalize_fiat(raw: &str) -> Result<String, EscrowError> {
    let clean = raw.trim().to_ascii_uppercase();
    if !(3..=5).contains(&clean.len()) || !clean.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(EscrowError::InvalidFiatCurrency);
    }
    Ok(clean)
}

fn normalize_single_method(raw: &str) -> Result<String, EscrowError> {
    let clean = raw.trim().to_ascii_lowercase();
    if !(2..=24).contains(&clean.len())
        || !clean
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(EscrowError::InvalidPaymentMethods);
    }
    Ok(clean)
}

fn normalize_methods(raw: &[String]) -> Result<Vec<String>, EscrowError> {
    if raw.is_empty() || raw.len() > MAX_METHODS {
        return Err(EscrowError::InvalidPaymentMethods);
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let slug = normalize_single_method(item)?;
        if !out.contains(&slug) {
            out.push(slug);
        }
    }
    Ok(out)
}

fn normalize_terms(raw: &str) -> Result<String, EscrowError> {
    let clean = raw.trim().to_string();
    if clean.len() > MAX_TERMS_LEN {
        return Err(EscrowError::TermsTooLong);
    }
    Ok(clean)
}

fn clamp_limit(limit: Option<u32>) -> usize {
    limit
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT) as usize
}
