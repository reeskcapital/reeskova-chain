pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

use cosmwasm_std::{entry_point, Binary, Deps, DepsMut, Env, MessageInfo, Response, StdResult};

use crate::error::EscrowError;
use crate::msg::{ExecuteMsg, InstantiateMsg, QueryMsg};

#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, EscrowError> {
    contract::instantiate(deps, env, info, msg)
}

#[entry_point]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, EscrowError> {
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
        BuyAdsResponse, SellAdsResponse, StatsResponse, TradeRoleFilter, TradesResponse,
    };
    use crate::state::{
        load_buy_ad, load_sell_ad, load_trade, Trade, TradeStatus, TraderStats, AREESK_SCALE,
        NATIVE_DENOM,
    };
    use cosmwasm_std::testing::{
        message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage,
    };
    use cosmwasm_std::{from_json, Addr, BankMsg, Coin, CosmosMsg, OwnedDeps, Timestamp, Uint128};

    const FEE_REESK_TENTH: u128 = AREESK_SCALE / 10; // 0.1 REESK
    const ONE_REESK: u128 = AREESK_SCALE;

    fn hex_pk(byte: u8) -> String {
        format!("{:02x}", byte).repeat(32)
    }

    fn reesk(n: u128) -> Uint128 {
        Uint128::from(n * ONE_REESK)
    }

    fn coin_reesk(n: u128) -> Vec<Coin> {
        vec![Coin::new(n * ONE_REESK, NATIVE_DENOM)]
    }

    struct Harness {
        deps: OwnedDeps<MockStorage, MockApi, MockQuerier>,
        env: Env,
        admin: Addr,
        arbiter: Addr,
        treasury: Addr,
        seller: Addr,
        buyer: Addr,
        outsider: Addr,
        contract_balance: u128,
    }

    impl Harness {
        fn setup() -> Self {
            let mut deps = mock_dependencies();
            let mut env = mock_env();
            env.block.time = Timestamp::from_seconds(1_700_000_000);
            let admin = deps.api.addr_make("admin");
            let arbiter = deps.api.addr_make("arbiter");
            let treasury = deps.api.addr_make("treasury");
            let seller = deps.api.addr_make("seller");
            let buyer = deps.api.addr_make("buyer");
            let outsider = deps.api.addr_make("outsider");

            let msg = InstantiateMsg {
                admin: Some(admin.to_string()),
                arbiter: arbiter.to_string(),
                arbiter_enc_pubkey: hex_pk(0xa1),
                treasury: treasury.to_string(),
                fixed_fee: Uint128::from(FEE_REESK_TENTH),
                min_trade: reesk(1),
                max_trade: reesk(10_000),
                payment_window_secs: 1_800,
                dispute_after_secs: 900,
                max_open_trades_per_buyer: 3,
                max_open_ads_per_account: 4,
            };
            instantiate(deps.as_mut(), env.clone(), message_info(&admin, &[]), msg).unwrap();

            let h = Self {
                deps,
                env,
                admin,
                arbiter,
                treasury,
                seller,
                buyer,
                outsider,
                contract_balance: 0,
            };
            h.assert_invariants();
            h
        }

        fn exec(
            &mut self,
            sender: &Addr,
            funds: &[Coin],
            msg: ExecuteMsg,
        ) -> Result<Vec<(String, u128)>, EscrowError> {
            let incoming: u128 = funds
                .iter()
                .filter(|c| c.denom == NATIVE_DENOM)
                .map(|c| Uint128::try_from(c.amount).unwrap().u128())
                .sum();
            let res = execute(
                self.deps.as_mut(),
                self.env.clone(),
                message_info(sender, funds),
                msg,
            )?;
            self.contract_balance = self.contract_balance.checked_add(incoming).unwrap();
            let mut payouts = Vec::new();
            for sub in res.messages {
                if let CosmosMsg::Bank(BankMsg::Send { to_address, amount }) = sub.msg {
                    for c in amount {
                        assert_eq!(c.denom, NATIVE_DENOM);
                        let amt = Uint128::try_from(c.amount).unwrap().u128();
                        self.contract_balance = self.contract_balance.checked_sub(amt).unwrap();
                        payouts.push((to_address.clone(), amt));
                    }
                } else {
                    panic!("unexpected CosmosMsg");
                }
            }
            self.assert_invariants();
            Ok(payouts)
        }

        fn advance(&mut self, secs: u64) {
            self.env.block.time = self.env.block.time.plus_seconds(secs);
        }

        fn stats(&self) -> StatsResponse {
            from_json(query(self.deps.as_ref(), self.env.clone(), QueryMsg::Stats {}).unwrap())
                .unwrap()
        }

        fn trade(&self, id: u64) -> Trade {
            from_json(
                query(
                    self.deps.as_ref(),
                    self.env.clone(),
                    QueryMsg::Trade { trade_id: id },
                )
                .unwrap(),
            )
            .unwrap()
        }

        fn trader_stats(&self, who: &Addr) -> TraderStats {
            from_json(
                query(
                    self.deps.as_ref(),
                    self.env.clone(),
                    QueryMsg::TraderStats {
                        account: who.to_string(),
                    },
                )
                .unwrap(),
            )
            .unwrap()
        }

        /// Verifica invariantes contables tras cada transición exitosa.
        fn assert_invariants(&self) {
            let st = self.stats();
            let mut sum_ads = 0u128;
            let mut reserved_by_ad = std::collections::BTreeMap::<u64, u128>::new();

            for id in 1..=st.total_sell_ads {
                let ad = load_sell_ad(&self.deps.storage, id).unwrap().unwrap();
                if !ad.open {
                    assert_eq!(ad.available.u128(), 0, "closed sell ad must have 0 available");
                }
                sum_ads += ad.available.u128();
                reserved_by_ad.insert(id, 0);
            }
            for id in 1..=st.total_buy_ads {
                let ad = load_buy_ad(&self.deps.storage, id).unwrap().unwrap();
                if !ad.open {
                    assert_eq!(ad.wanted.u128(), 0, "closed buy ad must have 0 wanted");
                }
            }

            let mut sum_trades = 0u128;
            let mut open_count = 0u64;
            for id in 1..=st.total_trades {
                let tr = load_trade(&self.deps.storage, id).unwrap().unwrap();
                assert_ne!(tr.seller, tr.buyer);
                if tr.status.is_open() {
                    open_count += 1;
                    sum_trades += tr.amount.u128();
                    if tr.ad_kind == crate::state::AdKind::SellAd {
                        *reserved_by_ad.get_mut(&tr.ad_id).unwrap() += tr.amount.u128();
                    }
                } else {
                    assert!(tr.closed_at.is_some());
                }
            }

            for (ad_id, expected_reserved) in reserved_by_ad {
                let ad = load_sell_ad(&self.deps.storage, ad_id).unwrap().unwrap();
                assert_eq!(ad.reserved.u128(), expected_reserved, "ad.reserved mismatch");
            }

            assert_eq!(st.open_trades, open_count);
            assert_eq!(st.locked_in_ads.u128(), sum_ads);
            assert_eq!(st.locked_in_trades.u128(), sum_trades);
            assert_eq!(st.total_custody.u128(), sum_ads + sum_trades);
            assert_eq!(
                self.contract_balance,
                st.total_custody.u128(),
                "bank custody != tracked custody"
            );
        }
    }

    #[test]
    fn sell_ad_happy_path_charges_fixed_fee_and_updates_reputation() {
        let mut h = Harness::setup();
        let seller = h.seller.clone();
        let buyer = h.buyer.clone();
        let treasury = h.treasury.clone();

        h.exec(
            &seller,
            &coin_reesk(100),
            ExecuteMsg::CreateSellAd {
                seller_enc_pubkey: hex_pk(0x11),
                min_take: reesk(10),
                max_take: reesk(50),
                fiat_currency: "brl".into(),
                unit_price_minor: 502, // R$ 5,02
                payment_methods: vec!["BANK".into(), "ted".into()],
                terms: "Titular only".into(),
            },
        )
        .unwrap();

        let book: SellAdsResponse = from_json(
            query(
                h.deps.as_ref(),
                h.env.clone(),
                QueryMsg::SellAds {
                    fiat_currency: Some("BRL".into()),
                    payment_method: Some("bank".into()),
                    seller: None,
                    include_closed: None,
                    start_after: None,
                    limit: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(book.ads.len(), 1);
        assert_eq!(book.ads[0].ad.available, reesk(100));

        h.exec(
            &buyer,
            &[],
            ExecuteMsg::TakeSellAd {
                ad_id: 1,
                amount: reesk(20),
                payment_method: "bank".into(),
                buyer_enc_pubkey: hex_pk(0x22),
            },
        )
        .unwrap();

        let tr = h.trade(1);
        assert_eq!(tr.fiat_amount_minor, Uint128::from(20u128 * 502));
        assert_eq!(tr.status, TradeStatus::Funded);

        // Sin pago marcado, el vendedor no puede sacar el REESK de custodia.
        assert!(matches!(
            h.exec(&seller, &[], ExecuteMsg::Release { trade_id: 1 }),
            Err(EscrowError::InvalidTradeStatus)
        ));

        h.exec(
            &buyer,
            &[],
            ExecuteMsg::MarkPaid {
                trade_id: 1,
                payment_ref: Some("media:abcd1234".into()),
            },
        )
        .unwrap();

        // Un trade en `Paid` NO puede expirar aunque pase el deadline.
        h.advance(3_600);
        assert!(matches!(
            h.exec(&seller, &[], ExecuteMsg::Expire { trade_id: 1 }),
            Err(EscrowError::InvalidTradeStatus)
        ));

        let payouts = h
            .exec(&seller, &[], ExecuteMsg::Release { trade_id: 1 })
            .unwrap();
        assert_eq!(
            payouts,
            vec![
                (buyer.to_string(), 20 * ONE_REESK - FEE_REESK_TENTH),
                (treasury.to_string(), FEE_REESK_TENTH),
            ]
        );
        assert_eq!(h.trader_stats(&seller).completed_trades, 1);
        assert_eq!(h.trader_stats(&buyer).completed_trades, 1);
        assert_eq!(h.stats().total_fees_collected.u128(), FEE_REESK_TENTH);

        let recent: TradesResponse = from_json(
            query(
                h.deps.as_ref(),
                h.env.clone(),
                QueryMsg::RecentTrades { limit: Some(10) },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(recent.trades.len(), 1);
        assert_eq!(recent.trades[0].unit_price_minor, 502);
        assert_eq!(recent.trades[0].status, TradeStatus::Released);
    }

    #[test]
    fn expire_and_cancel_return_funds_to_ad_or_seller_when_ad_closed() {
        let mut h = Harness::setup();
        let seller = h.seller.clone();
        let buyer = h.buyer.clone();
        let outsider = h.outsider.clone();

        h.exec(
            &seller,
            &coin_reesk(30),
            ExecuteMsg::CreateSellAd {
                seller_enc_pubkey: hex_pk(0x11),
                min_take: reesk(5),
                max_take: reesk(20),
                fiat_currency: "USD".into(),
                unit_price_minor: 100,
                payment_methods: vec!["zelle".into()],
                terms: String::new(),
            },
        )
        .unwrap();

        // Trade 1: cancelado por el comprador -> vuelve a `available` del anuncio abierto.
        h.exec(
            &buyer,
            &[],
            ExecuteMsg::TakeSellAd {
                ad_id: 1,
                amount: reesk(10),
                payment_method: "zelle".into(),
                buyer_enc_pubkey: hex_pk(0x22),
            },
        )
        .unwrap();
        assert!(matches!(
            h.exec(&seller, &[], ExecuteMsg::CancelTrade { trade_id: 1 }),
            Err(EscrowError::Unauthorized)
        ));
        let payouts = h
            .exec(&buyer, &[], ExecuteMsg::CancelTrade { trade_id: 1 })
            .unwrap();
        assert!(payouts.is_empty());
        assert_eq!(load_sell_ad(&h.deps.storage, 1).unwrap().unwrap().available, reesk(30));

        // Trade 2: comprador toma 12 REESK, vendedor cierra el anuncio (recibe los 18 libres),
        // luego vence el plazo y cualquiera dispara `Expire` -> los 12 REESK van directo al vendedor.
        h.exec(
            &buyer,
            &[],
            ExecuteMsg::TakeSellAd {
                ad_id: 1,
                amount: reesk(12),
                payment_method: "zelle".into(),
                buyer_enc_pubkey: hex_pk(0x22),
            },
        )
        .unwrap();
        let close_payout = h
            .exec(&seller, &[], ExecuteMsg::CloseSellAd { ad_id: 1 })
            .unwrap();
        assert_eq!(close_payout, vec![(seller.to_string(), 18 * ONE_REESK)]);

        assert!(matches!(
            h.exec(&outsider, &[], ExecuteMsg::Expire { trade_id: 2 }),
            Err(EscrowError::NotExpiredYet)
        ));
        h.advance(1_801);
        let exp_payout = h
            .exec(&outsider, &[], ExecuteMsg::Expire { trade_id: 2 })
            .unwrap();
        assert_eq!(exp_payout, vec![(seller.to_string(), 12 * ONE_REESK)]);
        assert_eq!(h.trader_stats(&buyer).expired_as_buyer, 1);
        assert_eq!(h.contract_balance, 0);
    }

    #[test]
    fn buy_ad_flow_and_dispute_split_and_pause_safety() {
        let mut h = Harness::setup();
        let admin = h.admin.clone();
        let arbiter = h.arbiter.clone();
        let treasury = h.treasury.clone();
        let seller = h.seller.clone();
        let buyer = h.buyer.clone();

        h.exec(
            &buyer,
            &[],
            ExecuteMsg::CreateBuyAd {
                buyer_enc_pubkey: hex_pk(0x33),
                wanted: reesk(50),
                min_take: reesk(5),
                max_take: reesk(50),
                fiat_currency: "ARS".into(),
                unit_price_minor: 120_000,
                payment_methods: vec!["mp".into()],
                terms: "Mercado Pago inmediato".into(),
            },
        )
        .unwrap();

        let buy_ads: BuyAdsResponse = from_json(
            query(
                h.deps.as_ref(),
                h.env.clone(),
                QueryMsg::BuyAds {
                    fiat_currency: Some("ARS".into()),
                    payment_method: None,
                    buyer: None,
                    include_closed: None,
                    start_after: None,
                    limit: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(buy_ads.ads.len(), 1);

        // El vendedor toma el anuncio de compra adjuntando 10 REESK.
        h.exec(
            &seller,
            &coin_reesk(10),
            ExecuteMsg::TakeBuyAd {
                ad_id: 1,
                payment_method: "mp".into(),
                seller_enc_pubkey: hex_pk(0x44),
            },
        )
        .unwrap();

        // Admin pausa el contrato: nuevas entradas bloqueadas, pero salidas siguen operativas.
        h.exec(&admin, &[], ExecuteMsg::Pause {}).unwrap();
        assert!(matches!(
            h.exec(
                &seller,
                &coin_reesk(10),
                ExecuteMsg::TakeBuyAd {
                    ad_id: 1,
                    payment_method: "mp".into(),
                    seller_enc_pubkey: hex_pk(0x44),
                },
            ),
            Err(EscrowError::Paused)
        ));

        // Aun en pausa, el comprador puede marcar pagado, abrir disputa tras el cooldown y el árbitro resolver.
        h.exec(
            &buyer,
            &[],
            ExecuteMsg::MarkPaid {
                trade_id: 1,
                payment_ref: None,
            },
        )
        .unwrap();

        assert!(matches!(
            h.exec(
                &buyer,
                &[],
                ExecuteMsg::OpenDispute {
                    trade_id: 1,
                    reason: Some("no libera".into()),
                },
            ),
            Err(EscrowError::DisputeCooldownActive)
        ));
        h.advance(900);
        h.exec(
            &buyer,
            &[],
            ExecuteMsg::OpenDispute {
                trade_id: 1,
                reason: Some("no libera".into()),
            },
        )
        .unwrap();

        // 60% comprador (6 REESK brutos -> 5.9 REESK netos + 0.1 REESK fee), 40% vendedor (4 REESK sin fee).
        let payouts = h
            .exec(
                &arbiter,
                &[],
                ExecuteMsg::ResolveDispute {
                    trade_id: 1,
                    buyer_bps: 6_000,
                },
            )
            .unwrap();
        assert_eq!(
            payouts,
            vec![
                (seller.to_string(), 4 * ONE_REESK),
                (buyer.to_string(), 6 * ONE_REESK - FEE_REESK_TENTH),
                (treasury.to_string(), FEE_REESK_TENTH),
            ]
        );

        let buyer_trades: TradesResponse = from_json(
            query(
                h.deps.as_ref(),
                h.env.clone(),
                QueryMsg::TradesByAccount {
                    account: buyer.to_string(),
                    role: Some(TradeRoleFilter::Buyer),
                    include_closed: Some(true),
                    start_after: None,
                    limit: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(buyer_trades.trades.len(), 1);
        assert_eq!(buyer_trades.trades[0].status, TradeStatus::Released);
        assert_eq!(h.contract_balance, 0);
    }
}
