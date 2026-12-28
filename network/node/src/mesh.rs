//! Despacho P2P del nodo. Usa la base que ya abrió `main`. No abre otra.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rsc_chain::{
    decode_block, encode_block, validate_block, Block, ChainStore, ChainValidationContext,
};
use rsc_consensus::{
    verify_commit_chain, verify_qc, ConsensusEngine, ConsensusEvent, FinalityProof, Vote, VotePhase,
};
use rsc_core::{AccountId, BlockHash, Hash};
use rsc_genesis::Genesis;
use rsc_ledger::Transaction;
use rsc_mempool::Mempool;
use rsc_p2p::{
    apply_linked_range, classify_ingress, decode_consensus_frame, BootstrapRoster, ConsensusFrame,
    GossipAcceptance, GossipTopic, Ingress, NetworkEvent, NetworkHandle, PeerBook, PeerId,
    RangeFault, RscRequest, RscRequestId, RscResponse,
};
use rsc_state::StateTransition;

use super::{
    load_monetary_runtime, load_network_parameters, persist_monetary_runtime,
    push_transfer_operation, rebuild_ledger, store_finality, ChainBody,
};

pub(crate) struct Mesh {
    book: PeerBook,
    book_path: PathBuf,
    roster: BootstrapRoster,
    held: Option<Block>,
    parked: Vec<Vec<u8>>,
    precommit_open: bool,
    commit_open: bool,
    genesis: Option<Genesis>,
    sync_peers: Vec<PeerId>,
    sync_from: Option<PeerId>,
    social: Arc<super::social::SocialBook>,
}

impl Mesh {
    pub(crate) fn open(
        data_dir: &str,
        primary: Vec<String>,
        alternates: Vec<String>,
        genesis: Option<Genesis>,
        social: Arc<super::social::SocialBook>,
    ) -> Self {
        let book_path = PathBuf::from(data_dir).join("peers.txt");
        let mut book = PeerBook::load(&book_path);
        let roster = BootstrapRoster::new(primary, alternates);
        for address in roster.all() {
            if !book.contains(&address) {
                book.remember(&address, 0, 0);
            }
        }
        let _ = book.save(&book_path);
        Self {
            book,
            book_path,
            roster,
            held: None,
            parked: Vec::new(),
            precommit_open: false,
            commit_open: false,
            genesis,
            sync_peers: Vec::new(),
            sync_from: None,
            social,
        }
    }

    pub(crate) fn dial_targets(&self) -> Vec<String> {
        self.book.dial_order()
    }

    pub(crate) fn handle(
        &mut self,
        pool: &Mempool,
        network: &NetworkHandle,
        chain: &Mutex<ChainBody>,
        committee: bool,
        event: NetworkEvent,
    ) {
        match event {
            NetworkEvent::PeerConnected(peer) => {
                println!("par conectado {peer}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            NetworkEvent::PeerDisconnected(peer) => {
                println!("par desconectado {peer}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                self.note_peer_failure(&peer.to_string());
                let marker = format!("/p2p/{peer}");
                for address in self.book.dial_order() {
                    if address.contains(&marker) {
                        if let Ok(addr) = address.parse() {
                            let _ = network.dial(addr);
                        }
                    }
                }
                self.sync_peers.retain(|id| *id != peer);
                if self.sync_from == Some(peer) {
                    self.sync_from = None;
                    if let Some(other) = self.sync_peers.first().copied() {
                        self.request_range(network, chain, other);
                    }
                }
            }
            NetworkEvent::DialFailed { peer, .. } => {
                if let Some(peer) = peer {
                    self.note_peer_failure(&peer.to_string());
                    for address in self.book.dial_order() {
                        if address.contains(&format!("/p2p/{peer}")) {
                            for alternate in self.roster.alternates_for(&address) {
                                eprintln!("semilla de repuesto {alternate}");
                                if let Ok(addr) = alternate.parse() {
                                    let _ = network.dial(addr);
                                }
                            }
                        }
                    }
                }
            }
            NetworkEvent::HandshakeAccepted(peer) => {
                if !self.sync_peers.contains(&peer) {
                    self.sync_peers.push(peer);
                }
                self.mark_peer_ok(&peer.to_string());
                if committee && self.sync_from.is_none() {
                    self.request_range(network, chain, peer);
                }
            }
            NetworkEvent::DiscoveryEvent(rsc_p2p::DiscoveryEvent::AddressDiscovered {
                peer_id,
                address,
            }) => {
                let announced = if rsc_p2p::discovery::peer_id_from_multiaddr(&address).is_some() {
                    address
                } else {
                    format!("{address}/p2p/{peer_id}")
                        .parse()
                        .unwrap_or(address)
                };
                let label = rsc_p2p::reach_label(&announced);
                if matches!(label, "global" | "private" | "loopback" | "relay") {
                    let text = announced.to_string();
                    if !self.book.contains(&text) {
                        self.book.remember(&text, 0, 0);
                        let _ = self.book.save(&self.book_path);
                        if let Ok(addr) = text.parse() {
                            let _ = network.dial(addr);
                        }
                    }
                }
            }
            NetworkEvent::GossipMessageReceived {
                topic,
                data,
                message_id,
                ..
            } => self.on_gossip(pool, network, chain, committee, topic, &data, message_id),
            NetworkEvent::RequestReceived {
                request_id,
                request,
                ..
            } => self.serve(network, chain, request_id, request),
            NetworkEvent::ResponseReceived { peer, response, .. } => {
                if self.sync_from == Some(peer) {
                    self.sync_from = None;
                }
                self.take_range(pool, network, chain, peer, response);
            }
            NetworkEvent::RequestFailed { peer, .. } => {
                if self.sync_from == Some(peer) {
                    self.sync_from = None;
                    eprintln!("sincronización fallida");
                }
            }
            NetworkEvent::ListeningAddressAdded(_)
            | NetworkEvent::ListeningStarted
            | NetworkEvent::Presence(_)
            | NetworkEvent::Relay(_)
            | NetworkEvent::PeerIdentified { .. }
            | NetworkEvent::GossipSubscribed(_)
            | NetworkEvent::GossipUnsubscribed(_)
            | NetworkEvent::DiscoveryEvent(_)
            | NetworkEvent::TransportError
            | NetworkEvent::HandshakeRejected { .. }
            | NetworkEvent::PeerBanned(_)
            | NetworkEvent::PeerUnbanned(_)
            | NetworkEvent::Backpressure => {}
        }
    }

    fn note_peer_failure(&mut self, peer: &str) {
        self.book.mark_failure_of_peer(peer);
        let _ = self.book.save(&self.book_path);
    }

    fn mark_peer_ok(&mut self, peer: &str) {
        let marker = format!("/p2p/{peer}");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let addresses: Vec<String> = self
            .book
            .dial_order()
            .into_iter()
            .filter(|address| address.contains(&marker))
            .collect();
        for address in addresses {
            self.book.mark_ok(&address, now);
        }
        let _ = self.book.save(&self.book_path);
    }

    fn on_gossip(
        &mut self,
        pool: &Mempool,
        network: &NetworkHandle,
        chain: &Mutex<ChainBody>,
        committee: bool,
        topic: GossipTopic,
        data: &[u8],
        message_id: Vec<u8>,
    ) {
        match classify_ingress(topic, committee) {
            Ingress::OfferTransaction if super::social::is_mailbox_frame(data) => {
                let acceptance = if self.social.ingest_mailbox(data).is_ok() {
                    GossipAcceptance::Accept
                } else {
                    GossipAcceptance::Reject
                };
                let _ = network.report_gossip_validation(message_id, acceptance);
            }
            Ingress::OfferTransaction if super::social::is_social_payload(data) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or(0);
                let acceptance = if self.social.ingest_remote(data, now).is_ok() {
                    GossipAcceptance::Accept
                } else {
                    GossipAcceptance::Reject
                };
                let _ = network.report_gossip_validation(message_id, acceptance);
            }
            Ingress::OfferTransaction => match pool.insert(data.to_vec()) {
                Ok(_) | Err(rsc_mempool::MempoolError::AlreadyKnown) => {
                    let _ = network.report_gossip_validation(message_id, GossipAcceptance::Accept);
                }
                Err(err) => {
                    eprintln!("tx rechazada: {err}");
                    let _ = network.report_gossip_validation(message_id, GossipAcceptance::Reject);
                }
            },
            Ingress::HoldBlock => {
                let acceptance = match self.hold_block(pool, chain, data) {
                    Ok(hash) => {
                        eprintln!("bloque retenido {hash}");
                        GossipAcceptance::Accept
                    }
                    Err(err) => {
                        eprintln!("bloque rechazado: {err}");
                        GossipAcceptance::Reject
                    }
                };
                let _ = network.report_gossip_validation(message_id, acceptance);
            }
            Ingress::HoldConsensus => {
                let acceptance = self.ingest_consensus(pool, chain, data);
                let _ = network.report_gossip_validation(message_id, acceptance);
            }
            Ingress::HoldEvidence => {
                eprintln!("evidencia no persistida");
                let _ = network.report_gossip_validation(message_id, GossipAcceptance::Reject);
            }
            Ingress::Reject(reason) => {
                eprintln!("{reason}");
                let _ = network.report_gossip_validation(message_id, GossipAcceptance::Reject);
            }
        }
    }

    /// Valida el bloque y lo retiene. Llegar por gossip no lo escribe ni lo finaliza.
    fn hold_block(
        &mut self,
        pool: &Mempool,
        chain: &Mutex<ChainBody>,
        data: &[u8],
    ) -> Result<String, String> {
        let block = decode_block(data).map_err(|err| err.to_string())?;
        let mut body = chain.lock().map_err(|err| err.to_string())?;
        if let Some(genesis) = self.genesis.clone() {
            align_engine(&mut body, &genesis, block.header.height.0)?;
        }
        let ctx = validation_context(&body, &block)?;
        validate_block(&block, &ctx).map_err(|err| err.to_string())?;
        let hash = block.block_hash().map_err(|err| err.to_string())?;
        if let Some(engine) = body.consensus.as_mut() {
            let event = engine
                .receive_proposal(&block, Some(&ctx))
                .map_err(|err| err.to_string())?;
            if !matches!(event, ConsensusEvent::ProposalAccepted) {
                return Err("propuesta no aceptada".into());
            }
        }
        drop(body);
        self.held = Some(block);
        self.precommit_open = false;
        self.commit_open = false;
        self.flush_parked(pool, chain);
        Ok(rsc_rpc::encode_hex(&hash.0 .0))
    }

    fn ingest_consensus(
        &mut self,
        pool: &Mempool,
        chain: &Mutex<ChainBody>,
        data: &[u8],
    ) -> GossipAcceptance {
        let frame = match decode_consensus_frame(data) {
            Ok(frame) => frame,
            Err(()) => {
                eprintln!("consenso rechazado: invalid encoding");
                return GossipAcceptance::Reject;
            }
        };
        match frame {
            ConsensusFrame::Vote(vote) => self.ingest_vote(pool, chain, vote, data),
            ConsensusFrame::Certificate(qc) => {
                let Ok(body) = chain.lock() else {
                    return GossipAcceptance::Reject;
                };
                let Some(engine) = body.consensus.as_ref() else {
                    eprintln!("certificado sin comité");
                    return GossipAcceptance::Reject;
                };
                match verify_qc(&qc, &engine.state().committee) {
                    Ok(()) => {
                        eprintln!("certificado verificado");
                        GossipAcceptance::Accept
                    }
                    Err(err) => {
                        eprintln!("certificado rechazado: {err}");
                        GossipAcceptance::Reject
                    }
                }
            }
        }
    }

    fn ingest_vote(
        &mut self,
        pool: &Mempool,
        chain: &Mutex<ChainBody>,
        vote: Vote,
        raw: &[u8],
    ) -> GossipAcceptance {
        if self.held.is_none() {
            self.parked.push(raw.to_vec());
            return GossipAcceptance::Accept;
        }
        let park = match vote.phase {
            VotePhase::Prepare => false,
            VotePhase::PreCommit => !self.precommit_open,
            VotePhase::Commit => !self.commit_open,
        };
        if park {
            self.parked.push(raw.to_vec());
            return GossipAcceptance::Accept;
        }
        let mut body = match chain.lock() {
            Ok(body) => body,
            Err(_) => return GossipAcceptance::Reject,
        };
        let Some(engine) = body.consensus.as_mut() else {
            return GossipAcceptance::Reject;
        };
        let event = match engine.receive_vote(vote) {
            Ok(event) => event,
            Err(err) => {
                eprintln!("voto rechazado: {err}");
                return GossipAcceptance::Reject;
            }
        };
        match event {
            ConsensusEvent::QuorumReached(VotePhase::Prepare) => {
                drop(body);
                self.precommit_open = true;
                self.flush_parked(pool, chain);
                GossipAcceptance::Accept
            }
            ConsensusEvent::QuorumReached(VotePhase::PreCommit) => {
                drop(body);
                self.commit_open = true;
                self.flush_parked(pool, chain);
                GossipAcceptance::Accept
            }
            ConsensusEvent::BlockFinalized(proof) => {
                drop(body);
                match finalize_held(pool, chain, self.held.clone(), &proof, &self.social) {
                    Ok(hash) => {
                        eprintln!("finalizado {hash}");
                        self.held = None;
                        self.parked.clear();
                        self.precommit_open = false;
                        self.commit_open = false;
                        GossipAcceptance::Accept
                    }
                    Err(err) => {
                        eprintln!("finalidad rechazada: {err}");
                        GossipAcceptance::Reject
                    }
                }
            }
            ConsensusEvent::Equivocation(_) => {
                eprintln!("voto rechazado: equivocation");
                GossipAcceptance::Reject
            }
            _ => GossipAcceptance::Accept,
        }
    }

    fn flush_parked(&mut self, pool: &Mempool, chain: &Mutex<ChainBody>) {
        let parked = std::mem::take(&mut self.parked);
        for bytes in parked {
            let _ = self.ingest_consensus(pool, chain, &bytes);
        }
    }

    fn request_range(&mut self, network: &NetworkHandle, chain: &Mutex<ChainBody>, peer: PeerId) {
        let Ok(body) = chain.lock() else {
            return;
        };
        let Ok(Some(hash)) = body.store.get_canonical_tip() else {
            return;
        };
        let Ok(Some(block)) = body.store.get_block(&hash) else {
            return;
        };
        let start = block.header.height.0.saturating_add(1);
        drop(body);
        self.sync_from = Some(peer);
        eprintln!("sincronización pedida {start}");
        let _ = network.request(
            peer,
            RscRequest::GetBlockRange {
                start,
                end: start.saturating_add(8),
            },
        );
    }

    fn serve(
        &self,
        network: &NetworkHandle,
        chain: &Mutex<ChainBody>,
        id: RscRequestId,
        request: RscRequest,
    ) {
        if matches!(request, RscRequest::Handshake(_)) {
            return;
        }
        let Ok(body) = chain.lock() else {
            return;
        };
        let response = match request {
            RscRequest::GetBlockByHeight { height } => match encoded_at(&body, height) {
                Some(bytes) => RscResponse::Blocks {
                    payloads: vec![bytes],
                },
                None => RscResponse::Empty,
            },
            RscRequest::GetBlockByHash { hash } => {
                let Ok(raw) = <[u8; 32]>::try_from(hash.as_slice()) else {
                    return;
                };
                match body.store.get_block(&BlockHash(Hash(raw))) {
                    Ok(Some(block)) => match encode_block(&block) {
                        Ok(bytes) => RscResponse::Blocks {
                            payloads: vec![bytes],
                        },
                        Err(_) => RscResponse::Empty,
                    },
                    _ => RscResponse::Empty,
                }
            }
            RscRequest::GetBlockRange { start, end } => {
                if end < start {
                    RscResponse::Empty
                } else {
                    let last = end.min(start.saturating_add(8));
                    let mut payloads = Vec::new();
                    for height in start..=last {
                        match encoded_at(&body, height) {
                            Some(bytes) => payloads.push(bytes),
                            None => break,
                        }
                    }
                    if payloads.is_empty() {
                        RscResponse::Empty
                    } else {
                        RscResponse::Blocks { payloads }
                    }
                }
            }
            RscRequest::Handshake(_) => return,
        };
        let _ = network.send_response(id, response);
    }

    fn take_range(
        &mut self,
        pool: &Mempool,
        network: &NetworkHandle,
        chain: &Mutex<ChainBody>,
        peer: PeerId,
        response: RscResponse,
    ) {
        let RscResponse::Blocks { payloads } = response else {
            return;
        };
        let Ok(body) = chain.lock() else {
            return;
        };
        let Ok(Some(parent_hash)) = body.store.get_canonical_tip() else {
            return;
        };
        let Ok(Some(parent)) = body.store.get_block(&parent_hash) else {
            return;
        };
        let expected = parent.header.height.0.saturating_add(1);
        drop(body);
        let progress = apply_linked_range(&payloads, expected, parent_hash, |block| {
            let mut body = chain.lock().map_err(|err| err.to_string())?;
            import_block(&mut body, pool, block, &self.social)
        });
        if progress.applied > 1 {
            eprintln!("lote sincronizado {}", progress.applied);
        } else if progress.applied == 1 {
            eprintln!("sincronizado {expected}");
        }
        match progress.stop {
            None => {
                if progress.applied > 0 {
                    self.request_range(network, chain, peer);
                }
            }
            Some(RangeFault::Empty) => eprintln!("lote vacío"),
            Some(RangeFault::Rejected(err)) => eprintln!("lote rechazado: {err}"),
            Some(RangeFault::Step(err)) => eprintln!("lote rechazado: {err}"),
        }
    }
}

fn encoded_at(body: &ChainBody, height: u64) -> Option<Vec<u8>> {
    let hash = body
        .store
        .get_block_by_height(rsc_core::BlockHeight(height))
        .ok()??;
    let block = body.store.get_block(&hash).ok()??;
    if block.header.height.0 != height {
        return None;
    }
    encode_block(&block).ok()
}

fn align_engine(body: &mut ChainBody, genesis: &Genesis, height: u64) -> Result<(), String> {
    if body
        .consensus
        .as_ref()
        .is_some_and(|engine| engine.state().height == height)
    {
        return Ok(());
    }
    let set = genesis.validator_set().map_err(|err| err.to_string())?;
    let config = genesis
        .parameters
        .consensus_config()
        .map_err(|err| err.to_string())?;
    let randomness = if height <= 1 {
        genesis.parameters.consensus_randomness_seed
    } else {
        Hash::ZERO
    };
    let engine = ConsensusEngine::new(config, set, randomness, AccountId::ZERO, height)
        .map_err(|err| err.to_string())?;
    if engine
        .state()
        .committee
        .members
        .iter()
        .any(|member| member.validator_id == AccountId::ZERO)
    {
        return Err("el observador coincide con un validador".into());
    }
    body.consensus = Some(engine);
    Ok(())
}

fn validation_context(body: &ChainBody, block: &Block) -> Result<ChainValidationContext, String> {
    let limits = load_network_parameters(body.store.database().as_ref())?;
    let parent = if block.header.height.0 == 0 {
        None
    } else {
        let tip = body
            .store
            .get_canonical_tip()
            .map_err(|err| err.to_string())?
            .ok_or("falta tip")?;
        let parent = body
            .store
            .get_block(&tip)
            .map_err(|err| err.to_string())?
            .ok_or("bloque ausente")?;
        if parent.header.height.0.saturating_add(1) != block.header.height.0 {
            return Err("invalid height".into());
        }
        if block.header.previous_block_hash != tip {
            return Err("invalid parent".into());
        }
        Some(parent.header)
    };
    Ok(ChainValidationContext {
        expected_chain_id: parent
            .as_ref()
            .map(|header| header.chain_id)
            .unwrap_or(block.header.chain_id),
        expected_protocol_version: parent
            .as_ref()
            .map(|header| header.version)
            .unwrap_or(block.header.version),
        max_block_size: limits.max_block_size as usize,
        max_transactions_per_block: limits.max_transactions_per_block as usize,
        parent,
    })
}

fn finalize_held(
    pool: &Mempool,
    chain: &Mutex<ChainBody>,
    held: Option<Block>,
    proof: &FinalityProof,
    social: &super::social::SocialBook,
) -> Result<String, String> {
    let Some(block) = held else {
        return Err("falta el bloque retenido".into());
    };
    let hash = block.block_hash().map_err(|err| err.to_string())?;
    if proof.block_hash != hash || proof.height != block.header.height.0 {
        return Err("finality distinta".into());
    }
    let mut body = chain.lock().map_err(|err| err.to_string())?;
    let committee = body
        .consensus
        .as_ref()
        .ok_or("falta comité")?
        .state()
        .committee
        .clone();
    verify_commit_chain(proof, &committee).map_err(|err| err.to_string())?;
    let tip = body
        .store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?;
    if tip != Some(hash) {
        import_block(&mut body, pool, &block, social)?;
    }
    store_finality(&body.store, proof)?;
    if let Some(engine) = body.consensus.as_mut() {
        if engine.state().phase == rsc_consensus::ConsensusPhase::Decide {
            engine
                .new_height(None, Hash::ZERO)
                .map_err(|err| err.to_string())?;
        }
    }
    Ok(rsc_rpc::encode_hex(&hash.0 .0))
}

pub(crate) fn import_block(
    body: &mut ChainBody,
    pool: &Mempool,
    block: &Block,
    social: &super::social::SocialBook,
) -> Result<(), String> {
    let hash = block.block_hash().map_err(|err| err.to_string())?;
    if body
        .store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        == Some(hash)
    {
        return Ok(());
    }
    let ctx = validation_context(body, block)?;
    validate_block(block, &ctx).map_err(|err| err.to_string())?;
    let mut ids = Vec::new();
    let ledger_only: Vec<_> = block
        .transactions
        .iter()
        .filter(|raw| !rsc_ledger::is_block_note(&raw.0))
        .collect();
    if ledger_only.is_empty() {
        let root = body.state.state_root().map_err(|err| err.to_string())?;
        if block.header.state_root != Hash(*root.as_bytes()) {
            return Err("state root distinto".into());
        }
        let mut batch = rsc_storage::StorageBatch::new();
        body.store
            .stage_canonical(&mut batch, block)
            .map_err(|err| err.to_string())?;
        body.store
            .database()
            .write(batch)
            .map_err(|err| err.to_string())?;
    } else if let Some(raw) = native_payload_tx(&ledger_only)? {
        let id = import_native_block(body, block, &raw.0)?;
        pool.remove_committed(&[id]);
    } else {
        let root = body.state.state_root().map_err(|err| err.to_string())?;
        let version = body.state.version().map_err(|err| err.to_string())?;
        let minimum_fee = load_network_parameters(body.store.database().as_ref())
            .map(|params| params.minimum_fee)
            .unwrap_or(0);
        let mut transition = StateTransition::new(root, version);
        let mut plans = Vec::new();
        let mut receipt = None;
        for raw in &ledger_only {
            let transaction =
                Transaction::from_canonical_bytes(&raw.0).map_err(|err| err.to_string())?;
            if super::contracts::is_contract(&transaction) {
                if ledger_only.len() != 1 {
                    return Err("transacción de contrato acompañada".into());
                }
                let plan = super::contracts::plan_contract_block(
                    &body.state,
                    &body.store.database(),
                    &transaction,
                    &raw.0,
                    &block.header,
                )
                .map_err(super::contracts::PlanError::into_message)?;
                transition = plan.transition;
                plans.extend(plan.fee_plan);
                receipt = Some((*transaction.id().0.as_bytes(), plan.receipt));
                ids.push(rsc_core::TransactionId(Hash(
                    *transaction.id().0.as_bytes(),
                )));
                continue;
            }
            let rsc_ledger::TransactionPayload::Transfer { recipient, amount } =
                transaction.payload.clone()
            else {
                return Err("payload distinto".into());
            };
            // v2 trae la clave: el seguidor comprueba la firma igual que la admisión.
            // v1 solo aparece en bloques ya escritos; no trae clave para verificarla.
            if transaction.version == rsc_ledger::TRANSACTION_VERSION_V2 {
                let sender: rsc_state::AccountId = transaction.sender.into();
                let account = body
                    .state
                    .get_account(&sender)
                    .map_err(|err| err.to_string())?
                    .ok_or("cuenta emisora ausente")?;
                let verified = Transaction::from_verified_wire(&raw.0, &account.owner_key_id())
                    .map_err(|err| err.to_string())?;
                if verified != transaction {
                    return Err("transacción canónica distinta".into());
                }
            }
            if let Some(plan) = push_transfer_operation(
                &mut transition,
                transaction.sender,
                recipient,
                amount,
                transaction.nonce,
                minimum_fee,
            )? {
                plans.push(plan);
            }
            ids.push(rsc_core::TransactionId(Hash(
                *transaction.id().0.as_bytes(),
            )));
        }
        let next = version.checked_add(1).ok_or("versión de estado agotada")?;
        let mut ledger = rebuild_ledger(&body.store)?;
        for raw in &ledger_only {
            let transaction =
                Transaction::from_canonical_bytes(&raw.0).map_err(|err| err.to_string())?;
            ledger
                .append(transaction.id())
                .map_err(|err| err.to_string())?;
        }
        let ledger_root = ledger.root();
        let mut batch = rsc_storage::StorageBatch::new();
        let commitment = body
            .state
            .stage_transition(&mut batch, &transition, next)
            .map_err(|err| err.to_string())?;
        if Hash(*commitment.new_root().as_bytes()) != block.header.state_root {
            return Err("state root distinto".into());
        }
        if let Some((tx_hash, receipt)) = &receipt {
            super::contracts::stage_receipt(&mut batch, tx_hash, receipt)?;
        }
        body.store
            .stage_canonical(&mut batch, block)
            .map_err(|err| err.to_string())?;
        body.store
            .database()
            .write(batch)
            .map_err(|err| err.to_string())?;
        if body.state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
            return Err("state root distinto".into());
        }
        if rebuild_ledger(&body.store)?.root() != ledger_root {
            return Err("ledger distinto".into());
        }
        if !plans.is_empty() {
            let mut monetary = load_monetary_runtime(body.store.database().as_ref())?;
            for plan in plans {
                monetary
                    .settle_protocol_fee(plan)
                    .map_err(|err| err.to_string())?;
            }
            persist_monetary_runtime(body.store.database().as_ref(), &monetary)?;
        }
        pool.remove_committed(&ids);
    }
    if body
        .store
        .get_canonical_tip()
        .map_err(|err| err.to_string())?
        != Some(hash)
    {
        return Err("tip distinto".into());
    }
    let block_hash = rsc_rpc::encode_hex(&hash.0 .0);
    for raw in &block.transactions {
        if rsc_ledger::is_social_envelope(&raw.0) {
            let _ = social.ingest_included(
                &raw.0,
                &block_hash,
                block.header.height.0,
                block.header.timestamp.0,
            );
        }
    }
    Ok(())
}

/// La transacción AMM o de activos del bloque, si es de ese tipo. Va sola en su bloque.
fn native_payload_tx<'a>(
    ledger_only: &[&'a rsc_chain::RawTransaction],
) -> Result<Option<&'a rsc_chain::RawTransaction>, String> {
    let mut found = None;
    for raw in ledger_only {
        let transaction =
            Transaction::from_canonical_bytes(&raw.0).map_err(|err| err.to_string())?;
        if matches!(
            transaction.payload,
            rsc_ledger::TransactionPayload::Amm { .. }
                | rsc_ledger::TransactionPayload::TransferAsset { .. }
                | rsc_ledger::TransactionPayload::IssueAsset { .. }
                | rsc_ledger::TransactionPayload::RedeemAsset { .. }
        ) {
            if ledger_only.len() != 1 {
                return Err("transacción nativa acompañada".into());
            }
            found = Some(*raw);
        }
    }
    Ok(found)
}

/// Aplica en un seguidor un bloque con una transacción AMM o `TransferAsset`.
///
/// Misma ejecución que el productor (`AmmRuntime::stage_transaction`) y misma raíz de
/// estado esperada. La v2 se verifica contra la clave dueña de la cuenta. v1 solo se
/// acepta para AMM: es historia ya escrita en la cadena y no trae clave para comprobarla.
fn import_native_block(
    body: &mut ChainBody,
    block: &Block,
    raw: &[u8],
) -> Result<rsc_core::TransactionId, String> {
    let transaction = Transaction::from_canonical_bytes(raw).map_err(|err| err.to_string())?;
    let legacy_amm = transaction.version == rsc_ledger::TRANSACTION_VERSION_V1
        && matches!(
            transaction.payload,
            rsc_ledger::TransactionPayload::Amm { .. }
        );
    if !legacy_amm {
        let sender: rsc_state::AccountId = transaction.sender.into();
        let account = body
            .state
            .get_account(&sender)
            .map_err(|err| err.to_string())?
            .ok_or("cuenta emisora ausente")?;
        let verified = Transaction::from_verified_wire(raw, &account.owner_key_id())
            .map_err(|err| err.to_string())?;
        if verified != transaction {
            return Err("transacción canónica distinta".into());
        }
    }
    let id = transaction.id();
    let version = body.state.version().map_err(|err| err.to_string())?;
    let next = version.checked_add(1).ok_or("versión de estado agotada")?;
    let runtime = rsc_amm::native::AmmRuntime::new(
        body.store.database(),
        rsc_state::State::open(body.store.database()).map_err(|err| err.to_string())?,
    );
    let mut batch = rsc_storage::StorageBatch::new();
    let result = runtime
        .stage_transaction(
            &mut batch,
            &transaction,
            rsc_amm::native::BlockContext {
                height: block.header.height,
                new_state_version: next,
            },
        )
        .map_err(|err| err.to_string())?;
    let commitment = result.state_commitment;
    if commitment.previous_version() != version || commitment.new_version() != next {
        return Err("transición distinta".into());
    }
    if Hash(*commitment.new_root().as_bytes()) != block.header.state_root {
        return Err("state root distinto".into());
    }
    let mut ledger = rebuild_ledger(&body.store)?;
    ledger.append(id).map_err(|err| err.to_string())?;
    let ledger_root = ledger.root();
    body.store
        .stage_canonical(&mut batch, block)
        .map_err(|err| err.to_string())?;
    body.store
        .database()
        .write(batch)
        .map_err(|err| err.to_string())?;
    if body.state.state_root().map_err(|err| err.to_string())? != commitment.new_root() {
        return Err("state root distinto".into());
    }
    if rebuild_ledger(&body.store)?.root() != ledger_root {
        return Err("ledger distinto".into());
    }
    Ok(rsc_core::TransactionId(Hash(*id.0.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::Mesh;

    #[test]
    fn known_peers_are_still_there_after_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "rsc-mesh-peers-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_str().unwrap();
        let primary_id = rsc_p2p::PeerId::random();
        let alternate_id = rsc_p2p::PeerId::random();
        let primary = format!("/ip4/203.0.113.10/tcp/9000/p2p/{primary_id}");
        let alternate = format!("/ip4/203.0.113.20/tcp/9000/p2p/{alternate_id}");
        let mesh = Mesh::open(
            path,
            vec![primary.clone()],
            vec![alternate.clone()],
            None,
            std::sync::Arc::new(super::super::social::SocialBook::memory()),
        );
        assert!(mesh.dial_targets().iter().any(|addr| addr == &primary));
        assert!(mesh.dial_targets().iter().any(|addr| addr == &alternate));
        drop(mesh);
        let again = Mesh::open(
            path,
            Vec::new(),
            Vec::new(),
            None,
            std::sync::Arc::new(super::super::social::SocialBook::memory()),
        );
        let targets = again.dial_targets();
        assert!(targets.iter().any(|addr| addr == &primary), "{targets:?}");
        assert!(targets.iter().any(|addr| addr == &alternate), "{targets:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
