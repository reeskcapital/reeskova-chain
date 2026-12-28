use cosmwasm_std::StdError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum TokenError {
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

    #[error("minting is disabled for this token")]
    MintDisabled,

    #[error("mint cap exceeded")]
    CapExceeded,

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
impl PartialEq for TokenError {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}
