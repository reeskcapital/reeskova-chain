use cosmwasm_std::StdError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum EscrowError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("unauthorized")]
    Unauthorized,

    #[error("contract is paused")]
    Paused,

    #[error("invalid configuration: {0}")]
    InvalidConfig(&'static str),

    #[error("invalid encryption public key: expected 64 lowercase hex characters")]
    InvalidEncPubkey,

    #[error("invalid fiat currency: expected 3..=5 uppercase ASCII letters")]
    InvalidFiatCurrency,

    #[error("invalid unit price: must be greater than zero")]
    InvalidUnitPrice,

    #[error("invalid payment methods: expected 1..=6 lowercase slugs (2..=24 chars)")]
    InvalidPaymentMethods,

    #[error("payment method is not accepted by this ad")]
    UnsupportedPaymentMethod,

    #[error("terms exceed maximum length")]
    TermsTooLong,

    #[error("reference or reason exceeds maximum length")]
    NoteTooLong,

    #[error("unexpected funds attached: expected exact areesk coin or none")]
    InvalidFunds,

    #[error("amount out of bounds")]
    AmountOutOfBounds,

    #[error("amount must exceed fixed fee so buyer payout is positive")]
    AmountDoesNotCoverFee,

    #[error("fiat value rounds to zero")]
    ZeroFiatValue,

    #[error("arithmetic overflow")]
    Overflow,

    #[error("ad not found")]
    AdNotFound,

    #[error("ad is closed")]
    AdClosed,

    #[error("insufficient available liquidity in ad")]
    InsufficientAdLiquidity,

    #[error("too many open ads for this account")]
    TooManyOpenAds,

    #[error("too many open trades for buyer")]
    TooManyOpenTrades,

    #[error("buyer and seller cannot be the same account")]
    SelfTrade,

    #[error("trade not found")]
    TradeNotFound,

    #[error("invalid trade status for this action")]
    InvalidTradeStatus,

    #[error("payment deadline has already passed")]
    PaymentWindowExpired,

    #[error("payment deadline has not passed yet")]
    NotExpiredYet,

    #[error("dispute cooldown after payment has not elapsed yet")]
    DisputeCooldownActive,

    #[error("invalid buyer basis points: must be <= 10000")]
    InvalidBuyerBps,
}
