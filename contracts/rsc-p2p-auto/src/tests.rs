use super::*;
use contract::{AutoError, AREESK_SCALE, NATIVE_DENOM, PAUSE_HOLD_SECS};
use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage};
use cosmwasm_std::{from_json, Addr, BankMsg, Coin, CosmosMsg, OwnedDeps, Timestamp, Uint128};
use msg::*;
use serde::de::DeserializeOwned;

const T0: u64 = 1_700_000_000;
const USDT: u128 = 1_000_000;

fn r(n: u128) -> Uint128 {
    Uint128::new(n * AREESK_SCALE)
}
fn evm(b: u8) -> String {
    format!("0x{}", format!("{b:02x}").repeat(20))
}
fn hash(b: u8) -> String {
    format!("0x{}", format!("{b:02x}").repeat(32))
}
fn proof() -> String {
    format!("0x{}", "ab".repeat(65))
}
fn asset(id: &str, chain: u64, token: Option<String>) -> AssetInput {
    AssetInput { id: id.into(), chain_id: chain, token, decimals: 6, symbol: "USDT".into() }
}
fn err<T: std::fmt::Debug>(res: Result<T, AutoError>) -> String {
    res.unwrap_err().to_string()
}

struct H {
    deps: OwnedDeps<MockStorage, MockApi, MockQuerier>,
    env: Env,
    admin: Addr,
    verifier: Addr,
    treasury: Addr,
    seller: Addr,
    buyer: Addr,
    other: Addr,
    held: u128,
}

impl H {
    fn new() -> Self {
        let mut deps = mock_dependencies();
        let mut env = mock_env();
        env.block.time = Timestamp::from_seconds(T0);
        let a = |n: &str| deps.api.addr_make(n);
        let (admin, verifier, treasury, seller, buyer, other) =
            (a("admin"), a("verifier"), a("treasury"), a("seller"), a("buyer"), a("other"));
        instantiate(
            deps.as_mut(),
            env.clone(),
            message_info(&admin, &[]),
            InstantiateMsg {
                admin: None,
                verifier: verifier.to_string(),
                treasury: treasury.to_string(),
                fixed_fee: Uint128::new(AREESK_SCALE / 10),
                min_trade: r(1),
                max_trade: r(1000),
                payment_window_secs: 1200,
                settle_grace_secs: 86_400,
                max_open_trades_per_buyer: 2,
                max_open_offers_per_seller: 3,
                assets: vec![asset("usdt-eth", 1, Some(evm(0xee))), asset("eth", 1, None)],
            },
        )
        .unwrap();
        H { deps, env, admin, verifier, treasury, seller, buyer, other, held: 0 }
    }

    fn exec(&mut self, who: &Addr, funds: u128, m: ExecuteMsg) -> Result<Vec<(String, u128)>, AutoError> {
        let coins = if funds > 0 { vec![Coin::new(funds, NATIVE_DENOM)] } else { vec![] };
        let res = execute(self.deps.as_mut(), self.env.clone(), message_info(who, &coins), m)?;
        self.held += funds;
        let mut out = vec![];
        for sub in res.messages {
            let CosmosMsg::Bank(BankMsg::Send { to_address, amount }) = sub.msg else { panic!() };
            let v = Uint128::try_from(amount[0].amount).unwrap().u128();
            self.held -= v;
            out.push((to_address, v));
        }
        assert_eq!(self.q::<Stats>(QueryMsg::Stats {}).total_custody.u128(), self.held);
        Ok(out)
    }

    fn q<T: DeserializeOwned>(&self, m: QueryMsg) -> T {
        from_json(query(self.deps.as_ref(), self.env.clone(), m).unwrap()).unwrap()
    }
    fn trade(&self, id: u64) -> Trade {
        self.q(QueryMsg::Trade { trade_id: id })
    }
    fn offer_of(&self, id: u64) -> Offer {
        self.q(QueryMsg::Offer { offer_id: id })
    }
    fn wait(&mut self, s: u64) {
        self.env.block.time = self.env.block.time.plus_seconds(s);
    }
    fn offer(&mut self, asset: &str, total: u128) {
        let s = self.seller.clone();
        self.exec(&s, total * AREESK_SCALE, create(asset)).unwrap();
    }
    fn open(&mut self, offer: u64, n: u128) -> Result<Vec<(String, u128)>, AutoError> {
        let b = self.buyer.clone();
        self.exec(&b, 0, open(offer, n))
    }
    fn settle(&mut self, id: u64, h: u8) -> Result<Vec<(String, u128)>, AutoError> {
        let v = self.verifier.clone();
        self.exec(&v, 0, ExecuteMsg::Settle { trade_id: id, tx_hash: hash(h) })
    }
}

fn create(asset: &str) -> ExecuteMsg {
    ExecuteMsg::CreateOffer {
        asset: asset.into(),
        price: Uint128::new(2 * USDT),
        payee: evm(0x51),
        min_take: r(1),
        max_take: r(100),
    }
}

fn open(offer_id: u64, n: u128) -> ExecuteMsg {
    ExecuteMsg::OpenTrade {
        offer_id,
        amount: r(n),
        payer: evm(0xb1),
        payer_proof: proof(),
        max_pay: Uint128::new(n * 2 * USDT),
    }
}

#[test]
fn verifier_settles_once() {
    let mut h = H::new();
    h.offer("usdt-eth", 100);
    h.open(1, 10).unwrap();
    let t = h.trade(1);
    assert_eq!(t.pay_amount.u128(), 20 * USDT);
    assert_eq!((t.pay_deadline, t.refund_after), (T0 + 1200, T0 + 1200 + 86_400));

    for who in [h.buyer.clone(), h.seller.clone(), h.admin.clone()] {
        let m = ExecuteMsg::Settle { trade_id: 1, tx_hash: hash(1) };
        assert_eq!(err(h.exec(&who, 0, m)), "unauthorized");
    }
    let out = h.settle(1, 1).unwrap();
    let fee = AREESK_SCALE / 10;
    assert_eq!(out, vec![(h.buyer.to_string(), 10 * AREESK_SCALE - fee), (h.treasury.to_string(), fee)]);
    assert_eq!(err(h.settle(1, 2)), "trade is closed");
    assert_eq!(h.q::<PaymentResponse>(QueryMsg::Payment { chain_id: 1, tx_hash: hash(1) }).trade_id, Some(1));

    // El mismo pago no sirve para otra operación, ni con otro activo de la misma red.
    h.offer("eth", 10);
    h.open(2, 5).unwrap();
    assert_eq!(h.trade(2).pay_from, T0 + 1);
    assert_eq!(err(h.settle(2, 1)), "payment already used");
    h.settle(2, 2).unwrap();
    let st: Stats = h.q(QueryMsg::Stats {});
    assert_eq!((st.open_trades, st.released_trades), (0, 2));
}

#[test]
fn guards_on_open() {
    let mut h = H::new();
    h.offer("usdt-eth", 50);
    let (s, b) = (h.seller.clone(), h.buyer.clone());
    assert_eq!(err(h.exec(&s, 0, open(1, 5))), "self trade");
    assert_eq!(err(h.open(1, 60)), "insufficient liquidity");
    h.exec(&s, 0, ExecuteMsg::SetOfferPrice { offer_id: 1, price: Uint128::new(3 * USDT) }).unwrap();
    assert_eq!(err(h.open(1, 5)), "price changed");
    h.exec(&s, 0, ExecuteMsg::SetOfferPrice { offer_id: 1, price: Uint128::new(2 * USDT) }).unwrap();

    let bad = |payer: String, p: String| ExecuteMsg::OpenTrade {
        offer_id: 1, amount: r(5), payer, payer_proof: p, max_pay: Uint128::MAX,
    };
    assert_eq!(err(h.exec(&b, 0, bad(evm(0x51), proof()))), "payer equals payee");
    assert_eq!(err(h.exec(&b, 0, bad(evm(0), proof()))), "invalid evm address");
    assert_eq!(err(h.exec(&b, 0, bad("0x12".into(), proof()))), "invalid evm address");
    assert_eq!(err(h.exec(&b, 0, bad(evm(9), "0x12".into()))), "invalid payer proof");

    h.open(1, 5).unwrap();
    assert_eq!(err(h.open(1, 5)), "trade already open for this wallet pair");
    // Otra cuenta no bloquea el par del comprador.
    let o = h.other.clone();
    h.exec(&o, 0, open(1, 5)).unwrap();
    h.exec(&b, 0, bad(evm(9), proof())).unwrap();
    assert_eq!(err(h.exec(&b, 0, bad(evm(8), proof()))), "too many open trades");
}

#[test]
fn expiry_windows() {
    let mut h = H::new();
    h.offer("usdt-eth", 50);
    h.open(1, 10).unwrap();
    let (v, s, b) = (h.verifier.clone(), h.seller.clone(), h.buyer.clone());
    let exp = |id| ExecuteMsg::Expire { trade_id: id };
    assert_eq!(err(h.exec(&v, 0, exp(1))), "trade not expired");
    h.wait(1201);
    assert_eq!(err(h.exec(&s, 0, exp(1))), "trade not expired");
    assert!(h.exec(&v, 0, exp(1)).unwrap().is_empty());
    assert_eq!(h.offer_of(1).available, r(50));

    h.wait(5);
    h.open(1, 10).unwrap();
    assert_eq!(h.exec(&s, 0, ExecuteMsg::CloseOffer { offer_id: 1 }).unwrap(), vec![(s.to_string(), 40 * AREESK_SCALE)]);
    h.wait(1200 + 86_401);
    let a = h.admin.clone();
    h.exec(&a, 0, ExecuteMsg::SetPaused { paused: true }).unwrap();
    assert_eq!(err(h.exec(&s, 0, exp(2))), "trade not expired");
    h.wait(PAUSE_HOLD_SECS);
    assert_eq!(h.exec(&b, 0, exp(2)).unwrap(), vec![(s.to_string(), 10 * AREESK_SCALE)]);
    assert_eq!(h.held, 0);
}

#[test]
fn seller_release_and_admin() {
    let mut h = H::new();
    h.offer("usdt-eth", 20);
    h.open(1, 5).unwrap();
    let (a, s, b, o) = (h.admin.clone(), h.seller.clone(), h.buyer.clone(), h.other.clone());
    assert_eq!(err(h.exec(&b, 0, ExecuteMsg::Release { trade_id: 1 })), "unauthorized");
    h.exec(&a, 0, ExecuteMsg::SetAssetEnabled { id: "usdt-eth".into(), enabled: false }).unwrap();
    // Desactivar un activo no frena las operaciones abiertas.
    h.settle(1, 7).unwrap();
    assert_eq!(err(h.open(1, 5)), "asset disabled");
    h.exec(&a, 0, ExecuteMsg::SetAssetEnabled { id: "usdt-eth".into(), enabled: true }).unwrap();
    h.open(1, 5).unwrap();
    h.exec(&s, 0, ExecuteMsg::Release { trade_id: 2 }).unwrap();

    let add = |x| ExecuteMsg::AddAsset { asset: x };
    assert_eq!(err(h.exec(&o, 0, add(asset("bnb", 56, None)))), "unauthorized");
    assert_eq!(err(h.exec(&a, 0, add(asset("dup", 1, Some(evm(0xee)))))), "asset already exists");
    h.exec(&a, 0, add(asset("bnb", 56, None))).unwrap();

    h.exec(&a, 0, ExecuteMsg::ProposeAdmin { new_admin: o.to_string() }).unwrap();
    assert_eq!(err(h.exec(&b, 0, ExecuteMsg::AcceptAdmin {})), "unauthorized");
    h.exec(&o, 0, ExecuteMsg::AcceptAdmin {}).unwrap();
    assert_eq!(h.q::<Config>(QueryMsg::Config {}).admin, o);
}

#[test]
fn listings() {
    let mut h = H::new();
    h.offer("usdt-eth", 10);
    h.offer("eth", 10);
    h.offer("usdt-eth", 10);
    let s = h.seller.clone();
    assert_eq!(err(h.exec(&s, 10 * AREESK_SCALE, create("eth"))), "too many open offers");
    let list = |h: &H, asset: Option<&str>, seller: Option<String>, before| -> OffersResponse {
        h.q(QueryMsg::Offers { asset: asset.map(Into::into), seller, before, limit: Some(1) })
    };
    let p = list(&h, Some("usdt-eth"), None, None);
    assert_eq!((p.offers[0].id, p.next), (3, Some(3)));
    assert_eq!(list(&h, Some("usdt-eth"), None, p.next).offers[0].id, 1);

    h.open(1, 10).unwrap();
    let all: OffersResponse = h.q(QueryMsg::Offers { asset: None, seller: None, before: None, limit: None });
    assert_eq!(all.offers.len(), 2);
    let mine: OffersResponse = h.q(QueryMsg::Offers { asset: None, seller: Some(s.to_string()), before: None, limit: None });
    assert_eq!(mine.offers.len(), 3);
    let o = h.other.clone();
    h.exec(&o, 0, open(2, 5)).unwrap();
    let open: TradesResponse = h.q(QueryMsg::OpenTrades { after: Some(1), limit: None });
    assert_eq!(open.trades.iter().map(|t| t.id).collect::<Vec<_>>(), vec![2]);
    let by: TradesResponse = h.q(QueryMsg::TradesByAccount { account: s.to_string(), before: None, limit: None });
    assert_eq!(by.trades.iter().map(|t| t.id).collect::<Vec<_>>(), vec![2, 1]);
}

#[test]
fn rounds_up() {
    assert_eq!(contract::pay_amount(Uint128::one(), Uint128::one()).unwrap().u128(), 1);
    assert_eq!(contract::pay_amount(r(3), Uint128::new(7)).unwrap().u128(), 21);
    assert!(contract::pay_amount(r(2), Uint128::MAX).is_err());
}
