//! Prueba de integración real: compila/carga `rsc_p2p_escrow.wasm` dentro de
//! `ContractEngine` (Wasmer singlepass + `rsc-state` SMT + RocksDB) y verifica
//! el ciclo completo de venta P2P con comisión fija en REESK.

use flate2::write::GzEncoder;
use flate2::Compression;
use rsc_contracts::{
    contract_address, format_address, BlockEnv, ContractCall, ContractCallKind, ContractEngine,
    ContractOutcome, ContractTx,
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
const FIXED_FEE: u128 = ONE_REESK / 10; // 0.1 REESK
const MIN_FEE: u128 = 1_000;

fn owner(byte: u8) -> KeyId {
    KeyId::from_bytes(&[byte; 32]).unwrap()
}

fn enc_pk(byte: u8) -> String {
    format!("{:02x}", byte).repeat(32)
}

fn locate_wasm() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    // El artefacto de `scripts/build-contract.ps1` ya pasó por wasm-opt y no
    // trae bulk-memory, que la VM de CosmWasm rechaza.
    let optimized = root
        .join("contracts")
        .join("rsc-p2p-escrow")
        .join("artifacts")
        .join("rsc_p2p_escrow.wasm");
    if optimized.exists() {
        return optimized;
    }
    root.join("target")
        .join("wasm32-unknown-unknown")
        .join("wasm")
        .join("rsc_p2p_escrow.wasm")
}

struct LiveChain {
    _dir: tempfile::TempDir,
    _cache: tempfile::TempDir,
    db: Arc<RscDatabase>,
    state: State,
    engine: ContractEngine,
    admin: AccountId,
    arbiter: AccountId,
    treasury: AccountId,
    seller: AccountId,
    buyer: AccountId,
    fee_pool: AccountId,
    height: u64,
    time_secs: u64,
}

impl LiveChain {
    fn new() -> Self {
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
        state
            .initialize_genesis(
                &[
                    GenesisAccount::new(owner(1), 10_000 * ONE_REESK), // admin
                    GenesisAccount::new(owner(2), 1_000 * ONE_REESK),  // arbiter
                    GenesisAccount::new(owner(3), 0),                // treasury (saldo inicial 0)
                    GenesisAccount::new(owner(4), 5_000 * ONE_REESK),  // seller
                    GenesisAccount::new(owner(5), 500 * ONE_REESK),    // buyer
                    GenesisAccount::new(owner(9), 0),                // fee_pool
                ],
                1,
            )
            .unwrap();
        Self {
            engine: ContractEngine::open(cache.path()).unwrap(),
            _dir: dir,
            _cache: cache,
            db,
            state,
            admin: derive_account_id(&owner(1)),
            arbiter: derive_account_id(&owner(2)),
            treasury: derive_account_id(&owner(3)),
            seller: derive_account_id(&owner(4)),
            buyer: derive_account_id(&owner(5)),
            fee_pool: derive_account_id(&owner(9)),
            height: 1,
            time_secs: 1_700_000_000,
        }
    }

    fn block(&self) -> BlockEnv {
        BlockEnv {
            height: self.height + 1,
            time_nanos: self.time_secs * 1_000_000_000,
            chain_id: "3".into(),
        }
    }

    fn balance(&self, acct: &AccountId) -> u128 {
        self.state.get_account(acct).unwrap().unwrap().native_balance()
    }

    fn nonce(&self, acct: &AccountId) -> u64 {
        self.state.get_account(acct).unwrap().unwrap().nonce()
    }

    fn commit(
        &mut self,
        sender: AccountId,
        gas_limit: u64,
        kind: ContractCallKind,
    ) -> ContractOutcome {
        let nonce = self.nonce(&sender);
        let call = ContractCall { gas_limit, kind }.encode();
        let mut tx_hash = [0u8; 32];
        tx_hash[..8].copy_from_slice(&self.height.to_be_bytes());
        let tx = ContractTx {
            sender,
            nonce,
            tx_hash,
            call,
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

    fn query(&self, contract: &AccountId, msg: Value) -> Value {
        let raw = self
            .engine
            .query_smart(
                &self.db,
                &self.block(),
                contract,
                &serde_json::to_vec(&msg).unwrap(),
            )
            .unwrap();
        serde_json::from_slice(&raw).unwrap()
    }
}

#[test]
fn full_p2p_escrow_lifecycle_on_real_cosmwasm_vm() {
    let wasm_path = locate_wasm();
    let wasm_raw = std::fs::read(&wasm_path).unwrap_or_else(|_| {
        panic!(
            "Falta compilar rsc_p2p_escrow.wasm antes de este test: {:?}",
            wasm_path
        )
    });
    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&wasm_raw).unwrap();
    let wasm_gz = gz.finish().unwrap();

    let mut chain = LiveChain::new();

    // 1. StoreCode (gzip)
    let stored = chain.commit(
        chain.admin,
        8_000_000,
        ContractCallKind::StoreCode { wasm: wasm_gz },
    );
    assert!(stored.receipt.success, "StoreCode failed: {:?}", stored.receipt.error);
    assert_eq!(stored.receipt.code_id, Some(1));

    // 2. Instantiate con etiqueta canónica `rsc-p2p-escrow` y comisión fija 0.1 REESK
    let init_msg = json!({
        "admin": format_address(chain.admin.as_bytes()),
        "arbiter": format_address(chain.arbiter.as_bytes()),
        "arbiter_enc_pubkey": enc_pk(0xa1),
        "treasury": format_address(chain.treasury.as_bytes()),
        "fixed_fee": FIXED_FEE.to_string(),
        "min_trade": ONE_REESK.to_string(),
        "max_trade": (10_000 * ONE_REESK).to_string(),
        "payment_window_secs": 1800,
        "dispute_after_secs": 900,
        "max_open_trades_per_buyer": 3,
        "max_open_ads_per_account": 5
    });
    let created = chain.commit(
        chain.admin,
        2_000_000,
        ContractCallKind::Instantiate {
            code_id: 1,
            funds: 0,
            label: "rsc-p2p-escrow".into(),
            msg: serde_json::to_vec(&init_msg).unwrap(),
        },
    );
    assert!(
        created.receipt.success,
        "Instantiate failed: {:?}",
        created.receipt.error
    );
    let escrow = contract_address(1);
    let discovered = ContractEngine::latest_contract_by_label(&chain.db, "rsc-p2p-escrow")
        .unwrap()
        .expect("contract should be discoverable by label");
    assert_eq!(discovered.address, escrow);

    // 3. Vendedor crea anuncio bloqueando 100 REESK
    let ad_out = chain.commit(
        chain.seller,
        1_200_000,
        ContractCallKind::Execute {
            contract: *escrow.as_bytes(),
            funds: 100 * ONE_REESK,
            msg: serde_json::to_vec(&json!({
                "create_sell_ad": {
                    "seller_enc_pubkey": enc_pk(0x11),
                    "min_take": (5 * ONE_REESK).to_string(),
                    "max_take": (50 * ONE_REESK).to_string(),
                    "fiat_currency": "BRL",
                    "unit_price_minor": 502,
                    "payment_methods": ["bank", "ted"],
                    "terms": "Titular only"
                }
            }))
            .unwrap(),
        },
    );
    assert!(ad_out.receipt.success, "{:?}", ad_out.receipt.error);
    assert_eq!(chain.balance(&escrow), 100 * ONE_REESK);

    // 4. Comprador toma 25 REESK
    let buyer_before = chain.balance(&chain.buyer);
    let take_out = chain.commit(
        chain.buyer,
        1_200_000,
        ContractCallKind::Execute {
            contract: *escrow.as_bytes(),
            funds: 0,
            msg: serde_json::to_vec(&json!({
                "take_sell_ad": {
                    "ad_id": 1,
                    "amount": (25 * ONE_REESK).to_string(),
                    "payment_method": "bank",
                    "buyer_enc_pubkey": enc_pk(0x22)
                }
            }))
            .unwrap(),
        },
    );
    assert!(take_out.receipt.success, "{:?}", take_out.receipt.error);

    // 5. Comprador marca pagado
    let paid_out = chain.commit(
        chain.buyer,
        900_000,
        ContractCallKind::Execute {
            contract: *escrow.as_bytes(),
            funds: 0,
            msg: serde_json::to_vec(&json!({
                "mark_paid": {
                    "trade_id": 1,
                    "payment_ref": "bank-e2e-ok"
                }
            }))
            .unwrap(),
        },
    );
    assert!(paid_out.receipt.success, "{:?}", paid_out.receipt.error);

    // 6. Vendedor confirma y libera los REESK
    let rel_out = chain.commit(
        chain.seller,
        1_200_000,
        ContractCallKind::Execute {
            contract: *escrow.as_bytes(),
            funds: 0,
            msg: serde_json::to_vec(&json!({
                "release": { "trade_id": 1 }
            }))
            .unwrap(),
        },
    );
    assert!(rel_out.receipt.success, "{:?}", rel_out.receipt.error);

    // Verificaciones de saldos en `rsc-state` y métricas del contrato
    let buyer_fees = take_out.fee + paid_out.fee;
    let expected_buyer = buyer_before - buyer_fees + (25 * ONE_REESK - FIXED_FEE);
    assert_eq!(chain.balance(&chain.buyer), expected_buyer);
    assert_eq!(chain.balance(&chain.treasury), FIXED_FEE);
    assert_eq!(chain.balance(&escrow), 75 * ONE_REESK);

    let stats = chain.query(&escrow, json!({ "stats": {} }));
    assert_eq!(stats["open_trades"], 0);
    assert_eq!(stats["locked_in_ads"], (75 * ONE_REESK).to_string());
    assert_eq!(stats["total_custody"], (75 * ONE_REESK).to_string());
    assert_eq!(stats["total_fees_collected"], FIXED_FEE.to_string());
}

/// Ciclo completo de `rsc-p2p-auto` con el límite de gas que usa la app (el verificador usa uno mayor).
#[test]
fn p2p_auto_lifecycle_on_real_cosmwasm_vm() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let raw = std::fs::read(root.join("contracts/rsc-p2p-auto/artifacts/rsc_p2p_auto.wasm"))
        .expect("Falta compilar rsc_p2p_auto.wasm");
    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&raw).unwrap();
    let mut chain = LiveChain::new();
    let stored = chain.commit(chain.admin, 8_000_000, ContractCallKind::StoreCode { wasm: gz.finish().unwrap() });
    assert!(stored.receipt.success, "{:?}", stored.receipt.error);

    let addr = |a: AccountId| format_address(a.as_bytes());
    let assets: Vec<Value> = (0..11)
        .map(|i| json!({"id": format!("usdt-{i}"), "chain_id": 56, "token": format!("0x{:040x}", i + 1), "decimals": 18, "symbol": "USDT"}))
        .collect();
    let init = json!({
        "admin": addr(chain.admin), "verifier": addr(chain.arbiter), "treasury": addr(chain.treasury),
        "fixed_fee": FIXED_FEE.to_string(), "min_trade": ONE_REESK.to_string(),
        "max_trade": (1000 * ONE_REESK).to_string(), "payment_window_secs": 1200,
        "settle_grace_secs": 86_400, "max_open_trades_per_buyer": 3,
        "max_open_offers_per_seller": 5, "assets": assets
    });
    let created = chain.commit(chain.admin, 3_000_000, ContractCallKind::Instantiate {
        code_id: 1, funds: 0, label: "rsc-p2p-auto".into(), msg: serde_json::to_vec(&init).unwrap(),
    });
    assert!(created.receipt.success, "{:?}", created.receipt.error);
    println!("instantiate gas {}", created.receipt.gas_used);
    let c = contract_address(1);
    let exec = |chain: &mut LiveChain, who: AccountId, funds: u128, msg: Value| {
        let out = chain.commit(who, 800_000, ContractCallKind::Execute {
            contract: *c.as_bytes(), funds, msg: serde_json::to_vec(&msg).unwrap(),
        });
        assert!(out.receipt.success, "{msg}: {:?}", out.receipt.error);
        println!("{msg} gas {}", out.receipt.gas_used);
    };
    let (seller, buyer, verifier) = (chain.seller, chain.buyer, chain.arbiter);
    let payee = format!("0x{}", "51".repeat(20));
    let open = |id: u64| json!({"open_trade": {"offer_id": id, "amount": (10 * ONE_REESK).to_string(),
        "payer": format!("0x{}", "b1".repeat(20)), "payer_proof": format!("0x{}", "ab".repeat(65)),
        "max_pay": (20 * ONE_REESK).to_string()}});
    for _ in 0..5 {
        exec(&mut chain, seller, 100 * ONE_REESK, json!({"create_offer": {"asset": "usdt-10",
            "price": (2 * ONE_REESK).to_string(), "payee": payee,
            "min_take": ONE_REESK.to_string(), "max_take": (100 * ONE_REESK).to_string()}}));
    }
    exec(&mut chain, buyer, 0, open(1));
    let list = chain.query(&c, json!({"open_trades": {"after": null, "limit": 30}}));
    assert_eq!(list["trades"][0]["pay_amount"], (20 * ONE_REESK).to_string());
    let hash = format!("0x{}", "aa".repeat(32));
    let before = chain.balance(&buyer);
    exec(&mut chain, verifier, 0, json!({"settle": {"trade_id": 1, "tx_hash": hash}}));
    assert_eq!(chain.balance(&buyer), before + 10 * ONE_REESK - FIXED_FEE);
    assert_eq!(chain.query(&c, json!({"payment": {"chain_id": 56, "tx_hash": hash}}))["trade_id"], 1);

    chain.time_secs += 10;
    exec(&mut chain, buyer, 0, open(1));
    exec(&mut chain, seller, 0, json!({"close_offer": {"offer_id": 1}}));
    chain.time_secs += 1300;
    exec(&mut chain, verifier, 0, json!({"expire": {"trade_id": 2}}));
    let offers = chain.query(&c, json!({"offers": {"asset": null, "seller": null, "before": null, "limit": 30}}));
    assert_eq!(offers["offers"].as_array().unwrap().len(), 4);
    let mine = chain.query(&c, json!({"trades_by_account": {"account": addr(buyer), "limit": 30}}));
    assert_eq!(mine["trades"][0]["status"], "refunded");
    assert_eq!(chain.balance(&c), 400 * ONE_REESK);
}
