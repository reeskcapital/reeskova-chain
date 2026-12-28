//! Historial por cuenta: transferencias nativas y operaciones AMM incluidas en la cadena canónica.
//!
//! Vive en memoria. Al arrancar recorre la cadena; después, cada consulta lee solo
//! los bloques que no vio. Si el tip ya no desciende de lo indexado, recorta desde
//! el último bloque en común y vuelve a leer desde ahí.
//!
//! `seq` es la posición de la entrada en el índice. Es el cursor de `before`.

use std::collections::HashMap;
use std::sync::Mutex;

use rsc_chain::{Block, ChainStore, RocksDbChainStore};
use rsc_core::{BlockHash, BlockHeight};
use rsc_ledger::{Transaction, TransactionPayload};
use rsc_rpc::encode_hex;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum Kind {
    Transfer,
    TransferAsset,
    Amm,
    Contract,
}

struct Entry {
    hash: [u8; 32],
    block_hash: [u8; 32],
    height: u64,
    timestamp: u64,
    from: [u8; 32],
    to: Option<[u8; 32]>,
    amount: u128,
    nonce: u64,
    kind: Kind,
}

#[derive(Default)]
struct Index {
    /// Hash canónico por altura, desde el génesis.
    hashes: Vec<BlockHash>,
    entries: Vec<Entry>,
    by_account: HashMap<[u8; 32], Vec<usize>>,
}

impl Index {
    fn cut(&mut self, height: usize) {
        if height >= self.hashes.len() {
            return;
        }
        self.hashes.truncate(height);
        let keep = self.entries.partition_point(|entry| entry.height < height as u64);
        self.entries.truncate(keep);
        self.by_account.clear();
        for pos in 0..self.entries.len() {
            self.link(pos);
        }
    }

    fn link(&mut self, pos: usize) {
        let (from, to) = (self.entries[pos].from, self.entries[pos].to);
        self.by_account.entry(from).or_default().push(pos);
        if let Some(to) = to.filter(|to| *to != from) {
            self.by_account.entry(to).or_default().push(pos);
        }
    }

    fn ingest(&mut self, hash: BlockHash, block: &Block) -> Result<(), String> {
        if block.header.height.0 != self.hashes.len() as u64 {
            return Err("altura inconsistente".into());
        }
        for raw in &block.transactions {
            if rsc_ledger::is_block_note(&raw.0) {
                continue;
            }
            let Ok(tx) = Transaction::from_canonical_bytes(&raw.0) else {
                continue;
            };
            let (to, amount, kind) = match &tx.payload {
                TransactionPayload::Transfer { recipient, amount } => {
                    (Some(recipient.0), *amount, Kind::Transfer)
                }
                TransactionPayload::TransferAsset {
                    recipient, amount, ..
                } => (Some(recipient.0), *amount, Kind::TransferAsset),
                TransactionPayload::IssueAsset {
                    recipient, amount, ..
                } => (Some(recipient.0), *amount, Kind::TransferAsset),
                TransactionPayload::RedeemAsset { amount, .. } => {
                    (None, *amount, Kind::TransferAsset)
                }
                TransactionPayload::Amm { .. } => (None, 0, Kind::Amm),
                TransactionPayload::Contract { call } => {
                    match rsc_contracts::ContractCall::decode(call) {
                        Ok(decoded) => match decoded.kind {
                            rsc_contracts::ContractCallKind::Execute {
                                contract, funds, ..
                            } => (Some(contract), funds, Kind::Contract),
                            rsc_contracts::ContractCallKind::Instantiate { funds, .. } => {
                                (None, funds, Kind::Contract)
                            }
                            rsc_contracts::ContractCallKind::StoreCode { .. } => {
                                (None, 0, Kind::Contract)
                            }
                        },
                        Err(_) => (None, 0, Kind::Contract),
                    }
                }
                TransactionPayload::CreateAccount { .. } => continue,
            };
            self.entries.push(Entry {
                hash: *tx.id().0.as_bytes(),
                block_hash: hash.0 .0,
                height: block.header.height.0,
                timestamp: block.header.timestamp.0,
                from: tx.sender.0,
                to,
                amount,
                nonce: tx.nonce,
                kind,
            });
            self.link(self.entries.len() - 1);
        }
        self.hashes.push(hash);
        Ok(())
    }
}

#[derive(Default)]
pub struct AccountTxBook {
    index: Mutex<Index>,
}

impl AccountTxBook {
    /// Lee los bloques canónicos que faltan. Quien llama tiene el lock de la cadena.
    pub fn catch_up(&self, store: &RocksDbChainStore) -> Result<(), String> {
        let tip = store
            .get_canonical_tip()
            .map_err(|err| err.to_string())?
            .ok_or("falta tip")?;
        let mut index = self.index.lock().map_err(|_| "índice bloqueado")?;
        if index.hashes.last() == Some(&tip) {
            return Ok(());
        }
        let mut fresh = Vec::new();
        let mut current = tip;
        let keep = loop {
            let block = store
                .get_block(&current)
                .map_err(|err| err.to_string())?
                .ok_or("bloque ausente")?;
            let height = usize::try_from(block.header.height.0).map_err(|_| "altura inconsistente")?;
            if index.hashes.get(height) == Some(&current) {
                break height + 1;
            }
            fresh.push(current);
            if block.header.height == BlockHeight::GENESIS {
                break 0;
            }
            current = block.header.previous_block_hash;
        };
        index.cut(keep);
        for hash in fresh.into_iter().rev() {
            let block = store
                .get_block(&hash)
                .map_err(|err| err.to_string())?
                .ok_or("bloque ausente")?;
            index.ingest(hash, &block)?;
        }
        Ok(())
    }

    /// Página de la cuenta, de la más nueva a la más vieja. `next` es el `before` de la siguiente.
    pub fn page(&self, account: &[u8; 32], limit: usize, before: Option<u64>) -> Result<Value, String> {
        let index = self.index.lock().map_err(|_| "índice bloqueado")?;
        let positions = index.by_account.get(account).map(Vec::as_slice).unwrap_or(&[]);
        let end = match before {
            Some(before) => positions.partition_point(|&pos| (pos as u64) < before),
            None => positions.len(),
        };
        let start = end.saturating_sub(limit);
        let transactions: Vec<Value> = positions[start..end]
            .iter()
            .rev()
            .map(|&pos| view(&index.entries[pos], pos, account))
            .collect();
        let next = if start > 0 {
            json!(positions[start] as u64)
        } else {
            Value::Null
        };
        Ok(json!({
            "account": encode_hex(account),
            "transactions": transactions,
            "next": next,
        }))
    }
}

fn view(entry: &Entry, seq: usize, account: &[u8; 32]) -> Value {
    let direction = match (entry.from == *account, entry.to == Some(*account)) {
        (true, true) => "self",
        (true, false) => "out",
        _ => "in",
    };
    json!({
        "seq": seq as u64,
        "hash": encode_hex(&entry.hash),
        "block_hash": encode_hex(&entry.block_hash),
        "block_height": entry.height,
        "timestamp": entry.timestamp,
        "kind": match entry.kind {
            Kind::Transfer => "transfer",
            Kind::TransferAsset => "transfer_asset",
            Kind::Amm => "amm",
            Kind::Contract => "contract",
        },
        "direction": direction,
        "from": encode_hex(&entry.from),
        "to": entry.to.map(|to| encode_hex(&to)),
        "amount": entry.amount.to_string(),
        "nonce": entry.nonce,
    })
}
