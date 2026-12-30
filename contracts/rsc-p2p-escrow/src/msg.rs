use cosmwasm_std::{Addr, Uint128};
use serde::{Deserialize, Serialize};

use crate::state::{AdKind, BuyAd, Config, SellAd, Trade, TradeStatus, TraderStats};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InstantiateMsg {
    pub admin: Option<String>,
    pub arbiter: String,
    pub arbiter_enc_pubkey: String,
    pub treasury: String,
    pub fixed_fee: Uint128,
    pub min_trade: Uint128,
    pub max_trade: Uint128,
    pub payment_window_secs: u64,
    pub dispute_after_secs: u64,
    pub max_open_trades_per_buyer: u32,
    pub max_open_ads_per_account: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteMsg {
    /// Publica un anuncio de venta bloqueando REESK (`areesk` adjuntos en `funds`).
    CreateSellAd {
        seller_enc_pubkey: String,
        min_take: Uint128,
        max_take: Uint128,
        fiat_currency: String,
        unit_price_minor: u64,
        payment_methods: Vec<String>,
        terms: String,
    },
    /// Actualiza condiciones de un anuncio de venta abierto.
    UpdateSellAd {
        ad_id: u64,
        seller_enc_pubkey: Option<String>,
        min_take: Option<Uint128>,
        max_take: Option<Uint128>,
        unit_price_minor: Option<u64>,
        payment_methods: Option<Vec<String>>,
        terms: Option<String>,
    },
    /// Agrega liquidez en REESK a un anuncio de venta abierto (`areesk` en `funds`).
    TopUpSellAd {
        ad_id: u64,
    },
    /// Retira parte de la liquidez libre (`available`) de un anuncio de venta.
    WithdrawSellAd {
        ad_id: u64,
        amount: Uint128,
    },
    /// Cierra un anuncio de venta y devuelve toda la liquidez libre al vendedor.
    CloseSellAd {
        ad_id: u64,
    },
    /// Publica un anuncio de compra (sin adjuntar REESK; el comprador paga en fiat).
    CreateBuyAd {
        buyer_enc_pubkey: String,
        wanted: Uint128,
        min_take: Uint128,
        max_take: Uint128,
        fiat_currency: String,
        unit_price_minor: u64,
        payment_methods: Vec<String>,
        terms: String,
    },
    /// Actualiza condiciones de un anuncio de compra abierto.
    UpdateBuyAd {
        ad_id: u64,
        buyer_enc_pubkey: Option<String>,
        wanted: Option<Uint128>,
        min_take: Option<Uint128>,
        max_take: Option<Uint128>,
        unit_price_minor: Option<u64>,
        payment_methods: Option<Vec<String>>,
        terms: Option<String>,
    },
    /// Cierra un anuncio de compra abierto.
    CloseBuyAd {
        ad_id: u64,
    },
    /// El comprador toma un anuncio de venta (reserva REESK ya bloqueados por el vendedor).
    TakeSellAd {
        ad_id: u64,
        amount: Uint128,
        payment_method: String,
        buyer_enc_pubkey: String,
    },
    /// El vendedor toma un anuncio de compra adjuntando los REESK (`areesk` en `funds`).
    TakeBuyAd {
        ad_id: u64,
        payment_method: String,
        seller_enc_pubkey: String,
    },
    /// El comprador cancela un trade en estado `Funded` antes de pagar.
    CancelTrade {
        trade_id: u64,
    },
    /// El comprador marca que realizó el pago fiat dentro del plazo.
    MarkPaid {
        trade_id: u64,
        payment_ref: Option<String>,
    },
    /// El vendedor confirma haber recibido el pago fiat y libera los REESK al comprador.
    Release {
        trade_id: u64,
    },
    /// Cualquiera expira un trade `Funded` cuyo `pay_deadline` venció sin pago.
    Expire {
        trade_id: u64,
    },
    /// Comprador o vendedor abre disputa sobre un trade `Paid`.
    OpenDispute {
        trade_id: u64,
        reason: Option<String>,
    },
    /// El árbitro resuelve un trade `Disputed` indicando la parte del comprador en puntos base (`0..=10000`).
    ResolveDispute {
        trade_id: u64,
        buyer_bps: u16,
    },
    /// Ajusta parámetros operativos (solo admin). No afecta montos ni comisiones ya fijados en trades abiertos.
    UpdateConfig {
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
    },
    Pause {},
    Unpause {},
    ProposeAdmin {
        new_admin: String,
    },
    AcceptAdmin {},
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TradeRoleFilter {
    Any,
    Buyer,
    Seller,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueryMsg {
    Config {},
    SellAd {
        ad_id: u64,
    },
    SellAds {
        fiat_currency: Option<String>,
        payment_method: Option<String>,
        seller: Option<String>,
        include_closed: Option<bool>,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    BuyAd {
        ad_id: u64,
    },
    BuyAds {
        fiat_currency: Option<String>,
        payment_method: Option<String>,
        buyer: Option<String>,
        include_closed: Option<bool>,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    Trade {
        trade_id: u64,
    },
    TradesByAccount {
        account: String,
        role: Option<TradeRoleFilter>,
        include_closed: Option<bool>,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    TraderStats {
        account: String,
    },
    Stats {},
    /// Últimas operaciones liberadas, de la más reciente a la más antigua.
    RecentTrades {
        limit: Option<u32>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SellAdView {
    pub ad: SellAd,
    pub seller_stats: TraderStats,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SellAdsResponse {
    pub ads: Vec<SellAdView>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BuyAdView {
    pub ad: BuyAd,
    pub buyer_stats: TraderStats,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BuyAdsResponse {
    pub ads: Vec<BuyAdView>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TradesResponse {
    pub trades: Vec<Trade>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StatsResponse {
    pub total_sell_ads: u64,
    pub total_buy_ads: u64,
    pub total_trades: u64,
    pub open_trades: u64,
    pub locked_in_ads: Uint128,
    pub locked_in_trades: Uint128,
    pub total_custody: Uint128,
    pub total_fees_collected: Uint128,
}

/// Vista resumida compatible con `rsc_getP2pOrders` en `chainView.ts`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct OrderSummary {
    pub id: String,
    pub trade_id: u64,
    pub ad_kind: AdKind,
    pub ad_id: u64,
    pub seller: Addr,
    pub buyer: Addr,
    pub amount: Uint128,
    pub fee: Uint128,
    pub fiat_currency: String,
    pub unit_price_minor: u64,
    pub fiat_amount_minor: Uint128,
    pub payment_method: String,
    pub status: TradeStatus,
    pub pay_deadline: u64,
}

pub type ConfigResponse = Config;
