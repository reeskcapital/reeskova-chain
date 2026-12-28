use cosmwasm_std::StdError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum NftError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("unauthorized")]
    Unauthorized,

    #[error("token {0} not found")]
    NotFound(String),

    #[error("token {0} already exists")]
    AlreadyExists(String),

    #[error("invalid token id: 1 to 64 characters in A-Z, a-z, 0-9, '.', '_', ':' or '-'")]
    InvalidTokenId,

    #[error("invalid collection name: 3 to 50 printable ASCII characters")]
    InvalidName,

    #[error("invalid collection symbol: 3 to 12 characters in A-Z, a-z, 0-9 or '-'")]
    InvalidSymbol,

    #[error("invalid metadata: {0}")]
    InvalidMetadata(&'static str),

    #[error("minting is closed for this collection")]
    MintClosed,

    #[error("too many approvals for one token (max {0})")]
    TooManyApprovals(usize),

    #[error("cannot approve yourself")]
    SelfApproval,

    #[error("cannot send tokens to the collection contract itself")]
    SelfRecipient,

    #[error("this contract does not accept native funds")]
    FundsNotAccepted,
}

/// `StdError` no implementa `PartialEq`; dos errores son iguales si dicen lo mismo.
impl PartialEq for NftError {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}
