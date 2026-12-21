#![cfg(test)]
extern crate std;

use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Events as _, Ledger},
    token::{StellarAssetClient, TokenClient},
    Address, Env,
};

use crate::{Config, PrivateCreditAdapter, PrivateCreditAdapterClient};

const USDC: i128 = 10_000_000; // 7 dp on Stellar
const TK: i128 = 1_000_000; // fund share: 6 dp
const PRICE_ONE: i128 = 10_000_000; // oracle: 7 dp
const DAY: u64 = 86_400;

struct S<'a> {
    e: Env,
    engine: Address,
    vault: MockVaultClient<'a>,
    operator: Address,
    usdc: TokenClient<'a>,
    mint: StellarAssetClient<'a>,
    oracle: AgamaOracleClient<'a>,
    reporter: Address,
    a: PrivateCreditAdapterClient<'a>,
}

mod mocks {
    use soroban_sdk::{contract, contractimpl, Address, Env};

    /// The engine as `dispatch` sees it: it names its vault.
    #[contract]
    pub struct MockEngine;
    #[contractimpl]
    impl MockEngine {
        pub fn __constructor(e: Env, vault: Address) {
            e.storage().instance().set(&0u32, &vault);
        }
        pub fn vault(e: Env) -> Address {
            e.storage().instance().get(&0u32).unwrap()
        }
        pub fn adapters(e: Env) -> soroban_sdk::Vec<Address> {
            soroban_sdk::Vec::new(&e)
        }
    }

    /// The vault as `dispatch` sees it: what the redeem queue is owed beyond
    /// its liquidity.
    #[contract]
    pub struct MockVault;
    #[contractimpl]
    impl MockVault {
        pub fn set_shortfall(e: Env, usdc: i128) {
            e.storage().instance().set(&0u32, &usdc);
        }
        pub fn queue_shortfall_given(e: Env, _deployed: i128) -> i128 {
            e.storage().instance().get(&0u32).unwrap_or(0)
        }
        pub fn set_paused(e: Env, paused: bool) {
            e.storage().instance().set(&1u32, &paused);
        }
        pub fn paused(e: Env) -> bool {
            e.storage().instance().get(&1u32).unwrap_or(false)
        }
    }
}
use mocks::{MockEngine, MockVault, MockVaultClient};

fn feed() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

fn setup<'a>() -> S<'a> {
    let e = Env::default();
    e.mock_all_auths();
    e.ledger().set_timestamp(100 * DAY);
    let owner = Address::generate(&e);
    let vault = e.register(MockVault, ());
    let engine = e.register(MockEngine, (vault.clone(),));
    let operator = Address::generate(&e);
    let sac = e
        .register_stellar_asset_contract_v2(owner.clone())
        .address();
    let oracle_id = e.register(
        AgamaOracle,
        (owner.clone(), Asset::Stellar(sac.clone()), 7u32, DAY as u32),
    );
    let oracle = AgamaOracleClient::new(&e, &oracle_id);
    let reporter = Address::generate(&e);
    oracle.set_reporter(&reporter, &true);
    oracle.add_feed(&feed(), &500, &0);
    open_guard(&e, &oracle, &feed());
    oracle.force_price(&feed(), &PRICE_ONE, &(100 * DAY));
    let cfg = Config {
        engine: engine.clone(),
        asset: sac.clone(),
        operator: operator.clone(),
        oracle: oracle_id,
        feed: feed(),
        unit_decimals: 6,
        max_age: 14 * DAY,
        max_slippage_bps: 100,
    };
    let id = e.register(PrivateCreditAdapter, (owner, cfg));
    S {
        vault: MockVaultClient::new(&e, &vault),
        engine,
        operator,
        usdc: TokenClient::new(&e, &sac),
        mint: StellarAssetClient::new(&e, &sac),
        oracle,
        reporter,
        a: PrivateCreditAdapterClient::new(&e, &id),
        e,
    }
}

impl S<'_> {
    /// The vault releases `amount` to the adapter and the engine notifies it.
    fn fund(&self, amount: i128) {
        self.mint.mint(&self.a.address, &amount);
        self.a.deposit(&amount);
    }
    fn price(&self, price: i128, at: u64) {
        self.e.ledger().set_timestamp(at);
        self.oracle.push(&self.reporter, &feed(), &price, &at);
    }
}

#[test]
fn full_cycle_keeps_value_continuous() {
    let s = setup();
    s.fund(100 * USDC);
    assert_eq!(s.a.total_value(), 100 * USDC);

    s.a.dispatch(&(100 * USDC));
    assert_eq!(s.usdc.balance(&s.operator), 100 * USDC);
    assert_eq!(s.a.in_transit(), 100 * USDC);
    assert_eq!(s.a.total_value(), 100 * USDC);

    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &crate::oid(&s.a.env));
    assert_eq!(s.a.in_transit(), 0);
    assert_eq!(s.a.units(), 100 * TK);
    assert_eq!(s.a.total_value(), 100 * USDC);

    // a week of yield: fund share +0.2%
    s.price(PRICE_ONE * 1002 / 1000, 107 * DAY);
    assert_eq!(s.a.total_value(), 100 * USDC * 1002 / 1000);

    // half redeemed, USDC comes back
    let back = 50 * USDC * 1002 / 1000;
    s.a.settle_redemption(&(50 * TK), &back);
    assert_eq!(s.a.units(), 50 * TK);
    assert_eq!(s.a.available(), back);
    assert_eq!(s.a.total_value(), 100 * USDC * 1002 / 1000);

    // engine sends it to the vault
    let vault = Address::generate(&s.e);
    s.a.withdraw(&back, &vault);
    assert_eq!(s.usdc.balance(&vault), back);
}

#[test]
fn an_order_is_booked_once() {
    let s = setup();
    s.fund(200 * USDC);
    s.a.dispatch(&(200 * USDC));
    let order = crate::oid(&s.e);
    assert!(!s.a.order_booked(&order));
    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &order);
    assert!(s.a.order_booked(&order));
    // a retry after a crash, with in-transit USDC left to cover it: refused
    assert_eq!(
        s.a.try_confirm_subscription(&(100 * USDC), &(100 * TK), &order)
            .err()
            .unwrap()
            .unwrap(),
        crate::AdapterError::OrderBooked.into()
    );
    assert_eq!(s.a.units(), 100 * TK);
    assert_eq!(s.a.in_transit(), 100 * USDC);
    // another order books normally
    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &crate::oid(&s.e));
    assert_eq!(s.a.units(), 200 * TK);
}

#[test]
fn stale_or_missing_price_stops_valuation() {
    let s = setup();
    s.fund(10 * USDC);
    s.a.dispatch(&(10 * USDC));
    s.a.confirm_subscription(&(10 * USDC), &(10 * TK), &crate::oid(&s.a.env));
    s.e.ledger().set_timestamp(100 * DAY + 14 * DAY + 1);
    assert!(s.a.try_total_value().is_err());
    // fresh price restores it
    s.price(PRICE_ONE, 100 * DAY + 14 * DAY + 2);
    assert_eq!(s.a.total_value(), 10 * USDC);
}

#[test]
fn fills_must_match_the_oracle_price() {
    let s = setup();
    // the band alone: a 0.5% fill on the whole position is past the default
    // weekly loss budget (0.1%), within the largest one (1%)
    s.a.set_loss_budget(&crate::MAX_LOSS_BUDGET_BPS);
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    // 100 USDC for 95 units at price 1.0 = 5% off, above 1%
    assert!(s
        .a
        .try_confirm_subscription(&(100 * USDC), &(95 * TK), &crate::oid(&s.a.env))
        .is_err());
    s.a.confirm_subscription(&(100 * USDC), &(99_500_000), &crate::oid(&s.a.env)); // 0.5% off
                                                                                   // redemption paying far below fair value is refused
    s.mint.mint(&s.operator, &(100 * USDC));
    assert!(s.a.try_settle_redemption(&(50 * TK), &(40 * USDC)).is_err());
}

#[test]
fn buckets_cannot_go_negative() {
    let s = setup();
    s.fund(10 * USDC);
    assert!(s.a.try_dispatch(&(11 * USDC)).is_err());
    s.a.dispatch(&(10 * USDC));
    assert!(s
        .a
        .try_confirm_subscription(&(11 * USDC), &(11 * TK), &crate::oid(&s.a.env))
        .is_err());
    assert!(s.a.try_cancel_transit(&(11 * USDC)).is_err());
    s.a.cancel_transit(&(4 * USDC));
    assert_eq!(s.a.available(), 4 * USDC);
    assert_eq!(s.a.total_value(), 10 * USDC);
    s.a.confirm_subscription(&(6 * USDC), &(6 * TK), &crate::oid(&s.a.env));
    assert!(s.a.try_settle_redemption(&(7 * TK), &(7 * USDC)).is_err());
    assert!(s.a.try_withdraw(&(5 * USDC), &s.engine).is_err());
}

#[test]
fn write_down_flows_into_value() {
    let s = setup();
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &crate::oid(&s.a.env));
    // a default marks the fund down 20%: beyond the 5% feed bound, the
    // oracle owner forces it
    s.e.ledger().set_timestamp(101 * DAY);
    s.oracle
        .force_price(&feed(), &(PRICE_ONE * 80 / 100), &(101 * DAY));
    assert_eq!(s.a.total_value(), 80 * USDC);
}

#[test]
#[should_panic]
fn only_operator_dispatches() {
    let s = setup();
    s.fund(10 * USDC);
    s.e.set_auths(&[]);
    s.a.dispatch(&USDC);
}

#[test]
#[should_panic]
fn only_engine_withdraws() {
    let s = setup();
    s.fund(10 * USDC);
    s.e.set_auths(&[]);
    s.a.withdraw(&USDC, &s.operator);
}

#[test]
fn owner_writes_off_lost_transit() {
    let s = setup();
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    // only with the vault paused
    assert!(s.a.try_write_off_transit(&(40 * USDC)).is_err());
    s.vault.set_paused(&true);
    assert!(s.a.try_write_off_transit(&(101 * USDC)).is_err());
    s.a.write_off_transit(&(40 * USDC));
    assert_eq!(s.a.in_transit(), 60 * USDC);
    assert_eq!(s.a.total_value(), 60 * USDC);
}

#[test]
fn slippage_tolerance_is_capped() {
    let s = setup();
    assert!(s.a.try_set_limits(&3_600, &501).is_err());
    s.a.set_limits(&3_600, &500);
}

// ---------------------------------------------------------------- CCTP bridge

mod messenger {
    use soroban_sdk::{contract, contractimpl, contracttype, token, Address, BytesN, Env};

    #[contracttype]
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Burn {
        pub caller: Address,
        pub amount: i128,
        pub domain: u32,
        pub recipient: BytesN<32>,
        pub max_fee: i128,
        pub finality: u32,
    }

    /// Stands in for Circle's TokenMessengerMinter: pulls the USDC with
    /// transfer_from, as the real one does, and records the burn.
    #[contract]
    pub struct MockMessenger;

    #[contractimpl]
    impl MockMessenger {
        #[allow(clippy::too_many_arguments)]
        pub fn deposit_for_burn(
            e: Env,
            caller: Address,
            amount: i128,
            destination_domain: u32,
            mint_recipient: BytesN<32>,
            burn_token: Address,
            _destination_caller: BytesN<32>,
            max_fee: i128,
            min_finality_threshold: u32,
        ) {
            caller.require_auth();
            let me = e.current_contract_address();
            token::Client::new(&e, &burn_token).transfer_from(&me, &caller, &me, &amount);
            e.storage().instance().set(
                &0u32,
                &Burn {
                    caller,
                    amount,
                    domain: destination_domain,
                    recipient: mint_recipient,
                    max_fee,
                    finality: min_finality_threshold,
                },
            );
        }

        pub fn last(e: Env) -> Option<Burn> {
            e.storage().instance().get(&0u32)
        }
    }
}

use crate::Bridge;
use messenger::{MockMessenger, MockMessengerClient};
use soroban_sdk::BytesN;

fn with_bridge(s: &S) -> MockMessengerClient<'static> {
    let id = s.e.register(MockMessenger, ());
    s.a.set_bridge(&Some(Bridge {
        token_messenger: id.clone(),
        domain: 0,
        mint_recipient: BytesN::from_array(&s.e, &[7; 32]),
        max_fee_bps: 0,
        min_finality: 1000,
    }));
    MockMessengerClient::new(&s.e, &id)
}

#[test]
fn bridged_dispatch_burns_to_the_configured_account() {
    let s = setup();
    let m = with_bridge(&s);
    s.fund(1_000 * USDC);
    let op0 = s.usdc.balance(&s.operator);
    s.a.dispatch(&(600 * USDC));
    let b = m.last().unwrap();
    assert_eq!(b.caller, s.a.address);
    assert_eq!(b.amount, 600 * USDC);
    assert_eq!(b.domain, 0);
    assert_eq!(b.recipient, BytesN::from_array(&s.e, &[7; 32]));
    assert_eq!(b.max_fee, 0);
    assert_eq!(b.finality, 1000);
    assert_eq!(
        s.usdc.balance(&m.address),
        600 * USDC,
        "messenger took the USDC"
    );
    assert_eq!(
        s.usdc.balance(&s.operator),
        op0,
        "nothing passes through the operator"
    );
    assert_eq!(
        s.usdc.allowance(&s.a.address, &m.address),
        0,
        "no allowance left behind"
    );
    // No fee asked: what is burned is what arrives.
    let fee = 0;
    assert_eq!(s.a.in_transit(), 600 * USDC - fee);
    assert_eq!(
        s.a.total_value(),
        1_000 * USDC - fee,
        "value drops by the most CCTP can keep"
    );

    // Circle kept nothing: 600 arrived and bought 600 TK. The operator books
    // the in-transit amount; the fee held back returns as value.
    s.a.confirm_subscription(&(600 * USDC - fee), &(600 * TK), &crate::oid(&s.a.env));
    assert_eq!(s.a.in_transit(), 0);
    assert_eq!(s.a.total_value(), 1_000 * USDC);
    s.mint.mint(&s.operator, &(600 * USDC));
    s.a.settle_redemption(&(600 * TK), &(600 * USDC));
    assert_eq!(s.a.total_value(), 1_000 * USDC);
    assert_eq!(s.a.available(), 1_000 * USDC);
}

#[test]
#[should_panic(expected = "Error(Contract, #6009)")]
fn bridged_dispatch_needs_whole_micro_usdc() {
    let s = setup();
    with_bridge(&s);
    s.fund(1_000 * USDC);
    s.a.dispatch(&(100 * USDC + 5));
}

#[test]
fn clearing_the_bridge_goes_back_to_the_operator() {
    let s = setup();
    with_bridge(&s);
    s.a.set_bridge(&None);
    assert_eq!(s.a.bridge(), None);
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    assert_eq!(s.usdc.balance(&s.operator), 100 * USDC);
}

#[test]
#[should_panic(expected = "Error(Contract, #6008)")]
fn a_bridge_fee_is_refused() {
    let s = setup();
    let id = s.e.register(MockMessenger, ());
    s.a.set_bridge(&Some(Bridge {
        token_messenger: id,
        domain: 0,
        mint_recipient: BytesN::from_array(&s.e, &[7; 32]),
        max_fee_bps: 1,
        min_finality: 1000,
    }));
}

#[test]
#[should_panic(expected = "Error(Contract, #6008)")]
fn bridge_needs_a_recipient() {
    let s = setup();
    let id = s.e.register(MockMessenger, ());
    s.a.set_bridge(&Some(Bridge {
        token_messenger: id,
        domain: 0,
        mint_recipient: BytesN::from_array(&s.e, &[0; 32]),
        max_fee_bps: 0,
        min_finality: 1000,
    }));
}

#[test]
#[should_panic]
fn only_owner_sets_the_bridge() {
    let s = setup();
    let id = s.e.register(MockMessenger, ());
    s.e.set_auths(&[]);
    s.a.set_bridge(&Some(Bridge {
        token_messenger: id,
        domain: 0,
        mint_recipient: BytesN::from_array(&s.e, &[7; 32]),
        max_fee_bps: 0,
        min_finality: 1000,
    }));
}

#[test]
#[should_panic(expected = "Error(Contract, #6010)")]
fn no_dispatch_while_redemptions_wait() {
    let s = setup();
    s.fund(100 * USDC);
    s.vault.set_shortfall(&1);
    s.a.dispatch(&(100 * USDC));
}

#[test]
fn dispatch_keeps_back_only_what_the_queue_needs() {
    let s = setup();
    s.fund(100 * USDC);
    // A dust request cannot hold the whole position back: only its shortfall
    // stays idle.
    s.vault.set_shortfall(&(30 * USDC));
    assert!(s.a.try_dispatch(&(71 * USDC)).is_err());
    s.a.dispatch(&(70 * USDC));
    assert_eq!(s.a.in_transit(), 70 * USDC);
    assert_eq!(s.a.available(), 30 * USDC);
}

#[test]
fn dispatch_resumes_once_the_queue_is_paid() {
    let s = setup();
    s.fund(100 * USDC);
    s.vault.set_shortfall(&1);
    assert!(s.a.try_dispatch(&(100 * USDC)).is_err());
    s.vault.set_shortfall(&0);
    s.a.dispatch(&(100 * USDC));
    assert_eq!(s.a.in_transit(), 100 * USDC);
}

#[test]
fn bridged_dispatch_asks_for_no_fee() {
    let s = setup();
    let m = with_bridge(&s);
    s.fund(1_000 * USDC);
    s.a.dispatch(&(123_456_780));
    assert_eq!(m.last().unwrap().max_fee, 0);
    assert_eq!(s.a.in_transit(), 123_456_780, "booked in full, no dip");
}

#[test]
fn bridge_finality_must_be_standard_or_fast() {
    let s = setup();
    let id = s.e.register(MockMessenger, ());
    let b = |fin: u32| {
        Some(Bridge {
            token_messenger: id.clone(),
            domain: 0,
            mint_recipient: BytesN::from_array(&s.e, &[7; 32]),
            max_fee_bps: 0,
            min_finality: fin,
        })
    };
    assert!(s.a.try_set_bridge(&b(2000)).is_ok());
    assert!(s.a.try_set_bridge(&b(1000)).is_ok());
    assert!(s.a.try_set_bridge(&b(1500)).is_err());
}

// ------------------------------------------------- CCTP return (receive_redemption)

mod transmitter {
    use soroban_sdk::{
        address_payload::AddressPayload, contract, contractimpl, token, Address, Bytes, BytesN, Env,
    };

    /// Offsets in a CCTP V2 message: header, then the BurnMessageV2 body.
    pub const NONCE: u32 = 12;
    pub const DESTINATION_CALLER: u32 = 108;
    pub const BODY: u32 = 148;
    pub const MINT_RECIPIENT: u32 = BODY + 36;
    pub const AMOUNT: u32 = BODY + 68;
    pub const FEE_EXECUTED: u32 = BODY + 196;
    pub const LEN: u32 = BODY + 260;

    fn b32(m: &Bytes, at: u32) -> BytesN<32> {
        m.slice(at..at + 32).try_into().unwrap()
    }

    fn u64_at(m: &Bytes, at: u32) -> i128 {
        let mut v: i128 = 0;
        for i in at + 24..at + 32 {
            v = (v << 8) | m.get(i).unwrap() as i128;
        }
        v
    }

    /// Stands in for Circle's MessageTransmitter + TokenMessengerMinter on
    /// Stellar, with the checks that matter here, as Circle's code does them:
    /// `caller.require_auth()`, the destination caller compared with the
    /// caller's 32 bytes, one use per nonce, the mint recipient always read as
    /// a contract id, 6-decimal amounts scaled by 10, the fee kept back. The
    /// attestation is a stand-in ("ok"); the USDC comes from a pre-funded
    /// balance, as Circle's swap minter's does.
    #[contract]
    pub struct MockTransmitter;

    #[contractimpl]
    impl MockTransmitter {
        pub fn __constructor(e: Env, usdc: Address) {
            e.storage().instance().set(&0u32, &usdc);
        }

        pub fn receive_message(
            e: Env,
            caller: Address,
            message: Bytes,
            attestation: Bytes,
        ) -> bool {
            caller.require_auth();
            assert!(
                attestation == Bytes::from_slice(&e, b"ok"),
                "bad attestation"
            );
            assert!(message.len() >= LEN, "bad format");
            let dc = b32(&message, DESTINATION_CALLER);
            if dc != BytesN::from_array(&e, &[0; 32]) {
                let mine = match caller.to_payload().unwrap() {
                    AddressPayload::ContractIdHash(h) => h,
                    AddressPayload::AccountIdPublicKeyEd25519(k) => k,
                };
                assert!(dc == mine, "invalid destination caller");
            }
            let nonce = b32(&message, NONCE);
            assert!(!e.storage().persistent().has(&nonce), "nonce used");
            e.storage().persistent().set(&nonce, &true);
            let recipient = Address::from_payload(
                &e,
                AddressPayload::ContractIdHash(b32(&message, MINT_RECIPIENT)),
            );
            let net = (u64_at(&message, AMOUNT) - u64_at(&message, FEE_EXECUTED)) * 10;
            let usdc: Address = e.storage().instance().get(&0u32).unwrap();
            token::Client::new(&e, &usdc).transfer(&e.current_contract_address(), &recipient, &net);
            true
        }
    }
}

use soroban_sdk::{address_payload::AddressPayload, Bytes};
use transmitter::{MockTransmitter, MockTransmitterClient};

fn id32(a: &Address) -> [u8; 32] {
    match a.to_payload().unwrap() {
        AddressPayload::ContractIdHash(h) => h.to_array(),
        AddressPayload::AccountIdPublicKeyEd25519(k) => k.to_array(),
    }
}

/// A CCTP V2 burn message from Ethereum (domain 0) to Stellar (27).
fn cctp_message(
    e: &Env,
    nonce: u8,
    recipient: &Address,
    caller: Option<&Address>,
    amount6: u64,
    fee6: u64,
) -> Bytes {
    use transmitter::*;
    let mut m = [0u8; LEN as usize];
    m[0..4].copy_from_slice(&1u32.to_be_bytes());
    m[8..12].copy_from_slice(&27u32.to_be_bytes());
    m[NONCE as usize + 31] = nonce;
    if let Some(c) = caller {
        m[DESTINATION_CALLER as usize..DESTINATION_CALLER as usize + 32].copy_from_slice(&id32(c));
    }
    m[MINT_RECIPIENT as usize..MINT_RECIPIENT as usize + 32].copy_from_slice(&id32(recipient));
    m[AMOUNT as usize + 24..AMOUNT as usize + 32].copy_from_slice(&amount6.to_be_bytes());
    m[FEE_EXECUTED as usize + 24..FEE_EXECUTED as usize + 32].copy_from_slice(&fee6.to_be_bytes());
    Bytes::from_slice(e, &m)
}

fn ok(e: &Env) -> Bytes {
    Bytes::from_slice(e, b"ok")
}

/// 100 units booked at price 1.0, a transmitter wired and funded.
fn with_units(s: &S) -> MockTransmitterClient<'static> {
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &crate::oid(&s.a.env));
    let id = s.e.register(MockTransmitter, (s.usdc.address.clone(),));
    s.mint.mint(&id, &(1_000 * USDC));
    s.a.set_transmitter(&Some(id.clone()));
    MockTransmitterClient::new(&s.e, &id)
}

#[test]
fn receive_books_the_minted_delta() {
    let s = setup();
    let t = with_units(&s);
    let operator_before = s.usdc.balance(&s.operator);
    // a week of yield, then half redeemed: 50 fund share at 1.002 = 50.1 USDC (6 dp on Ethereum)
    s.price(PRICE_ONE * 1002 / 1000, 107 * DAY);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_100_000, 0);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.units(), 50 * TK);
    assert_eq!(s.a.available(), 501_000_000, "6 dp scaled to 7 dp");
    assert_eq!(s.a.total_value(), 100 * USDC * 1002 / 1000, "no jump");
    assert_eq!(
        s.usdc.balance(&s.operator),
        operator_before,
        "the operator never holds it"
    );
    assert_eq!(s.usdc.balance(&t.address), 1_000 * USDC - 501_000_000);
}

#[test]
fn the_fee_is_not_booked() {
    let s = setup();
    with_units(&s);
    // fast transfer: Circle keeps 0.01 USDC; 49.99 arrives for 50 units (0.02% off)
    let m = cctp_message(
        &s.e,
        1,
        &s.a.address,
        Some(&s.a.address),
        50_000_000,
        10_000,
    );
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.available(), 499_900_000);
    assert_eq!(s.a.units(), 50 * TK);
}

#[test]
fn a_third_party_cannot_complete_the_mint() {
    let s = setup();
    let t = with_units(&s);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    // a relayer calling as itself fails the destination caller check
    let relayer = Address::generate(&s.e);
    assert!(t.try_receive_message(&relayer, &m, &ok(&s.e)).is_err());
    // nor can it name the adapter as caller: that needs the adapter's auth
    s.e.set_auths(&[]);
    assert!(t.try_receive_message(&s.a.address, &m, &ok(&s.e)).is_err());
    s.e.mock_all_auths();
    assert_eq!(s.a.available(), 0);
    // the adapter can
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.available(), 50 * USDC);
    // once
    assert!(s
        .a
        .try_receive_redemption(&(50 * TK), &m, &ok(&s.e))
        .is_err());
}

#[test]
#[should_panic]
fn only_operator_receives() {
    let s = setup();
    with_units(&s);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    s.e.set_auths(&[]);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
}

#[test]
fn a_mint_elsewhere_books_nothing() {
    let s = setup();
    with_units(&s);
    // mint recipient is another contract (e.g. the forwarder): the adapter's balance does not move
    let other = s.e.register(MockVault, ());
    let m = cctp_message(&s.e, 1, &other, Some(&s.a.address), 50_000_000, 0);
    assert_eq!(
        s.a.try_receive_redemption(&(50 * TK), &m, &ok(&s.e)),
        Err(Ok(crate::AdapterError::NothingReceived.into()))
    );
    assert_eq!(s.a.units(), 100 * TK);
}

#[test]
fn receive_is_bound_by_units_and_fill() {
    let s = setup();
    let t = with_units(&s);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    // more units than booked
    assert_eq!(
        s.a.try_receive_redemption(&(101 * TK), &m, &ok(&s.e)),
        Err(Ok(crate::AdapterError::ExceedsUnits.into()))
    );
    // 50 USDC for 60 units at 1.0 (16% under fair value) is not booked, but
    // the mint completes: reverting would strand the message (full-review F3)
    s.a.receive_redemption(&(60 * TK), &m, &ok(&s.e));
    assert_eq!(s.usdc.balance(&t.address), 950 * USDC);
    assert_eq!(s.a.units(), 100 * TK);
    assert_eq!(s.a.unbooked(), 50 * USDC);
    assert!(s.a.try_book_received(&(60 * TK), &(50 * USDC)).is_err());
    s.a.book_received(&(50 * TK), &(50 * USDC));
    assert_eq!(s.a.units(), 50 * TK);
    // zero units refused
    let m2 = cctp_message(&s.e, 2, &s.a.address, Some(&s.a.address), 1_000_000, 0);
    assert!(s.a.try_receive_redemption(&0, &m2, &ok(&s.e)).is_err());
}

#[test]
fn receive_needs_a_transmitter() {
    let s = setup();
    let t = with_units(&s);
    s.a.set_transmitter(&None);
    assert_eq!(s.a.transmitter(), None);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    assert_eq!(
        s.a.try_receive_redemption(&(50 * TK), &m, &ok(&s.e)),
        Err(Ok(crate::AdapterError::NoTransmitter.into()))
    );
    s.a.set_transmitter(&Some(t.address.clone()));
    assert_eq!(s.a.transmitter(), Some(t.address.clone()));
}

#[test]
#[should_panic]
fn only_owner_sets_the_transmitter() {
    let s = setup();
    let id = s.e.register(MockTransmitter, (s.usdc.address.clone(),));
    s.e.set_auths(&[]);
    s.a.set_transmitter(&Some(id));
}

#[test]
fn a_halted_feed_holds_received_proceeds_unbooked() {
    // Audit case: a halted price used to block the CCTP mint itself, leaving
    // the queue's USDC at Circle until the owner repriced.
    let s = setup();
    let _t = with_units(&s);
    s.price(PRICE_ONE * 2, 101 * DAY); // past the bound: the feed halts
    assert!(s.oracle.is_halted(&feed()));
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.unbooked(), 50 * USDC);
    assert_eq!(s.a.units(), 100 * TK, "units stay booked");
    assert_eq!(s.a.available(), 0, "held USDC is not idle");
    // once repriced, the operator books it within the fill bound
    s.oracle.force_price(&feed(), &PRICE_ONE, &(101 * DAY));
    assert!(s.a.try_book_received(&(50 * TK), &(45 * USDC)).is_err());
    assert!(s.a.try_book_received(&(50 * TK), &(51 * USDC)).is_err());
    s.a.book_received(&(50 * TK), &(50 * USDC));
    assert_eq!(s.a.unbooked(), 0);
    assert_eq!(s.a.units(), 50 * TK);
    assert_eq!(s.a.total_value(), 100 * USDC, "never counted twice");
}

#[test]
fn proceeds_relayed_by_a_third_party_can_be_booked() {
    // Audit case: USDC minted outside receive_redemption landed as idle while
    // its units stayed booked, with no way to book it.
    let s = setup();
    let _t = with_units(&s);
    s.mint.mint(&s.a.address, &(50 * USDC)); // the relayed mint
    assert_eq!(s.a.total_value(), 150 * USDC, "counted twice");
    assert!(
        s.a.try_hold_received(&(50 * USDC)).is_err(),
        "vault must be paused"
    );
    s.vault.set_paused(&true);
    assert!(s.a.try_hold_received(&(51 * USDC)).is_err());
    s.a.hold_received(&(50 * USDC));
    assert_eq!(s.a.total_value(), 100 * USDC);
    s.a.book_received(&(50 * TK), &(50 * USDC));
    assert_eq!(s.a.total_value(), 100 * USDC);
    assert_eq!(s.a.units(), 50 * TK);
    assert_eq!(s.a.available(), 50 * USDC);
}

#[test]
fn the_received_event_carries_the_cctp_message_hash() {
    let s = setup();
    with_units(&s);
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    let log = std::format!("{:?}", s.e.events().all().events());
    let hash = s.e.crypto().sha256(&m).to_array();
    let hex: std::string::String = hash.iter().map(|b| std::format!("{b:02x}")).collect();
    assert!(log.contains("redemption_received"));
    assert!(log.contains("message_hash"));
    assert!(log.contains(&hex), "the event names the message it booked");
}

// ------------------------------------------------- unlocked valuation

const WEEK: u64 = 7 * DAY;

#[test]
fn the_valuation_unlocks_a_rise_fills_use_the_raw_price() {
    let s = setup();
    s.oracle.set_unlock_secs(&feed(), &WEEK);
    s.fund(100 * USDC);
    s.a.dispatch(&(100 * USDC));
    s.a.confirm_subscription(&(100 * USDC), &(100 * TK), &crate::oid(&s.a.env));
    // the weekly NAV step, +0.1%: not in the value at once
    s.price(PRICE_ONE * 1001 / 1000, 101 * DAY);
    assert_eq!(s.a.total_value(), 100 * USDC);
    s.e.ledger().set_timestamp(101 * DAY + WEEK / 2);
    assert_eq!(s.a.total_value(), 100 * USDC + USDC / 20);
    // a redemption at the raw price loses nothing against it, and does not
    // release the locked half of the step at once (stateful fuzz F1)
    s.mint.mint(&s.operator, &(100 * USDC));
    let v = s.a.total_value();
    s.a.settle_redemption(&(50 * TK), &(50 * USDC * 1001 / 1000));
    assert_eq!(s.a.loss_window().1, 0);
    assert!((s.a.total_value() - v).abs() <= 1, "no jump");
    // one paid at the half-unlocked price is short of the raw value
    s.a.settle_redemption(&(20 * TK), &(20 * USDC * 10005 / 10000));
    assert_eq!(s.a.loss_window().1, 20 * USDC / 2_000);
    s.e.ledger().set_timestamp(101 * DAY + WEEK);
    assert_eq!(
        s.a.total_value(),
        50 * USDC * 1001 / 1000 + 20 * USDC * 10005 / 10000 + 30 * USDC * 1001 / 1000
    );
}

// ------------------------------------------------- loss budget

/// 1M USDC subscribed at par.
fn big(s: &S) {
    s.fund(1_000_000 * USDC);
    s.a.dispatch(&(1_000_000 * USDC));
    s.a.confirm_subscription(
        &(1_000_000 * USDC),
        &(1_000_000 * TK),
        &crate::oid(&s.a.env),
    );
    s.mint.mint(&s.operator, &(2_000_000 * USDC));
}

/// Audit PoC: the operator redeems at 1% under the oracle and subscribes at 1%
/// over, again and again. Each fill is inside the band; before the budget, ten
/// cycles took 18% of a 1M vault. Returns the value lost.
fn cycle_until_refused(s: &S) -> i128 {
    let v0 = s.a.total_value();
    for _ in 0..10 {
        let units = 100_000 * TK;
        let usdc = 99_000 * USDC; // 1% under fair
        if s.a.try_settle_redemption(&units, &usdc).is_err() {
            break;
        }
        s.a.dispatch(&usdc);
        // 1% fewer units than the USDC buys
        let short = 98_020 * TK;
        match s
            .a
            .try_confirm_subscription(&usdc, &short, &crate::oid(&s.a.env))
        {
            Ok(_) => {}
            Err(err) => {
                assert_eq!(err, Ok(crate::AdapterError::LossBudgetExceeded.into()));
                break;
            }
        }
    }
    v0 - s.a.total_value()
}

#[test]
fn cycling_fills_at_the_edge_of_the_band_is_stopped_by_the_loss_budget() {
    let s = setup();
    big(&s);
    let lost = cycle_until_refused(&s);
    let budget = 1_000_000 * USDC * 10 / 10_000;
    assert_eq!(lost, budget, "one fill used the week's 0.1%, then refused");
    // further losing fills are refused, of any kind and size
    assert_eq!(
        s.a.try_settle_redemption(&TK, &(USDC - 1)),
        Err(Ok(crate::AdapterError::LossBudgetExceeded.into()))
    );
    // fair fills still go through
    s.a.settle_redemption(&(1_000 * TK), &(1_000 * USDC));
}

#[test]
fn the_largest_budget_still_caps_cycling_at_one_percent_a_week() {
    let s = setup();
    s.a.set_loss_budget(&crate::MAX_LOSS_BUDGET_BPS);
    big(&s);
    let lost = cycle_until_refused(&s);
    assert!(lost > 0);
    assert!(lost <= 1_000_000 * USDC / 100, "lost {lost}");
}

#[test]
fn the_loss_window_resets_after_seven_days() {
    let s = setup();
    big(&s);
    let t0 = s.e.ledger().timestamp();
    s.a.settle_redemption(&(100_000 * TK), &(99_000 * USDC));
    assert_eq!(s.a.loss_window(), (t0, 1_000 * USDC));
    s.price(PRICE_ONE, t0 + 7 * DAY - 1);
    assert!(s
        .a
        .try_settle_redemption(&(1_000 * TK), &(999 * USDC))
        .is_err());
    // a week after the window opened, a new one starts empty, but the
    // previous window's loss still counts against the budget: a loss just
    // across the boundary cannot double the budget over seven days
    s.price(PRICE_ONE, t0 + 7 * DAY);
    assert_eq!(s.a.loss_window(), (t0 + 7 * DAY, 0));
    assert!(s
        .a
        .try_settle_redemption(&(1_000 * TK), &(999 * USDC))
        .is_err());
    // two weeks after, the old loss is out of reach
    s.price(PRICE_ONE, t0 + 14 * DAY);
    s.a.settle_redemption(&(1_000 * TK), &(999 * USDC));
    assert_eq!(s.a.loss_window(), (t0 + 14 * DAY, USDC));
}

#[test]
fn gains_count_against_the_budget() {
    let s = setup();
    s.fund(1_000 * USDC);
    s.a.dispatch(&(1_000 * USDC));
    s.a.confirm_subscription(&(1_000 * USDC), &(1_000 * TK), &crate::oid(&s.a.env));
    s.mint.mint(&s.operator, &(1_000 * USDC));
    // a redemption 0.5 USDC above fair: charged like a loss
    s.a.settle_redemption(&(100 * TK), &(100 * USDC + USDC / 2));
    assert_eq!(s.a.loss_window().1, USDC / 2);
    // never netted: a 1 USDC loss after it is past the ~1 USDC budget
    assert_eq!(
        s.a.try_settle_redemption(&(100 * TK), &(99 * USDC)),
        Err(Ok(crate::AdapterError::LossBudgetExceeded.into()))
    );
    s.a.settle_redemption(&(100 * TK), &(100 * USDC - USDC * 4 / 10));
    assert_eq!(s.a.loss_window().1, USDC * 9 / 10);
}

#[test]
fn an_operator_cannot_mint_value_with_generous_fills() {
    // fourteenth pass: 10 subscriptions booking 0.99% more units than paid for
    // used to add ~1% of value, unbudgeted. Now they stop at the week's 0.1%.
    let s = setup();
    big(&s);
    let v0 = s.a.total_value();
    let mut booked = 0;
    for _ in 0..10 {
        s.fund(100_000 * USDC);
        s.a.dispatch(&(100_000 * USDC));
        if s.a
            .try_confirm_subscription(&(100_000 * USDC), &(100_990 * TK), &crate::oid(&s.a.env))
            .is_ok()
        {
            booked += 1;
        } else {
            s.a.cancel_transit(&(100_000 * USDC));
        }
    }
    assert!(booked < 10, "every generous fill went through");
    let gained = s.a.total_value() - v0 - 10 * 100_000 * USDC; // every round funded 100k
                                                               // the week's gains stay within 0.1% of the value the budget is measured on
    assert!(gained <= s.a.total_value() * 10 / 10_000, "gained {gained}");
}

#[test]
fn owner_writes_off_units_the_safe_does_not_hold() {
    let s = setup();
    s.fund(1_000 * USDC);
    s.a.dispatch(&(1_000 * USDC));
    s.a.confirm_subscription(&(1_000 * USDC), &(1_000 * TK), &crate::oid(&s.a.env));
    assert!(
        s.a.try_write_off_units(&(10 * TK)).is_err(),
        "vault not paused"
    );
    s.vault.set_paused(&true);
    assert_eq!(
        s.a.try_write_off_units(&(1_001 * TK)),
        Err(Ok(crate::AdapterError::ExceedsUnits.into()))
    );
    s.a.write_off_units(&(10 * TK));
    assert_eq!(s.a.units(), 990 * TK);
    assert_eq!(s.a.total_value(), 990 * USDC);
}

#[test]
#[should_panic]
fn only_owner_writes_off_units() {
    let s = setup();
    s.fund(1_000 * USDC);
    s.a.dispatch(&(1_000 * USDC));
    s.a.confirm_subscription(&(1_000 * USDC), &(1_000 * TK), &crate::oid(&s.a.env));
    s.vault.set_paused(&true);
    s.e.set_auths(&[]);
    s.a.write_off_units(&(10 * TK));
}

#[test]
fn receive_and_book_count_against_the_budget() {
    let s = setup();
    let _t = with_units(&s); // 100 units, budget 0.1 USDC
                             // 49.95 USDC for 50 units: 0.05 short
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 49_950_000, 0);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.loss_window().1, USDC / 20);
    // another 0.06 short is past the 0.1 budget (measured without the minted
    // USDC counted twice)
    // is held unbooked rather than reverting the mint, and booking it is
    // held to the same budget
    let m2 = cctp_message(&s.e, 2, &s.a.address, Some(&s.a.address), 49_940_000, 0);
    s.a.receive_redemption(&(50 * TK), &m2, &ok(&s.e));
    assert_eq!(s.a.unbooked(), 49_940_000 * 10);
    assert_eq!(s.a.units(), 50 * TK);
    assert_eq!(s.a.loss_window().1, USDC / 20);
    assert_eq!(
        s.a.try_book_received(&(50 * TK), &(49_940_000 * 10)),
        Err(Ok(crate::AdapterError::LossBudgetExceeded.into()))
    );
    s.a.set_loss_budget(&20);
    s.a.book_received(&(50 * TK), &(49_940_000 * 10));
    assert_eq!(s.a.loss_window().1, USDC / 20 + USDC * 6 / 100);
}

#[test]
fn the_loss_budget_is_owner_set_capped_and_evented() {
    let s = setup();
    assert_eq!(s.a.loss_budget_bps(), crate::DEFAULT_LOSS_BUDGET_BPS);
    assert_eq!(
        s.a.try_set_loss_budget(&(crate::MAX_LOSS_BUDGET_BPS + 1)),
        Err(Ok(crate::AdapterError::InvalidConfig.into()))
    );
    s.a.set_loss_budget(&25);
    let log = std::format!("{:?}", s.e.events().all().events());
    assert!(log.contains("loss_budget_set"));
    assert_eq!(s.a.loss_budget_bps(), 25);
}

#[test]
#[should_panic]
fn only_owner_sets_the_loss_budget() {
    let s = setup();
    s.e.set_auths(&[]);
    s.a.set_loss_budget(&50);
}

// Property tests (Sunbeam counterparts), sharing this setup.
#[path = "spec_props.rs"]
mod spec_props;

#[test]
fn nothing_is_dispatched_while_the_vault_is_paused() {
    let s = setup();
    s.fund(100 * USDC);
    s.vault.set_paused(&true);
    assert!(s.a.try_dispatch(&(10 * USDC)).is_err());
    s.vault.set_paused(&false);
    s.a.dispatch(&(10 * USDC));
}

#[test]
fn the_price_age_limit_is_capped() {
    let s = setup();
    assert!(s.a.try_set_limits(&(16 * DAY), &100).is_err());
    s.a.set_limits(&(15 * DAY), &100);
}

#[test]
fn a_large_redemption_does_not_lock_the_budget_for_the_rest() {
    // Full-review F3: the budget was measured on what was left after a large
    // redemption, refusing every later one until the window ended.
    let s = setup();
    let _t = with_units(&s);
    s.a.set_loss_budget(&50); // 0.5% of 100 = 0.5 USDC
                              // 90 units for 89.6 USDC: 0.4 lost
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 89_600_000, 0);
    s.a.receive_redemption(&(90 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.units(), 10 * TK);
    // 10 units for 9.95 USDC: 0.05 more, within the 0.5 measured at the start
    let m2 = cctp_message(&s.e, 2, &s.a.address, Some(&s.a.address), 9_950_000, 0);
    s.a.receive_redemption(&(10 * TK), &m2, &ok(&s.e));
    assert_eq!(s.a.units(), 0);
    assert_eq!(s.a.unbooked(), 0);
    assert_eq!(s.a.loss_window().1, 45 * USDC / 100);
}

#[test]
fn unbooked_usdc_can_be_released_with_the_vault_paused() {
    // Full-review F4: unbooked USDC with no units to book it against was
    // stranded, and remove_adapter would leave it outside the books.
    let s = setup();
    let _t = with_units(&s);
    s.price(PRICE_ONE * 2, 101 * DAY); // halts: the receipt is held
    let m = cctp_message(&s.e, 1, &s.a.address, Some(&s.a.address), 50_000_000, 0);
    s.a.receive_redemption(&(50 * TK), &m, &ok(&s.e));
    assert_eq!(s.a.unbooked(), 50 * USDC);
    assert!(
        s.a.try_release_unbooked(&(50 * USDC)).is_err(),
        "needs a pause"
    );
    s.vault.set_paused(&true);
    assert!(s.a.try_release_unbooked(&(51 * USDC)).is_err());
    s.a.release_unbooked(&(50 * USDC));
    assert_eq!(s.a.unbooked(), 0);
    assert_eq!(s.a.available(), 50 * USDC);
}

#[test]
fn a_fill_during_an_unlock_does_not_move_the_value() {
    // Stateful fuzz F1: a fill at the raw price booked the locked part of a
    // NAV rise at once (redemption up, subscription down), front-runnable.
    let s = setup();
    s.oracle.set_unlock_secs(&feed(), &WEEK);
    s.fund(1_000 * USDC);
    s.a.dispatch(&(1_000 * USDC));
    s.a.confirm_subscription(&(500 * USDC), &(500 * TK), &crate::oid(&s.a.env));
    s.price(PRICE_ONE * 1004 / 1000, 101 * DAY); // +0.4%
    s.e.ledger().set_timestamp(101 * DAY + 60);
    s.mint.mint(&s.operator, &(1_000 * USDC));
    let v0 = s.a.total_value();
    // redeem everything at the raw price
    s.a.settle_redemption(&(500 * TK), &(500 * USDC * 1004 / 1000));
    assert!((s.a.total_value() - v0).abs() <= 1);
    // subscribe again at the raw price
    let v1 = s.a.total_value();
    s.a.confirm_subscription(&(251 * USDC), &(250 * TK), &crate::oid(&s.a.env));
    assert!((s.a.total_value() - v1).abs() <= 2 * USDC / 1000 + 1);
    // the difference is released on the oracle's schedule
    s.e.ledger().set_timestamp(101 * DAY + WEEK);
    assert_eq!(s.a.deferred(), 0);
}

#[test]
fn a_carried_loss_is_judged_on_its_own_base() {
    // Tenth-pass review: with the next window's budget measured on what a
    // large redemption left, the carried loss blocked every fill for a week.
    let s = setup();
    s.fund(1_000 * USDC);
    s.a.dispatch(&(1_000 * USDC));
    s.a.confirm_subscription(&(1_000 * USDC), &(1_000 * TK), &crate::oid(&s.a.env));
    s.mint.mint(&s.operator, &(1_000 * USDC));
    let paid = 900 * USDC - 8 * USDC / 10;
    s.a.settle_redemption(&(900 * TK), &paid);
    let vault = Address::generate(&s.e);
    s.a.withdraw(&paid, &vault);
    s.price(PRICE_ONE, 100 * DAY + crate::LOSS_WINDOW_SECS + 1);
    s.a.settle_redemption(&(10 * TK), &(10 * USDC - 1));
    // the next window carries this window's own (small) base, not the old one
    s.price(PRICE_ONE, 100 * DAY + 2 * crate::LOSS_WINDOW_SECS + 3);
    assert!(
        s.a.loss_prev_base() < 200 * USDC,
        "{}",
        s.a.loss_prev_base()
    );
}

// The partner entries and exits go through ERC-4626 rounding and an AUSD/USDC pool
// (about 2.5 bps each way): a fill exactly at a NAV other than 1 already loses
// a few stroops, so a zero budget would refuse every real fill.
#[test]
fn a_zero_loss_budget_refuses_even_a_fill_at_nav() {
    let s = setup();
    s.price(PRICE_ONE * 1_0234 / 1_0000, 100 * DAY + 1);
    s.fund(100_000 * USDC);
    s.a.dispatch(&(100_000 * USDC));
    let at_nav = 50_000 * TK * 1_0000 / 1_0234; // rounded down, as convertToShares does
    let after_swap = at_nav * 99_975 / 100_000;

    s.a.set_loss_budget(&0);
    for units in [at_nav, after_swap] {
        assert_eq!(
            s.a.try_confirm_subscription(&(50_000 * USDC), &units, &crate::oid(&s.a.env)),
            Err(Ok(crate::AdapterError::LossBudgetExceeded.into()))
        );
    }

    s.a.set_loss_budget(&crate::DEFAULT_LOSS_BUDGET_BPS);
    s.a.confirm_subscription(&(50_000 * USDC), &at_nav, &crate::oid(&s.a.env));
    s.a.confirm_subscription(&(50_000 * USDC), &after_swap, &crate::oid(&s.a.env));
    assert_eq!(s.a.in_transit(), 0);
}
