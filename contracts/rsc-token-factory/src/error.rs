use cosmwasm_std::StdError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum FactoryError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("a treasury is required when the creation fee is not zero")]
    TreasuryRequired,

    #[error("creation fee must be exactly {0} areesk")]
    WrongFee(String),

    #[error("invalid token symbol: 3 to 12 characters in A-Z, a-z, 0-9 or '-'")]
    InvalidSymbol,

    #[error("symbol {0} is already registered")]
    SymbolTaken(String),

    #[error("invalid metadata: {0}")]
    InvalidMetadata(&'static str),

    #[error("this factory does not create {0} assets")]
    KindDisabled(&'static str),

    #[error("unknown reply id {0}")]
    UnknownReply(u64),

    #[error("token instantiation did not return an address")]
    MissingAddress,
}

/// `StdError` no implementa `PartialEq`; dos errores son iguales si dicen lo mismo.
impl PartialEq for FactoryError {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}
