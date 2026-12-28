//! Fábrica y registro de tokens de RSC Chain.
//!
//! Crea en una sola transacción un `rsc-token` (fungible), una colección
//! `rsc-nft` o un `rsc-rwa-token` (regulado) y lo anota en un registro
//! consultable (por dirección, símbolo o creador) para que wallets y
//! exploradores listen los activos tokenizados. El símbolo es único dentro de
//! la fábrica sin distinguir mayúsculas. El contrato es inmutable: los
//! `code_id` y la tarifa quedan fijos al desplegarlo.

pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

use cosmwasm_std::{
    entry_point, Binary, Deps, DepsMut, Env, MessageInfo, Reply, Response, StdResult,
};

use crate::error::FactoryError;
use crate::msg::{ExecuteMsg, InstantiateMsg, QueryMsg};

#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, FactoryError> {
    contract::instantiate(deps, env, info, msg)
}

#[entry_point]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, FactoryError> {
    contract::execute(deps, env, info, msg)
}

#[entry_point]
pub fn reply(deps: DepsMut, env: Env, msg: Reply) -> Result<Response, FactoryError> {
    contract::reply(deps, env, msg)
}

#[entry_point]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> StdResult<Binary> {
    contract::query(deps, env, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{NATIVE_DENOM, REPLY_CREATE};
    use crate::msg::{ConfigResponse, InitialBalance, TokenKind, TokenMetadata, TokensResponse};
    use crate::state::TokenRecord;
    use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env};
    use cosmwasm_std::testing::{MockApi, MockQuerier, MockStorage};
    use cosmwasm_std::{
        from_json, Addr, BankMsg, Coin, CosmosMsg, MsgResponse, OwnedDeps, SubMsgResponse,
        SubMsgResult, Uint128, WasmMsg,
    };
    use serde_json::{json, Value};

    type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;

    const FEE: u128 = 5_000;

    struct Ctx {
        deps: Deps,
        alice: Addr,
        bob: Addr,
        treasury: Addr,
    }

    fn setup(fee: u128) -> Ctx {
        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let bob = deps.api.addr_make("bob");
        let treasury = deps.api.addr_make("treasury");
        let msg = InstantiateMsg {
            token_code_id: 7,
            nft_code_id: Some(8),
            rwa_code_id: Some(9),
            creation_fee: Uint128::new(fee),
            treasury: Some(treasury.to_string()),
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), msg).unwrap();
        Ctx {
            deps,
            alice,
            bob,
            treasury,
        }
    }

    fn create(symbol: &str, holder: &Addr, metadata: TokenMetadata) -> ExecuteMsg {
        ExecuteMsg::CreateToken {
            name: "Casa Centro".into(),
            symbol: symbol.into(),
            decimals: 0,
            initial_balances: vec![InitialBalance {
                address: holder.to_string(),
                amount: Uint128::new(1_000),
            }],
            mint: None,
            metadata,
        }
    }

    fn proto_address(address: &str) -> Vec<u8> {
        let mut out = vec![0x0a, address.len() as u8];
        out.extend_from_slice(address.as_bytes());
        out
    }

    impl Ctx {
        fn fee(&self) -> Vec<Coin> {
            vec![Coin::new(FEE, NATIVE_DENOM)]
        }

        fn run(&mut self, who: &Addr, funds: &[Coin], msg: ExecuteMsg) -> Result<Response, FactoryError> {
            execute(self.deps.as_mut(), mock_env(), message_info(who, funds), msg)
        }

        /// Ejecuta `create_token` y simula la respuesta de la VM con `token` como dirección nueva.
        fn create_and_reply(&mut self, who: &Addr, symbol: &str, token: &Addr) -> Response {
            self.run_and_reply(who, create(symbol, who, TokenMetadata::default()), token)
        }

        fn run_and_reply(&mut self, who: &Addr, msg: ExecuteMsg, token: &Addr) -> Response {
            let funds = self.fee();
            let response = self.run(who, &funds, msg).unwrap();
            let submsg = response.messages[0].clone();
            #[allow(deprecated)]
            let result = SubMsgResult::Ok(SubMsgResponse {
                events: Vec::new(),
                data: None,
                msg_responses: vec![MsgResponse {
                    type_url: "/cosmwasm.wasm.v1.MsgInstantiateContractResponse".into(),
                    value: proto_address(token.as_str()).into(),
                }],
            });
            reply(
                self.deps.as_mut(),
                mock_env(),
                Reply {
                    id: submsg.id,
                    payload: submsg.payload,
                    gas_used: 0,
                    result,
                },
            )
            .unwrap()
        }

        fn q<T: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> T {
            from_json(query(self.deps.as_ref(), mock_env(), msg).unwrap()).unwrap()
        }
    }

    #[test]
    fn create_token_instantiates_rsc_token_and_forwards_the_fee() {
        let mut c = setup(FEE);
        let (alice, treasury) = (c.alice.clone(), c.treasury.clone());
        let funds = c.fee();
        let response = c
            .run(&alice, &funds, create("CASA1", &alice, TokenMetadata::default()))
            .unwrap();
        assert_eq!(response.messages.len(), 2);
        assert_eq!(response.messages[0].id, REPLY_CREATE);
        let CosmosMsg::Wasm(WasmMsg::Instantiate {
            admin,
            code_id,
            msg,
            funds,
            label,
        }) = &response.messages[0].msg
        else {
            panic!("expected instantiate");
        };
        assert_eq!((admin, *code_id, funds.len()), (&None, 7, 0));
        assert_eq!(label, "rsc-token:CASA1");
        let init: Value = from_json(msg).unwrap();
        assert_eq!(
            init,
            json!({
                "name": "Casa Centro", "symbol": "CASA1", "decimals": 0,
                "initial_balances": [{ "address": alice.to_string(), "amount": "1000" }],
                "mint": null
            })
        );
        assert_eq!(
            response.messages[1].msg,
            CosmosMsg::Bank(BankMsg::Send {
                to_address: treasury.to_string(),
                amount: vec![Coin::new(FEE, NATIVE_DENOM)],
            })
        );
    }

    #[test]
    fn the_fee_must_be_exact() {
        let mut c = setup(FEE);
        let alice = c.alice.clone();
        let wrong = FactoryError::WrongFee(FEE.to_string());
        for funds in [
            vec![],
            vec![Coin::new(FEE - 1, NATIVE_DENOM)],
            vec![Coin::new(FEE, "uatom")],
            vec![Coin::new(FEE, NATIVE_DENOM), Coin::new(1u128, "x")],
        ] {
            let msg = create("CASA1", &alice, TokenMetadata::default());
            assert_eq!(c.run(&alice, &funds, msg).unwrap_err(), wrong);
        }

        let mut free = setup(0);
        let response = free
            .run(&alice, &[], create("FREE", &alice, TokenMetadata::default()))
            .unwrap();
        assert_eq!(response.messages.len(), 1);
        let paid = free.run(
            &alice,
            &[Coin::new(1u128, NATIVE_DENOM)],
            create("FREE", &alice, TokenMetadata::default()),
        );
        assert_eq!(paid.unwrap_err(), FactoryError::WrongFee("0".into()));
    }

    #[test]
    fn a_fee_without_treasury_is_rejected() {
        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let msg = InstantiateMsg {
            token_code_id: 1,
            nft_code_id: None,
            rwa_code_id: None,
            creation_fee: Uint128::new(1),
            treasury: None,
        };
        let err = instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), msg);
        assert_eq!(err.unwrap_err(), FactoryError::TreasuryRequired);
    }

    #[test]
    fn reply_registers_the_token_and_queries_find_it() {
        let mut c = setup(FEE);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        let t1 = c.deps.api.addr_make("token1");
        let t2 = c.deps.api.addr_make("token2");
        let t3 = c.deps.api.addr_make("token3");
        c.create_and_reply(&alice, "CASA1", &t1);
        c.create_and_reply(&bob, "BOND-26", &t2);
        let registered = c.create_and_reply(&alice, "ART", &t3);
        assert!(registered
            .attributes
            .iter()
            .any(|a| a.key == "token_address" && a.value == t3.as_str()));

        let config: ConfigResponse = c.q(QueryMsg::Config {});
        assert_eq!(config.token_count, 3);

        let token: TokenRecord = c.q(QueryMsg::Token {
            address: t2.to_string(),
        });
        assert_eq!((token.id, token.symbol.as_str()), (2, "BOND-26"));
        assert_eq!(token.creator, bob);
        assert_eq!(token.created_height, mock_env().block.height);

        let by_symbol: TokenRecord = c.q(QueryMsg::TokenBySymbol {
            symbol: "casa1".into(),
        });
        assert_eq!(by_symbol.address, t1);

        let page: TokensResponse = c.q(QueryMsg::Tokens {
            start_after: Some(1),
            limit: Some(1),
        });
        assert_eq!(page.tokens.len(), 1);
        assert_eq!(page.tokens[0].address, t2);

        let mine: TokensResponse = c.q(QueryMsg::TokensByCreator {
            creator: alice.to_string(),
            start_after: None,
            limit: None,
        });
        let ids: Vec<u64> = mine.tokens.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 3]);
    }

    fn instantiate_of(response: &Response) -> (u64, String, Value) {
        let CosmosMsg::Wasm(WasmMsg::Instantiate {
            code_id, msg, label, ..
        }) = &response.messages[0].msg
        else {
            panic!("expected instantiate");
        };
        (*code_id, label.clone(), from_json(msg).unwrap())
    }

    #[test]
    fn collections_and_rwa_tokens_name_the_caller_as_issuer() {
        let mut c = setup(FEE);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        let funds = c.fee();
        let collection = ExecuteMsg::CreateCollection {
            name: "Obras Reeskova".into(),
            symbol: "ART".into(),
            metadata: TokenMetadata::default(),
        };
        let response = c.run(&alice, &funds, collection.clone()).unwrap();
        let (code_id, label, init) = instantiate_of(&response);
        assert_eq!((code_id, label.as_str()), (8, "rsc-nft:ART"));
        assert_eq!(
            init,
            json!({ "name": "Obras Reeskova", "symbol": "ART", "minter": alice.to_string() })
        );

        let rwa = ExecuteMsg::CreateRwaToken {
            name: "Bono Rural 2027".into(),
            symbol: "BONO27".into(),
            decimals: 2,
            initial_balances: vec![InitialBalance {
                address: bob.to_string(),
                amount: Uint128::new(500),
            }],
            cap: Some(Uint128::new(10_000)),
            metadata: TokenMetadata::default(),
        };
        let response = c.run(&alice, &funds, rwa.clone()).unwrap();
        let (code_id, label, init) = instantiate_of(&response);
        assert_eq!((code_id, label.as_str()), (9, "rsc-rwa:BONO27"));
        assert_eq!(init["issuer"], json!(alice.to_string()));
        assert_eq!(init["cap"], json!("10000"));

        let t1 = c.deps.api.addr_make("nft1");
        c.run_and_reply(&alice, collection, &t1);
        let t2 = c.deps.api.addr_make("rwa1");
        c.run_and_reply(&alice, rwa, &t2);
        let art: TokenRecord = c.q(QueryMsg::TokenBySymbol { symbol: "art".into() });
        assert_eq!((art.kind, art.decimals), (TokenKind::Nft, 0));
        let bono: TokenRecord = c.q(QueryMsg::Token { address: t2.to_string() });
        assert_eq!((bono.kind, bono.decimals), (TokenKind::Rwa, 2));
    }

    #[test]
    fn disabled_kinds_are_rejected() {
        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let msg = InstantiateMsg {
            token_code_id: 1,
            nft_code_id: None,
            rwa_code_id: None,
            creation_fee: Uint128::zero(),
            treasury: None,
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), msg).unwrap();
        let collection = ExecuteMsg::CreateCollection {
            name: "Obras".into(),
            symbol: "ART".into(),
            metadata: TokenMetadata::default(),
        };
        let err = execute(deps.as_mut(), mock_env(), message_info(&alice, &[]), collection);
        assert_eq!(err.unwrap_err(), FactoryError::KindDisabled("nft"));
    }

    #[test]
    fn symbols_are_unique_ignoring_case() {
        let mut c = setup(FEE);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        let t1 = c.deps.api.addr_make("token1");
        c.create_and_reply(&alice, "CASA1", &t1);
        let funds = c.fee();
        let err = c
            .run(&bob, &funds, create("casa1", &bob, TokenMetadata::default()))
            .unwrap_err();
        assert_eq!(err, FactoryError::SymbolTaken("casa1".into()));
        let err = c
            .run(&bob, &funds, create("no good", &bob, TokenMetadata::default()))
            .unwrap_err();
        assert_eq!(err, FactoryError::InvalidSymbol);
    }

    #[test]
    fn metadata_is_validated() {
        let mut c = setup(0);
        let alice = c.alice.clone();
        let cases = [
            (
                TokenMetadata {
                    description: Some("x".repeat(501)),
                    ..Default::default()
                },
                "description",
            ),
            (
                TokenMetadata {
                    logo_uri: Some("https://a b".into()),
                    ..Default::default()
                },
                "uri",
            ),
            (
                TokenMetadata {
                    document_sha256: Some("AB".repeat(32)),
                    ..Default::default()
                },
                "document_sha256",
            ),
        ];
        for (meta, field) in cases {
            let err = c.run(&alice, &[], create("CASA1", &alice, meta)).unwrap_err();
            assert_eq!(err, FactoryError::InvalidMetadata(field));
        }
        let ok = TokenMetadata {
            description: Some("Departamento 3B, Rua Augusta 100".into()),
            logo_uri: Some("https://example.com/casa.png".into()),
            document_uri: Some("ipfs://bafy".into()),
            document_sha256: Some("ab".repeat(32)),
        };
        c.run(&alice, &[], create("CASA1", &alice, ok)).unwrap();
    }

    #[test]
    fn unknown_reply_ids_and_fields_are_rejected() {
        let mut c = setup(0);
        #[allow(deprecated)]
        let result = SubMsgResult::Ok(SubMsgResponse {
            events: Vec::new(),
            data: None,
            msg_responses: Vec::new(),
        });
        let err = reply(
            c.deps.as_mut(),
            mock_env(),
            Reply {
                id: 99,
                payload: Binary::default(),
                gas_used: 0,
                result,
            },
        );
        assert_eq!(err.unwrap_err(), FactoryError::UnknownReply(99));
        let raw = br#"{"create_token":{"name":"x","symbol":"ABC","decimals":0,"initial_balances":[],"mint":null,"extra":1}}"#;
        assert!(from_json::<ExecuteMsg>(raw).is_err());
    }
}
