//! Flujo de alto nivel: firmar, enviar, esperar el recibo.

use crate::keyfile::Wallet;
use crate::rpc::RpcClient;
use anyhow::{anyhow, bail, Context, Result};
use rsc_contracts::{ContractCall, ContractCallKind, MAX_TX_GAS};
use rsc_ledger::Transaction;
use serde_json::{json, Value};
use std::io::Write;
use std::time::{Duration, Instant};

pub const GAS_STORE: u64 = MAX_TX_GAS;
pub const GAS_DEFAULT: u64 = 3_000_000;

pub struct Client {
    pub rpc: RpcClient,
    pub wait: Duration,
}

impl Client {
    pub fn new(url: &str, wait: Duration) -> Self {
        Self {
            rpc: RpcClient::new(url),
            wait,
        }
    }

    pub fn nonce(&self, address: &str) -> Result<u64> {
        let account = self
            .rpc
            .call("rsc_getAccount", json!({ "account": address }))
            .with_context(|| {
                format!("account {address} not found on chain; fund it before sending transactions")
            })?;
        account
            .get("nonce")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("account response has no nonce"))
    }

    /// Firma `call`, la envía y espera el recibo. Falla si la ejecución falló.
    pub fn send(&self, wallet: &Wallet, call: &ContractCall) -> Result<Value> {
        let sender = wallet.account();
        let nonce = self.nonce(&wallet.address())?;
        let (_, wire) = Transaction::signed_contract_v2(sender, nonce, call.encode(), &wallet.key)
            .map_err(|e| anyhow!("cannot sign transaction: {e}"))?;
        let submitted = self.rpc.call(
            "rsc_sendTransaction",
            json!({ "signed_transaction": hex::encode(&wire) }),
        )?;
        let hash = submitted
            .get("transaction_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("node returned no transaction hash"))?
            .to_string();
        eprintln!("tx {hash} sent, waiting for inclusion...");
        let receipt = self.receipt(&hash)?;
        if receipt.get("success").and_then(Value::as_bool) != Some(true) {
            let reason = receipt
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            bail!(
                "contract call failed: {reason} (gas used {}; the fee was still charged)\n{}",
                receipt.get("gas_used").unwrap_or(&Value::Null),
                serde_json::to_string_pretty(&receipt)?
            );
        }
        Ok(receipt)
    }

    pub fn receipt(&self, tx_hash: &str) -> Result<Value> {
        let deadline = Instant::now() + self.wait;
        loop {
            let last = match self
                .rpc
                .call("rsc_getContractReceipt", json!({ "tx_hash": tx_hash }))
            {
                Ok(receipt) => return Ok(receipt),
                Err(err) => err.to_string(),
            };
            if Instant::now() >= deadline {
                bail!(
                    "transaction {tx_hash} was not included in {}s: {last}",
                    self.wait.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(1000));
            eprint!(".");
            let _ = std::io::stderr().flush();
        }
    }

    pub fn store(&self, wallet: &Wallet, wasm: Vec<u8>, gas_limit: u64) -> Result<u64> {
        let receipt = self.send(
            wallet,
            &ContractCall {
                gas_limit,
                kind: ContractCallKind::StoreCode { wasm },
            },
        )?;
        receipt
            .get("code_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("receipt has no code_id"))
    }

    pub fn instantiate(
        &self,
        wallet: &Wallet,
        code_id: u64,
        label: &str,
        msg: Vec<u8>,
        funds: u128,
        gas_limit: u64,
    ) -> Result<String> {
        let receipt = self.send(
            wallet,
            &ContractCall {
                gas_limit,
                kind: ContractCallKind::Instantiate {
                    code_id,
                    funds,
                    label: label.to_string(),
                    msg,
                },
            },
        )?;
        receipt
            .get("contract")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("receipt has no contract address"))
    }

    pub fn execute(
        &self,
        wallet: &Wallet,
        contract: [u8; 32],
        msg: Vec<u8>,
        funds: u128,
        gas_limit: u64,
    ) -> Result<Value> {
        self.send(
            wallet,
            &ContractCall {
                gas_limit,
                kind: ContractCallKind::Execute {
                    contract,
                    funds,
                    msg,
                },
            },
        )
    }

    pub fn query(&self, contract: &str, msg: Value) -> Result<Value> {
        self.rpc
            .call("rsc_queryContract", json!({ "contract": contract, "msg": msg }))
    }
}
