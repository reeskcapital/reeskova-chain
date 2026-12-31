use cosmwasm_std::{
    from_json, to_json_binary, to_json_vec, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env,
    Event, MessageInfo, Order, Response, StdError, StdResult, Storage, Uint128, Uint256,
};
use serde::{de::DeserializeOwned, Serialize};
use thiserror::Error;

use crate::msg::*;

pub const NATIVE_DENOM: &str = "areesk";
pub const AREESK_SCALE: u128 = 1_000_000_000_000_000_000;
/// Tolerancia entre el reloj de RSC Chain y el de la red de pago.
pub const CLOCK_SKEW_SECS: u64 = 30;
/// Con el contrato en pausa, el reembolso público se posterga como máximo este tiempo.
pub const PAUSE_HOLD_SECS: u64 = 7 * 86_400;

const MAX_ASSETS: usize = 32;
const MAX_PAGE: u32 = 30;
const MAX_SCAN: usize = 200;
const MARK: &[u8] = &[1];

const K_CONFIG: &[u8] = b"cfg";
const K_STATS: &[u8] = b"st";
const K_ASSETS: &[u8] = b"as";

#[derive(Error, Debug, PartialEq)]
pub enum AutoError {
    #[error("{0}")]
    Std(String),
    #[error("{0}")]
    Msg(&'static str),
}

impl From<StdError> for AutoError {
    fn from(e: StdError) -> Self {
        AutoError::Std(e.to_string())
    }
}
impl From<cosmwasm_std::OverflowError> for AutoError {
    fn from(_: cosmwasm_std::OverflowError) -> Self {
        AutoError::Msg("overflow")
    }
}

type R<T> = Result<T, AutoError>;

fn ensure(ok: bool, msg: &'static str) -> R<()> {
    if ok {
        Ok(())
    } else {
        Err(AutoError::Msg(msg))
    }
}

// ---------- almacenamiento ----------

fn key(prefix: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut k = prefix.as_bytes().to_vec();
    for p in parts {
        k.push(b'/');
        k.extend_from_slice(p);
    }
    k
}

fn id_key(prefix: &str, id: u64) -> Vec<u8> {
    key(prefix, &[&id.to_be_bytes()])
}

fn acct_prefix(prefix: &str, who: &Addr) -> Vec<u8> {
    let mut k = key(prefix, &[who.as_bytes()]);
    k.push(b'/');
    k
}

fn acct_id_key(prefix: &str, who: &Addr, id: u64) -> Vec<u8> {
    let mut k = acct_prefix(prefix, who);
    k.extend_from_slice(&id.to_be_bytes());
    k
}

fn read<T: DeserializeOwned>(s: &dyn Storage, k: &[u8]) -> StdResult<Option<T>> {
    match s.get(k) {
        Some(b) => Ok(Some(from_json(b)?)),
        None => Ok(None),
    }
}

fn read_or<T: DeserializeOwned + Default>(s: &dyn Storage, k: &[u8]) -> StdResult<T> {
    Ok(read(s, k)?.unwrap_or_default())
}

fn write<T: Serialize>(s: &mut dyn Storage, k: &[u8], v: &T) -> StdResult<()> {
    s.set(k, &to_json_vec(v)?);
    Ok(())
}

fn load_config(s: &dyn Storage) -> StdResult<Config> {
    read(s, K_CONFIG)?.ok_or_else(|| StdError::msg("not initialized"))
}

fn load_offer(s: &dyn Storage, id: u64) -> R<Offer> {
    read(s, &id_key("o", id))?.ok_or(AutoError::Msg("offer not found"))
}

fn load_trade(s: &dyn Storage, id: u64) -> R<Trade> {
    read(s, &id_key("t", id))?.ok_or(AutoError::Msg("trade not found"))
}

fn save_offer(s: &mut dyn Storage, o: &Offer) -> StdResult<()> {
    write(s, &id_key("o", o.id), o)?;
    let live = id_key("ol", o.id);
    let mine = acct_id_key("os", &o.seller, o.id);
    if o.open {
        s.set(&live, MARK);
        s.set(&mine, MARK);
    } else {
        s.remove(&live);
        s.remove(&mine);
    }
    Ok(())
}

fn pair_key(t: &Trade) -> Vec<u8> {
    key(
        "pair",
        &[
            t.buyer.as_bytes(),
            &t.chain_id.to_be_bytes(),
            t.payer.as_bytes(),
            t.payee.as_bytes(),
        ],
    )
}

fn payment_key(chain_id: u64, tx_hash: &str) -> Vec<u8> {
    key("pay", &[&chain_id.to_be_bytes(), tx_hash.as_bytes()])
}

fn save_trade(s: &mut dyn Storage, t: &Trade) -> StdResult<()> {
    write(s, &id_key("t", t.id), t)?;
    if t.status == TradeStatus::Open {
        s.set(&id_key("to", t.id), MARK);
        s.set(&acct_id_key("ta", &t.seller, t.id), MARK);
        s.set(&acct_id_key("ta", &t.buyer, t.id), MARK);
        s.set(&pair_key(t), MARK);
    } else {
        s.remove(&id_key("to", t.id));
        s.remove(&pair_key(t));
        // Un pago anterior al cierre de esta operación no puede valer para la siguiente.
        let mut last = pair_key(t);
        last[0] = b'L';
        write(s, &last, &t.closed_at.unwrap_or(t.created_at))?;
    }
    Ok(())
}

fn bump(s: &mut dyn Storage, prefix: &str, who: &Addr, up: bool) -> StdResult<u32> {
    let k = key(prefix, &[who.as_bytes()]);
    let n: u32 = read_or(s, &k)?;
    let n = if up { n + 1 } else { n.saturating_sub(1) };
    write(s, &k, &n)?;
    Ok(n)
}

fn upper(prefix: &[u8]) -> Vec<u8> {
    let mut u = prefix.to_vec();
    // Todos los prefijos terminan en '/'.
    if let Some(b) = u.last_mut() {
        *b += 1;
    }
    u
}

fn scan(s: &dyn Storage, prefix: &[u8], cursor: Option<u64>, desc: bool, max: usize) -> Vec<u64> {
    let with = |id: u64| {
        let mut k = prefix.to_vec();
        k.extend_from_slice(&id.to_be_bytes());
        k
    };
    let (lo, hi, order) = match (desc, cursor) {
        (true, Some(c)) => (prefix.to_vec(), with(c), Order::Descending),
        (true, None) => (prefix.to_vec(), upper(prefix), Order::Descending),
        (false, Some(u64::MAX)) => return vec![],
        (false, Some(c)) => (with(c + 1), upper(prefix), Order::Ascending),
        (false, None) => (prefix.to_vec(), upper(prefix), Order::Ascending),
    };
    s.range(Some(&lo), Some(&hi), order)
        .take(max)
        .filter_map(|(k, _)| {
            let tail: [u8; 8] = k.get(k.len().checked_sub(8)?..)?.try_into().ok()?;
            Some(u64::from_be_bytes(tail))
        })
        .collect()
}

// ---------- validación ----------

fn hex_0x(raw: &str, bytes: usize, err: &'static str) -> R<String> {
    let v = raw.to_ascii_lowercase();
    let body = v.strip_prefix("0x").ok_or(AutoError::Msg(err))?;
    ensure(
        body.len() == bytes * 2 && body.bytes().all(|b| b.is_ascii_hexdigit()),
        err,
    )?;
    Ok(v)
}

fn evm_addr(raw: &str) -> R<String> {
    let v = hex_0x(raw, 20, "invalid evm address")?;
    ensure(v[2..].bytes().any(|b| b != b'0'), "invalid evm address")?;
    Ok(v)
}

fn slug_ok(v: &str) -> bool {
    (2..=24).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn validate_config(c: &Config) -> R<()> {
    ensure(
        !c.min_trade.is_zero() && c.max_trade >= c.min_trade,
        "invalid trade limits",
    )?;
    ensure(c.min_trade > c.fixed_fee, "min_trade must exceed fixed_fee")?;
    ensure(
        (300..=86_400).contains(&c.payment_window_secs),
        "payment_window_secs out of range",
    )?;
    ensure(
        (600..=7 * 86_400).contains(&c.settle_grace_secs),
        "settle_grace_secs out of range",
    )?;
    ensure(
        (1..=20).contains(&c.max_open_trades_per_buyer)
            && (1..=20).contains(&c.max_open_offers_per_seller),
        "invalid quota",
    )
}

fn add_asset(list: &mut Vec<Asset>, a: AssetInput) -> R<()> {
    ensure(list.len() < MAX_ASSETS, "too many assets")?;
    ensure(slug_ok(&a.id), "invalid asset id")?;
    ensure(a.chain_id > 0 && a.decimals <= 18, "invalid asset")?;
    ensure(
        (2..=8).contains(&a.symbol.len())
            && a.symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        "invalid symbol",
    )?;
    let token = match a.token {
        Some(t) => Some(evm_addr(&t)?),
        None => None,
    };
    ensure(
        !list
            .iter()
            .any(|x| x.id == a.id || (x.chain_id == a.chain_id && x.token == token)),
        "asset already exists",
    )?;
    list.push(Asset {
        id: a.id,
        chain_id: a.chain_id,
        token,
        decimals: a.decimals,
        symbol: a.symbol,
        enabled: true,
    });
    Ok(())
}

fn enabled_asset(s: &dyn Storage, id: &str) -> R<Asset> {
    let list: Vec<Asset> = read_or(s, K_ASSETS)?;
    let a = list
        .into_iter()
        .find(|a| a.id == id)
        .ok_or(AutoError::Msg("unknown asset"))?;
    ensure(a.enabled, "asset disabled")?;
    Ok(a)
}

fn funds(info: &MessageInfo) -> R<Uint128> {
    ensure(info.funds.len() == 1, "invalid funds")?;
    let c = &info.funds[0];
    ensure(c.denom == NATIVE_DENOM && !c.amount.is_zero(), "invalid funds")?;
    Uint128::try_from(c.amount).map_err(|_| AutoError::Msg("overflow"))
}

fn no_funds(info: &MessageInfo) -> R<()> {
    ensure(info.funds.is_empty(), "invalid funds")
}

fn send(resp: Response, to: &Addr, amount: Uint128) -> Response {
    if amount.is_zero() {
        return resp;
    }
    resp.add_message(BankMsg::Send {
        to_address: to.to_string(),
        amount: vec![Coin::new(amount.u128(), NATIVE_DENOM)],
    })
}

/// Total a pagar, redondeado hacia arriba.
pub fn pay_amount(amount: Uint128, price: Uint128) -> R<Uint128> {
    ensure(!price.is_zero(), "invalid price")?;
    let scale = Uint256::from(AREESK_SCALE);
    let prod = Uint256::from(amount).checked_mul(Uint256::from(price))?;
    let mut q = prod.checked_div(scale).map_err(|_| AutoError::Msg("overflow"))?;
    if q * scale != prod {
        q += Uint256::one();
    }
    Uint128::try_from(q).map_err(|_| AutoError::Msg("overflow"))
}

fn check_offer(c: &Config, min: Uint128, max: Uint128, price: Uint128) -> R<()> {
    ensure(
        min >= c.min_trade && max <= c.max_trade && min <= max,
        "amount out of bounds",
    )?;
    pay_amount(min, price)?;
    pay_amount(max, price)?;
    Ok(())
}

fn admin_config(s: &dyn Storage, info: &MessageInfo) -> R<Config> {
    no_funds(info)?;
    let c = load_config(s)?;
    ensure(info.sender == c.admin, "unauthorized")?;
    Ok(c)
}

fn event(kind: &str, k: &str, id: u64) -> Event {
    Event::new(kind).add_attribute(k, id.to_string())
}

// ---------- ejecución ----------

pub fn instantiate(deps: DepsMut, _env: Env, info: MessageInfo, m: InstantiateMsg) -> R<Response> {
    no_funds(&info)?;
    let admin = match m.admin {
        Some(a) => deps.api.addr_validate(&a)?,
        None => info.sender,
    };
    let c = Config {
        admin,
        pending_admin: None,
        verifier: deps.api.addr_validate(&m.verifier)?,
        treasury: deps.api.addr_validate(&m.treasury)?,
        fixed_fee: m.fixed_fee,
        min_trade: m.min_trade,
        max_trade: m.max_trade,
        payment_window_secs: m.payment_window_secs,
        settle_grace_secs: m.settle_grace_secs,
        max_open_trades_per_buyer: m.max_open_trades_per_buyer,
        max_open_offers_per_seller: m.max_open_offers_per_seller,
        paused: false,
    };
    validate_config(&c)?;
    let mut assets = Vec::new();
    for a in m.assets {
        add_asset(&mut assets, a)?;
    }
    write(deps.storage, K_CONFIG, &c)?;
    write(deps.storage, K_ASSETS, &assets)?;
    write(deps.storage, K_STATS, &Stats::default())?;
    Ok(Response::new())
}

pub fn execute(deps: DepsMut, env: Env, info: MessageInfo, msg: ExecuteMsg) -> R<Response> {
    let now = env.block.time.seconds();
    let s = deps.storage;
    match msg {
        ExecuteMsg::CreateOffer {
            asset,
            price,
            payee,
            min_take,
            max_take,
        } => {
            let c = load_config(s)?;
            ensure(!c.paused, "contract is paused")?;
            let total = funds(&info)?;
            let a = enabled_asset(s, &asset)?;
            let payee = evm_addr(&payee)?;
            ensure(a.token.as_deref() != Some(payee.as_str()), "invalid evm address")?;
            check_offer(&c, min_take, max_take, price)?;
            ensure(total >= min_take, "amount out of bounds")?;
            let open: u32 = read_or(s, &key("qo", &[info.sender.as_bytes()]))?;
            ensure(open < c.max_open_offers_per_seller, "too many open offers")?;
            bump(s, "qo", &info.sender, true)?;
            let mut st: Stats = read_or(s, K_STATS)?;
            st.total_offers += 1;
            st.total_custody = st.total_custody.checked_add(total)?;
            let o = Offer {
                id: st.total_offers,
                seller: info.sender,
                asset,
                price,
                payee,
                available: total,
                reserved: Uint128::zero(),
                min_take,
                max_take,
                open: true,
                created_at: now,
            };
            save_offer(s, &o)?;
            write(s, K_STATS, &st)?;
            Ok(Response::new().add_event(event("auto_offer_created", "offer_id", o.id)))
        }
        ExecuteMsg::TopUpOffer { offer_id } => {
            let c = load_config(s)?;
            ensure(!c.paused, "contract is paused")?;
            let extra = funds(&info)?;
            let mut o = own_offer(s, offer_id, &info.sender)?;
            o.available = o.available.checked_add(extra)?;
            let mut st: Stats = read_or(s, K_STATS)?;
            st.total_custody = st.total_custody.checked_add(extra)?;
            save_offer(s, &o)?;
            write(s, K_STATS, &st)?;
            Ok(Response::new().add_event(event("auto_offer_topped_up", "offer_id", o.id)))
        }
        ExecuteMsg::SetOfferPrice { offer_id, price } => {
            no_funds(&info)?;
            let mut o = own_offer(s, offer_id, &info.sender)?;
            pay_amount(o.min_take, price)?;
            pay_amount(o.max_take, price)?;
            o.price = price;
            save_offer(s, &o)?;
            Ok(Response::new().add_event(event("auto_offer_repriced", "offer_id", o.id)))
        }
        ExecuteMsg::CloseOffer { offer_id } => {
            no_funds(&info)?;
            let mut o = own_offer(s, offer_id, &info.sender)?;
            let back = o.available;
            o.available = Uint128::zero();
            o.open = false;
            let mut st: Stats = read_or(s, K_STATS)?;
            st.total_custody = st.total_custody.checked_sub(back)?;
            bump(s, "qo", &o.seller, false)?;
            save_offer(s, &o)?;
            write(s, K_STATS, &st)?;
            let resp = Response::new().add_event(event("auto_offer_closed", "offer_id", o.id));
            Ok(send(resp, &o.seller, back))
        }
        ExecuteMsg::OpenTrade {
            offer_id,
            amount,
            payer,
            payer_proof,
            max_pay,
        } => {
            no_funds(&info)?;
            let c = load_config(s)?;
            ensure(!c.paused, "contract is paused")?;
            let mut o = load_offer(s, offer_id)?;
            ensure(o.open, "offer is closed")?;
            ensure(o.seller != info.sender, "self trade")?;
            let a = enabled_asset(s, &o.asset)?;
            let payer = evm_addr(&payer)?;
            ensure(payer != o.payee, "payer equals payee")?;
            let payer_proof = hex_0x(&payer_proof, 65, "invalid payer proof")?;
            ensure(amount <= o.available, "insufficient liquidity")?;
            ensure(
                amount >= o.min_take
                    && amount <= o.max_take
                    && amount >= c.min_trade
                    && amount <= c.max_trade,
                "amount out of bounds",
            )?;
            let pay = pay_amount(amount, o.price)?;
            ensure(pay <= max_pay, "price changed")?;
            let open: u32 = read_or(s, &key("qt", &[info.sender.as_bytes()]))?;
            ensure(open < c.max_open_trades_per_buyer, "too many open trades")?;
            let mut st: Stats = read_or(s, K_STATS)?;
            st.total_trades += 1;
            st.open_trades += 1;
            let pay_deadline = now + c.payment_window_secs;
            let mut t = Trade {
                id: st.total_trades,
                offer_id,
                seller: o.seller.clone(),
                buyer: info.sender,
                asset: a.id,
                chain_id: a.chain_id,
                payer,
                payee: o.payee.clone(),
                payer_proof,
                amount,
                fee: c.fixed_fee,
                price: o.price,
                pay_amount: pay,
                status: TradeStatus::Open,
                created_at: now,
                pay_from: now.saturating_sub(CLOCK_SKEW_SECS),
                pay_deadline,
                refund_after: pay_deadline + c.settle_grace_secs,
                closed_at: None,
                tx_hash: None,
            };
            let pk = pair_key(&t);
            ensure(s.get(&pk).is_none(), "trade already open for this wallet pair")?;
            let mut last = pk;
            last[0] = b'L';
            if let Some(closed) = read::<u64>(s, &last)? {
                t.pay_from = t.pay_from.max(closed + 1);
            }
            bump(s, "qt", &t.buyer, true)?;
            o.available = o.available.checked_sub(amount)?;
            o.reserved = o.reserved.checked_add(amount)?;
            save_offer(s, &o)?;
            save_trade(s, &t)?;
            write(s, K_STATS, &st)?;
            Ok(Response::new().add_event(
                event("auto_trade_opened", "trade_id", t.id)
                    .add_attribute("pay_amount", pay.to_string()),
            ))
        }
        ExecuteMsg::Settle { trade_id, tx_hash } => {
            no_funds(&info)?;
            let c = load_config(s)?;
            ensure(info.sender == c.verifier, "unauthorized")?;
            let mut t = open_trade(s, trade_id)?;
            let tx_hash = hex_0x(&tx_hash, 32, "invalid tx hash")?;
            let pk = payment_key(t.chain_id, &tx_hash);
            ensure(s.get(&pk).is_none(), "payment already used")?;
            write(s, &pk, &t.id)?;
            t.tx_hash = Some(tx_hash);
            release(s, &c, t, now)
        }
        ExecuteMsg::Release { trade_id } => {
            no_funds(&info)?;
            let c = load_config(s)?;
            let t = open_trade(s, trade_id)?;
            ensure(info.sender == t.seller, "unauthorized")?;
            release(s, &c, t, now)
        }
        ExecuteMsg::Expire { trade_id } => {
            no_funds(&info)?;
            let c = load_config(s)?;
            let mut t = open_trade(s, trade_id)?;
            let allowed_at = if info.sender == c.verifier {
                t.pay_deadline
            } else if c.paused {
                t.refund_after + PAUSE_HOLD_SECS
            } else {
                t.refund_after
            };
            ensure(now > allowed_at, "trade not expired")?;
            let mut o = load_offer(s, t.offer_id)?;
            let mut st: Stats = read_or(s, K_STATS)?;
            o.reserved = o.reserved.checked_sub(t.amount)?;
            st.open_trades = st.open_trades.saturating_sub(1);
            let mut resp = Response::new().add_event(event("auto_trade_expired", "trade_id", t.id));
            if o.open {
                o.available = o.available.checked_add(t.amount)?;
            } else {
                st.total_custody = st.total_custody.checked_sub(t.amount)?;
                resp = send(resp, &t.seller, t.amount);
            }
            bump(s, "qt", &t.buyer, false)?;
            t.status = TradeStatus::Refunded;
            t.closed_at = Some(now);
            save_offer(s, &o)?;
            save_trade(s, &t)?;
            write(s, K_STATS, &st)?;
            Ok(resp)
        }
        ExecuteMsg::AddAsset { asset } => {
            admin_config(s, &info)?;
            let mut list: Vec<Asset> = read_or(s, K_ASSETS)?;
            add_asset(&mut list, asset)?;
            write(s, K_ASSETS, &list)?;
            Ok(Response::new())
        }
        ExecuteMsg::SetAssetEnabled { id, enabled } => {
            admin_config(s, &info)?;
            let mut list: Vec<Asset> = read_or(s, K_ASSETS)?;
            let a = list
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or(AutoError::Msg("unknown asset"))?;
            a.enabled = enabled;
            write(s, K_ASSETS, &list)?;
            Ok(Response::new())
        }
        ExecuteMsg::UpdateConfig {
            verifier,
            treasury,
            fixed_fee,
            min_trade,
            max_trade,
            payment_window_secs,
            settle_grace_secs,
            max_open_trades_per_buyer,
            max_open_offers_per_seller,
        } => {
            let mut c = admin_config(s, &info)?;
            if let Some(v) = verifier {
                c.verifier = deps.api.addr_validate(&v)?;
            }
            if let Some(v) = treasury {
                c.treasury = deps.api.addr_validate(&v)?;
            }
            c.fixed_fee = fixed_fee.unwrap_or(c.fixed_fee);
            c.min_trade = min_trade.unwrap_or(c.min_trade);
            c.max_trade = max_trade.unwrap_or(c.max_trade);
            c.payment_window_secs = payment_window_secs.unwrap_or(c.payment_window_secs);
            c.settle_grace_secs = settle_grace_secs.unwrap_or(c.settle_grace_secs);
            c.max_open_trades_per_buyer =
                max_open_trades_per_buyer.unwrap_or(c.max_open_trades_per_buyer);
            c.max_open_offers_per_seller =
                max_open_offers_per_seller.unwrap_or(c.max_open_offers_per_seller);
            validate_config(&c)?;
            write(s, K_CONFIG, &c)?;
            Ok(Response::new())
        }
        ExecuteMsg::SetPaused { paused } => {
            let mut c = admin_config(s, &info)?;
            c.paused = paused;
            write(s, K_CONFIG, &c)?;
            Ok(Response::new())
        }
        ExecuteMsg::ProposeAdmin { new_admin } => {
            let mut c = admin_config(s, &info)?;
            c.pending_admin = Some(deps.api.addr_validate(&new_admin)?);
            write(s, K_CONFIG, &c)?;
            Ok(Response::new())
        }
        ExecuteMsg::AcceptAdmin {} => {
            no_funds(&info)?;
            let mut c = load_config(s)?;
            ensure(c.pending_admin.as_ref() == Some(&info.sender), "unauthorized")?;
            c.admin = info.sender;
            c.pending_admin = None;
            write(s, K_CONFIG, &c)?;
            Ok(Response::new())
        }
    }
}

fn own_offer(s: &dyn Storage, id: u64, who: &Addr) -> R<Offer> {
    let o = load_offer(s, id)?;
    ensure(&o.seller == who, "unauthorized")?;
    ensure(o.open, "offer is closed")?;
    Ok(o)
}

fn open_trade(s: &dyn Storage, id: u64) -> R<Trade> {
    let t = load_trade(s, id)?;
    ensure(t.status == TradeStatus::Open, "trade is closed")?;
    Ok(t)
}

fn release(s: &mut dyn Storage, c: &Config, mut t: Trade, now: u64) -> R<Response> {
    let fee = t.fee.min(t.amount);
    let payout = t.amount.checked_sub(fee)?;
    let mut o = load_offer(s, t.offer_id)?;
    o.reserved = o.reserved.checked_sub(t.amount)?;
    let mut st: Stats = read_or(s, K_STATS)?;
    st.open_trades = st.open_trades.saturating_sub(1);
    st.released_trades += 1;
    st.total_custody = st.total_custody.checked_sub(t.amount)?;
    st.total_fees = st.total_fees.checked_add(fee)?;
    bump(s, "qt", &t.buyer, false)?;
    t.status = TradeStatus::Released;
    t.closed_at = Some(now);
    save_offer(s, &o)?;
    save_trade(s, &t)?;
    write(s, K_STATS, &st)?;
    let mut ev = event("auto_trade_released", "trade_id", t.id);
    if let Some(h) = &t.tx_hash {
        ev = ev.add_attribute("tx_hash", h.as_str());
    }
    let resp = send(Response::new().add_event(ev), &t.buyer, payout);
    Ok(send(resp, &c.treasury, fee))
}

// ---------- consultas ----------

fn page(limit: Option<u32>) -> usize {
    limit.unwrap_or(20).clamp(1, MAX_PAGE) as usize
}

fn trades(s: &dyn Storage, ids: Vec<u64>) -> StdResult<Binary> {
    let mut trades = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(t) = read::<Trade>(s, &id_key("t", id))? {
            trades.push(t);
        }
    }
    to_json_binary(&TradesResponse { trades })
}

pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    let s = deps.storage;
    match msg {
        QueryMsg::Config {} => to_json_binary(&load_config(s)?),
        QueryMsg::Assets {} => to_json_binary(&AssetsResponse {
            assets: read_or(s, K_ASSETS)?,
        }),
        QueryMsg::Stats {} => to_json_binary(&read_or::<Stats>(s, K_STATS)?),
        QueryMsg::Offer { offer_id } => {
            let o: Offer =
                read(s, &id_key("o", offer_id))?.ok_or_else(|| StdError::msg("offer not found"))?;
            to_json_binary(&o)
        }
        QueryMsg::Offers {
            asset,
            seller,
            before,
            limit,
        } => {
            let cap = page(limit);
            let (prefix, mine) = match seller {
                Some(a) => (acct_prefix("os", &deps.api.addr_validate(&a)?), true),
                None => (b"ol/".to_vec(), false),
            };
            let ids = scan(s, &prefix, before, true, MAX_SCAN);
            let mut offers = Vec::new();
            let mut next = if ids.len() == MAX_SCAN {
                ids.last().copied()
            } else {
                None
            };
            for id in ids {
                let Some(o) = read::<Offer>(s, &id_key("o", id))? else {
                    continue;
                };
                if asset.as_ref().is_some_and(|a| a != &o.asset) {
                    continue;
                }
                if !mine && o.available < o.min_take {
                    continue;
                }
                offers.push(o);
                if offers.len() == cap {
                    next = Some(id);
                    break;
                }
            }
            to_json_binary(&OffersResponse { offers, next })
        }
        QueryMsg::Trade { trade_id } => {
            let t: Trade =
                read(s, &id_key("t", trade_id))?.ok_or_else(|| StdError::msg("trade not found"))?;
            to_json_binary(&t)
        }
        QueryMsg::OpenTrades { after, limit } => {
            trades(s, scan(s, b"to/", after, false, page(limit)))
        }
        QueryMsg::TradesByAccount {
            account,
            before,
            limit,
        } => {
            let a = deps.api.addr_validate(&account)?;
            trades(s, scan(s, &acct_prefix("ta", &a), before, true, page(limit)))
        }
        QueryMsg::Payment { chain_id, tx_hash } => to_json_binary(&PaymentResponse {
            trade_id: read(s, &payment_key(chain_id, &tx_hash.to_ascii_lowercase()))?,
        }),
    }
}
