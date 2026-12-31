use cosmwasm_std::{Addr, Uint128};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub admin: Option<String>,
    pub verifier: String,
    pub treasury: String,
    pub fixed_fee: Uint128,
    pub min_trade: Uint128,
    pub max_trade: Uint128,
    pub payment_window_secs: u64,
    pub settle_grace_secs: u64,
    pub max_open_trades_per_buyer: u32,
    pub max_open_offers_per_seller: u32,
    pub assets: Vec<AssetInput>,
}

/// Moneda de pago en una red EVM. `token = None` es la moneda nativa.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AssetInput {
    pub id: String,
    pub chain_id: u64,
    pub token: Option<String>,
    pub decimals: u8,
    pub symbol: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub id: String,
    pub chain_id: u64,
    pub token: Option<String>,
    pub decimals: u8,
    pub symbol: String,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub verifier: Addr,
    pub treasury: Addr,
    pub fixed_fee: Uint128,
    pub min_trade: Uint128,
    pub max_trade: Uint128,
    pub payment_window_secs: u64,
    pub settle_grace_secs: u64,
    pub max_open_trades_per_buyer: u32,
    pub max_open_offers_per_seller: u32,
    pub paused: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: u64,
    pub seller: Addr,
    pub asset: String,
    /// Unidades mínimas del activo por 1 REESK.
    pub price: Uint128,
    pub payee: String,
    pub available: Uint128,
    pub reserved: Uint128,
    pub min_take: Uint128,
    pub max_take: Uint128,
    pub open: bool,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TradeStatus {
    Open,
    Released,
    Refunded,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Trade {
    pub id: u64,
    pub offer_id: u64,
    pub seller: Addr,
    pub buyer: Addr,
    pub asset: String,
    pub chain_id: u64,
    pub payer: String,
    pub payee: String,
    /// Firma EIP-191 con la que `payer` autoriza a `buyer`. La comprueba el verificador.
    pub payer_proof: String,
    pub amount: Uint128,
    pub fee: Uint128,
    pub price: Uint128,
    pub pay_amount: Uint128,
    pub status: TradeStatus,
    pub created_at: u64,
    /// El bloque del pago debe tener hora en `[pay_from, pay_deadline]`.
    pub pay_from: u64,
    pub pay_deadline: u64,
    pub refund_after: u64,
    pub closed_at: Option<u64>,
    pub tx_hash: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub total_offers: u64,
    pub total_trades: u64,
    pub open_trades: u64,
    pub released_trades: u64,
    pub total_custody: Uint128,
    pub total_fees: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecuteMsg {
    /// Bloquea los REESK adjuntos.
    CreateOffer {
        asset: String,
        price: Uint128,
        payee: String,
        min_take: Uint128,
        max_take: Uint128,
    },
    TopUpOffer {
        offer_id: u64,
    },
    /// El precio nuevo solo afecta a operaciones futuras.
    SetOfferPrice {
        offer_id: u64,
        price: Uint128,
    },
    CloseOffer {
        offer_id: u64,
    },
    /// `max_pay` protege al comprador si el precio cambió.
    OpenTrade {
        offer_id: u64,
        amount: Uint128,
        payer: String,
        payer_proof: String,
        max_pay: Uint128,
    },
    /// Solo el verificador: el pago quedó confirmado en la otra red.
    Settle {
        trade_id: u64,
        tx_hash: String,
    },
    /// El vendedor libera por su cuenta.
    Release {
        trade_id: u64,
    },
    /// El verificador después de `pay_deadline`; cualquiera después de `refund_after`.
    Expire {
        trade_id: u64,
    },
    AddAsset {
        asset: AssetInput,
    },
    SetAssetEnabled {
        id: String,
        enabled: bool,
    },
    UpdateConfig {
        verifier: Option<String>,
        treasury: Option<String>,
        fixed_fee: Option<Uint128>,
        min_trade: Option<Uint128>,
        max_trade: Option<Uint128>,
        payment_window_secs: Option<u64>,
        settle_grace_secs: Option<u64>,
        max_open_trades_per_buyer: Option<u32>,
        max_open_offers_per_seller: Option<u32>,
    },
    SetPaused {
        paused: bool,
    },
    ProposeAdmin {
        new_admin: String,
    },
    AcceptAdmin {},
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryMsg {
    Config {},
    Assets {},
    Stats {},
    Offer {
        offer_id: u64,
    },
    /// Ofertas abiertas, de la más nueva a la más vieja.
    Offers {
        asset: Option<String>,
        seller: Option<String>,
        before: Option<u64>,
        limit: Option<u32>,
    },
    Trade {
        trade_id: u64,
    },
    /// Operaciones abiertas, de la más vieja a la más nueva.
    OpenTrades {
        after: Option<u64>,
        limit: Option<u32>,
    },
    TradesByAccount {
        account: String,
        before: Option<u64>,
        limit: Option<u32>,
    },
    /// Operación que ya usó ese pago, o `null`.
    Payment {
        chain_id: u64,
        tx_hash: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AssetsResponse {
    pub assets: Vec<Asset>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct OffersResponse {
    pub offers: Vec<Offer>,
    pub next: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TradesResponse {
    pub trades: Vec<Trade>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PaymentResponse {
    pub trade_id: Option<u64>,
}
