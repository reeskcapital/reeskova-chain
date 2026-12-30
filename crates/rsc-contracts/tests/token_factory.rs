//! Prueba de integración real: `rsc_token_factory.wasm` crea un `rsc_token.wasm`
//! dentro de `ContractEngine` mediante un submensaje con `reply`, lo registra y
//! cobra la tarifa de creación en REESK.

use flate2::write::GzEncoder;
use flate2::Compression;
use rsc_contracts::{
    contract_address, format_address, parse_address, BlockEnv, ContractCall, ContractCallKind,
    ContractEngine, ContractOutcome, ContractTx,
};
use rsc_crypto::KeyId;
use rsc_state::{
    derive_account_id, AccountId, GenesisAccount, State, StateOperation, StateTransition,
};
use rsc_storage::{DatabaseConfig, RscDatabase};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

const ONE_REESK: u128 = 1_000_000_000_000_000_000;
const CREATION_FEE: u128 = ONE_REESK;
const MIN_FEE: u128 = 1_000;

fn owner(byte: u8) -> KeyId {
    KeyId::from_bytes(&[byte; 32]).unwrap()
}

/// Artefacto ya pasado por `scripts/build-contract.ps1` (sin bulk-memory).
fn artifact(package: &str) -> Vec<u8> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let name = package.replace('-', "_");
    let path = manifest
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("contracts")
        .join(package)
        .join("artifacts")
        .join(format!("{name}.wasm"));
    let raw = std::fs::read(&path).unwrap_or_else(|_| {
        panic!("Falta compilar {path:?}: ./scripts/build-contract.ps1 {package}")
    });
    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&raw).unwrap();
    gz.finish().unwrap()
}

struct LiveChain {
    _dir: tempfile::TempDir,
    _cache: tempfile::TempDir,
    db: Arc<RscDatabase>,
    state: State,
    engine: ContractEngine,
    fee_pool: AccountId,
    height: u64,
}

impl LiveChain {
    fn new(mut accounts: Vec<GenesisAccount>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let db = Arc::new(
            RscDatabase::open(
                dir.path(),
                DatabaseConfig {
                    max_value_size: 8 * 1024 * 1024,
                    network_id: "devnet".into(),
                    chain_id: "3".into(),
                },
            )
            .unwrap(),
        );
        let state = State::open(Arc::clone(&db)).unwrap();
        accounts.push(GenesisAccount::new(owner(9), 0));
        state.initialize_genesis(&accounts, 1).unwrap();
        Self {
            engine: ContractEngine::open(cache.path()).unwrap(),
            _dir: dir,
            _cache: cache,
            db,
            state,
            fee_pool: derive_account_id(&owner(9)),
            height: 1,
        }
    }

    fn block(&self) -> BlockEnv {
        BlockEnv {
            height: self.height + 1,
            time_nanos: 1_700_000_000 * 1_000_000_000,
            chain_id: "3".into(),
        }
    }

    fn balance(&self, acct: &AccountId) -> u128 {
        self.state.get_account(acct).unwrap().unwrap().native_balance()
    }

    fn commit(&mut self, sender: AccountId, gas_limit: u64, kind: ContractCallKind) -> ContractOutcome {
        let nonce = self.state.get_account(&sender).unwrap().unwrap().nonce();
        let mut tx_hash = [0u8; 32];
        tx_hash[..8].copy_from_slice(&self.height.to_be_bytes());
        let tx = ContractTx {
            sender,
            nonce,
            tx_hash,
            call: ContractCall { gas_limit, kind }.encode(),
            minimum_fee: MIN_FEE,
        };
        let outcome = self.engine.execute(&self.db, &self.block(), &tx).unwrap();
        let burn = outcome.fee * 3 / 10;
        let mut transition = StateTransition::new(outcome.previous_root, outcome.previous_version);
        transition.push(StateOperation::ChargeFee {
            account: sender,
            expected_nonce: nonce,
            validator_fee: outcome.fee - burn,
            burn_fee: burn,
            fee_pool: self.fee_pool,
        });
        for op in outcome.operations.clone() {
            transition.push(op);
        }
        self.state
            .apply_transition(&transition, outcome.previous_version + 1)
            .unwrap();
        self.height += 1;
        outcome
    }

    fn execute(&mut self, sender: AccountId, contract: &AccountId, funds: u128, msg: Value) -> ContractOutcome {
        self.commit(
            sender,
            3_000_000,
            ContractCallKind::Execute {
                contract: *contract.as_bytes(),
                funds,
                msg: serde_json::to_vec(&msg).unwrap(),
            },
        )
    }

    fn query(&self, contract: &AccountId, msg: Value) -> Value {
        let raw = self
            .engine
            .query_smart(&self.db, &self.block(), contract, &serde_json::to_vec(&msg).unwrap())
            .unwrap();
        serde_json::from_slice(&raw).unwrap()
    }
}

#[test]
fn factory_creates_registers_and_charges_for_a_real_token() {
    let mut chain = LiveChain::new(vec![
        GenesisAccount::new(owner(1), 10_000 * ONE_REESK),
        GenesisAccount::new(owner(2), 10 * ONE_REESK),
        GenesisAccount::new(owner(3), 0),
    ]);
    let issuer = derive_account_id(&owner(1));
    let investor = derive_account_id(&owner(2));
    let treasury = derive_account_id(&owner(3));
    let issuer_hex = format_address(issuer.as_bytes());
    let investor_hex = format_address(investor.as_bytes());

    for (package, code_id) in [("rsc-token", 1), ("rsc-token-factory", 2)] {
        let stored = chain.commit(issuer, 8_000_000, ContractCallKind::StoreCode { wasm: artifact(package) });
        assert!(stored.receipt.success, "StoreCode {package}: {:?}", stored.receipt.error);
        assert_eq!(stored.receipt.code_id, Some(code_id));
    }

    let created = chain.commit(
        issuer,
        2_000_000,
        ContractCallKind::Instantiate {
            code_id: 2,
            funds: 0,
            label: "rsc-token-factory".into(),
            msg: serde_json::to_vec(&json!({
                "token_code_id": 1,
                "creation_fee": CREATION_FEE.to_string(),
                "treasury": format_address(treasury.as_bytes()),
            }))
            .unwrap(),
        },
    );
    assert!(created.receipt.success, "{:?}", created.receipt.error);
    let factory = contract_address(1);

    let document = "ab".repeat(32);
    let create = json!({
        "create_token": {
            "name": "Casa Centro SP",
            "symbol": "CASA1",
            "decimals": 0,
            "initial_balances": [{ "address": issuer_hex, "amount": "1000" }],
            "mint": null,
            "metadata": { "description": "Departamento 3B", "document_sha256": document }
        }
    });
    let out = chain.execute(issuer, &factory, CREATION_FEE, create.clone());
    assert!(out.receipt.success, "create_token: {:?}", out.receipt.error);
    assert_eq!(chain.balance(&treasury), CREATION_FEE);
    assert_eq!(chain.balance(&factory), 0);

    let record = chain.query(&factory, json!({ "token_by_symbol": { "symbol": "casa1" } }));
    let address = parse_address(record["address"].as_str().unwrap()).unwrap();
    let token = AccountId::from_bytes(&address).unwrap();
    assert_eq!(token, contract_address(2));
    assert_eq!(record["id"], 1);
    assert_eq!(record["creator"], json!(issuer_hex));
    assert_eq!(record["metadata"]["document_sha256"], json!(document));
    let info = ContractEngine::contract_info(&chain.db, &token).unwrap().unwrap();
    assert_eq!(info.label, "rsc-token:CASA1");
    assert_eq!(info.admin, None);

    assert_eq!(
        chain.query(&token, json!({ "token_info": {} })),
        json!({ "name": "Casa Centro SP", "symbol": "CASA1", "decimals": 0, "total_supply": "1000" })
    );
    let sent = chain.execute(
        issuer,
        &token,
        0,
        json!({ "transfer": { "recipient": investor_hex, "amount": "250" } }),
    );
    assert!(sent.receipt.success, "{:?}", sent.receipt.error);
    assert_eq!(
        chain.query(&token, json!({ "balance": { "address": investor_hex } })),
        json!({ "balance": "250" })
    );

    // Símbolo repetido: la transacción se incluye fallida y la tarifa vuelve al emisor.
    let issuer_before = chain.balance(&issuer);
    let dup = chain.execute(issuer, &factory, CREATION_FEE, create);
    assert!(!dup.receipt.success);
    assert_eq!(chain.balance(&treasury), CREATION_FEE);
    assert_eq!(chain.balance(&issuer), issuer_before - dup.fee);

    let listed = chain.query(&factory, json!({ "tokens_by_creator": { "creator": issuer_hex } }));
    assert_eq!(listed["tokens"].as_array().unwrap().len(), 1);
    let config = chain.query(&factory, json!({ "config": {} }));
    assert_eq!(config["token_count"], 1);
}

#[test]
fn factory_creates_nft_collections_and_regulated_tokens() {
    let mut chain = LiveChain::new(vec![
        GenesisAccount::new(owner(1), 10_000 * ONE_REESK),
        GenesisAccount::new(owner(2), 10 * ONE_REESK),
        GenesisAccount::new(owner(4), 10 * ONE_REESK),
    ]);
    let issuer = derive_account_id(&owner(1));
    let investor = derive_account_id(&owner(2));
    let outsider = derive_account_id(&owner(4));
    let issuer_hex = format_address(issuer.as_bytes());
    let investor_hex = format_address(investor.as_bytes());
    let outsider_hex = format_address(outsider.as_bytes());

    let packages = [("rsc-token", 1), ("rsc-nft", 2), ("rsc-rwa-token", 3), ("rsc-token-factory", 4)];
    for (package, code_id) in packages {
        let stored = chain.commit(issuer, 8_000_000, ContractCallKind::StoreCode { wasm: artifact(package) });
        assert!(stored.receipt.success, "StoreCode {package}: {:?}", stored.receipt.error);
        assert_eq!(stored.receipt.code_id, Some(code_id));
    }
    let created = chain.commit(
        issuer,
        2_000_000,
        ContractCallKind::Instantiate {
            code_id: 4,
            funds: 0,
            label: "rsc-token-factory".into(),
            msg: serde_json::to_vec(&json!({
                "token_code_id": 1,
                "nft_code_id": 2,
                "rwa_code_id": 3,
                "creation_fee": "0",
                "treasury": null,
            }))
            .unwrap(),
        },
    );
    assert!(created.receipt.success, "{:?}", created.receipt.error);
    let factory = contract_address(1);

    // Colección NFT: quien la crea es el único que acuña.
    let out = chain.execute(
        issuer,
        &factory,
        0,
        json!({ "create_collection": { "name": "Escrituras SP", "symbol": "DEED", "metadata": {} } }),
    );
    assert!(out.receipt.success, "create_collection: {:?}", out.receipt.error);
    let collection = contract_address(2);
    assert_eq!(
        ContractEngine::contract_info(&chain.db, &collection).unwrap().unwrap().label,
        "rsc-nft:DEED"
    );
    let mint = |id: &str| json!({ "mint": { "token_id": id, "owner": issuer_hex, "token_uri": null, "extension": null } });
    assert!(!chain.execute(outsider, &collection, 0, mint("lote-1")).receipt.success);
    assert!(chain.execute(issuer, &collection, 0, mint("lote-1")).receipt.success);
    let moved = chain.execute(
        issuer,
        &collection,
        0,
        json!({ "transfer_nft": { "recipient": investor_hex, "token_id": "lote-1" } }),
    );
    assert!(moved.receipt.success, "{:?}", moved.receipt.error);
    assert_eq!(
        chain.query(&collection, json!({ "owner_of": { "token_id": "lote-1" } }))["owner"],
        json!(investor_hex)
    );
    assert!(!chain
        .execute(issuer, &collection, 0, json!({ "transfer_nft": { "recipient": issuer_hex, "token_id": "lote-1" } }))
        .receipt
        .success);

    // Token regulado: solo cuentas habilitadas por el emisor reciben unidades.
    let out = chain.execute(
        issuer,
        &factory,
        0,
        json!({ "create_rwa_token": {
            "name": "Fondo Inmobiliario",
            "symbol": "FII1",
            "decimals": 0,
            "initial_balances": [{ "address": issuer_hex, "amount": "1000" }],
            "cap": "5000",
            "metadata": { "description": "Cuotas del fondo" }
        } }),
    );
    assert!(out.receipt.success, "create_rwa_token: {:?}", out.receipt.error);
    let rwa = contract_address(3);
    let transfer = |to: &str, amount: &str| json!({ "transfer": { "recipient": to, "amount": amount } });

    assert!(!chain.execute(issuer, &rwa, 0, transfer(&investor_hex, "100")).receipt.success);
    let whitelist = json!({ "set_whitelist": { "addresses": [investor_hex], "allowed": true } });
    assert!(!chain.execute(outsider, &rwa, 0, whitelist.clone()).receipt.success);
    assert!(chain.execute(issuer, &rwa, 0, whitelist).receipt.success);
    assert!(chain.execute(issuer, &rwa, 0, transfer(&investor_hex, "100")).receipt.success);
    assert!(!chain.execute(investor, &rwa, 0, transfer(&outsider_hex, "10")).receipt.success);

    let freeze = json!({ "freeze": { "address": investor_hex, "reason": "orden judicial 42" } });
    assert!(chain.execute(issuer, &rwa, 0, freeze).receipt.success);
    assert!(!chain.execute(investor, &rwa, 0, transfer(&issuer_hex, "10")).receipt.success);
    assert_eq!(
        chain.query(&rwa, json!({ "compliance": { "address": investor_hex } })),
        json!({ "whitelisted": true, "frozen": true })
    );
    let force = json!({ "force_transfer": {
        "from": investor_hex, "recipient": issuer_hex, "amount": "40", "reason": "orden judicial 42"
    } });
    assert!(!chain.execute(outsider, &rwa, 0, force.clone()).receipt.success);
    let forced = chain.execute(issuer, &rwa, 0, force);
    assert!(forced.receipt.success, "{:?}", forced.receipt.error);
    assert_eq!(chain.query(&rwa, json!({ "balance": { "address": investor_hex } })), json!({ "balance": "60" }));

    assert!(chain.execute(issuer, &rwa, 0, json!({ "pause": {} })).receipt.success);
    let blocked = chain.query(&rwa, json!({ "can_transfer": { "from": issuer_hex, "recipient": investor_hex, "amount": "1" } }));
    assert_eq!(blocked["allowed"], json!(false));
    assert!(!chain.execute(issuer, &rwa, 0, json!({ "mint": { "recipient": issuer_hex, "amount": "4001" } })).receipt.success);

    let listed = chain.query(&factory, json!({ "tokens": {} }));
    let kinds: Vec<&str> = listed["tokens"].as_array().unwrap().iter().map(|t| t["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["nft", "rwa"]);
}
