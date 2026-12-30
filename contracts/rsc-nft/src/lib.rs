//! Colección de piezas únicas para RSC Chain (interfaz compatible con CW721).
//!
//! Sirve para tokenizar activos que no se dividen: un inmueble, un
//! certificado, una obra. Cada pieza tiene un `token_id`, un dueño, un URI y un
//! hash opcional del documento que la respalda. Solo el `minter` emite piezas
//! y puede cerrar la colección para siempre. El contrato es inmutable y no
//! acepta fondos nativos. Las aprobaciones no vencen: se borran al transferir.

pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

use cosmwasm_std::{entry_point, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult};

use crate::error::NftError;
use crate::msg::{ExecuteMsg, InstantiateMsg, QueryMsg};

#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, NftError> {
    contract::instantiate(deps, env, info, msg)
}

#[entry_point]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, NftError> {
    contract::execute(deps, env, info, msg)
}

#[entry_point]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> StdResult<Binary> {
    contract::query(deps, env, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{
        MinterResponse, NftExtension, NumTokensResponse, OperatorResponse, OwnerOfResponse,
        TokensResponse,
    };
    use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env};
    use cosmwasm_std::testing::{MockApi, MockQuerier, MockStorage};
    use cosmwasm_std::{from_json, Addr, Coin, CosmosMsg, OwnedDeps, WasmMsg};

    type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;

    struct Ctx {
        deps: Deps,
        minter: Addr,
        alice: Addr,
        bob: Addr,
        carol: Addr,
    }

    fn setup() -> Ctx {
        let mut deps = mock_dependencies();
        let minter = deps.api.addr_make("minter");
        let alice = deps.api.addr_make("alice");
        let bob = deps.api.addr_make("bob");
        let carol = deps.api.addr_make("carol");
        let msg = InstantiateMsg {
            name: "Obras Reeskova".into(),
            symbol: "ART".into(),
            minter: minter.to_string(),
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&minter, &[]), msg).unwrap();
        let mut c = Ctx {
            deps,
            minter,
            alice,
            bob,
            carol,
        };
        let (minter, alice) = (c.minter.clone(), c.alice.clone());
        c.run(&minter, mint("casa-1", &alice)).unwrap();
        c
    }

    fn mint(id: &str, owner: &Addr) -> ExecuteMsg {
        ExecuteMsg::Mint {
            token_id: id.into(),
            owner: owner.to_string(),
            token_uri: Some("ipfs://bafy/casa.json".into()),
            extension: Some(NftExtension {
                description: Some("Departamento 3B".into()),
                image: None,
                document_sha256: Some("ab".repeat(32)),
            }),
        }
    }

    fn transfer(id: &str, to: &Addr) -> ExecuteMsg {
        ExecuteMsg::TransferNft {
            recipient: to.to_string(),
            token_id: id.into(),
        }
    }

    impl Ctx {
        fn run(&mut self, who: &Addr, msg: ExecuteMsg) -> Result<Response, NftError> {
            execute(self.deps.as_mut(), mock_env(), message_info(who, &[]), msg)
        }
        fn q<T: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> T {
            from_json(query(self.deps.as_ref(), mock_env(), msg).unwrap()).unwrap()
        }
        fn owner(&self, id: &str) -> Addr {
            let r: OwnerOfResponse = self.q(QueryMsg::OwnerOf { token_id: id.into() });
            Addr::unchecked(r.owner)
        }
        fn tokens(&self, owner: &Addr) -> Vec<String> {
            let r: TokensResponse = self.q(QueryMsg::Tokens {
                owner: owner.to_string(),
                start_after: None,
                limit: None,
            });
            r.tokens
        }
    }

    #[test]
    fn only_the_minter_mints_unique_ids() {
        let mut c = setup();
        let (minter, alice, bob) = (c.minter.clone(), c.alice.clone(), c.bob.clone());
        assert_eq!(c.run(&alice, mint("casa-2", &alice)), Err(NftError::Unauthorized));
        assert_eq!(
            c.run(&minter, mint("casa-1", &bob)),
            Err(NftError::AlreadyExists("casa-1".into()))
        );
        assert_eq!(c.run(&minter, mint("bad/id", &bob)), Err(NftError::InvalidTokenId));
        assert_eq!(c.run(&minter, mint("", &bob)), Err(NftError::InvalidTokenId));
        c.run(&minter, mint("casa-2", &bob)).unwrap();
        let n: NumTokensResponse = c.q(QueryMsg::NumTokens {});
        assert_eq!(n.count, 2);
        assert_eq!(c.owner("casa-1"), alice);
    }

    #[test]
    fn transfers_need_owner_approval_or_operator() {
        let mut c = setup();
        let (alice, bob, carol) = (c.alice.clone(), c.bob.clone(), c.carol.clone());
        assert_eq!(c.run(&bob, transfer("casa-1", &bob)), Err(NftError::Unauthorized));

        c.run(
            &alice,
            ExecuteMsg::Approve {
                spender: bob.to_string(),
                token_id: "casa-1".into(),
            },
        )
        .unwrap();
        c.run(&bob, transfer("casa-1", &carol)).unwrap();
        assert_eq!(c.owner("casa-1"), carol);
        assert_eq!(c.tokens(&alice), Vec::<String>::new());
        assert_eq!(c.tokens(&carol), vec!["casa-1".to_string()]);
        // La aprobación de Bob muere con la transferencia.
        assert_eq!(c.run(&bob, transfer("casa-1", &bob)), Err(NftError::Unauthorized));

        c.run(&carol, ExecuteMsg::ApproveAll { operator: alice.to_string() })
            .unwrap();
        let op: OperatorResponse = c.q(QueryMsg::Operator {
            owner: carol.to_string(),
            operator: alice.to_string(),
        });
        assert!(op.approved);
        c.run(&alice, transfer("casa-1", &bob)).unwrap();
        assert_eq!(c.owner("casa-1"), bob);
        // El operador de Carol no controla las piezas de Bob.
        assert_eq!(c.run(&alice, transfer("casa-1", &alice)), Err(NftError::Unauthorized));
    }

    #[test]
    fn revoke_and_revoke_all_take_effect() {
        let mut c = setup();
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        let approve = ExecuteMsg::Approve {
            spender: bob.to_string(),
            token_id: "casa-1".into(),
        };
        c.run(&alice, approve).unwrap();
        c.run(
            &alice,
            ExecuteMsg::Revoke {
                spender: bob.to_string(),
                token_id: "casa-1".into(),
            },
        )
        .unwrap();
        assert_eq!(c.run(&bob, transfer("casa-1", &bob)), Err(NftError::Unauthorized));
        c.run(&alice, ExecuteMsg::ApproveAll { operator: bob.to_string() })
            .unwrap();
        c.run(&alice, ExecuteMsg::RevokeAll { operator: bob.to_string() })
            .unwrap();
        assert_eq!(c.run(&bob, transfer("casa-1", &bob)), Err(NftError::Unauthorized));
        assert_eq!(
            c.run(&alice, ExecuteMsg::ApproveAll { operator: alice.to_string() }),
            Err(NftError::SelfApproval)
        );
    }

    #[test]
    fn send_nft_notifies_the_receiving_contract() {
        let mut c = setup();
        let alice = c.alice.clone();
        let market = c.deps.api.addr_make("market");
        let response = c
            .run(
                &alice,
                ExecuteMsg::SendNft {
                    contract: market.to_string(),
                    token_id: "casa-1".into(),
                    msg: Binary::from(b"{\"list\":{}}".to_vec()),
                },
            )
            .unwrap();
        assert_eq!(c.owner("casa-1"), market);
        let CosmosMsg::Wasm(WasmMsg::Execute { contract_addr, msg, .. }) = &response.messages[0].msg
        else {
            panic!("expected execute");
        };
        assert_eq!(contract_addr, market.as_str());
        let notice: serde_json::Value = from_json(msg).unwrap();
        assert_eq!(notice["receive_nft"]["sender"], alice.to_string());
        assert_eq!(notice["receive_nft"]["token_id"], "casa-1");
    }

    #[test]
    fn burn_and_closing_the_collection() {
        let mut c = setup();
        let (minter, alice, bob) = (c.minter.clone(), c.alice.clone(), c.bob.clone());
        assert_eq!(
            c.run(&bob, ExecuteMsg::Burn { token_id: "casa-1".into() }),
            Err(NftError::Unauthorized)
        );
        c.run(&alice, ExecuteMsg::Burn { token_id: "casa-1".into() })
            .unwrap();
        assert!(query(
            c.deps.as_ref(),
            mock_env(),
            QueryMsg::OwnerOf { token_id: "casa-1".into() }
        )
        .is_err());
        assert_eq!(c.tokens(&alice), Vec::<String>::new());

        assert_eq!(c.run(&alice, ExecuteMsg::RenounceMinter {}), Err(NftError::Unauthorized));
        c.run(&minter, ExecuteMsg::RenounceMinter {}).unwrap();
        let m: MinterResponse = c.q(QueryMsg::Minter {});
        assert_eq!(m.minter, None);
        assert_eq!(c.run(&minter, mint("casa-9", &bob)), Err(NftError::MintClosed));
    }

    #[test]
    fn pagination_and_input_hygiene() {
        let mut c = setup();
        let (minter, alice) = (c.minter.clone(), c.alice.clone());
        for id in ["casa-2", "casa-3", "casa-4"] {
            c.run(&minter, mint(id, &alice)).unwrap();
        }
        let page: TokensResponse = c.q(QueryMsg::AllTokens {
            start_after: Some("casa-2".into()),
            limit: Some(2),
        });
        assert_eq!(page.tokens, vec!["casa-3".to_string(), "casa-4".to_string()]);

        let mut bad = mint("casa-5", &alice);
        if let ExecuteMsg::Mint { extension, .. } = &mut bad {
            extension.as_mut().unwrap().document_sha256 = Some("XYZ".into());
        }
        assert_eq!(c.run(&minter, bad), Err(NftError::InvalidMetadata("document_sha256")));
        let paid = execute(
            c.deps.as_mut(),
            mock_env(),
            message_info(&alice, &[Coin::new(1u128, "areesk")]),
            transfer("casa-2", &alice),
        );
        assert_eq!(paid.unwrap_err(), NftError::FundsNotAccepted);
        let contract = mock_env().contract.address;
        assert_eq!(c.run(&alice, transfer("casa-2", &contract)), Err(NftError::SelfRecipient));
        let raw = br#"{"transfer_nft":{"recipient":"x","token_id":"1","extra":1}}"#;
        assert!(from_json::<ExecuteMsg>(raw).is_err());
    }
}
