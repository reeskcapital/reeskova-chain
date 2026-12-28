use cosmwasm_std::StdError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum RwaError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("unauthorized")]
    Unauthorized,

    #[error("amount must be greater than zero")]
    ZeroAmount,

    #[error("insufficient balance")]
    InsufficientBalance,

    #[error("insufficient allowance")]
    InsufficientAllowance,

    #[error("supply overflow")]
    Overflow,

    #[error("supply cap exceeded")]
    CapExceeded,

    #[error("transfers are paused")]
    Paused,

    #[error("{0} is not whitelisted")]
    NotWhitelisted(String),

    #[error("{0} is frozen")]
    Frozen(String),

    #[error("a reason of 1 to {0} characters is required")]
    InvalidReason(usize),

    #[error("between 1 and {0} addresses per call")]
    InvalidBatch(usize),

    #[error("no issuer change is pending for this account")]
    NoPendingIssuer,

    #[error("duplicate initial balance for {0}")]
    DuplicateInitialBalance(String),

    #[error("too many initial balances (max {0})")]
    TooManyInitialBalances(usize),

    #[error("invalid token name: 3 to 50 printable ASCII characters")]
    InvalidName,

    #[error("invalid token symbol: 3 to 12 characters in A-Z, a-z, 0-9 or '-'")]
    InvalidSymbol,

    #[error("invalid decimals: at most 18")]
    InvalidDecimals,

    #[error("cannot send tokens to the token contract itself")]
    SelfRecipient,

    #[error("this contract does not accept native funds")]
    FundsNotAccepted,
}

/// `StdError` no implementa `PartialEq`; dos errores son iguales si dicen lo mismo.
impl PartialEq for RwaError {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}
