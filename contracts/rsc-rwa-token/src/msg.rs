use cosmwasm_std::Uint128;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InitialBalance {
    pub address: String,
    pub amount: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    /// Emisor: habilita inversores, congela, fuerza transferencias y emite.
    pub issuer: String,
    /// Los tenedores iniciales quedan habilitados.
    pub initial_balances: Vec<InitialBalance>,
    /// Suministro máximo. Sin tope si es `null`.
    pub cap: Option<Uint128>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecuteMsg {
    Transfer {
        recipient: String,
        amount: Uint128,
    },
    TransferFrom {
        owner: String,
        recipient: String,
        amount: Uint128,
    },
    IncreaseAllowance {
        spender: String,
        amount: Uint128,
    },
    DecreaseAllowance {
        spender: String,
        amount: Uint128,
    },
    /// El tenedor rescata (destruye) sus propias unidades.
    Burn {
        amount: Uint128,
    },
    // Solo el emisor:
    Mint {
        recipient: String,
        amount: Uint128,
    },
    SetWhitelist {
        addresses: Vec<String>,
        allowed: bool,
    },
    Freeze {
        address: String,
        reason: String,
    },
    Unfreeze {
        address: String,
    },
    /// Mueve unidades sin el consentimiento del tenedor (orden judicial,
    /// recuperación de una clave perdida). Funciona con la cuenta congelada y
    /// con el token en pausa; el motivo queda en el evento.
    ForceTransfer {
        from: String,
        recipient: String,
        amount: Uint128,
        reason: String,
    },
    Pause {},
    Unpause {},
    /// Primer paso del cambio de emisor; el nuevo debe aceptar.
    ProposeIssuer {
        new_issuer: String,
    },
    AcceptIssuer {},
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryMsg {
    Balance { address: String },
    TokenInfo {},
    Allowance { owner: String, spender: String },
    /// Compatible con CW20: el emisor es quien emite.
    Minter {},
    Compliance { address: String },
    Config {},
    /// Dice si una transferencia pasaría hoy y, si no, por qué.
    CanTransfer {
        from: String,
        recipient: String,
        amount: Uint128,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BalanceResponse {
    pub balance: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokenInfoResponse {
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    pub total_supply: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AllowanceResponse {
    pub allowance: Uint128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MinterResponse {
    pub minter: Option<String>,
    pub cap: Option<Uint128>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ComplianceResponse {
    pub whitelisted: bool,
    pub frozen: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConfigResponse {
    pub issuer: String,
    pub pending_issuer: Option<String>,
    pub paused: bool,
    pub cap: Option<Uint128>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CanTransferResponse {
    pub allowed: bool,
    pub reason: Option<String>,
}
