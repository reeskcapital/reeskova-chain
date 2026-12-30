//! Ciclo completo: subir código, instanciar, ejecutar, consultar y comprometer
//! en `rsc-state`, con un contrato CosmWasm mínimo escrito en WAT.

use rsc_contracts::{
    contract_address, format_address, BlockEnv, ContractCall, ContractCallKind, ContractEngine,
    ContractError, ContractOutcome, ContractTx, GAS_PRICE,
};
use rsc_crypto::KeyId;
use rsc_state::{
    derive_account_id, AccountId, GenesisAccount, State, StateOperation, StateTransition,
};
use rsc_storage::{DatabaseConfig, RscDatabase};
use std::sync::Arc;

const GAS: u64 = 3_000_000;
const MIN_FEE: u128 = 1_000;

fn owner(byte: u8) -> KeyId {
    KeyId::from_bytes(&[byte; 32]).unwrap()
}

fn wat_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Contrato de prueba.
///
/// `instantiate` guarda el mensaje en la clave `k`. `execute` también, y según
/// la longitud del mensaje: 1 byte devuelve error, 2 bytes envía 5 areesk a
/// `recipient`, 3 bytes entra en un bucle infinito, otro tamaño responde ok.
/// `query` responde siempre `{}`.
fn test_contract(recipient: &AccountId) -> Vec<u8> {
    let ok = r#"{"ok":{"messages":[],"attributes":[{"key":"action","value":"ok"}],"events":[],"data":null}}"#;
    let err = r#"{"error":"boom"}"#;
    let send = format!(
        r#"{{"ok":{{"messages":[{{"id":0,"payload":"","msg":{{"bank":{{"send":{{"to_address":"{}","amount":[{{"denom":"areesk","amount":"5"}}]}}}}}},"gas_limit":null,"reply_on":"never"}}],"attributes":[],"events":[],"data":null}}}}"#,
        format_address(recipient.as_bytes())
    );
    let query = r#"{"ok":"e30="}"#;
    let wat = format!(
        r#"(module
  (import "env" "db_write" (func $db_write (param i32 i32)))
  (memory (export "memory") 4)
  (global $heap (mut i32) (i32.const 65536))
  (data (i32.const 1024) "{ok}")
  (data (i32.const 4096) "{err}")
  (data (i32.const 8192) "{send}")
  (data (i32.const 12288) "{query}")
  (data (i32.const 16384) "k")
  (func $bump (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap
      (i32.add (global.get $heap)
        (i32.and (i32.add (local.get $size) (i32.const 7)) (i32.const -8))))
    (local.get $p))
  (func $region (param $offset i32) (param $capacity i32) (param $len i32) (result i32)
    (local $r i32)
    (local.set $r (call $bump (i32.const 12)))
    (i32.store (local.get $r) (local.get $offset))
    (i32.store offset=4 (local.get $r) (local.get $capacity))
    (i32.store offset=8 (local.get $r) (local.get $len))
    (local.get $r))
  (func (export "allocate") (param $size i32) (result i32)
    (call $region (call $bump (local.get $size)) (local.get $size) (i32.const 0)))
  (func (export "deallocate") (param i32))
  (func (export "interface_version_8"))
  (func (export "instantiate") (param i32 i32 i32) (result i32)
    (call $db_write (call $region (i32.const 16384) (i32.const 1) (i32.const 1)) (local.get 2))
    (call $region (i32.const 1024) (i32.const {ok_len}) (i32.const {ok_len})))
  (func (export "execute") (param i32 i32 i32) (result i32)
    (local $len i32)
    (call $db_write (call $region (i32.const 16384) (i32.const 1) (i32.const 1)) (local.get 2))
    (local.set $len (i32.load offset=8 (local.get 2)))
    (if (i32.eq (local.get $len) (i32.const 1))
      (then (return (call $region (i32.const 4096) (i32.const {err_len}) (i32.const {err_len})))))
    (if (i32.eq (local.get $len) (i32.const 2))
      (then (return (call $region (i32.const 8192) (i32.const {send_len}) (i32.const {send_len})))))
    (if (i32.eq (local.get $len) (i32.const 3))
      (then (loop $spin (br $spin))))
    (call $region (i32.const 1024) (i32.const {ok_len}) (i32.const {ok_len})))
  (func (export "query") (param i32 i32) (result i32)
    (call $region (i32.const 12288) (i32.const {query_len}) (i32.const {query_len})))
)"#,
        ok = wat_string(ok),
        err = wat_string(err),
        send = wat_string(&send),
        query = wat_string(query),
        ok_len = ok.len(),
        err_len = err.len(),
        send_len = send.len(),
        query_len = query.len(),
    );
    wat::parse_str(wat).unwrap()
}

struct Chain {
    _dir: tempfile::TempDir,
    _cache: tempfile::TempDir,
    db: Arc<RscDatabase>,
    state: State,
    engine: ContractEngine,
    alice: AccountId,
    bob: AccountId,
    fee_pool: AccountId,
    height: u64,
}

impl Chain {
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
                    GenesisAccount::new(owner(1), 10u128.pow(24)),
                    GenesisAccount::new(owner(2), 1),
                    GenesisAccount::new(owner(9), 0),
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
            alice: derive_account_id(&owner(1)),
            bob: derive_account_id(&owner(2)),
            fee_pool: derive_account_id(&owner(9)),
            height: 1,
        }
    }

    fn block(&self) -> BlockEnv {
        BlockEnv {
            height: self.height + 1,
            time_nanos: 1_700_000_000_000_000_000,
            chain_id: "3".into(),
        }
    }

    fn tx(&self, kind: ContractCallKind, nonce: u64) -> ContractTx {
        self.tx_with_gas(kind, nonce, GAS)
    }

    fn tx_with_gas(&self, kind: ContractCallKind, nonce: u64, gas_limit: u64) -> ContractTx {
        self.tx_from(self.alice, kind, nonce, gas_limit)
    }

    fn tx_from(
        &self,
        sender: AccountId,
        kind: ContractCallKind,
        nonce: u64,
        gas_limit: u64,
    ) -> ContractTx {
        let call = ContractCall { gas_limit, kind }.encode();
        let mut tx_hash = [0u8; 32];
        tx_hash[..8].copy_from_slice(&nonce.to_be_bytes());
        tx_hash[8..16].copy_from_slice(&sender.as_bytes()[..8]);
        ContractTx {
            sender,
            nonce,
            tx_hash,
            call,
            minimum_fee: MIN_FEE,
        }
    }

    fn nonce(&self) -> u64 {
        self.nonce_of(&self.alice)
    }

    fn nonce_of(&self, account: &AccountId) -> u64 {
        self.state.get_account(account).unwrap().unwrap().nonce()
    }

    /// Transferencia nativa de Alice, para que otra cuenta pueda pagar comisiones.
    fn fund(&mut self, to: AccountId, amount: u128) {
        let mut transition = StateTransition::new(
            self.state.state_root().unwrap(),
            self.state.version().unwrap(),
        );
        transition.push(StateOperation::Transfer {
            from: self.alice,
            to,
            amount,
            expected_nonce: self.nonce(),
        });
        let version = self.state.version().unwrap();
        self.state.apply_transition(&transition, version + 1).unwrap();
        self.height += 1;
    }

    fn balance(&self, account: &AccountId) -> u128 {
        self.state
            .get_account(account)
            .unwrap()
            .unwrap()
            .native_balance()
    }

    /// Ejecuta y compromete como haría el nodo: cobro primero, cambios después.
    fn commit(&mut self, kind: ContractCallKind) -> ContractOutcome {
        self.commit_with_gas(kind, GAS)
    }

    fn commit_with_gas(&mut self, kind: ContractCallKind, gas_limit: u64) -> ContractOutcome {
        self.commit_as(self.alice, kind, gas_limit)
    }

    fn commit_as(
        &mut self,
        sender: AccountId,
        kind: ContractCallKind,
        gas_limit: u64,
    ) -> ContractOutcome {
        let tx = self.tx_from(sender, kind, self.nonce_of(&sender), gas_limit);
        let outcome = self.engine.execute(&self.db, &self.block(), &tx).unwrap();
        let burn = outcome.fee * 3 / 10;
        let mut transition =
            StateTransition::new(outcome.previous_root, outcome.previous_version);
        transition.push(StateOperation::ChargeFee {
            account: tx.sender,
            expected_nonce: tx.nonce,
            validator_fee: outcome.fee - burn,
            burn_fee: burn,
            fee_pool: self.fee_pool,
        });
        for operation in outcome.operations.clone() {
            transition.push(operation);
        }
        self.state
            .apply_transition(&transition, outcome.previous_version + 1)
            .unwrap();
        self.height += 1;
        outcome
    }

    fn deploy(&mut self) -> AccountId {
        let wasm = test_contract(&self.bob);
        let stored = self.commit(ContractCallKind::StoreCode { wasm });
        assert!(stored.receipt.success, "{:?}", stored.receipt.error);
        assert_eq!(stored.receipt.code_id, Some(1));
        let created = self.commit(ContractCallKind::Instantiate {
            code_id: 1,
            funds: 100,
            label: "prueba".into(),
            msg: b"{}".to_vec(),
        });
        assert!(created.receipt.success, "{:?}", created.receipt.error);
        let contract = contract_address(1);
        assert_eq!(
            created.receipt.contract,
            Some(format_address(contract.as_bytes()))
        );
        contract
    }

    fn execute(&mut self, contract: AccountId, msg: &[u8]) -> ContractOutcome {
        self.commit(ContractCallKind::Execute {
            contract: contract.to_bytes(),
            funds: 0,
            msg: msg.to_vec(),
        })
    }

    fn stored(&self, contract: &AccountId) -> Option<Vec<u8>> {
        ContractEngine::raw_storage(&self.db, contract, b"k").unwrap()
    }
}

#[test]
fn store_instantiate_execute_and_query() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    assert_eq!(chain.balance(&contract), 100);
    assert_eq!(chain.stored(&contract), Some(b"{}".to_vec()));
    let info = ContractEngine::contract_info(&chain.db, &contract)
        .unwrap()
        .unwrap();
    assert_eq!(info.code_id, 1);
    assert_eq!(info.creator, chain.alice);
    assert_eq!(info.label, "prueba");
    let code = ContractEngine::code_info(&chain.db, 1).unwrap().unwrap();
    assert_eq!(code.creator, chain.alice);

    let done = chain.execute(contract, b"abcd");
    assert!(done.receipt.success, "{:?}", done.receipt.error);
    assert_eq!(chain.stored(&contract), Some(b"abcd".to_vec()));
    assert!(done
        .receipt
        .events
        .iter()
        .any(|event| event.kind == "wasm"
            && event.attributes.contains(&("action".into(), "ok".into()))));

    let answer = chain
        .engine
        .query_smart(&chain.db, &chain.block(), &contract, b"{}")
        .unwrap();
    assert_eq!(answer, b"{}");
    chain.state.verify_integrity().unwrap();
}

#[test]
fn failed_execution_reverts_changes_but_charges_fee() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let before_root = chain.state.state_root().unwrap();
    let before_balance = chain.balance(&chain.alice);
    let before_nonce = chain.nonce();

    let failed = chain.execute(contract, b"a");
    assert!(!failed.receipt.success);
    assert_eq!(failed.receipt.error.as_deref(), Some("boom"));
    assert!(failed.operations.is_empty());
    assert_eq!(chain.stored(&contract), Some(b"{}".to_vec()));
    assert_eq!(chain.nonce(), before_nonce + 1);
    assert_eq!(chain.balance(&chain.alice), before_balance - failed.fee);
    assert_eq!(
        failed.fee,
        u128::from(failed.gas_used) * GAS_PRICE + MIN_FEE
    );
    assert_ne!(chain.state.state_root().unwrap(), before_root);
}

#[test]
fn infinite_loop_burns_exactly_the_gas_limit() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let spun = chain.execute(contract, b"abc");
    assert!(!spun.receipt.success);
    assert_eq!(spun.receipt.error.as_deref(), Some("out of gas"));
    assert_eq!(spun.gas_used, GAS);
    assert_eq!(spun.fee, u128::from(GAS) * GAS_PRICE + MIN_FEE);
    assert_eq!(chain.stored(&contract), Some(b"{}".to_vec()));
}

#[test]
fn bank_send_moves_contract_funds() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let bob_before = chain.balance(&chain.bob);
    let sent = chain.execute(contract, b"ab");
    assert!(sent.receipt.success, "{:?}", sent.receipt.error);
    assert_eq!(chain.balance(&chain.bob), bob_before + 5);
    assert_eq!(chain.balance(&contract), 95);
    chain.state.verify_integrity().unwrap();
}

#[test]
fn value_is_conserved_across_contract_activity() {
    let mut chain = Chain::new();
    let total = |chain: &Chain| {
        chain.balance(&chain.alice) + chain.balance(&chain.bob) + chain.balance(&chain.fee_pool)
    };
    let start = total(&chain);
    let mut burned = 0u128;
    let contract = {
        let wasm = test_contract(&chain.bob);
        burned += chain.commit(ContractCallKind::StoreCode { wasm }).fee * 3 / 10;
        burned += chain
            .commit(ContractCallKind::Instantiate {
                code_id: 1,
                funds: 100,
                label: "x".into(),
                msg: b"{}".to_vec(),
            })
            .fee
            * 3
            / 10;
        contract_address(1)
    };
    for msg in [&b"ab"[..], b"a", b"abc", b"abcd"] {
        burned += chain.execute(contract, msg).fee * 3 / 10;
    }
    assert_eq!(total(&chain) + chain.balance(&contract) + burned, start);
}

#[test]
fn two_nodes_reach_the_same_root() {
    let mut a = Chain::new();
    let mut b = Chain::new();
    for chain in [&mut a, &mut b] {
        let contract = chain.deploy();
        chain.execute(contract, b"ab");
        chain.execute(contract, b"a");
        chain.execute(contract, b"abc");
        chain.execute(contract, b"abcdef");
    }
    assert_eq!(a.state.state_root().unwrap(), b.state.state_root().unwrap());
    assert_eq!(a.state.version().unwrap(), b.state.version().unwrap());
}

#[test]
fn execution_is_repeatable_and_does_not_write() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let root = chain.state.state_root().unwrap();
    let tx = chain.tx(
        ContractCallKind::Execute {
            contract: contract.to_bytes(),
            funds: 7,
            msg: b"ab".to_vec(),
        },
        chain.nonce(),
    );
    let first = chain.engine.execute(&chain.db, &chain.block(), &tx).unwrap();
    let second = chain.engine.execute(&chain.db, &chain.block(), &tx).unwrap();
    assert_eq!(first.operations, second.operations);
    assert_eq!(first.gas_used, second.gas_used);
    assert_eq!(first.fee, second.fee);
    assert_eq!(chain.state.state_root().unwrap(), root);
}

#[test]
fn a_fresh_cache_rebuilds_modules_from_state() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let tx = chain.tx(
        ContractCallKind::Execute {
            contract: contract.to_bytes(),
            funds: 0,
            msg: b"abcd".to_vec(),
        },
        chain.nonce(),
    );
    let warm = chain.engine.execute(&chain.db, &chain.block(), &tx).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let cold_engine = ContractEngine::open(empty.path()).unwrap();
    let cold = cold_engine.execute(&chain.db, &chain.block(), &tx).unwrap();
    assert!(cold.receipt.success, "{:?}", cold.receipt.error);
    assert_eq!(warm.operations, cold.operations);
    assert_eq!(warm.gas_used, cold.gas_used);
}

#[test]
fn invalid_code_is_a_failed_execution() {
    let mut chain = Chain::new();
    let mut garbage = b"\0asm\x01\0\0\0".to_vec();
    garbage.extend_from_slice(&[0xff; 32]);
    let stored = chain.commit(ContractCallKind::StoreCode { wasm: garbage });
    assert!(!stored.receipt.success);
    assert!(ContractEngine::code_info(&chain.db, 1).unwrap().is_none());

    let missing = chain.commit(ContractCallKind::Instantiate {
        code_id: 42,
        funds: 0,
        label: "x".into(),
        msg: b"{}".to_vec(),
    });
    assert!(!missing.receipt.success);
}

#[test]
fn unincludable_transactions_are_rejected() {
    let chain = Chain::new();
    let kind = ContractCallKind::Execute {
        contract: [7; 32],
        funds: 0,
        msg: b"{}".to_vec(),
    };
    let stale = chain.tx(kind.clone(), 5);
    assert_eq!(
        chain.engine.execute(&chain.db, &chain.block(), &stale).unwrap_err(),
        ContractError::NonceMismatch
    );
    let tiny = chain.tx_with_gas(kind.clone(), 0, 1);
    assert_eq!(
        chain.engine.execute(&chain.db, &chain.block(), &tiny).unwrap_err(),
        ContractError::InvalidGasLimit
    );
    let mut poor = chain.tx(kind.clone(), 0);
    poor.sender = chain.bob;
    assert_eq!(
        chain.engine.execute(&chain.db, &chain.block(), &poor).unwrap_err(),
        ContractError::InsufficientFee
    );
    let mut garbled = chain.tx(kind, 0);
    garbled.call.push(0);
    assert_eq!(
        chain.engine.execute(&chain.db, &chain.block(), &garbled).unwrap_err(),
        ContractError::Malformed
    );
}

#[test]
fn funds_beyond_the_spendable_balance_fail_without_touching_the_fee_reserve() {
    let mut chain = Chain::new();
    let contract = chain.deploy();
    let balance = chain.balance(&chain.alice);
    let overdraw = chain.commit(ContractCallKind::Execute {
        contract: contract.to_bytes(),
        funds: balance,
        msg: b"abcd".to_vec(),
    });
    assert!(!overdraw.receipt.success);
    assert_eq!(overdraw.receipt.error.as_deref(), Some("insufficient funds"));
    assert_eq!(chain.balance(&chain.alice), balance - overdraw.fee);
}

#[test]
fn reuploading_identical_wasm_after_instantiation_succeeds() {
    let mut chain = Chain::new();
    let first = chain.deploy();
    let exec = chain.commit(ContractCallKind::Execute {
        contract: first.to_bytes(),
        funds: 0,
        msg: b"abcd".to_vec(),
    });
    assert!(exec.receipt.success);

    // Con el módulo ya mapeado en memoria por Wasmer, un segundo StoreCode del
    // mismo bytecode asigna code_id 2 sin fallar por bloqueo de archivo.
    let wasm = test_contract(&chain.bob);
    let second_store = chain.commit(ContractCallKind::StoreCode { wasm });
    assert!(second_store.receipt.success);
    assert_eq!(second_store.receipt.code_id, Some(2));
}


const TOKEN_WASM: &[u8] = include_bytes!("../../../contracts/rsc-token/artifacts/rsc_token.wasm");

fn query_json(chain: &Chain, contract: &AccountId, msg: &str) -> serde_json::Value {
    let bytes = chain
        .engine
        .query_smart(&chain.db, &chain.block(), contract, msg.as_bytes())
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// El token real, compilado a WASM, corre dentro del motor y conserva el suministro.
#[test]
fn the_real_token_contract_runs_on_the_engine() {
    let mut chain = Chain::new();
    let alice = format_address(chain.alice.as_bytes());
    let bob = format_address(chain.bob.as_bytes());

    let stored = chain.commit_with_gas(
        ContractCallKind::StoreCode {
            wasm: TOKEN_WASM.to_vec(),
        },
        rsc_contracts::MAX_TX_GAS,
    );
    assert!(stored.receipt.success, "{:?}", stored.receipt.error);
    eprintln!("store gas: {}", stored.receipt.gas_used);

    let init = serde_json::json!({
        "name": "Rock Token",
        "symbol": "ROCK",
        "decimals": 6,
        "initial_balances": [{ "address": alice, "amount": "1000" }],
        "mint": null
    });
    let created = chain.commit(ContractCallKind::Instantiate {
        code_id: 1,
        funds: 0,
        label: "rock".into(),
        msg: serde_json::to_vec(&init).unwrap(),
    });
    assert!(created.receipt.success, "{:?}", created.receipt.error);
    eprintln!("instantiate gas: {}", created.receipt.gas_used);
    let token = contract_address(1);

    let moved = chain.execute(
        token,
        serde_json::json!({ "transfer": { "recipient": bob, "amount": "300" } })
            .to_string()
            .as_bytes(),
    );
    assert!(moved.receipt.success, "{:?}", moved.receipt.error);
    eprintln!("transfer gas: {}", moved.receipt.gas_used);
    assert!(moved
        .receipt
        .events
        .iter()
        .any(|e| e.attributes.contains(&("action".into(), "transfer".into()))));

    fn balance(chain: &Chain, token: &AccountId, who: &str) -> serde_json::Value {
        query_json(chain, token, &format!(r#"{{"balance":{{"address":"{who}"}}}}"#))["balance"]
            .clone()
    }
    assert_eq!(balance(&chain, &token, &alice), serde_json::json!("700"));
    assert_eq!(balance(&chain, &token, &bob), serde_json::json!("300"));
    let info = query_json(&chain, &token, r#"{"token_info":{}}"#);
    assert_eq!(info["total_supply"], serde_json::json!("1000"));
    assert_eq!(info["symbol"], serde_json::json!("ROCK"));

    // Gastar más de lo que se tiene falla, revierte y aun así cobra la comisión.
    let before = chain.balance(&chain.alice);
    let overdraft = chain.execute(
        token,
        serde_json::json!({ "transfer": { "recipient": bob, "amount": "701" } })
            .to_string()
            .as_bytes(),
    );
    assert!(!overdraft.receipt.success);
    assert!(overdraft
        .receipt
        .error
        .as_deref()
        .unwrap()
        .contains("insufficient balance"));
    assert_eq!(chain.balance(&chain.alice), before - overdraft.fee);
    assert_eq!(balance(&chain, &token, &alice), serde_json::json!("700"));

    // Suministro fijo: nadie puede emitir.
    let mint = chain.execute(
        token,
        serde_json::json!({ "mint": { "recipient": alice, "amount": "1" } })
            .to_string()
            .as_bytes(),
    );
    assert!(!mint.receipt.success);
}

const ESCROW_WASM: &[u8] =
    include_bytes!("../../../contracts/rsc-p2p-escrow/artifacts/rsc_p2p_escrow.wasm");

/// El escrow P2P real custodia REESK nativo: el vendedor bloquea, el comprador
/// toma y marca pagado, y al liberar el comprador cobra el neto y la
/// tesorería la comisión fija. Ningún areesk aparece ni desaparece.
#[test]
fn the_real_p2p_escrow_holds_and_releases_native_funds() {
    const REESK: u128 = 1_000_000_000_000_000_000;
    let mut chain = Chain::new();
    let (bob, treasury) = (chain.bob, chain.fee_pool);
    chain.fund(bob, 1_000 * REESK);

    let stored = chain.commit_with_gas(
        ContractCallKind::StoreCode {
            wasm: ESCROW_WASM.to_vec(),
        },
        rsc_contracts::MAX_TX_GAS,
    );
    assert!(stored.receipt.success, "{:?}", stored.receipt.error);
    eprintln!("store gas: {}", stored.receipt.gas_used);

    let init = serde_json::json!({
        "admin": null,
        "arbiter": format_address(treasury.as_bytes()),
        "arbiter_enc_pubkey": "a1".repeat(32),
        "treasury": format_address(treasury.as_bytes()),
        "fixed_fee": (REESK / 10).to_string(),
        "min_trade": REESK.to_string(),
        "max_trade": (10_000 * REESK).to_string(),
        "payment_window_secs": 1_800,
        "dispute_after_secs": 900,
        "max_open_trades_per_buyer": 3,
        "max_open_ads_per_account": 4
    });
    let created = chain.commit(ContractCallKind::Instantiate {
        code_id: 1,
        funds: 0,
        label: "p2p".into(),
        msg: serde_json::to_vec(&init).unwrap(),
    });
    assert!(created.receipt.success, "{:?}", created.receipt.error);
    let escrow = contract_address(1);

    fn call(escrow: AccountId, funds: u128, msg: serde_json::Value) -> ContractCallKind {
        ContractCallKind::Execute {
            contract: escrow.to_bytes(),
            funds,
            msg: msg.to_string().into_bytes(),
        }
    }

    let ad = chain.commit(call(
        escrow,
        100 * REESK,
        serde_json::json!({ "create_sell_ad": {
            "seller_enc_pubkey": "11".repeat(32),
            "min_take": (10 * REESK).to_string(),
            "max_take": (50 * REESK).to_string(),
            "fiat_currency": "BRL",
            "unit_price_minor": 502,
            "payment_methods": ["bank"],
            "terms": ""
        }}),
    ));
    assert!(ad.receipt.success, "{:?}", ad.receipt.error);
    eprintln!("create_sell_ad gas: {}", ad.receipt.gas_used);
    assert_eq!(chain.balance(&escrow), 100 * REESK);

    let taken = chain.commit_as(
        bob,
        call(
            escrow,
            0,
            serde_json::json!({ "take_sell_ad": {
                "ad_id": 1,
                "amount": (20 * REESK).to_string(),
                "payment_method": "bank",
                "buyer_enc_pubkey": "22".repeat(32)
            }}),
        ),
        GAS,
    );
    assert!(taken.receipt.success, "{:?}", taken.receipt.error);

    // Sin pago marcado, el vendedor no puede liberar.
    let early = chain.commit(call(
        escrow,
        0,
        serde_json::json!({ "release": { "trade_id": 1 } }),
    ));
    assert!(!early.receipt.success);
    assert!(early
        .receipt
        .error
        .as_deref()
        .unwrap()
        .contains("invalid trade status"));
    assert_eq!(chain.balance(&escrow), 100 * REESK);

    let paid = chain.commit_as(
        bob,
        call(
            escrow,
            0,
            serde_json::json!({ "mark_paid": { "trade_id": 1, "payment_ref": null } }),
        ),
        GAS,
    );
    assert!(paid.receipt.success, "{:?}", paid.receipt.error);

    let bob_before = chain.balance(&bob);
    let treasury_before = chain.balance(&treasury);
    let released = chain.commit(call(
        escrow,
        0,
        serde_json::json!({ "release": { "trade_id": 1 } }),
    ));
    assert!(released.receipt.success, "{:?}", released.receipt.error);
    eprintln!("release gas: {}", released.receipt.gas_used);
    let validator_share = released.fee - released.fee * 3 / 10;
    assert_eq!(chain.balance(&bob), bob_before + 20 * REESK - REESK / 10);
    assert_eq!(
        chain.balance(&treasury),
        treasury_before + REESK / 10 + validator_share
    );
    assert_eq!(chain.balance(&escrow), 80 * REESK);

    let trade = query_json(&chain, &escrow, r#"{"trade":{"trade_id":1}}"#);
    assert_eq!(trade["status"], serde_json::json!("released"));
    let stats = query_json(&chain, &escrow, r#"{"stats":{}}"#);
    assert_eq!(stats["total_custody"], serde_json::json!((80 * REESK).to_string()));
    assert_eq!(
        stats["total_fees_collected"],
        serde_json::json!((REESK / 10).to_string())
    );
}
