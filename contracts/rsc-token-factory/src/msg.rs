use cosmwasm_std::Uint128;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    /// `code_id` del `rsc-token` ya subido a la cadena.
    pub token_code_id: u64,
    /// `code_id` de `rsc-nft`. Sin él no se crean colecciones.
    pub nft_code_id: Option<u64>,
    /// `code_id` de `rsc-rwa-token`. Sin él no se crean tokens regulados.
    pub rwa_code_id: Option<u64>,
    /// Precio en `areesk` por crear un activo. `0` lo hace gratuito.
    pub creation_fee: Uint128,
    /// Recibe la tarifa. Obligatorio si `creation_fee > 0`.
    pub treasury: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InitialBalance {
    pub address: String,
    pub amount: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MinterInit {
    pub minter: String,
    pub cap: Option<Uint128>,
}

/// Datos descriptivos del activo. No afectan saldos; quedan en el registro.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TokenMetadata {
    pub description: Option<String>,
    pub logo_uri: Option<String>,
    /// Documento que respalda el activo (contrato, escritura, prospecto).
    pub document_uri: Option<String>,
    /// SHA-256 del documento en hex minúscula: prueba de qué documento se tokenizó.
    pub document_sha256: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// `rsc-token`: fungible y de libre circulación.
    Fungible,
    /// `rsc-nft`: colección de piezas únicas.
    Nft,
    /// `rsc-rwa-token`: fungible con lista de inversores habilitados.
    Rwa,
}

impl TokenKind {
    pub fn label_prefix(self) -> &'static str {
        match self {
            TokenKind::Fungible => "rsc-token",
            TokenKind::Nft => "rsc-nft",
            TokenKind::Rwa => "rsc-rwa",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecuteMsg {
    CreateToken {
        name: String,
        symbol: String,
        decimals: u8,
        initial_balances: Vec<InitialBalance>,
        mint: Option<MinterInit>,
        #[serde(default)]
        metadata: TokenMetadata,
    },
    /// Crea una colección `rsc-nft` cuyo emisor (minter) es quien llama.
    CreateCollection {
        name: String,
        symbol: String,
        #[serde(default)]
        metadata: TokenMetadata,
    },
    /// Crea un `rsc-rwa-token` cuyo emisor es quien llama. Los tenedores
    /// iniciales quedan habilitados.
    CreateRwaToken {
        name: String,
        symbol: String,
        decimals: u8,
        initial_balances: Vec<InitialBalance>,
        cap: Option<Uint128>,
        #[serde(default)]
        metadata: TokenMetadata,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryMsg {
    Config {},
    Token { address: String },
    TokenBySymbol { symbol: String },
    /// Del más viejo al más nuevo.
    Tokens {
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    TokensByCreator {
        creator: String,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConfigResponse {
    pub token_code_id: u64,
    pub nft_code_id: Option<u64>,
    pub rwa_code_id: Option<u64>,
    pub creation_fee: Uint128,
    pub treasury: Option<String>,
    pub token_count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokensResponse {
    pub tokens: Vec<crate::state::TokenRecord>,
}
