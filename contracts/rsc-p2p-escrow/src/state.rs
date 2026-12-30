use cosmwasm_std::{from_json, to_json_vec, Addr, Order, StdError, StdResult, Storage, Uint128};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const NATIVE_DENOM: &str = "areesk";
pub const AREESK_SCALE: u128 = 1_000_000_000_000_000_000;
pub const BPS_DENOMINATOR: u16 = 10_000;
pub const MAX_PAGE_LIMIT: u32 = 50;
pub const DEFAULT_PAGE_LIMIT: u32 = 25;

const KEY_CONFIG: &[u8] = b"cfg";
const KEY_COUNTERS: &[u8] = b"cnt";
const PREFIX_SELL_AD: &[u8] = b"sa/";
const PREFIX_OPEN_SELL_AD: &[u8] = b"sao/";
const PREFIX_SELLER_SELL_AD: &[u8] = b"sas/";
const PREFIX_BUY_AD: &[u8] = b"ba/";
const PREFIX_OPEN_BUY_AD: &[u8] = b"bao/";
const PREFIX_BUYER_BUY_AD: &[u8] = b"bab/";
const PREFIX_TRADE: &[u8] = b"tr/";
const PREFIX_ACCT_TRADE: &[u8] = b"tra/";
const PREFIX_STATS: &[u8] = b"st/";
const PREFIX_QUOTA: &[u8] = b"qt/";

/// En `rsc-state` los valores vacíos (`b""`) se rechazan: todo marcador usa 1 byte no nulo.
const MARKER_PRESENT: &[u8] = &[1u8];
pub const ROLE_SELLER: u8 = 1;
pub const ROLE_BUYER: u8 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub arbiter: Addr,
    pub arbiter_enc_pubkey: String,
    pub treasury: Addr,
    pub fixed_fee: Uint128,
    pub min_trade: Uint128,
    pub max_trade: Uint128,
    pub payment_window_secs: u64,
    pub dispute_after_secs: u64,
    pub max_open_trades_per_buyer: u32,
    pub max_open_ads_per_account: u32,
    pub paused: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub next_sell_ad_id: u64,
    pub next_buy_ad_id: u64,
    pub next_trade_id: u64,
    pub open_trades: u64,
    pub locked_in_ads: Uint128,
    pub locked_in_trades: Uint128,
    pub total_fees_collected: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SellAd {
    pub id: u64,
    pub seller: Addr,
    pub seller_enc_pubkey: String,
    pub available: Uint128,
    pub reserved: Uint128,
    pub min_take: Uint128,
    pub max_take: Uint128,
    pub fiat_currency: String,
    pub unit_price_minor: u64,
    pub payment_methods: Vec<String>,
    pub terms: String,
    pub open: bool,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BuyAd {
    pub id: u64,
    pub buyer: Addr,
    pub buyer_enc_pubkey: String,
    pub wanted: Uint128,
    pub min_take: Uint128,
    pub max_take: Uint128,
    pub fiat_currency: String,
    pub unit_price_minor: u64,
    pub payment_methods: Vec<String>,
    pub terms: String,
    pub open: bool,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdKind {
    SellAd,
    BuyAd,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TradeStatus {
    Funded,
    Paid,
    Disputed,
    Released,
    Refunded,
    Cancelled,
}

impl TradeStatus {
    pub fn is_open(self) -> bool {
        matches!(
            self,
            TradeStatus::Funded | TradeStatus::Paid | TradeStatus::Disputed
        )
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Trade {
    pub id: u64,
    pub ad_kind: AdKind,
    pub ad_id: u64,
    pub seller: Addr,
    pub buyer: Addr,
    pub seller_enc_pubkey: String,
    pub buyer_enc_pubkey: String,
    pub amount: Uint128,
    pub fee: Uint128,
    pub fiat_currency: String,
    pub unit_price_minor: u64,
    pub fiat_amount_minor: Uint128,
    pub payment_method: String,
    pub status: TradeStatus,
    pub created_at: u64,
    pub pay_deadline: u64,
    pub paid_at: Option<u64>,
    pub closed_at: Option<u64>,
    pub payment_ref: Option<String>,
    pub dispute_reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct TraderStats {
    pub completed_trades: u64,
    pub disputed_trades: u64,
    pub expired_as_buyer: u64,
    pub volume_areesk: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountQuota {
    pub open_ads: u32,
    pub open_buyer_trades: u32,
}

fn read_json<T: DeserializeOwned>(storage: &dyn Storage, key: &[u8]) -> StdResult<Option<T>> {
    match storage.get(key) {
        Some(bytes) => Ok(Some(from_json(bytes)?)),
        None => Ok(None),
    }
}

fn write_json<T: Serialize>(storage: &mut dyn Storage, key: &[u8], value: &T) -> StdResult<()> {
    let bytes = to_json_vec(value)?;
    storage.set(key, &bytes);
    Ok(())
}

fn id_key(prefix: &[u8], id: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(prefix.len() + 8);
    key.extend_from_slice(prefix);
    key.extend_from_slice(&id.to_be_bytes());
    key
}

fn acct_id_key(prefix: &[u8], addr: &Addr, id: u64) -> Vec<u8> {
    let addr_bytes = addr.as_bytes();
    let mut key = Vec::with_capacity(prefix.len() + addr_bytes.len() + 1 + 8);
    key.extend_from_slice(prefix);
    key.extend_from_slice(addr_bytes);
    key.push(b'/');
    key.extend_from_slice(&id.to_be_bytes());
    key
}

fn acct_prefix(prefix: &[u8], addr: &Addr) -> Vec<u8> {
    let addr_bytes = addr.as_bytes();
    let mut key = Vec::with_capacity(prefix.len() + addr_bytes.len() + 1);
    key.extend_from_slice(prefix);
    key.extend_from_slice(addr_bytes);
    key.push(b'/');
    key
}

fn acct_single_key(prefix: &[u8], addr: &Addr) -> Vec<u8> {
    let addr_bytes = addr.as_bytes();
    let mut key = Vec::with_capacity(prefix.len() + addr_bytes.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(addr_bytes);
    key
}

fn parse_trailing_u64(key: &[u8]) -> StdResult<u64> {
    if key.len() < 8 {
        return Err(StdError::msg("corrupted index key"));
    }
    let tail: [u8; 8] = key[key.len() - 8..]
        .try_into()
        .map_err(|_| StdError::msg("corrupted index tail"))?;
    Ok(u64::from_be_bytes(tail))
}

fn prefix_upper_bound(prefix: &[u8]) -> Vec<u8> {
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

pub fn load_config(storage: &dyn Storage) -> StdResult<Config> {
    read_json(storage, KEY_CONFIG)?.ok_or_else(|| StdError::msg("config not initialized"))
}

pub fn save_config(storage: &mut dyn Storage, cfg: &Config) -> StdResult<()> {
    write_json(storage, KEY_CONFIG, cfg)
}

pub fn load_counters(storage: &dyn Storage) -> StdResult<Counters> {
    Ok(read_json(storage, KEY_COUNTERS)?.unwrap_or_default())
}

pub fn save_counters(storage: &mut dyn Storage, counters: &Counters) -> StdResult<()> {
    write_json(storage, KEY_COUNTERS, counters)
}

pub fn load_sell_ad(storage: &dyn Storage, ad_id: u64) -> StdResult<Option<SellAd>> {
    read_json(storage, &id_key(PREFIX_SELL_AD, ad_id))
}

pub fn save_sell_ad(storage: &mut dyn Storage, ad: &SellAd) -> StdResult<()> {
    write_json(storage, &id_key(PREFIX_SELL_AD, ad.id), ad)?;
    let open_key = id_key(PREFIX_OPEN_SELL_AD, ad.id);
    if ad.open {
        storage.set(&open_key, MARKER_PRESENT);
    } else {
        storage.remove(&open_key);
    }
    storage.set(
        &acct_id_key(PREFIX_SELLER_SELL_AD, &ad.seller, ad.id),
        MARKER_PRESENT,
    );
    Ok(())
}

pub fn load_buy_ad(storage: &dyn Storage, ad_id: u64) -> StdResult<Option<BuyAd>> {
    read_json(storage, &id_key(PREFIX_BUY_AD, ad_id))
}

pub fn save_buy_ad(storage: &mut dyn Storage, ad: &BuyAd) -> StdResult<()> {
    write_json(storage, &id_key(PREFIX_BUY_AD, ad.id), ad)?;
    let open_key = id_key(PREFIX_OPEN_BUY_AD, ad.id);
    if ad.open {
        storage.set(&open_key, MARKER_PRESENT);
    } else {
        storage.remove(&open_key);
    }
    storage.set(
        &acct_id_key(PREFIX_BUYER_BUY_AD, &ad.buyer, ad.id),
        MARKER_PRESENT,
    );
    Ok(())
}

pub fn load_trade(storage: &dyn Storage, trade_id: u64) -> StdResult<Option<Trade>> {
    read_json(storage, &id_key(PREFIX_TRADE, trade_id))
}

pub fn save_trade(storage: &mut dyn Storage, trade: &Trade) -> StdResult<()> {
    write_json(storage, &id_key(PREFIX_TRADE, trade.id), trade)?;
    storage.set(
        &acct_id_key(PREFIX_ACCT_TRADE, &trade.seller, trade.id),
        &[ROLE_SELLER],
    );
    storage.set(
        &acct_id_key(PREFIX_ACCT_TRADE, &trade.buyer, trade.id),
        &[ROLE_BUYER],
    );
    Ok(())
}

pub fn load_stats(storage: &dyn Storage, addr: &Addr) -> StdResult<TraderStats> {
    Ok(read_json(storage, &acct_single_key(PREFIX_STATS, addr))?.unwrap_or_default())
}

pub fn save_stats(storage: &mut dyn Storage, addr: &Addr, stats: &TraderStats) -> StdResult<()> {
    write_json(storage, &acct_single_key(PREFIX_STATS, addr), stats)
}

pub fn load_quota(storage: &dyn Storage, addr: &Addr) -> StdResult<AccountQuota> {
    Ok(read_json(storage, &acct_single_key(PREFIX_QUOTA, addr))?.unwrap_or_default())
}

pub fn save_quota(storage: &mut dyn Storage, addr: &Addr, quota: &AccountQuota) -> StdResult<()> {
    write_json(storage, &acct_single_key(PREFIX_QUOTA, addr), quota)
}

/// Escanea IDs ascendentes bajo `prefix` de forma perezosa (no carga más allá de lo consumido).
pub fn scan_ids_asc<'a>(
    storage: &'a dyn Storage,
    prefix: &[u8],
    start_after: Option<u64>,
) -> Box<dyn Iterator<Item = StdResult<(u64, Vec<u8>)>> + 'a> {
    let lower = match start_after {
        Some(u64::MAX) => return Box::new(core::iter::empty()),
        Some(after) => {
            let mut k = Vec::with_capacity(prefix.len() + 8);
            k.extend_from_slice(prefix);
            k.extend_from_slice(&(after + 1).to_be_bytes());
            k
        }
        None => prefix.to_vec(),
    };
    let upper = prefix_upper_bound(prefix);
    Box::new(
        storage
            .range(Some(&lower), Some(&upper), Order::Ascending)
            .map(|(k, v)| Ok((parse_trailing_u64(&k)?, v))),
    )
}

/// Escanea IDs descendentes (más recientes primero) bajo `prefix` de forma perezosa.
pub fn scan_ids_desc<'a>(
    storage: &'a dyn Storage,
    prefix: &[u8],
    before: Option<u64>,
) -> Box<dyn Iterator<Item = StdResult<(u64, Vec<u8>)>> + 'a> {
    let lower = prefix.to_vec();
    let upper = match before {
        Some(0) => return Box::new(core::iter::empty()),
        Some(cursor) => {
            let mut k = Vec::with_capacity(prefix.len() + 8);
            k.extend_from_slice(prefix);
            k.extend_from_slice(&cursor.to_be_bytes());
            k
        }
        None => prefix_upper_bound(prefix),
    };
    Box::new(
        storage
            .range(Some(&lower), Some(&upper), Order::Descending)
            .map(|(k, v)| Ok((parse_trailing_u64(&k)?, v))),
    )
}

pub fn open_sell_ad_prefix() -> &'static [u8] {
    PREFIX_OPEN_SELL_AD
}

pub fn all_sell_ad_prefix() -> &'static [u8] {
    PREFIX_SELL_AD
}

pub fn seller_sell_ad_prefix(seller: &Addr) -> Vec<u8> {
    acct_prefix(PREFIX_SELLER_SELL_AD, seller)
}

pub fn open_buy_ad_prefix() -> &'static [u8] {
    PREFIX_OPEN_BUY_AD
}

pub fn all_buy_ad_prefix() -> &'static [u8] {
    PREFIX_BUY_AD
}

pub fn buyer_buy_ad_prefix(buyer: &Addr) -> Vec<u8> {
    acct_prefix(PREFIX_BUYER_BUY_AD, buyer)
}

pub fn account_trade_prefix(account: &Addr) -> Vec<u8> {
    acct_prefix(PREFIX_ACCT_TRADE, account)
}
