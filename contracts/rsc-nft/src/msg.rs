use cosmwasm_std::Binary;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub name: String,
    pub symbol: String,
    /// Única cuenta que puede emitir piezas nuevas.
    pub minter: String,
}

/// Datos de la pieza guardados en la cadena.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NftExtension {
    pub description: Option<String>,
    pub image: Option<String>,
    /// SHA-256 en hex minúscula del documento que respalda la pieza.
    pub document_sha256: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecuteMsg {
    Mint {
        token_id: String,
        owner: String,
        token_uri: Option<String>,
        extension: Option<NftExtension>,
    },
    TransferNft {
        recipient: String,
        token_id: String,
    },
    /// Transfiere a un contrato y le avisa con `receive_nft`.
    SendNft {
        contract: String,
        token_id: String,
        msg: Binary,
    },
    Approve {
        spender: String,
        token_id: String,
    },
    Revoke {
        spender: String,
        token_id: String,
    },
    ApproveAll {
        operator: String,
    },
    RevokeAll {
        operator: String,
    },
    Burn {
        token_id: String,
    },
    /// Cierra la colección: nadie podrá emitir más piezas.
    RenounceMinter {},
}

/// Mensaje que recibe el contrato destino de `send_nft`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReceiverExecuteMsg {
    ReceiveNft(Cw721ReceiveMsg),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cw721ReceiveMsg {
    pub sender: String,
    pub token_id: String,
    pub msg: Binary,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryMsg {
    OwnerOf { token_id: String },
    NftInfo { token_id: String },
    AllNftInfo { token_id: String },
    NumTokens {},
    ContractInfo {},
    Minter {},
    Tokens {
        owner: String,
        start_after: Option<String>,
        limit: Option<u32>,
    },
    AllTokens {
        start_after: Option<String>,
        limit: Option<u32>,
    },
    Operator { owner: String, operator: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Approval {
    pub spender: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OwnerOfResponse {
    pub owner: String,
    pub approvals: Vec<Approval>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NftInfoResponse {
    pub token_uri: Option<String>,
    pub extension: NftExtension,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AllNftInfoResponse {
    pub access: OwnerOfResponse,
    pub info: NftInfoResponse,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NumTokensResponse {
    pub count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ContractInfoResponse {
    pub name: String,
    pub symbol: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MinterResponse {
    pub minter: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokensResponse {
    pub tokens: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OperatorResponse {
    pub approved: bool,
}
