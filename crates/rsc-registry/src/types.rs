//! Tipo de nodo y estado de presencia. No son identidades financieras.

use serde::{Deserialize, Serialize};

/// Programa que se anuncia. Cada binario declara el suyo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeType {
    /// Nodo principal. Puede publicar el RPC de la cadena y sellar bloques.
    Full,
    /// Proceso validador. No es el RPC público principal.
    Validator,
    /// Nodo móvil. Puede publicar lecturas. No es el RPC principal.
    Mobile,
    /// Nodo comunitario. Puede publicar lecturas. No es el RPC principal.
    Community,
    /// Participa solo en libp2p.
    P2p,
}

impl NodeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Validator => "validator",
            Self::Mobile => "mobile",
            Self::Community => "community",
            Self::P2p => "p2p",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "validator" => Some(Self::Validator),
            "mobile" => Some(Self::Mobile),
            "community" => Some(Self::Community),
            "p2p" => Some(Self::P2p),
            _ => None,
        }
    }

    /// Solo el nodo principal sella bloques en este proceso.
    pub fn produces_blocks(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Solo el nodo principal puede ser el RPC público de las aplicaciones.
    pub fn allows_primary_rpc(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Full y validador publican el RPC de la cadena.
    /// Comunitario y móvil pueden publicar el mismo path, solo con lecturas.
    pub fn allows_rpc_url(self) -> bool {
        matches!(
            self,
            Self::Full | Self::Validator | Self::Mobile | Self::Community
        )
    }

    /// El comunitario y el móvil no sirven archivo ni aceptan transacciones.
    pub fn allows_capability(self, capability: RpcCapability) -> bool {
        match capability {
            RpcCapability::Read => self.allows_rpc_url(),
            RpcCapability::Submit | RpcCapability::Archive => {
                matches!(self, Self::Full | Self::Validator)
            }
        }
    }
}

/// Qué puede responder el RPC de un nodo.
///
/// `read` es el estado actual. `archive` es bloque y transacción históricos.
/// `submit` acepta una transacción ya firmada.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RpcCapability {
    Archive,
    Read,
    Submit,
}

impl RpcCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Read => "read",
            Self::Submit => "submit",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "archive" => Some(Self::Archive),
            "read" => Some(Self::Read),
            "submit" => Some(Self::Submit),
            _ => None,
        }
    }
}

/// Conjunto que ese tipo de nodo puede firmar. Orden alfabético, estable.
pub fn allowed_capabilities(kind: NodeType) -> &'static [RpcCapability] {
    match kind {
        NodeType::Full | NodeType::Validator => {
            &[RpcCapability::Archive, RpcCapability::Read, RpcCapability::Submit]
        }
        NodeType::Mobile | NodeType::Community => &[RpcCapability::Read],
        NodeType::P2p => &[],
    }
}

/// Token firmado. Vacío se escribe `-` para que la línea canónica no se mueva.
pub fn capability_token(items: &[RpcCapability]) -> String {
    if items.is_empty() {
        return "-".to_string();
    }
    let mut ordered = items.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    ordered
        .into_iter()
        .map(RpcCapability::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_capability_token(token: &str) -> Vec<String> {
    if token.is_empty() || token == "-" {
        Vec::new()
    } else {
        token.split(',').map(str::to_string).collect()
    }
}

/// Estado de presencia. `OFFLINE` también aparece cuando el heartbeat vence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeStatus {
    #[serde(rename = "STARTING")]
    Starting,
    #[serde(rename = "ONLINE")]
    Online,
    #[serde(rename = "DEGRADED")]
    Degraded,
    #[serde(rename = "OFFLINE")]
    Offline,
}

impl NodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "STARTING",
            Self::Online => "ONLINE",
            Self::Degraded => "DEGRADED",
            Self::Offline => "OFFLINE",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "STARTING" => Some(Self::Starting),
            "ONLINE" => Some(Self::Online),
            "DEGRADED" => Some(Self::Degraded),
            "OFFLINE" => Some(Self::Offline),
            _ => None,
        }
    }
}

/// Ficha pública. `primary_rpc` y `produces_blocks` los fija el registro.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub peer_id: String,
    pub network_id: String,
    pub chain_id: u32,
    pub p2p_multiaddr: Option<String>,
    pub rpc_public_url: Option<String>,
    pub service_url: Option<String>,
    pub node_type: String,
    pub status: String,
    pub last_heartbeat: u64,
    pub registered_at: u64,
    pub software_version: String,
    pub primary_rpc: bool,
    pub produces_blocks: bool,
    pub public_key_hex: String,
    pub sequence: u64,
    /// Hexadecimal de 32 bytes, o vacío si el nodo todavía no lo publicó.
    #[serde(default)]
    pub genesis_hash: String,
    #[serde(default)]
    pub block_height: u64,
    #[serde(default)]
    pub finalized_height: u64,
    /// `read`, `archive`, `submit`. El móvil y el comunitario solo pueden `read`.
    #[serde(default)]
    pub capabilities: Vec<String>,
}
