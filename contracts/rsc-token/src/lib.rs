//! Token fungible para RSC Chain (interfaz compatible con CW20).
//!
//! Plantilla lista para desplegar: transferencias, quema, permisos (allowance)
//! y emisión opcional con tope. El contrato es inmutable y no admite fondos
//! nativos, así que no puede retener `areesk` por error.

pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

use cosmwasm_std::{entry_point, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult};

use crate::error::TokenError;
use crate::msg::{ExecuteMsg, InstantiateMsg, QueryMsg};

#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, TokenError> {
    contract::instantiate(deps, env, info, msg)
}

#[entry_point]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, TokenError> {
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
        AllowanceResponse, BalanceResponse, InitialBalance, MinterInit, MinterResponse,
        TokenInfoResponse,
    };
    use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env};
    use cosmwasm_std::testing::{MockApi, MockQuerier, MockStorage};
    use cosmwasm_std::{from_json, Addr, Coin, OwnedDeps, Uint128};

    type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;

    struct Ctx {
        deps: Deps,
        alice: Addr,
        bob: Addr,
        carol: Addr,
    }

    fn setup(mint: Option<(&str, Option<u128>)>, supply: u128) -> Ctx {
        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let bob = deps.api.addr_make("bob");
        let carol = deps.api.addr_make("carol");
        let mint = mint.map(|(who, cap)| MinterInit {
            minter: deps.api.addr_make(who).to_string(),
            cap: cap.map(Uint128::new),
        });
        let msg = InstantiateMsg {
            name: "Rock Token".into(),
            symbol: "ROCK".into(),
            decimals: 6,
            initial_balances: vec![InitialBalance {
                address: alice.to_string(),
                amount: Uint128::new(supply),
            }],
            mint,
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), msg).unwrap();
        Ctx {
            deps,
            alice,
            bob,
            carol,
        }
    }

    impl Ctx {
        fn run(&mut self, who: &Addr, msg: ExecuteMsg) -> Result<Response, TokenError> {
            execute(self.deps.as_mut(), mock_env(), message_info(who, &[]), msg)
        }
        fn bal(&self, who: &Addr) -> u128 {
            let bin = query(
                self.deps.as_ref(),
                mock_env(),
                QueryMsg::Balance {
                    address: who.to_string(),
                },
            )
            .unwrap();
            from_json::<BalanceResponse>(bin).unwrap().balance.u128()
        }
        fn supply(&self) -> u128 {
            let bin = query(self.deps.as_ref(), mock_env(), QueryMsg::TokenInfo {}).unwrap();
            from_json::<TokenInfoResponse>(bin)
                .unwrap()
                .total_supply
                .u128()
        }
        fn allowance(&self, owner: &Addr, spender: &Addr) -> u128 {
            let bin = query(
                self.deps.as_ref(),
                mock_env(),
                QueryMsg::Allowance {
                    owner: owner.to_string(),
                    spender: spender.to_string(),
                },
            )
            .unwrap();
            from_json::<AllowanceResponse>(bin).unwrap().allowance.u128()
        }
    }

    fn transfer(to: &Addr, amount: u128) -> ExecuteMsg {
        ExecuteMsg::Transfer {
            recipient: to.to_string(),
            amount: Uint128::new(amount),
        }
    }

    #[test]
    fn transfers_conserve_supply_and_reject_overdraft() {
        let mut c = setup(None, 1_000);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        c.run(&alice, transfer(&bob, 400)).unwrap();
        assert_eq!((c.bal(&alice), c.bal(&bob), c.supply()), (600, 400, 1_000));
        assert_eq!(
            c.run(&bob, transfer(&alice, 401)),
            Err(TokenError::InsufficientBalance)
        );
        assert_eq!(c.run(&bob, transfer(&alice, 0)), Err(TokenError::ZeroAmount));
        // Transferirse a uno mismo no crea ni destruye valor.
        c.run(&alice, transfer(&alice, 600)).unwrap();
        assert_eq!(c.bal(&alice), 600);
        assert_eq!(c.supply(), 1_000);
    }

    #[test]
    fn allowance_flow_is_exact() {
        let mut c = setup(None, 1_000);
        let (alice, bob, carol) = (c.alice.clone(), c.bob.clone(), c.carol.clone());
        let pull = |amount| ExecuteMsg::TransferFrom {
            owner: alice.to_string(),
            recipient: carol.to_string(),
            amount: Uint128::new(amount),
        };
        assert_eq!(c.run(&bob, pull(1)), Err(TokenError::InsufficientAllowance));
        c.run(
            &alice,
            ExecuteMsg::IncreaseAllowance {
                spender: bob.to_string(),
                amount: Uint128::new(300),
            },
        )
        .unwrap();
        c.run(&bob, pull(200)).unwrap();
        assert_eq!(c.allowance(&alice, &bob), 100);
        assert_eq!(c.run(&bob, pull(101)), Err(TokenError::InsufficientAllowance));
        c.run(
            &alice,
            ExecuteMsg::DecreaseAllowance {
                spender: bob.to_string(),
                amount: Uint128::new(1_000),
            },
        )
        .unwrap();
        assert_eq!(c.allowance(&alice, &bob), 0);
        assert_eq!((c.bal(&alice), c.bal(&carol), c.supply()), (800, 200, 1_000));
    }

    #[test]
    fn burn_reduces_supply() {
        let mut c = setup(None, 1_000);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        c.run(&alice, ExecuteMsg::Burn { amount: Uint128::new(250) })
            .unwrap();
        assert_eq!((c.bal(&alice), c.supply()), (750, 750));
        assert_eq!(
            c.run(&bob, ExecuteMsg::Burn { amount: Uint128::new(1) }),
            Err(TokenError::InsufficientBalance)
        );
        c.run(
            &alice,
            ExecuteMsg::IncreaseAllowance {
                spender: bob.to_string(),
                amount: Uint128::new(50),
            },
        )
        .unwrap();
        c.run(
            &bob,
            ExecuteMsg::BurnFrom {
                owner: alice.to_string(),
                amount: Uint128::new(50),
            },
        )
        .unwrap();
        assert_eq!((c.bal(&alice), c.supply()), (700, 700));
    }

    #[test]
    fn fixed_supply_cannot_be_minted() {
        let mut c = setup(None, 1_000);
        let alice = c.alice.clone();
        let mint = ExecuteMsg::Mint {
            recipient: alice.to_string(),
            amount: Uint128::new(1),
        };
        assert_eq!(c.run(&alice, mint), Err(TokenError::MintDisabled));
    }

    #[test]
    fn only_the_minter_mints_and_never_beyond_the_cap() {
        let mut c = setup(Some(("alice", Some(1_500))), 1_000);
        let (alice, bob) = (c.alice.clone(), c.bob.clone());
        let mint = |amount| ExecuteMsg::Mint {
            recipient: bob.to_string(),
            amount: Uint128::new(amount),
        };
        assert_eq!(c.run(&bob, mint(1)), Err(TokenError::Unauthorized));
        c.run(&alice, mint(500)).unwrap();
        assert_eq!((c.bal(&bob), c.supply()), (500, 1_500));
        assert_eq!(c.run(&alice, mint(1)), Err(TokenError::CapExceeded));
        let bin = query(c.deps.as_ref(), mock_env(), QueryMsg::Minter {}).unwrap();
        let minter: MinterResponse = from_json(bin).unwrap();
        assert_eq!(minter.minter, Some(alice.to_string()));
        assert_eq!(minter.cap, Some(Uint128::new(1_500)));
    }

    #[test]
    fn supply_overflow_is_rejected() {
        let mut c = setup(Some(("alice", None)), u128::MAX);
        let alice = c.alice.clone();
        let mint = ExecuteMsg::Mint {
            recipient: alice.to_string(),
            amount: Uint128::new(1),
        };
        assert_eq!(c.run(&alice, mint), Err(TokenError::Overflow));
    }

    #[test]
    fn instantiate_validates_input() {
        let mut deps = mock_dependencies();
        let alice = deps.api.addr_make("alice");
        let entry = |address: &Addr, amount: u128| InitialBalance {
            address: address.to_string(),
            amount: Uint128::new(amount),
        };
        let base = || InstantiateMsg {
            name: "Rock Token".into(),
            symbol: "ROCK".into(),
            decimals: 6,
            initial_balances: vec![entry(&alice, 10)],
            mint: None,
        };
        let go = |deps: &mut Deps, msg: InstantiateMsg| {
            instantiate(deps.as_mut(), mock_env(), message_info(&alice, &[]), msg)
        };

        let mut bad = base();
        bad.name = "ab".into();
        assert_eq!(go(&mut deps, bad).unwrap_err(), TokenError::InvalidName);
        let mut bad = base();
        bad.symbol = "no good".into();
        assert_eq!(go(&mut deps, bad).unwrap_err(), TokenError::InvalidSymbol);
        let mut bad = base();
        bad.decimals = 19;
        assert_eq!(go(&mut deps, bad).unwrap_err(), TokenError::InvalidDecimals);
        let mut bad = base();
        bad.initial_balances = vec![entry(&alice, 1), entry(&alice, 2)];
        assert!(matches!(
            go(&mut deps, bad).unwrap_err(),
            TokenError::DuplicateInitialBalance(_)
        ));
        let mut bad = base();
        bad.initial_balances = vec![entry(&alice, 0)];
        assert_eq!(go(&mut deps, bad).unwrap_err(), TokenError::ZeroAmount);
        let mut bad = base();
        bad.mint = Some(MinterInit {
            minter: alice.to_string(),
            cap: Some(Uint128::new(5)),
        });
        assert_eq!(go(&mut deps, bad).unwrap_err(), TokenError::CapExceeded);

        let funded = instantiate(
            deps.as_mut(),
            mock_env(),
            message_info(&alice, &[Coin::new(1u128, "areesk")]),
            base(),
        );
        assert_eq!(funded.unwrap_err(), TokenError::FundsNotAccepted);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let raw = br#"{"transfer":{"recipient":"x","amount":"1","extra":true}}"#;
        assert!(from_json::<ExecuteMsg>(raw).is_err());
    }
}
