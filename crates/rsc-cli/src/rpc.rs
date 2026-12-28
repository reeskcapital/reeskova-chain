//! Cliente JSON-RPC mínimo (HTTP bloqueante).

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

pub struct RpcClient {
    url: String,
    agent: ureq::Agent,
}

impl RpcClient {
    pub fn new(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        let url = if base.ends_with("/rpc") {
            base.to_string()
        } else {
            format!("{base}/rpc")
        };
        Self {
            url,
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(30))
                .build(),
        }
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let response = match self.agent.post(&self.url).send_json(request) {
            Ok(response) => response,
            // El servidor devuelve errores JSON-RPC con códigos HTTP 4xx.
            Err(ureq::Error::Status(_, response)) => response,
            Err(err) => bail!("cannot reach {}: {err}", self.url),
        };
        let body: Value = response
            .into_json()
            .with_context(|| format!("{method}: response is not JSON"))?;
        if let Some(error) = body.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("{method} failed: {message} (code {code})");
        }
        body.get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method}: response has no result"))
    }
}
