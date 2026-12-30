//! Elige un RPC y no se fía de una sola respuesta.
//!
//! El directorio sale del registro. Una lectura se contrasta con un segundo
//! nodo. Una escritura que no obtuvo respuesta HTTP se reintenta una vez;
//! si el nodo contestó, aunque sea con error, no se vuelve a enviar.

use crate::types::{NodeRecord, NodeType, RpcCapability};
use crate::validate::{parse_http_target, validate_operator_backend};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodClass {
    Read,
    Archive,
    Submit,
    /// Operación de este proceso: wallet, enlace, admin. No se reparte.
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutePolicy {
    pub network_id: String,
    pub chain_id: u32,
    /// Vacío: no filtra. Si está puesto, el anuncio tiene que traer el mismo hex.
    pub genesis_hash: String,
    pub class: MethodClass,
    pub min_height: u64,
    pub min_finalized: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteError {
    Unavailable,
    Inconsistent,
    Rejected,
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "service unavailable",
            Self::Inconsistent => "inconsistent response",
            Self::Rejected => "transaction rejected",
        })
    }
}

pub fn classify_method(method: &str) -> MethodClass {
    match method {
        "rsc_chainId"
        | "rsc_getNodeInfo"
        | "rsc_getStatus"
        | "rsc_getRpcEndpoints"
        | "rsc_getAccount"
        | "rsc_getBalance"
        | "rsc_getAssets"
        | "rsc_getAssetBalance"
        | "rsc_getAssetBalances"
        | "rsc_getPools"
        | "rsc_getPool"
        | "rsc_quoteSwap"
        | "rsc_quoteAddLiquidity"
        | "rsc_getLpPosition"
        |         "rsc_getValidators"
        | "rsc_getFinality"
        | "rsc_getSocialProfile"
        | "rsc_getSocialProfileByHandle"
        | "rsc_getSocialFeed"
        | "rsc_getSocialPost"
        | "rsc_getSocialFollows"
        | "rsc_getSocialProfilePosts"
        | "rsc_getSocialStories"
        | "rsc_getSocialFollowers"
        | "rsc_getSocialNotices"
        | "rsc_getSocialMailbox"
        | "rsc_getSocialMedia" => MethodClass::Read,
        "rsc_getBlock"
        | "rsc_getBlockByHeight"
        | "rsc_getRawBlockRange"
        | "rsc_getStateSnapshot"
        | "rsc_getTransaction"
        | "rsc_getAccountTransactions" => MethodClass::Archive,
        "rsc_sendTransaction" | "rsc_putSocialMail" | "rsc_putSocialMedia" => MethodClass::Submit,
        _ => MethodClass::Local,
    }
}

/// En un lote manda la clase más estricta: local, luego escritura, luego archivo.
pub fn classify_body(bytes: &[u8]) -> MethodClass {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return MethodClass::Local;
    };
    let mut class = MethodClass::Read;
    let mut saw = false;
    let mut consider = |value: &Value| {
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            class = MethodClass::Local;
            saw = true;
            return;
        };
        saw = true;
        class = stricter(class, classify_method(method));
    };
    if let Some(batch) = value.as_array() {
        if batch.is_empty() {
            return MethodClass::Local;
        }
        for item in batch {
            consider(item);
        }
    } else {
        consider(&value);
    }
    if saw {
        class
    } else {
        MethodClass::Local
    }
}

fn stricter(left: MethodClass, right: MethodClass) -> MethodClass {
    fn rank(class: MethodClass) -> u8 {
        match class {
            MethodClass::Read => 0,
            MethodClass::Archive => 1,
            MethodClass::Submit => 2,
            MethodClass::Local => 3,
        }
    }
    if rank(right) > rank(left) {
        right
    } else {
        left
    }
}

pub fn rank_nodes<'a>(nodes: &'a [NodeRecord], policy: &RoutePolicy) -> Vec<&'a NodeRecord> {
    if policy.class == MethodClass::Local {
        return Vec::new();
    }
    let need = match policy.class {
        MethodClass::Read => RpcCapability::Read,
        MethodClass::Archive => RpcCapability::Archive,
        MethodClass::Submit => RpcCapability::Submit,
        MethodClass::Local => return Vec::new(),
    };
    let mut matched: Vec<&NodeRecord> = nodes
        .iter()
        .filter(|node| eligible(node, policy, need))
        .collect();
    matched.sort_by(|left, right| {
        right
            .primary_rpc
            .cmp(&left.primary_rpc)
            .then(right.finalized_height.cmp(&left.finalized_height))
            .then(right.block_height.cmp(&left.block_height))
            .then(left.peer_id.cmp(&right.peer_id))
    });
    matched
}

fn eligible(node: &NodeRecord, policy: &RoutePolicy, need: RpcCapability) -> bool {
    if node.status != "ONLINE" || node.rpc_public_url.is_none() {
        return false;
    }
    if node.network_id != policy.network_id || node.chain_id != policy.chain_id {
        return false;
    }
    if !policy.genesis_hash.is_empty() && node.genesis_hash != policy.genesis_hash {
        return false;
    }
    if node.block_height < policy.min_height || node.finalized_height < policy.min_finalized {
        return false;
    }
    let Some(kind) = NodeType::parse(&node.node_type) else {
        return false;
    };
    if !kind.allows_capability(need) {
        return false;
    }
    node.capabilities.iter().any(|item| item == need.as_str())
}

/// `https://nodo.example/rpc` → `https://nodo.example`.
pub fn rpc_origin(url: &str) -> Option<String> {
    let target = parse_http_target(url).ok()?;
    if target.path != "/rpc" {
        return None;
    }
    let host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host
    };
    let origin = match target.port {
        Some(port) => format!("{}://{}:{}", target.scheme, host, port),
        None => format!("{}://{}", target.scheme, host),
    };
    validate_operator_backend(&origin, None).ok()?;
    Some(origin)
}

pub struct RpcRouter {
    client: reqwest::Client,
    policy: RoutePolicy,
}

impl RpcRouter {
    pub fn new(policy: RoutePolicy) -> Result<Self, RouteError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| RouteError::Unavailable)?;
        Ok(Self { client, policy })
    }

    pub fn policy(&self) -> &RoutePolicy {
        &self.policy
    }

    pub async fn directory(&self, registry: &str) -> Result<Vec<NodeRecord>, RouteError> {
        load_registry(
            &self.client,
            registry,
            &self.policy.network_id,
            self.policy.chain_id,
        )
        .await
    }

    pub fn endpoints<'a>(&self, nodes: &'a [NodeRecord]) -> Vec<&'a str> {
        rank_nodes(nodes, &self.policy)
            .into_iter()
            .filter_map(|node| node.rpc_public_url.as_deref())
            .collect()
    }

    pub async fn call(&self, urls: &[String], method: &str, params: Value) -> Result<Value, RouteError> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut last = RouteError::Unavailable;
        for url in urls.iter().take(4) {
            match post_rpc(&self.client, url, &body).await {
                Ok(value) => return Ok(value),
                Err(err) => last = err,
            }
        }
        Err(last)
    }

    /// Dos lecturas. Si las dos contestan y el `result` difiere, no se elige una.
    pub async fn read_checked(
        &self,
        urls: &[String],
        method: &str,
        params: Value,
    ) -> Result<Value, RouteError> {
        if self.policy.class != MethodClass::Read && self.policy.class != MethodClass::Archive {
            return Err(RouteError::Unavailable);
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut first: Option<Value> = None;
        let mut tries = 0u32;
        for url in urls {
            if tries == 2 {
                break;
            }
            let Ok(value) = post_rpc(&self.client, url, &body).await else {
                continue;
            };
            tries = tries.saturating_add(1);
            if value.get("error").is_some() {
                return Ok(value);
            }
            match &first {
                None => first = Some(value),
                Some(previous) => {
                    if previous.get("result") != value.get("result") {
                        return Err(RouteError::Inconsistent);
                    }
                    return Ok(value);
                }
            }
        }
        first.ok_or(RouteError::Unavailable)
    }

    /// Reintenta el mismo cuerpo solo si el primer nodo no contestó HTTP.
    pub async fn submit(&self, urls: &[String], params: Value) -> Result<Value, RouteError> {
        if self.policy.class != MethodClass::Submit {
            return Err(RouteError::Unavailable);
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "rsc_sendTransaction",
            "params": params,
        });
        let mut attempts = 0u32;
        let mut last = RouteError::Unavailable;
        for url in urls {
            if attempts == 2 {
                break;
            }
            attempts = attempts.saturating_add(1);
            match post_rpc(&self.client, url, &body).await {
                Ok(value) => {
                    if value.get("error").is_some() {
                        return Err(RouteError::Rejected);
                    }
                    return Ok(value);
                }
                Err(err) => last = err,
            }
        }
        Err(last)
    }
}

pub async fn load_registry(
    client: &reqwest::Client,
    registry: &str,
    network_id: &str,
    chain_id: u32,
) -> Result<Vec<NodeRecord>, RouteError> {
    if !query_token(network_id) {
        return Err(RouteError::Unavailable);
    }
    let url = format!(
        "{}/v1/nodes?network_id={}&chain_id={}&status=ONLINE",
        registry.trim_end_matches('/'),
        network_id,
        chain_id
    );
    let response = client.get(url).send().await.map_err(|_| RouteError::Unavailable)?;
    if !response.status().is_success() {
        return Err(RouteError::Unavailable);
    }
    let value: Value = response.json().await.map_err(|_| RouteError::Unavailable)?;
    let nodes = value
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or(RouteError::Unavailable)?;
    Ok(nodes
        .iter()
        .filter_map(|item| serde_json::from_value::<NodeRecord>(item.clone()).ok())
        .collect())
}

async fn post_rpc(client: &reqwest::Client, url: &str, body: &Value) -> Result<Value, RouteError> {
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .json(body)
        .send()
        .await
        .map_err(|_| RouteError::Unavailable)?;
    if !response.status().is_success() {
        return Err(RouteError::Unavailable);
    }
    response.json().await.map_err(|_| RouteError::Unavailable)
}

fn query_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        peer: &str,
        kind: &str,
        caps: &[&str],
        height: u64,
        genesis: &str,
        primary: bool,
    ) -> NodeRecord {
        NodeRecord {
            peer_id: peer.into(),
            network_id: "rsc-public".into(),
            chain_id: 3,
            p2p_multiaddr: None,
            rpc_public_url: Some(format!("https://{peer}.example/rpc")),
            service_url: None,
            node_type: kind.into(),
            status: "ONLINE".into(),
            last_heartbeat: 1,
            registered_at: 1,
            software_version: "0.1.0".into(),
            primary_rpc: primary,
            produces_blocks: kind == "full",
            public_key_hex: "aa".into(),
            sequence: 1,
            genesis_hash: genesis.into(),
            block_height: height,
            finalized_height: height.saturating_sub(1),
            capabilities: caps.iter().map(|item| (*item).to_string()).collect(),
        }
    }

    fn policy(class: MethodClass) -> RoutePolicy {
        RoutePolicy {
            network_id: "rsc-public".into(),
            chain_id: 3,
            genesis_hash: "ab".repeat(32),
            class,
            min_height: 1,
            min_finalized: 0,
        }
    }

    #[test]
    fn rank_keeps_synced_nodes_of_the_same_genesis() {
        let genesis = "ab".repeat(32);
        let mut offline = node("down", "community", &["read"], 3, &genesis, false);
        offline.status = "OFFLINE".into();
        let all = vec![
            node("m", "mobile", &["read"], 4, &genesis, false),
            node("full", "full", &["archive", "read", "submit"], 9, &genesis, true),
            node("old", "full", &["archive", "read", "submit"], 0, &genesis, true),
            node("other", "full", &["read", "submit", "archive"], 9, &"cd".repeat(32), true),
            offline,
        ];
        let read = rank_nodes(&all, &policy(MethodClass::Read));
        assert_eq!(
            read.iter().map(|item| item.peer_id.as_str()).collect::<Vec<_>>(),
            vec!["full", "m"]
        );
        let archive = rank_nodes(&all, &policy(MethodClass::Archive));
        assert_eq!(archive.len(), 1);
        assert_eq!(archive[0].peer_id, "full");
        let submit = rank_nodes(&all, &policy(MethodClass::Submit));
        assert_eq!(submit.len(), 1);
        assert!(rank_nodes(&all, &policy(MethodClass::Local)).is_empty());
    }

    #[test]
    fn classify_treats_wallet_methods_as_local() {
        assert_eq!(classify_method("rsc_getBalance"), MethodClass::Read);
        assert_eq!(classify_method("rsc_getBlock"), MethodClass::Archive);
        assert_eq!(classify_method("rsc_sendTransaction"), MethodClass::Submit);
        assert_eq!(classify_method("rsc_createNodeLink"), MethodClass::Local);
        let batch = br#"[{"jsonrpc":"2.0","id":1,"method":"rsc_getBalance","params":{}},{"jsonrpc":"2.0","id":2,"method":"rsc_sendTransaction","params":{}}]"#;
        assert_eq!(classify_body(batch), MethodClass::Submit);
    }

    #[test]
    fn origin_strips_the_rpc_path() {
        assert_eq!(
            rpc_origin("https://rpc.reeskova-chain.xyz/rpc").as_deref(),
            Some("https://rpc.reeskova-chain.xyz")
        );
        assert!(rpc_origin("https://rpc.reeskova-chain.xyz/mobile").is_none());
        assert!(rpc_origin("http://127.0.0.1:8545/rpc").is_some());
    }
}

#[cfg(all(test, feature = "server"))]
mod http_tests {
    use super::*;
    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    async fn serve(app: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    fn router() -> RpcRouter {
        RpcRouter::new(RoutePolicy {
            network_id: "rsc-public".into(),
            chain_id: 3,
            genesis_hash: String::new(),
            class: MethodClass::Read,
            min_height: 0,
            min_finalized: 0,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn read_checked_rejects_two_different_balances() {
        let left = serve(Router::new().route(
            "/rpc",
            post(|| async { Json(json!({"jsonrpc":"2.0","id":1,"result":{"balance":"1"}})) }),
        ))
        .await;
        let right = serve(Router::new().route(
            "/rpc",
            post(|| async { Json(json!({"jsonrpc":"2.0","id":1,"result":{"balance":"2"}})) }),
        ))
        .await;
        let urls = vec![
            format!("http://{left}/rpc"),
            format!("http://{right}/rpc"),
        ];
        let err = router()
            .read_checked(&urls, "rsc_getBalance", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err, RouteError::Inconsistent);
    }

    #[tokio::test]
    async fn submit_stops_when_the_node_answers() {
        let hits = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&hits);
        let first = serve(
            Router::new()
                .route(
                    "/rpc",
                    post(|State(seen): State<Arc<AtomicU32>>| async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":-32006,"message":"transaction rejected"}}))
                    }),
                )
                .with_state(seen),
        )
        .await;
        let second_hits = Arc::new(AtomicU32::new(0));
        let second_seen = Arc::clone(&second_hits);
        let second = serve(
            Router::new()
                .route(
                    "/rpc",
                    post(|State(seen): State<Arc<AtomicU32>>| async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"jsonrpc":"2.0","id":1,"result":{"transaction_hash":"aa"}}))
                    }),
                )
                .with_state(second_seen),
        )
        .await;
        let mut policy = router();
        policy.policy.class = MethodClass::Submit;
        let err = policy
            .submit(
                &[format!("http://{first}/rpc"), format!("http://{second}/rpc")],
                json!({"signed_transaction": "ab"}),
            )
            .await
            .unwrap_err();
        assert_eq!(err, RouteError::Rejected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn submit_retries_once_when_the_first_node_is_down() {
        let hits = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&hits);
        let second = serve(
            Router::new()
                .route(
                    "/rpc",
                    post(|State(seen): State<Arc<AtomicU32>>| async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"jsonrpc":"2.0","id":1,"result":{"transaction_hash":"bb"}}))
                    }),
                )
                .with_state(seen),
        )
        .await;
        let mut policy = router();
        policy.policy.class = MethodClass::Submit;
        let value = policy
            .submit(
                &[
                    "http://127.0.0.1:1/rpc".into(),
                    format!("http://{second}/rpc"),
                ],
                json!({"signed_transaction": "ab"}),
            )
            .await
            .unwrap();
        assert_eq!(value["result"]["transaction_hash"], "bb");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
