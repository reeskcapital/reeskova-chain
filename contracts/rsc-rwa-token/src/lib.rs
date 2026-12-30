//! Token regulado para activos reales (acciones, deuda, inmuebles fraccionados).
//!
//! Interfaz de lectura y transferencia compatible con CW20, más controles que
//! la regulación suele exigir al emisor:
//!
//! - Solo cuentas habilitadas (KYC) envían y reciben. El emisor las habilita.
//! - El emisor congela cuentas y fuerza transferencias con un motivo que
//!   queda en el evento, para auditoría.
//! - El emisor pausa todas las transferencias voluntarias.
//! - Emisión con tope opcional; el cambio de emisor es en dos pasos.
//!
//! El contrato es inmutable y no acepta fondos nativos.

pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

use cosmwasm_std::{entry_point, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult};

use crate::error::RwaError;
use crate::msg::{ExecuteMsg, InstantiateMsg, QueryMsg};

#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, RwaError> {
    contract::instantiate(deps, env, info, msg)
}

#[entry_point]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, RwaError> {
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
        BalanceResponse, CanTransferResponse, ComplianceResponse, ConfigResponse, InitialBalance,
        TokenInfoResponse,
    };
    use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env};
    use cosmwasm_std::testing::{MockApi, MockQuerier, MockStorage};
    use cosmwasm_std::{from_json, Addr, Coin, OwnedDeps, Uint128};

    type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;

    struct Ctx {
        deps: Deps,
        issuer: Addr,
        alice: Addr,
        bob: Addr,
        mallory: Addr,
    }

    fn setup(cap: Option<u128>) -> Ctx {
        let mut deps = mock_dependencies();
        let issuer = deps.api.addr_make("issuer");
        let alice = deps.api.addr_make("alice");
        let bob = deps.api.addr_make("bob");
        let mallory = deps.api.addr_make("mallory");
        let msg = InstantiateMsg {
            name: "Bono Rural 2027".into(),
            symbol: "BONO27".into(),
            decimals: 2,
            issuer: issuer.to_string(),
            initial_balances: vec![InitialBalance {
                address: alice.to_string(),
                amount: Uint128::new(1_000),
            }],
            cap: cap.map(Uint128::new),
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&issuer, &[]), msg).unwrap();
        Ctx {
            deps,
            issuer,
            alice,
            bob,
            mallory,
        }
    }

    fn transfer(to: &Addr, amount: u128) -> ExecuteMsg {
        ExecuteMsg::Transfer {
            recipient: to.to_string(),
            amount: Uint128::new(amount),
        }
    }

    fn whitelist(who: &[&Addr], allowed: bool) -> ExecuteMsg {
        ExecuteMsg::SetWhitelist {
            addresses: who.iter().map(|a| a.to_string()).collect(),
            allowed,
        }
    }

    impl Ctx {
        fn run(&mut self, who: &Addr, msg: ExecuteMsg) -> Result<Response, RwaError> {
            execute(self.deps.as_mut(), mock_env(), message_info(who, &[]), msg)
        }
        fn q<T: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> T {
            from_json(query(self.deps.as_ref(), mock_env(), msg).unwrap()).unwrap()
        }
        fn bal(&self, who: &Addr) -> u128 {
            let r: BalanceResponse = self.q(QueryMsg::Balance {
                address: who.to_string(),
            });
            r.balance.u128()
        }
        fn supply(&self) -> u128 {
            let r: TokenInfoResponse = self.q(QueryMsg::TokenInfo {});
            r.total_supply.u128()
        }
    }

    #[test]
    fn only_whitelisted_accounts_send_and_receive() {
        let mut c = setup(None);
        let (issuer, alice, bob) = (c.issuer.clone(), c.alice.clone(), c.bob.clone());
        assert_eq!(
            c.run(&alice, transfer(&bob, 10)),
            Err(RwaError::NotWhitelisted(bob.to_string()))
        );
        let check: CanTransferResponse = c.q(QueryMsg::CanTransfer {
            from: alice.to_string(),
            recipient: bob.to_string(),
            amount: Uint128::new(10),
        });
        assert!(!check.allowed);
        assert!(check.reason.unwrap().contains("not whitelisted"));

        assert_eq!(c.run(&alice, whitelist(&[&bob], true)), Err(RwaError::Unauthorized));
        c.run(&issuer, whitelist(&[&bob], true)).unwrap();
        c.run(&alice, transfer(&bob, 10)).unwrap();
        assert_eq!((c.bal(&alice), c.bal(&bob)), (990, 10));

        // Quien sale de la lista ya no puede mover lo que tiene.
        c.run(&issuer, whitelist(&[&bob], false)).unwrap();
        assert_eq!(
            c.run(&bob, transfer(&alice, 1)),
            Err(RwaError::NotWhitelisted(bob.to_string()))
        );
    }

    #[test]
    fn frozen_accounts_cannot_move_but_force_transfer_can() {
        let mut c = setup(None);
        let (issuer, alice, bob) = (c.issuer.clone(), c.alice.clone(), c.bob.clone());
        c.run(&issuer, whitelist(&[&bob], true)).unwrap();
        let freeze = |reason: &str| ExecuteMsg::Freeze {
            address: alice.to_string(),
            reason: reason.into(),
        };
        assert_eq!(c.run(&issuer, freeze("  ")), Err(RwaError::InvalidReason(200)));
        assert_eq!(c.run(&bob, freeze("x")), Err(RwaError::Unauthorized));
        c.run(&issuer, freeze("orden judicial 123/2027")).unwrap();
        let state: ComplianceResponse = c.q(QueryMsg::Compliance {
            address: alice.to_string(),
        });
        assert_eq!((state.whitelisted, state.frozen), (true, true));
        assert_eq!(
            c.run(&alice, transfer(&bob, 1)),
            Err(RwaError::Frozen(alice.to_string()))
        );
        assert_eq!(
            c.run(&bob, transfer(&alice, 0)),
            Err(RwaError::ZeroAmount)
        );
        assert_eq!(
            c.run(&alice, ExecuteMsg::Burn { amount: Uint128::new(1) }),
            Err(RwaError::Frozen(alice.to_string()))
        );

        let force = ExecuteMsg::ForceTransfer {
            from: alice.to_string(),
            recipient: bob.to_string(),
            amount: Uint128::new(400),
            reason: "recuperacion de clave".into(),
        };
        assert_eq!(c.run(&bob, force.clone()), Err(RwaError::Unauthorized));
        let response = c.run(&issuer, force).unwrap();
        assert!(response
            .attributes
            .iter()
            .any(|a| a.key == "reason" && a.value == "recuperacion de clave"));
        assert_eq!((c.bal(&alice), c.bal(&bob), c.supply()), (600, 400, 1_000));

        c.run(&issuer, ExecuteMsg::Unfreeze { address: alice.to_string() })
            .unwrap();
        c.run(&alice, transfer(&bob, 100)).unwrap();
    }

    #[test]
    fn force_transfer_still_needs_an_eligible_recipient() {
        let mut c = setup(None);
        let (issuer, alice, mallory) = (c.issuer.clone(), c.alice.clone(), c.mallory.clone());
        let force = ExecuteMsg::ForceTransfer {
            from: alice.to_string(),
            recipient: mallory.to_string(),
            amount: Uint128::new(1),
            reason: "x".into(),
        };
        assert_eq!(
            c.run(&issuer, force),
            Err(RwaError::NotWhitelisted(mallory.to_string()))
        );
    }

    #[test]
    fn pause_stops_voluntary_moves_only() {
        let mut c = setup(None);
        let (issuer, alice, bob) = (c.issuer.clone(), c.alice.clone(), c.bob.clone());
        c.run(&issuer, whitelist(&[&bob], true)).unwrap();
        assert_eq!(c.run(&alice, ExecuteMsg::Pause {}), Err(RwaError::Unauthorized));
        c.run(&issuer, ExecuteMsg::Pause {}).unwrap();
        assert_eq!(c.run(&alice, transfer(&bob, 1)), Err(RwaError::Paused));
        c.run(
            &issuer,
            ExecuteMsg::ForceTransfer {
                from: alice.to_string(),
                recipient: bob.to_string(),
                amount: Uint128::new(5),
                reason: "liquidacion".into(),
            },
        )
        .unwrap();
        c.run(&issuer, ExecuteMsg::Unpause {}).unwrap();
        c.run(&alice, transfer(&bob, 1)).unwrap();
        assert_eq!(c.bal(&bob), 6);
    }

    #[test]
    fn transfer_from_respects_allowance_and_compliance() {
        let mut c = setup(None);
        let (issuer, alice, bob, mallory) =
            (c.issuer.clone(), c.alice.clone(), c.bob.clone(), c.mallory.clone());
        c.run(&issuer, whitelist(&[&bob], true)).unwrap();
        let pull = |to: &Addr, amount| ExecuteMsg::TransferFrom {
            owner: alice.to_string(),
            recipient: to.to_string(),
            amount: Uint128::new(amount),
        };
        assert_eq!(c.run(&mallory, pull(&bob, 1)), Err(RwaError::InsufficientAllowance));
        c.run(
            &alice,
            ExecuteMsg::IncreaseAllowance {
                spender: mallory.to_string(),
                amount: Uint128::new(50),
            },
        )
        .unwrap();
        assert_eq!(
            c.run(&mallory, pull(&mallory, 10)),
            Err(RwaError::NotWhitelisted(mallory.to_string()))
        );
        c.run(&mallory, pull(&bob, 50)).unwrap();
        assert_eq!(c.run(&mallory, pull(&bob, 1)), Err(RwaError::InsufficientAllowance));
        assert_eq!(c.bal(&bob), 50);
    }

    #[test]
    fn mint_respects_issuer_cap_and_whitelist() {
        let mut c = setup(Some(1_500));
        let (issuer, alice, bob) = (c.issuer.clone(), c.alice.clone(), c.bob.clone());
        let mint = |to: &Addr, amount| ExecuteMsg::Mint {
            recipient: to.to_string(),
            amount: Uint128::new(amount),
        };
        assert_eq!(c.run(&alice, mint(&alice, 1)), Err(RwaError::Unauthorized));
        assert_eq!(
            c.run(&issuer, mint(&bob, 1)),
            Err(RwaError::NotWhitelisted(bob.to_string()))
        );
        c.run(&issuer, mint(&alice, 500)).unwrap();
        assert_eq!(c.run(&issuer, mint(&alice, 1)), Err(RwaError::CapExceeded));
        assert_eq!(c.supply(), 1_500);
        c.run(&alice, ExecuteMsg::Burn { amount: Uint128::new(300) })
            .unwrap();
        assert_eq!((c.bal(&alice), c.supply()), (1_200, 1_200));
    }

    #[test]
    fn issuer_changes_in_two_steps() {
        let mut c = setup(None);
        let (issuer, alice, bob) = (c.issuer.clone(), c.alice.clone(), c.bob.clone());
        assert_eq!(c.run(&bob, ExecuteMsg::AcceptIssuer {}), Err(RwaError::NoPendingIssuer));
        c.run(&issuer, ExecuteMsg::ProposeIssuer { new_issuer: bob.to_string() })
            .unwrap();
        assert_eq!(c.run(&alice, ExecuteMsg::AcceptIssuer {}), Err(RwaError::NoPendingIssuer));
        // Hasta que acepta, el emisor sigue siendo el anterior.
        assert_eq!(c.run(&bob, ExecuteMsg::Pause {}), Err(RwaError::Unauthorized));
        c.run(&bob, ExecuteMsg::AcceptIssuer {}).unwrap();
        let cfg: ConfigResponse = c.q(QueryMsg::Config {});
        assert_eq!((cfg.issuer, cfg.pending_issuer), (bob.to_string(), None));
        assert_eq!(c.run(&issuer, ExecuteMsg::Pause {}), Err(RwaError::Unauthorized));
        let state: ComplianceResponse = c.q(QueryMsg::Compliance {
            address: bob.to_string(),
        });
        assert!(state.whitelisted);
    }

    #[test]
    fn input_hygiene() {
        let mut c = setup(None);
        let (issuer, alice) = (c.issuer.clone(), c.alice.clone());
        let paid = execute(
            c.deps.as_mut(),
            mock_env(),
            message_info(&alice, &[Coin::new(1u128, "areesk")]),
            transfer(&issuer, 1),
        );
        assert_eq!(paid.unwrap_err(), RwaError::FundsNotAccepted);
        let contract = mock_env().contract.address;
        assert_eq!(c.run(&alice, transfer(&contract, 1)), Err(RwaError::SelfRecipient));
        assert_eq!(c.run(&issuer, whitelist(&[], true)), Err(RwaError::InvalidBatch(50)));
        let raw = br#"{"transfer":{"recipient":"x","amount":"1","memo":"hi"}}"#;
        assert!(from_json::<ExecuteMsg>(raw).is_err());

        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let over_cap = InstantiateMsg {
            name: "Bono Rural 2027".into(),
            symbol: "BONO27".into(),
            decimals: 2,
            issuer: alice.to_string(),
            initial_balances: vec![InitialBalance {
                address: alice.to_string(),
                amount: Uint128::new(10),
            }],
            cap: Some(Uint128::new(9)),
        };
        let err = instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), over_cap);
        assert_eq!(err.unwrap_err(), RwaError::CapExceeded);
    }
}
