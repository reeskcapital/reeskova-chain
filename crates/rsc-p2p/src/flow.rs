//! Decisiones de sincronización y de peers. No abre una base.

use rsc_chain::{decode_block, Block};
use rsc_core::BlockHash;
use std::path::Path;

/// Por qué se detuvo un lote. Los bloques ya aplicados siguen aplicados.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeFault<E> {
    Empty,
    Rejected(&'static str),
    Step(E),
}

/// Un lote puede traer más de un bloque. El padre esperado avanza con cada acierto.
#[derive(Debug, PartialEq, Eq)]
pub struct RangeProgress<E> {
    pub applied: usize,
    pub next_height: u64,
    pub stop: Option<RangeFault<E>>,
}

pub fn apply_linked_range<E>(
    payloads: &[Vec<u8>],
    mut expected_height: u64,
    mut expected_parent: BlockHash,
    mut commit: impl FnMut(&Block) -> Result<(), E>,
) -> RangeProgress<E> {
    if payloads.is_empty() {
        return RangeProgress {
            applied: 0,
            next_height: expected_height,
            stop: Some(RangeFault::Empty),
        };
    }
    let mut applied = 0usize;
    for payload in payloads {
        let block = match decode_block(payload) {
            Ok(block) => block,
            Err(_) => {
                return RangeProgress {
                    applied,
                    next_height: expected_height,
                    stop: Some(RangeFault::Rejected("invalid encoding")),
                };
            }
        };
        if block.header.height.0 != expected_height {
            return RangeProgress {
                applied,
                next_height: expected_height,
                stop: Some(RangeFault::Rejected("invalid height")),
            };
        }
        if block.header.previous_block_hash != expected_parent {
            return RangeProgress {
                applied,
                next_height: expected_height,
                stop: Some(RangeFault::Rejected("invalid parent")),
            };
        }
        if let Err(err) = commit(&block) {
            return RangeProgress {
                applied,
                next_height: expected_height,
                stop: Some(RangeFault::Step(err)),
            };
        }
        let Ok(hash) = block.block_hash() else {
            return RangeProgress {
                applied,
                next_height: expected_height,
                stop: Some(RangeFault::Rejected("invalid block")),
            };
        };
        expected_parent = hash;
        expected_height = expected_height.saturating_add(1);
        applied += 1;
    }
    RangeProgress {
        applied,
        next_height: expected_height,
        stop: None,
    }
}

/// Dirección que se puede volver a marcar después de un reinicio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRecord {
    pub address: String,
    pub failures: u32,
    pub last_ok_secs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerBook {
    records: Vec<PeerRecord>,
}

impl PeerBook {
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut book = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            let Some(address) = parts.next() else {
                continue;
            };
            if address.is_empty() {
                continue;
            }
            let failures = parts.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            let last_ok_secs = parts.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            book.remember(address, failures, last_ok_secs);
        }
        book
    }

    pub fn save(&self, path: &Path) -> Result<(), ()> {
        let mut text = String::new();
        for record in &self.records {
            text.push_str(&record.address);
            text.push('\t');
            text.push_str(&record.failures.to_string());
            text.push('\t');
            text.push_str(&record.last_ok_secs.to_string());
            text.push('\n');
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|_| ())?;
            }
        }
        std::fs::write(path, text).map_err(|_| ())
    }

    pub fn remember(&mut self, address: &str, failures: u32, last_ok_secs: u64) {
        if let Ok(parsed) = address.parse::<crate::Multiaddr>() {
            if reach_label(&parsed) == "unspecified" {
                return;
            }
        }
        if let Some(found) = self.records.iter_mut().find(|record| record.address == address) {
            found.failures = failures;
            found.last_ok_secs = found.last_ok_secs.max(last_ok_secs);
            return;
        }
        self.records.push(PeerRecord {
            address: address.to_string(),
            failures,
            last_ok_secs,
        });
    }

    pub fn mark_ok(&mut self, address: &str, now_secs: u64) {
        if let Some(found) = self.records.iter_mut().find(|record| record.address == address) {
            found.failures = 0;
            found.last_ok_secs = now_secs;
        } else {
            self.remember(address, 0, now_secs);
        }
    }

    pub fn mark_failure(&mut self, address: &str) {
        if let Some(found) = self.records.iter_mut().find(|record| record.address == address) {
            found.failures = found.failures.saturating_add(1);
        }
    }

    pub fn mark_failure_of_peer(&mut self, peer: &str) {
        let marker = format!("/p2p/{peer}");
        for record in &mut self.records {
            if record.address.contains(&marker) {
                record.failures = record.failures.saturating_add(1);
            }
        }
    }

    /// Menos fallos primero. Un peer que ya respondió queda delante de uno que no.
    pub fn dial_order(&self) -> Vec<String> {
        let mut records = self.records.clone();
        records.sort_by(|left, right| {
            left.failures
                .cmp(&right.failures)
                .then(right.last_ok_secs.cmp(&left.last_ok_secs))
                .then(left.address.cmp(&right.address))
        });
        records.into_iter().map(|record| record.address).collect()
    }

    pub fn contains(&self, address: &str) -> bool {
        self.records.iter().any(|record| record.address == address)
    }
}

/// Semilla principal y semillas de repuesto. El registro no entra aquí.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootstrapRoster {
    pub primary: Vec<String>,
    pub alternates: Vec<String>,
}

impl BootstrapRoster {
    pub fn new(primary: Vec<String>, alternates: Vec<String>) -> Self {
        let mut roster = Self {
            primary: Vec::new(),
            alternates: Vec::new(),
        };
        for address in primary {
            roster.push_primary(address);
        }
        for address in alternates {
            roster.push_alternate(address);
        }
        roster
    }

    pub fn push_primary(&mut self, address: String) {
        if address.is_empty() || self.primary.iter().any(|known| known == &address) {
            return;
        }
        self.primary.push(address);
    }

    pub fn push_alternate(&mut self, address: String) {
        if address.is_empty()
            || self.primary.iter().any(|known| known == &address)
            || self.alternates.iter().any(|known| known == &address)
        {
            return;
        }
        self.alternates.push(address);
    }

    /// Si la semilla que falló es principal, hay que marcar las de repuesto.
    pub fn alternates_for(&self, failed: &str) -> Vec<String> {
        if !self.primary.iter().any(|address| address == failed) {
            return Vec::new();
        }
        self.alternates.clone()
    }

    pub fn all(&self) -> Vec<String> {
        let mut all = self.primary.clone();
        all.extend(self.alternates.clone());
        all
    }
}

/// Un circuito de relay no es una conexión directa pública.
pub fn reach_label(address: &crate::Multiaddr) -> &'static str {
    if crate::presence::is_circuit(address) {
        return "relay";
    }
    match crate::presence::classify(address) {
        crate::presence::AddrClass::Global => "global",
        crate::presence::AddrClass::Private => "private",
        crate::presence::AddrClass::Loopback => "loopback",
        crate::presence::AddrClass::Cgnat => "cgnat",
        crate::presence::AddrClass::LinkLocal => "link-local",
        crate::presence::AddrClass::Unspecified => "unspecified",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsc_chain::{encode_block, Block, BlockHeader};
    use rsc_core::{AccountId, BlockHash, BlockHeight, ChainId, Hash, Timestamp};

    fn linked(parent: BlockHash, height: u64) -> Vec<u8> {
        let mut block = Block {
            header: BlockHeader {
                version: 1,
                chain_id: ChainId(3),
                height: BlockHeight(height),
                previous_block_hash: parent,
                timestamp: Timestamp::from_secs(1),
                transactions_root: Hash::ZERO,
                state_root: Hash::ZERO,
                proposer: AccountId::ZERO,
            },
            transactions: Vec::new(),
        };
        block.header.transactions_root = block.compute_transaction_root();
        encode_block(&block).unwrap()
    }

    #[test]
    fn a_batch_of_three_blocks_is_applied_in_order() {
        let first = linked(BlockHash::ZERO, 1);
        let hash1 = decode_block(&first).unwrap().block_hash().unwrap();
        let second = linked(hash1, 2);
        let hash2 = decode_block(&second).unwrap().block_hash().unwrap();
        let third = linked(hash2, 3);
        let mut seen = Vec::new();
        let progress = apply_linked_range(
            &[first, second, third],
            1,
            BlockHash::ZERO,
            |block| {
                seen.push(block.header.height.0);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(progress.applied, 3);
        assert_eq!(progress.next_height, 4);
        assert!(progress.stop.is_none());
        assert_eq!(seen, vec![1, 2, 3]);
    }

    #[test]
    fn the_second_block_of_a_batch_is_not_checked_against_the_original_parent() {
        let first = linked(BlockHash::ZERO, 1);
        let hash1 = decode_block(&first).unwrap().block_hash().unwrap();
        let second = linked(hash1, 2);
        let progress = apply_linked_range(&[first, second], 1, BlockHash::ZERO, |_| {
            Ok::<(), &'static str>(())
        });
        assert_eq!(progress.applied, 2, "{progress:?}");
        assert!(progress.stop.is_none());
    }

    #[test]
    fn a_broken_second_block_keeps_the_first() {
        let first = linked(BlockHash::ZERO, 1);
        let broken = linked(BlockHash(Hash([9; 32])), 2);
        let progress = apply_linked_range(&[first, broken], 1, BlockHash::ZERO, |_| {
            Ok::<(), &'static str>(())
        });
        assert_eq!(progress.applied, 1);
        assert_eq!(progress.next_height, 2);
        assert!(matches!(
            progress.stop,
            Some(RangeFault::Rejected("invalid parent"))
        ));
    }

    #[test]
    fn an_empty_batch_is_not_a_block() {
        let progress = apply_linked_range(&[], 1, BlockHash::ZERO, |_| Ok::<(), ()>(()));
        assert_eq!(progress.applied, 0);
        assert!(matches!(progress.stop, Some(RangeFault::Empty)));
    }

    #[test]
    fn peer_book_prefers_a_peer_that_already_answered() {
        let dir = std::env::temp_dir().join(format!(
            "rsc-peers-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers.txt");
        let mut book = PeerBook::default();
        book.remember("/ip4/203.0.113.10/tcp/9000/p2p/12D3KooWprimary", 4, 0);
        book.remember("/ip4/203.0.113.20/tcp/9000/p2p/12D3KooWalternate", 0, 50);
        book.save(&path).unwrap();
        let loaded = PeerBook::load(&path);
        assert_eq!(
            loaded.dial_order()[0],
            "/ip4/203.0.113.20/tcp/9000/p2p/12D3KooWalternate"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_primary_points_at_the_other_machine() {
        let primary_id = libp2p::PeerId::random();
        let alternate_id = libp2p::PeerId::random();
        let client_id = libp2p::PeerId::random();
        let primary = format!("/ip4/203.0.113.10/tcp/9000/p2p/{primary_id}");
        let alternate = format!("/ip4/203.0.113.20/tcp/9000/p2p/{alternate_id}");
        let roster = BootstrapRoster::new(vec![primary.clone()], vec![alternate.clone()]);
        assert_eq!(roster.alternates_for(&primary), vec![alternate]);
        let primary_addr: crate::Multiaddr = primary.parse().unwrap();
        let alternate_addr: crate::Multiaddr = roster.alternates[0].parse().unwrap();
        assert_eq!(reach_label(&primary_addr), "global");
        assert_eq!(reach_label(&alternate_addr), "global");
        assert_ne!(primary_addr, alternate_addr);
        let circuit: crate::Multiaddr = format!(
            "/ip4/203.0.113.10/tcp/9000/p2p/{primary_id}/p2p-circuit/p2p/{client_id}"
        )
        .parse()
        .unwrap();
        assert_eq!(reach_label(&circuit), "relay");
        assert!(!circuit.to_string().contains("127.0.0.1"));
    }

    #[test]
    fn an_unspecified_address_is_not_remembered() {
        let id = libp2p::PeerId::random();
        let mut book = PeerBook::default();
        book.remember(&format!("/ip4/0.0.0.0/tcp/9000/p2p/{id}"), 0, 0);
        book.remember(&format!("/ip4/127.0.0.1/tcp/9000/p2p/{id}"), 0, 0);
        let order = book.dial_order();
        assert_eq!(order.len(), 1, "{order:?}");
        assert!(order[0].contains("127.0.0.1"), "{order:?}");
    }

    #[test]
    fn a_plain_peer_line_still_loads() {
        let dir = std::env::temp_dir().join(format!(
            "rsc-peers-plain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers.txt");
        std::fs::write(&path, "/ip4/10.0.0.8/tcp/9000/p2p/12D3KooWlan\n").unwrap();
        let book = PeerBook::load(&path);
        assert_eq!(book.dial_order(), vec!["/ip4/10.0.0.8/tcp/9000/p2p/12D3KooWlan".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
