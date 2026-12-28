//! Gateway HTTP. Reenvía método y cuerpo sin reescribir JSON-RPC.
//!
//! El backend principal es el que configura el operador. Un failover solo
//! entra si antes se leyó el `rsc_chainId` del primario y el suplente
//! responde el mismo valor. No se reparte carga entre cadenas distintas.

use crate::route::{self, classify_body, rank_nodes, MethodClass, RoutePolicy};
use crate::util::sanitize_log;
use crate::validate::validate_operator_backend;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub rpc_backends: Vec<String>,
    pub mobile_backend: Option<String>,
    pub community_backend: Option<String>,
    pub timeout: Duration,
    pub health_ttl: Duration,
    pub rate_per_window: u32,
    pub rate_window: Duration,
    /// Un proxy en red privada (Caddy en Docker) también puede dar la IP del cliente.
    /// Loopback siempre puede. Nadie más.
    pub trust_private_proxies: bool,
    /// Wallet con frase, clave o contraseña solo por HTTPS (según `X-Forwarded-Proto`
    /// de un proxy confiable) o desde loopback.
    pub secrets_need_tls: bool,
    pub max_body: usize,
    /// Si está puesto, un primario caído puede ceder la lectura a un nodo del registro.
    pub registry_url: Option<String>,
    pub expect_network_id: Option<String>,
    pub expect_chain_id: Option<u32>,
    pub expect_genesis: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    chain_id: String,
    network_id: String,
}

struct HealthCache {
    checked: Option<Instant>,
    primary_ok: bool,
    identity: Option<Identity>,
}

#[derive(Clone)]
struct Gw {
    config: GatewayConfig,
    client: reqwest::Client,
    health: std::sync::Arc<Mutex<HealthCache>>,
    hits: std::sync::Arc<Mutex<HashMap<String, (Instant, u32)>>>,
    breaks: std::sync::Arc<Mutex<HashMap<String, (u32, Option<Instant>)>>>,
}

struct ClientAddr(SocketAddr);

impl<S> FromRequestParts<S> for ClientAddr
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0)
            .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
        Ok(ClientAddr(addr))
    }
}

pub fn validate_gateway(config: &GatewayConfig, self_port: Option<u16>) -> Result<(), String> {
    if config.rpc_backends.is_empty() {
        return Err("falta backend rpc".into());
    }
    for backend in config
        .rpc_backends
        .iter()
        .chain(config.mobile_backend.iter())
        .chain(config.community_backend.iter())
    {
        validate_operator_backend(backend, self_port).map_err(|_| "backend inválido".to_string())?;
    }
    Ok(())
}

pub fn router(config: GatewayConfig) -> Result<Router, String> {
    validate_gateway(&config, None)?;
    let client = reqwest::Client::builder()
        .timeout(config.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "cliente".to_string())?;
    let state = Gw {
        config,
        client,
        health: std::sync::Arc::new(Mutex::new(HealthCache {
            checked: None,
            primary_ok: false,
            identity: None,
        })),
        hits: std::sync::Arc::new(Mutex::new(HashMap::new())),
        breaks: std::sync::Arc::new(Mutex::new(HashMap::new())),
    };
    Ok(Router::new().fallback(proxy).with_state(state))
}

pub async fn serve(bind: SocketAddr, config: GatewayConfig) -> Result<(), String> {
    if !bind.ip().is_loopback() && std::env::var("RSC_GATEWAY_ALLOW_PUBLIC_BIND").ok().as_deref() != Some("1")
    {
        return Err("el bind debe ser loopback".into());
    }
    validate_gateway(&config, Some(bind.port()))?;
    let listener = TcpListener::bind(bind).await.map_err(|_| "bind failed".to_string())?;
    let app = router(config)?.into_make_service_with_connect_info::<SocketAddr>();
    eprintln!("gateway bind {bind}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|_| "serve".to_string())
}

async fn proxy(
    State(state): State<Gw>,
    client: ClientAddr,
    req: Request,
) -> Response {
    let caller = client_ip(&state.config, &client, req.headers());
    if let Err(response) = limit(&state, caller) {
        return response;
    }
    let secrets_blocked = state.config.secrets_need_tls
        && !caller.is_loopback()
        && !over_tls(&state.config, &client, req.headers());
    let path = req.uri().path().to_string();
    if path.starts_with("/admin") || path.starts_with("/v1/admin") || path.contains("://") || path.contains("..")
    {
        return error(StatusCode::NOT_FOUND, "not found");
    }
    if req.headers().contains_key("x-rsc-gateway") {
        return error(StatusCode::LOOP_DETECTED, "proxy loop");
    }
    if *req.method() == Method::OPTIONS {
        let mut response = Response::new(axum::body::Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        apply_browser_cors(&mut response, req.headers());
        return response;
    }
    if !matches!(
        *req.method(),
        Method::GET | Method::POST | Method::HEAD | Method::OPTIONS
    ) {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let kind = match route_kind(&path) {
        Some(kind) => kind,
        None => return error(StatusCode::NOT_FOUND, "not found"),
    };
    let max_body = if path == "/media" { MEDIA_MAX_BODY } else { state.config.max_body };
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, max_body).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large"),
    };
    if path == "/rpc" && blocks_private_method(&bytes) {
        return error(StatusCode::FORBIDDEN, "unauthorized");
    }
    if secrets_blocked && carries_wallet_secret(&path, &bytes) {
        return error(StatusCode::FORBIDDEN, "https required");
    }
    let backend = match kind {
        RouteKind::Rpc => match pick_rpc(&state).await {
            Some(backend) => backend,
            None => {
                return forward_registry(
                    &state,
                    &path,
                    parts.uri.query(),
                    &parts.method,
                    &parts.headers,
                    bytes,
                )
                .await
            }
        },
        RouteKind::Mobile => match state.config.mobile_backend.clone() {
            Some(backend) => backend,
            None => return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable"),
        },
        RouteKind::Community => match state.config.community_backend.clone() {
            Some(backend) => backend,
            None => return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable"),
        },
    };
    if !healthy_enough(&state, &backend, kind).await {
        return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable");
    }
    forward(&state, &backend, &path, parts.uri.query(), &parts.method, &parts.headers, bytes).await
}

/// `POST /media` sube fotos y videos en bytes crudos; la descarga la sirve Caddy desde disco.
const MEDIA_MAX_BODY: usize = 50 * 1024 * 1024;
const MEDIA_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteKind {
    Rpc,
    Mobile,
    Community,
}

fn route_kind(path: &str) -> Option<RouteKind> {
    if path == "/rpc" || path == "/health" || path == "/peer" || path == "/swap" || path.starts_with("/swap/")
        || path == "/wallet" || path.starts_with("/wallet/") || path == "/media"
    {
        Some(RouteKind::Rpc)
    } else if path == "/mobile" || path.starts_with("/mobile/") {
        Some(RouteKind::Mobile)
    } else if path == "/community" || path.starts_with("/community/") {
        Some(RouteKind::Community)
    } else {
        None
    }
}

async fn healthy_enough(state: &Gw, backend: &str, kind: RouteKind) -> bool {
    match kind {
        RouteKind::Rpc => refresh_rpc(state).await,
        RouteKind::Mobile => probe_ready(&state.client, backend, "/mobile").await,
        RouteKind::Community => probe_ready(&state.client, backend, "/community").await,
    }
}

async fn probe_ready(client: &reqwest::Client, backend: &str, path: &str) -> bool {
    let url = format!("{}{}", backend.trim_end_matches('/'), path);
    match client
        .get(url)
        .header("x-rsc-gateway", "1")
        .send()
        .await
    {
        Ok(response) => response.status().is_success(),
        Err(_) => false,
    }
}

async fn pick_rpc(state: &Gw) -> Option<String> {
    if !refresh_rpc(state).await {
        return None;
    }
    let (primary_ok, expected) = {
        let cache = state.health.lock().ok()?;
        (cache.primary_ok, cache.identity.clone())
    };
    if primary_ok && expected.is_some() {
        return state.config.rpc_backends.first().cloned();
    }
    let expected = expected?;
    for backend in state.config.rpc_backends.iter().skip(1) {
        if probe_health(&state.client, backend).await {
            if fetch_identity(&state.client, backend).await.as_ref() == Some(&expected) {
                return Some(backend.clone());
            }
            eprintln!("gateway failover rechazado: identidad distinta");
        }
    }
    None
}

async fn refresh_rpc(state: &Gw) -> bool {
    let fresh = state
        .health
        .lock()
        .ok()
        .and_then(|cache| cache.checked)
        .map(|checked| checked.elapsed() < state.config.health_ttl && !state.config.health_ttl.is_zero())
        .unwrap_or(false);
    if fresh {
        return state
            .health
            .lock()
            .map(|cache| cache.primary_ok || (state.config.rpc_backends.len() > 1 && cache.identity.is_some()))
            .unwrap_or(false);
    }
    let Some(primary) = state.config.rpc_backends.first().cloned() else {
        return false;
    };
    let ok = probe_health(&state.client, &primary).await;
    let identity = if ok {
        fetch_identity(&state.client, &primary).await
    } else {
        None
    };
    if let Ok(mut cache) = state.health.lock() {
        if identity.is_some() {
            cache.identity = identity;
        }
        cache.primary_ok = ok && cache.identity.is_some();
        cache.checked = Some(Instant::now());
        let failover = state.config.rpc_backends.len() > 1 && cache.identity.is_some();
        return cache.primary_ok || failover;
    }
    false
}

async fn probe_health(client: &reqwest::Client, backend: &str) -> bool {
    let url = format!("{}/health", backend.trim_end_matches('/'));
    let Ok(response) = client
        .get(url)
        .header("x-rsc-gateway", "1")
        .send()
        .await
    else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let Ok(bytes) = response.bytes().await else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.get("status")?.as_str().map(|status| status == "ok"))
        .unwrap_or(false)
}

async fn rpc_result(client: &reqwest::Client, backend: &str, body: &str) -> Option<Value> {
    let url = format!("{}/rpc", backend.trim_end_matches('/'));
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-rsc-gateway", "1")
        .body(body.to_owned())
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("error").is_some() {
        return None;
    }
    Some(value.get("result")?.clone())
}

/// Acepta el backend solo si `rsc_chainId` y `rsc_getNodeInfo` coinciden.
async fn fetch_identity(client: &reqwest::Client, backend: &str) -> Option<Identity> {
    let chain = rpc_result(
        client,
        backend,
        r#"{"jsonrpc":"2.0","id":1,"method":"rsc_chainId","params":{}}"#,
    )
    .await?
    .as_str()?
    .to_owned();
    let info = rpc_result(
        client,
        backend,
        r#"{"jsonrpc":"2.0","id":1,"method":"rsc_getNodeInfo","params":{}}"#,
    )
    .await?;
    let network_id = info.get("network_id")?.as_str()?.to_owned();
    let info_chain = info.get("chain_id")?.as_str()?;
    if chain.is_empty() || network_id.is_empty() || info_chain != chain {
        return None;
    }
    Some(Identity {
        chain_id: chain,
        network_id,
    })
}

async fn forward_registry(
    state: &Gw,
    path: &str,
    query: Option<&str>,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    if query_rejected(query) {
        return error(StatusCode::BAD_REQUEST, "invalid request");
    }
    let Some(registry) = state.config.registry_url.clone() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable");
    };
    let class = classify_body(&body);
    if class == MethodClass::Local {
        return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable");
    }
    let Some((network, chain, genesis)) = expected_directory(state) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable");
    };
    let Ok(nodes) = route::load_registry(&state.client, &registry, &network, chain).await else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable");
    };
    let policy = RoutePolicy {
        network_id: network.clone(),
        chain_id: chain,
        genesis_hash: genesis,
        class,
        min_height: 1,
        min_finalized: 0,
    };
    let ranked = rank_nodes(&nodes, &policy);
    let limit = if class == MethodClass::Submit { 2 } else { 3 };
    let mut tried = 0u32;
    for node in ranked {
        if tried >= limit {
            break;
        }
        let Some(url) = node.rpc_public_url.as_deref() else {
            continue;
        };
        let Some(origin) = route::rpc_origin(url) else {
            continue;
        };
        if circuit_open(state, &origin) {
            continue;
        }
        if !probe_health(&state.client, &origin).await {
            note_fail(state, &origin);
            continue;
        }
        let Some(identity) = fetch_identity(&state.client, &origin).await else {
            note_fail(state, &origin);
            continue;
        };
        if identity.network_id != network || identity.chain_id != chain.to_string() {
            eprintln!("gateway registro rechazado: identidad distinta");
            continue;
        }
        tried = tried.saturating_add(1);
        match forward_transport(state, &origin, path, query, method, headers, body.clone()).await {
            Ok(response) => {
                note_ok(state, &origin);
                return response;
            }
            Err(()) => note_fail(state, &origin),
        }
    }
    error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable")
}

fn expected_directory(state: &Gw) -> Option<(String, u32, String)> {
    if let (Some(network), Some(chain)) = (
        state.config.expect_network_id.clone(),
        state.config.expect_chain_id,
    ) {
        return Some((
            network,
            chain,
            state.config.expect_genesis.clone().unwrap_or_default(),
        ));
    }
    let cache = state.health.lock().ok()?;
    let identity = cache.identity.clone()?;
    let chain = identity.chain_id.parse().ok()?;
    Some((
        identity.network_id,
        chain,
        state.config.expect_genesis.clone().unwrap_or_default(),
    ))
}

fn circuit_open(state: &Gw, backend: &str) -> bool {
    let Ok(guard) = state.breaks.lock() else {
        return false;
    };
    match guard.get(backend) {
        Some((_, Some(until))) if Instant::now() < *until => true,
        _ => false,
    }
}

fn note_fail(state: &Gw, backend: &str) {
    let Ok(mut guard) = state.breaks.lock() else {
        return;
    };
    let entry = guard.entry(backend.to_string()).or_insert((0, None));
    entry.0 = entry.0.saturating_add(1);
    if entry.0 >= 3 {
        entry.1 = Some(Instant::now() + Duration::from_secs(15));
        entry.0 = 0;
    }
}

fn note_ok(state: &Gw, backend: &str) {
    if let Ok(mut guard) = state.breaks.lock() {
        guard.remove(backend);
    }
}

async fn forward(
    state: &Gw,
    backend: &str,
    path: &str,
    query: Option<&str>,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    if query_rejected(query) {
        return error(StatusCode::BAD_REQUEST, "invalid request");
    }
    match forward_transport(state, backend, path, query, method, headers, body).await {
        Ok(response) => response,
        Err(()) => error(StatusCode::SERVICE_UNAVAILABLE, "backend unavailable"),
    }
}

async fn forward_transport(
    state: &Gw,
    backend: &str,
    path: &str,
    query: Option<&str>,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, ()> {
    let mut url = format!("{}{}", backend.trim_end_matches('/'), path);
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    let method = method.clone();
    let mut builder = state
        .client
        .request(method, &url)
        .header("x-rsc-gateway", "1")
        .body(body.to_vec());
    if path == "/media" {
        builder = builder.timeout(MEDIA_TIMEOUT);
    }
    if let Some(value) = headers.get(axum::http::header::CONTENT_TYPE) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, value);
    }
    if let Some(value) = headers.get(axum::http::header::ACCEPT) {
        builder = builder.header(axum::http::header::ACCEPT, value);
    }
    match builder.send().await {
        Ok(response) => {
            let status = StatusCode::from_u16(response.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .cloned();
            match response.bytes().await {
                Ok(bytes) => {
                    let mut out = Response::new(axum::body::Body::from(bytes));
                    *out.status_mut() = status;
                    if let Some(content_type) = content_type {
                        if let Ok(value) = HeaderValue::from_bytes(content_type.as_bytes()) {
                            out.headers_mut().insert(axum::http::header::CONTENT_TYPE, value);
                        }
                    }
                    apply_browser_cors(&mut out, headers);
                    Ok(out)
                }
                Err(_) => {
                    eprintln!("gateway upstream error {}", sanitize_log(backend));
                    Err(())
                }
            }
        }
        Err(_) => {
            eprintln!("gateway upstream unavailable {}", sanitize_log(backend));
            Err(())
        }
    }
}

fn apply_browser_cors(response: &mut Response, headers: &HeaderMap) {
    let Some(origin) = headers.get("origin").and_then(|value| value.to_str().ok()) else {
        return;
    };
    if origin.len() > 200
        || !(origin.starts_with("https://") || origin.starts_with("http://"))
        || origin.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return;
    }
    let Ok(value) = HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, authorization"),
    );
}

fn query_rejected(query: Option<&str>) -> bool {
    query.is_some_and(|query| query.contains("token=") || query.contains("://"))
}

/// Deciden la wallet que cobra el nodo. Solo se llaman en la máquina del nodo.
const OPERATOR_METHODS: &[&str] = &["rsc_createNodeLink", "rsc_linkNodeWallet"];

fn blocks_private_method(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let private = |value: &Value| {
        value
            .get("method")
            .and_then(Value::as_str)
            .map(|method| method.starts_with("rsc_admin") || OPERATOR_METHODS.contains(&method))
            .unwrap_or(false)
    };
    if let Some(batch) = value.as_array() {
        batch.iter().any(private)
    } else {
        private(&value)
    }
}

/// Devuelven o reciben frase, clave privada o contraseña.
const WALLET_SECRET_METHODS: &[&str] = &[
    "rsc_createNamedWallet",
    "rsc_openWallet",
    "rsc_resetWalletPassword",
];

fn carries_wallet_secret(path: &str, body: &[u8]) -> bool {
    if matches!(path, "/wallet/create" | "/wallet/login" | "/wallet/password") {
        return true;
    }
    if path != "/rpc" {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let secret = |value: &Value| {
        value
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| WALLET_SECRET_METHODS.contains(&method))
    };
    match value.as_array() {
        Some(batch) => batch.iter().any(secret),
        None => secret(&value),
    }
}

/// HTTPS terminado por un proxy confiable. El gateway mismo solo habla HTTP.
fn over_tls(config: &GatewayConfig, client: &ClientAddr, headers: &HeaderMap) -> bool {
    trusted_proxy(config, client.0.ip())
        && headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

/// Tope de IPs distintas en memoria. Al llegar, se descartan las ventanas vencidas.
const MAX_TRACKED_CLIENTS: usize = 10_000;

fn trusted_proxy(config: &GatewayConfig, ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        other => other,
    };
    if ip.is_loopback() {
        return true;
    }
    config.trust_private_proxies
        && match ip {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
        }
}

/// IP que cuenta para el límite. Detrás de un proxy confiable es la última de
/// `X-Forwarded-For`: la que agregó ese proxy, no la que mandó el cliente.
fn client_ip(config: &GatewayConfig, client: &ClientAddr, headers: &HeaderMap) -> IpAddr {
    let peer = client.0.ip();
    if !trusted_proxy(config, peer) {
        return peer;
    }
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|last| last.trim().parse::<IpAddr>().ok())
        .unwrap_or(peer)
}

fn limit(state: &Gw, caller: IpAddr) -> Result<(), Response> {
    if state.config.rate_per_window == 0 {
        return Ok(());
    }
    let mut hits = state
        .hits
        .lock()
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "storage"))?;
    let now = Instant::now();
    if hits.len() >= MAX_TRACKED_CLIENTS {
        let window = state.config.rate_window;
        hits.retain(|_, (start, _)| now.duration_since(*start) < window);
        if hits.len() >= MAX_TRACKED_CLIENTS {
            return Err(error(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
        }
    }
    let entry = hits.entry(caller.to_string()).or_insert((now, 0));
    if now.duration_since(entry.0) >= state.config.rate_window {
        *entry = (now, 0);
    }
    if entry.1 >= state.config.rate_per_window {
        return Err(error(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
    }
    entry.1 = entry.1.saturating_add(1);
    Ok(())
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicU32, Ordering};

    async fn serve_app(app: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });
        addr
    }

    fn rpc_app(chain: &'static str, network: &'static str, fail_health_after: u32) -> Router {
        let hits = std::sync::Arc::new(AtomicU32::new(0));
        let hits_health = std::sync::Arc::clone(&hits);
        Router::new()
            .route(
                "/health",
                get(move || {
                    let hits = std::sync::Arc::clone(&hits_health);
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if fail_health_after > 0 && n >= fail_health_after {
                            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status":"down"})))
                        } else {
                            (StatusCode::OK, Json(json!({"status":"ok"})))
                        }
                    }
                }),
            )
            .route(
                "/rpc",
                post(move |body: Bytes| async move {
                    if body.windows(15).any(|window| window == b"rsc_getNodeInfo") {
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "chain_id": chain, "network_id": network }
                        }))
                        .into_response()
                    } else if body.windows(11).any(|window| window == b"rsc_chainId") {
                        Json(json!({"jsonrpc":"2.0","id":1,"result": chain})).into_response()
                    } else if body.windows(9).any(|window| window == b"rsc_admin") {
                        Json(json!({"jsonrpc":"2.0","id":1,"result":"should-not-pass"})).into_response()
                    } else {
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                            .into_response()
                    }
                }),
            )
    }

    #[tokio::test]
    async fn proxies_json_rpc_unchanged_and_blocks_admin_and_loops() {
        let backend = serve_app(rpc_app("3", "rsc-public", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{backend}")],
                mobile_backend: None,
                community_backend: None,
                timeout: Duration::from_secs(2),
                health_ttl: Duration::from_secs(30),
                rate_per_window: 20,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: None,
                expect_network_id: None,
                expect_chain_id: None,
                expect_genesis: None,
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let payload = r#"{"jsonrpc":"2.0","id":9,"method":"rsc_getStatus","params":[]}"#;
        let response = client
            .post(format!("http://{gateway}/rpc"))
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = response.bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), payload.as_bytes());

        let admin = client
            .post(format!("http://{gateway}/rpc"))
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"rsc_adminCreditAsset","params":{}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(admin.status(), 403);
        let admin_body = admin.text().await.unwrap();
        assert!(!admin_body.contains("should-not-pass"));
        assert!(!admin_body.contains("\"result\""));

        let looped = client
            .get(format!("http://{gateway}/health"))
            .header("x-rsc-gateway", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(looped.status(), 508);

        let hidden = client
            .get(format!("http://{gateway}/v1/admin/expire"))
            .send()
            .await
            .unwrap();
        assert_eq!(hidden.status(), 404);
    }

    #[tokio::test]
    async fn unhealthy_primary_fails_over_only_with_same_chain() {
        let primary = serve_app(rpc_app("3", "rsc-public", 1)).await;
        let same = serve_app(rpc_app("3", "rsc-public", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{primary}"), format!("http://{same}")],
                mobile_backend: None,
                community_backend: None,
                timeout: Duration::from_secs(2),
                health_ttl: Duration::ZERO,
                rate_per_window: 50,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: None,
                expect_network_id: None,
                expect_chain_id: None,
                expect_genesis: None,
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let payload = r#"{"jsonrpc":"2.0","id":9,"method":"rsc_getStatus","params":[]}"#;
        let first = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(first.bytes().await.unwrap().as_ref(), payload.as_bytes());

        let second = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 200);
        assert_eq!(second.bytes().await.unwrap().as_ref(), payload.as_bytes());
    }

    #[tokio::test]
    async fn refuses_failover_when_chain_id_differs() {
        let primary = serve_app(rpc_app("3", "rsc-public", 1)).await;
        let other = serve_app(rpc_app("9", "rsc-public", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{primary}"), format!("http://{other}")],
                mobile_backend: None,
                community_backend: None,
                timeout: Duration::from_secs(2),
                health_ttl: Duration::ZERO,
                rate_per_window: 50,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: None,
                expect_network_id: None,
                expect_chain_id: None,
                expect_genesis: None,
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let payload = r#"{"jsonrpc":"2.0","id":9,"method":"rsc_getStatus","params":[]}"#;
        let first = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        let second = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 503);
        let text = second.text().await.unwrap();
        assert!(text.contains("backend unavailable"));
        assert!(!text.contains("\"result\""));
    }

    #[tokio::test]
    async fn refuses_failover_when_network_id_differs() {
        let primary = serve_app(rpc_app("3", "rsc-public", 1)).await;
        let other = serve_app(rpc_app("3", "devnet", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{primary}"), format!("http://{other}")],
                mobile_backend: None,
                community_backend: None,
                timeout: Duration::from_secs(2),
                health_ttl: Duration::ZERO,
                rate_per_window: 50,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: None,
                expect_network_id: None,
                expect_chain_id: None,
                expect_genesis: None,
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let payload = r#"{"jsonrpc":"2.0","id":9,"method":"rsc_getStatus","params":[]}"#;
        let first = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        let second = client
            .post(format!("http://{gateway}/rpc"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 503);
    }

    #[test]
    fn rejects_metadata_backend_and_self_port() {
        let config = GatewayConfig {
            rpc_backends: vec!["http://169.254.169.254".into()],
            mobile_backend: None,
            community_backend: None,
            timeout: Duration::from_secs(1),
            health_ttl: Duration::from_secs(1),
            rate_per_window: 1,
            rate_window: Duration::from_secs(60),
            trust_private_proxies: false,
            secrets_need_tls: false,
            max_body: 1024,
            registry_url: None,
            expect_network_id: None,
            expect_chain_id: None,
            expect_genesis: None,
        };
        assert!(validate_gateway(&config, Some(8544)).is_err());
        let looped = GatewayConfig {
            rpc_backends: vec!["http://127.0.0.1:8544".into()],
            ..config
        };
        assert!(validate_gateway(&looped, Some(8544)).is_err());
    }

    #[tokio::test]
    async fn mobile_health_is_its_own_path() {
        let mobile = serve_app(
            Router::new().route("/mobile", get(|| async { Json(json!({"linked": false})) })),
        )
        .await;
        let down = "http://127.0.0.1:1";
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![down.into()],
                mobile_backend: Some(format!("http://{mobile}")),
                community_backend: Some(down.into()),
                timeout: Duration::from_secs(2),
                health_ttl: Duration::from_secs(30),
                rate_per_window: 20,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: None,
                expect_network_id: None,
                expect_chain_id: None,
                expect_genesis: None,
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let ok = client
            .get(format!("http://{gateway}/mobile"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        let community = client
            .get(format!("http://{gateway}/community"))
            .send()
            .await
            .unwrap();
        assert_eq!(community.status(), 503);
        assert!(community.text().await.unwrap().contains("backend unavailable"));
    }

    #[tokio::test]
    async fn registry_read_uses_a_limited_node_and_archive_does_not() {
        let reader = serve_app(rpc_app("3", "rsc-public", 0)).await;
        let genesis = "ab".repeat(32);
        let record = json!({
            "peer_id": "12D3KooWReader",
            "network_id": "rsc-public",
            "chain_id": 3,
            "p2p_multiaddr": null,
            "rpc_public_url": format!("http://{reader}/rpc"),
            "service_url": null,
            "node_type": "community",
            "status": "ONLINE",
            "last_heartbeat": 10,
            "registered_at": 10,
            "software_version": "0.1.0",
            "primary_rpc": false,
            "produces_blocks": false,
            "public_key_hex": "aa",
            "sequence": 1,
            "genesis_hash": genesis,
            "block_height": 4,
            "finalized_height": 3,
            "capabilities": ["read"]
        });
        let registry = serve_app(Router::new().route(
            "/v1/nodes",
            get(move || {
                let record = record.clone();
                async move { Json(json!({"nodes": [record]})) }
            }),
        ))
        .await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec!["http://127.0.0.1:1".into()],
                mobile_backend: None,
                community_backend: None,
                timeout: Duration::from_secs(1),
                health_ttl: Duration::from_secs(30),
                rate_per_window: 20,
                rate_window: Duration::from_secs(60),
                trust_private_proxies: false,
                secrets_need_tls: false,
                max_body: 1024 * 1024,
                registry_url: Some(format!("http://{registry}")),
                expect_network_id: Some("rsc-public".into()),
                expect_chain_id: Some(3),
                expect_genesis: Some(genesis),
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let read = client
            .post(format!("http://{gateway}/rpc"))
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"rsc_getBalance","params":{}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(read.status(), 200);
        let archive = client
            .post(format!("http://{gateway}/rpc"))
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"rsc_getBlock","params":{}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(archive.status(), 503);
    }

    fn proxy_config(trust_private_proxies: bool) -> GatewayConfig {
        GatewayConfig {
            rpc_backends: vec!["http://127.0.0.1:1".into()],
            mobile_backend: None,
            community_backend: None,
            timeout: Duration::from_secs(1),
            health_ttl: Duration::from_secs(1),
            rate_per_window: 1,
            rate_window: Duration::from_secs(60),
            trust_private_proxies,
            secrets_need_tls: false,
            max_body: 1024,
            registry_url: None,
            expect_network_id: None,
            expect_chain_id: None,
            expect_genesis: None,
        }
    }

    fn forwarded(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn client_ip_trusts_forwarded_for_only_from_a_trusted_proxy() {
        let loopback = ClientAddr("127.0.0.1:4000".parse().unwrap());
        let docker = ClientAddr("172.18.0.3:4000".parse().unwrap());
        let outside = ClientAddr("198.51.100.7:4000".parse().unwrap());
        let spoofed = forwarded("10.9.9.9, 203.0.113.5");
        let real: IpAddr = "203.0.113.5".parse().unwrap();

        assert_eq!(client_ip(&proxy_config(false), &loopback, &spoofed), real);
        assert_eq!(client_ip(&proxy_config(false), &docker, &spoofed), docker.0.ip());
        assert_eq!(client_ip(&proxy_config(true), &docker, &spoofed), real);
        assert_eq!(client_ip(&proxy_config(true), &outside, &spoofed), outside.0.ip());
        assert_eq!(
            client_ip(&proxy_config(true), &loopback, &forwarded("basura")),
            loopback.0.ip()
        );
        assert_eq!(client_ip(&proxy_config(true), &loopback, &HeaderMap::new()), loopback.0.ip());
    }

    #[tokio::test]
    async fn rate_limit_counts_each_forwarded_client_apart() {
        let backend = serve_app(rpc_app("3", "rsc-public", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{backend}")],
                rate_per_window: 1,
                ..proxy_config(false)
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let send = |ip: &'static str| {
            client
                .get(format!("http://{gateway}/health"))
                .header("x-forwarded-for", ip)
                .send()
        };
        assert_eq!(send("203.0.113.1").await.unwrap().status(), 200);
        assert_eq!(send("203.0.113.1").await.unwrap().status(), 429);
        assert_eq!(send("203.0.113.2").await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn wallet_secrets_need_https_behind_the_proxy() {
        let backend = serve_app(rpc_app("3", "rsc-public", 0)).await;
        let gateway = serve_app(
            router(GatewayConfig {
                rpc_backends: vec![format!("http://{backend}")],
                rate_per_window: 50,
                secrets_need_tls: true,
                ..proxy_config(false)
            })
            .unwrap(),
        )
        .await;
        let client = reqwest::Client::new();
        let create = r#"{"jsonrpc":"2.0","id":1,"method":"rsc_openWallet","params":{"name":"a","seed_phrase":"b","password":"c"}}"#;
        let status = r#"{"jsonrpc":"2.0","id":1,"method":"rsc_getStatus","params":{}}"#;
        let send = |body: &'static str, proto: &'static str| {
            client
                .post(format!("http://{gateway}/rpc"))
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.4")
                .header("x-forwarded-proto", proto)
                .body(body)
                .send()
        };
        assert_eq!(send(create, "http").await.unwrap().status(), 403);
        assert_eq!(send(create, "https").await.unwrap().status(), 200);
        assert_eq!(send(status, "http").await.unwrap().status(), 200);
        let login = client
            .post(format!("http://{gateway}/wallet/login"))
            .header("x-forwarded-for", "203.0.113.4")
            .header("x-forwarded-proto", "http")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 403);
        let local = client
            .post(format!("http://{gateway}/rpc"))
            .header("content-type", "application/json")
            .body(create)
            .send()
            .await
            .unwrap();
        assert_eq!(local.status(), 200);
    }

    #[test]
    fn operator_methods_never_cross_the_gateway() {
        for body in [
            r#"{"jsonrpc":"2.0","id":1,"method":"rsc_createNodeLink","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"rsc_linkNodeWallet","params":{"seed_phrase":"x"}}"#,
            r#"[{"jsonrpc":"2.0","id":1,"method":"rsc_getStatus"},{"jsonrpc":"2.0","id":2,"method":"rsc_linkNodeWallet"}]"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"rsc_adminCreditAsset","params":{}}"#,
        ] {
            assert!(blocks_private_method(body.as_bytes()), "{body}");
        }
        assert!(!blocks_private_method(
            br#"{"jsonrpc":"2.0","id":1,"method":"rsc_getStatus","params":{}}"#
        ));
    }
}
