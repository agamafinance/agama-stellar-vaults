#![cfg(test)]
extern crate std;

use agama_interfaces::{AllocationEngineView, Side, VaultLiquidityClient};
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke},
    token::{StellarAssetClient, TokenClient},
    Address, Env, IntoVal, String, TryFromVal, Val, Vec,
};

pub(crate) use crate::{AgamaVaultContract, AgamaVaultContractClient};
use crate::{FeeRates, Guardrails, SettleMode, State, SyncMode, VaultError};

pub(crate) const USDC: i128 = 10_000_000; // 7 decimals
pub(crate) const HOUR: u64 = 3_600;
pub(crate) const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;

/// The error a call must fail with.
macro_rules! fails {
    ($call:expr, $err:expr) => {
        assert_eq!($call.err(), Some(Ok($err.into())))
    };
}

// ---------------------------------------------------------------- mock engine

#[contracttype]
enum MockKey {
    Value,
    Vault,
    Halted,
}

/// Stands in for the Allocation Engine: reports a value and pulls liquidity.
#[contract]
pub struct MockEngine;

#[contractimpl]
impl MockEngine {
    pub fn set_vault(e: Env, vault: Address) {
        e.storage().instance().set(&MockKey::Vault, &vault);
    }
    pub fn set_value(e: Env, value: i128) {
        e.storage().instance().set(&MockKey::Value, &value);
    }
    pub fn set_halted(e: Env, halted: bool) {
        e.storage().instance().set(&MockKey::Halted, &halted);
    }
    /// Pulls `amount` from the vault and books it as deployed value.
    pub fn pull(e: Env, amount: i128) {
        let vault: Address = e.storage().instance().get(&MockKey::Vault).unwrap();
        let v: i128 = e.storage().instance().get(&MockKey::Value).unwrap_or(0);
        VaultLiquidityClient::new(&e, &vault).release(&amount, &e.current_contract_address(), &v);
        e.storage().instance().set(&MockKey::Value, &(v + amount));
    }
}

#[contractimpl]
impl AllocationEngineView for MockEngine {
    fn total_value(e: Env) -> i128 {
        if e.storage()
            .instance()
            .get(&MockKey::Halted)
            .unwrap_or(false)
        {
            panic!("stale price");
        }
        e.storage().instance().get(&MockKey::Value).unwrap_or(0)
    }
    fn value_for(e: Env, _side: Side, _max_age: u64) -> i128 {
        Self::total_value(e)
    }
}

// ---------------------------------------------------------------- setup

pub(crate) struct Setup<'a> {
    pub e: Env,
    pub owner: Address,
    pub manager: Address,
    pub settler: Address,
    pub fees: Address,
    pub usdc: TokenClient<'a>,
    pub usdc_admin: StellarAssetClient<'a>,
    pub vault: AgamaVaultContractClient<'a>,
    pub engine: MockEngineClient<'a>,
}

pub(crate) fn setup_in<'a>(e: Env, rates: FeeRates) -> Setup<'a> {
    e.mock_all_auths();
    e.ledger().set_timestamp(100 * DAY);
    let owner = Address::generate(&e);
    let manager = Address::generate(&e);
    let settler = Address::generate(&e);
    let fees = Address::generate(&e);
    let sac = e.register_stellar_asset_contract_v2(owner.clone());
    let vault_id = e.register(
        AgamaVaultContract,
        (
            owner.clone(),
            sac.address(),
            String::from_str(&e, "Agama USD"),
            String::from_str(&e, "agUSD"),
            manager.clone(),
            settler.clone(),
            fees.clone(),
            rates,
        ),
    );
    let vault = AgamaVaultContractClient::new(&e, &vault_id);
    let engine_id = e.register(MockEngine, ());
    let engine = MockEngineClient::new(&e, &engine_id);
    engine.set_vault(&vault_id);
    vault.set_engine(&engine_id);
    Setup {
        usdc: TokenClient::new(&e, &sac.address()),
        usdc_admin: StellarAssetClient::new(&e, &sac.address()),
        e,
        owner,
        manager,
        settler,
        fees,
        vault,
        engine,
    }
}

fn setup<'a>() -> Setup<'a> {
    setup_in(Env::default(), FeeRates::default())
}

fn setup_with<'a>(rates: FeeRates) -> Setup<'a> {
    setup_in(Env::default(), rates)
}

impl Setup<'_> {
    pub fn user(&self, usdc: i128) -> Address {
        let u = Address::generate(&self.e);
        self.usdc_admin.mint(&u, &usdc);
        u
    }
    pub fn pass(&self, secs: u64) {
        self.e.ledger().with_mut(|l| {
            l.timestamp += secs;
            l.sequence_number += (secs / 5) as u32;
        });
    }
    pub fn none(&self) -> Vec<(Address, i128)> {
        Vec::new(&self.e)
    }
    /// Picks, put in the order `settle` wants.
    pub fn picks(&self, picks: &[(&Address, i128)]) -> Vec<(Address, i128)> {
        let mut p: std::vec::Vec<_> = picks.to_vec();
        p.sort_by(|a, b| a.0.cmp(b.0));
        let mut v = Vec::new(&self.e);
        for (c, shares) in p {
            v.push_back((c.clone(), shares));
        }
        v
    }
    /// Proposes the live valuation.
    pub fn propose(&self) -> i128 {
        let v = self.vault.live_valuation();
        self.vault.propose_valuation(&v);
        v
    }
    /// Proposes and settles the live valuation.
    pub fn settle(&self, mode: SettleMode, picks: &[(&Address, i128)]) {
        let v = self.propose();
        self.vault.settle(&v, &mode, &self.picks(picks));
    }
    pub fn request(&self, u: &Address, assets: i128) -> u64 {
        self.vault.request_deposit(&assets, u, u)
    }
    pub fn claim_shares(&self, u: &Address) -> i128 {
        let a = self.vault.claimable_deposit_request(u);
        self.vault.deposit(&a, u, u, u)
    }
    pub fn claim_assets(&self, u: &Address) -> i128 {
        let s = self.vault.claimable_redeem_request(u);
        self.vault.redeem(&s, u, u, u)
    }
    /// A holder of `usdc` settled now.
    pub fn holder(&self, usdc: i128) -> Address {
        let u = self.user(usdc);
        self.request(&u, usdc);
        self.settle(SettleMode::Deposit, &[]);
        self.claim_shares(&u);
        u
    }
    fn exit(&self, u: &Address, shares: i128) -> u64 {
        self.vault.request_redeem(&shares, u, u)
    }
    /// An adapter sends capital back to the vault.
    pub fn return_capital(&self, amount: i128) {
        self.usdc_admin.mint(&self.vault.address, &amount);
        self.engine.set_value(&(self.engine.total_value() - amount));
    }
    /// Synchronous operations on, valuation fresh for a day.
    fn sync_on(&self) {
        self.vault.set_sync_mode(&SyncMode::Both);
        self.vault.set_total_assets_lifespan(&DAY);
        self.settle(SettleMode::None, &[]);
    }
    /// Only `who` signs, only this call.
    fn only(&self, who: &Address, f: &'static str, args: Vec<Val>) {
        let who = std::boxed::Box::leak(std::boxed::Box::new(who.clone()));
        let contract = std::boxed::Box::leak(std::boxed::Box::new(self.vault.address.clone()));
        let invoke = std::boxed::Box::leak(std::boxed::Box::new(MockAuthInvoke {
            contract,
            fn_name: f,
            args,
            sub_invokes: &[],
        }));
        self.e.mock_auths(&[MockAuth {
            address: who,
            invoke,
        }]);
    }
}

// ---------------------------------------------------------------- deployment

#[test]
fn launch_settings() {
    let s = setup();
    let v = &s.vault;
    assert_eq!(v.query_asset(), s.usdc.address);
    assert_eq!(v.decimals(), 7);
    assert_eq!(v.symbol(), String::from_str(&s.e, "agUSD"));
    assert_eq!(v.get_owner(), Some(s.owner.clone()));
    assert_eq!(v.valuation_manager(), s.manager);
    assert_eq!(v.settler(), s.settler);
    assert_eq!(v.fee_receiver(), s.fees);
    assert_eq!(v.sync_mode(), SyncMode::None);
    assert_eq!(v.total_assets_lifespan(), 0);
    assert!(v.redeem_cherry_pick());
    assert!(v.guardrails_active());
    assert_eq!(
        v.guardrails(),
        Guardrails {
            upper_rate: 10_000,
            lower_rate: -5_000
        }
    );
    assert_eq!(v.fee_rates(), FeeRates::default());
    assert_eq!(v.max_nav_gap_bps(), 50);
    assert_eq!(v.max_cap(), i128::MAX);
    assert_eq!(v.min_deposit(), USDC);
    assert_eq!(v.min_redeem(), USDC);
    assert_eq!(v.epoch_ids(), (1, 2));
    assert_eq!(v.state(), State::Open);
    assert_eq!(v.total_assets(), 0);
}

/// Explorers read the symbol under the key of the Stellar token SDK.
#[test]
fn the_metadata_is_also_stored_for_explorers() {
    let s = setup();
    let v = &s.vault;
    let stored: crate::storage::TokenMetadata = s.e.as_contract(&v.address, || {
        s.e.storage()
            .instance()
            .get(&soroban_sdk::symbol_short!("METADATA"))
            .unwrap()
    });
    assert_eq!(stored.symbol, v.symbol());
    assert_eq!(stored.name, v.name());
    assert_eq!(stored.decimal, v.decimals());
}

#[test]
#[should_panic]
fn the_constructor_refuses_a_rate_above_its_cap() {
    setup_with(FeeRates {
        exit: 201,
        ..FeeRates::default()
    });
}

// ---------------------------------------------------------------- deposits

#[test]
fn deposit_cycle() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let epoch = s.request(&alice, 100 * USDC);
    assert_eq!(epoch, 1);
    // on the vault, but nobody's yet
    assert_eq!(s.usdc.balance(&s.vault.address), 100 * USDC);
    assert_eq!(s.vault.pending_assets(), 100 * USDC);
    assert_eq!(s.vault.liquid_assets(), 0);
    assert_eq!(s.vault.live_valuation(), 0);
    assert_eq!(s.vault.pending_deposit_request(&alice), 100 * USDC);
    assert_eq!(s.vault.max_deposit(&alice), 0);

    s.settle(SettleMode::Deposit, &[]);
    assert_eq!(s.vault.pending_deposit_request(&alice), 0);
    assert_eq!(s.vault.claimable_deposit_request(&alice), 100 * USDC);
    assert_eq!(s.vault.max_deposit(&alice), 100 * USDC);
    assert_eq!(s.vault.max_mint(&alice), 100 * USDC);
    assert_eq!(s.vault.total_assets(), 100 * USDC);
    assert_eq!(s.vault.liquid_assets(), 100 * USDC);
    assert_eq!(s.vault.pending_assets(), 0);
    // in custody until claimed
    assert_eq!(s.vault.balance(&s.vault.address), 100 * USDC);

    assert_eq!(s.claim_shares(&alice), 100 * USDC);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
    assert_eq!(s.vault.balance(&s.vault.address), 0);
    assert_eq!(s.vault.claimable_deposit_request(&alice), 0);

    let id = s.vault.epoch_settle_id(&epoch).unwrap();
    let d = s.vault.settle_data(&id).unwrap();
    assert_eq!((d.assets, d.shares), (100 * USDC, 100 * USDC));
    assert_eq!(d.settled_at, s.e.ledger().timestamp());
}

#[test]
fn a_deposit_is_paid_the_price_of_its_settlement_whenever_it_claims() {
    let s = setup();
    s.holder(100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.pass(WEEK);
    s.engine.set_value(&(101 * USDC));
    let bob = s.user(101 * USDC);
    s.request(&bob, 101 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    // the price moves on before the claim
    s.pass(WEEK);
    s.engine.set_value(&(102 * USDC));
    s.settle(SettleMode::None, &[]);
    let shares = s.claim_shares(&bob);
    assert!((100 * USDC - 1..=100 * USDC).contains(&shares), "{shares}");
}

#[test]
fn deposits_can_be_claimed_in_parts_by_assets_or_shares() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.request(&alice, 100 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    assert_eq!(
        s.vault.deposit(&(30 * USDC), &alice, &alice, &alice),
        30 * USDC
    );
    assert_eq!(
        s.vault.mint(&(20 * USDC), &alice, &alice, &alice),
        20 * USDC
    );
    assert_eq!(s.vault.claimable_deposit_request(&alice), 50 * USDC);
    fails!(
        s.vault
            .try_deposit(&(50 * USDC + 1), &alice, &alice, &alice),
        VaultError::ExceedsClaimable
    );
    fails!(
        s.vault.try_mint(&(50 * USDC + 1), &alice, &alice, &alice),
        VaultError::ExceedsClaimable
    );
    s.claim_shares(&alice);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
}

#[test]
fn late_requests_join_the_next_epoch() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    assert_eq!(s.request(&alice, 100 * USDC), 1);
    let v = s.propose();
    assert_eq!(s.vault.epoch_ids(), (3, 2));
    assert_eq!(s.request(&bob, 100 * USDC), 3);
    s.vault.settle(&v, &SettleMode::Both, &s.none());
    assert_eq!(s.vault.claimable_deposit_request(&alice), 100 * USDC);
    assert_eq!(s.vault.claimable_deposit_request(&bob), 0);
    assert_eq!(s.vault.pending_deposit_request(&bob), 100 * USDC);
    assert_eq!(s.vault.pending_assets(), 100 * USDC);
    s.settle(SettleMode::Both, &[]);
    assert_eq!(s.vault.claimable_deposit_request(&bob), 100 * USDC);
}

#[test]
fn a_new_proposal_takes_in_the_requests_made_since_the_last_one() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.request(&alice, 100 * USDC);
    s.propose();
    s.request(&bob, 100 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    assert_eq!(s.vault.claimable_deposit_request(&alice), 100 * USDC);
    assert_eq!(s.vault.claimable_deposit_request(&bob), 100 * USDC);
}

#[test]
fn one_open_request_per_controller() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.request(&alice, 10 * USDC);
    // the same epoch: the request grows
    s.request(&alice, 10 * USDC);
    assert_eq!(s.vault.pending_deposit_request(&alice), 20 * USDC);
    let v = s.propose();
    fails!(
        s.vault.try_request_deposit(&USDC, &alice, &alice),
        VaultError::OnlyOneRequest
    );
    s.vault.settle(&v, &SettleMode::Deposit, &s.none());
    // the settled request is claimed first, to its controller
    s.request(&alice, 10 * USDC);
    assert_eq!(s.vault.balance(&alice), 20 * USDC);
    assert_eq!(s.vault.claimable_deposit_request(&alice), 0);
    assert_eq!(s.vault.pending_deposit_request(&alice), 10 * USDC);
}

/// One request per side: anyone else could take the place with a dust one,
/// or send the request there to the back of the line.
#[test]
fn only_the_controller_or_its_operator_makes_a_request() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let mallory = s.holder(100 * USDC);
    s.usdc_admin.mint(&mallory, &(100 * USDC));
    let refused = |victim: &Address| {
        fails!(
            s.vault.try_request_redeem(&USDC, victim, &mallory),
            VaultError::NotOperator
        );
        fails!(
            s.vault.try_request_deposit(&USDC, victim, &mallory),
            VaultError::NotOperator
        );
    };
    refused(&alice); // nothing waits
    s.usdc_admin.mint(&alice, &(10 * USDC));
    s.request(&alice, 10 * USDC);
    s.exit(&alice, 50 * USDC);
    refused(&alice); // something waits
    s.settle(SettleMode::Both, &[(&alice, 50 * USDC)]);
    refused(&alice); // something is claimable: it is not claimed for her
    assert_eq!(s.vault.claimable_redeem_request(&alice), 50 * USDC);
    s.vault.set_operator(&alice, &mallory, &true);
    s.vault.request_redeem(&USDC, &alice, &mallory);
    s.vault.request_deposit(&USDC, &alice, &mallory);
    assert_eq!(s.vault.pending_redeem_request(&alice), USDC);
    assert_eq!(s.vault.pending_deposit_request(&alice), USDC);
}

#[test]
fn dust_redemptions_are_refused() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    fails!(
        s.vault.try_request_redeem(&(USDC - 1), &alice, &alice),
        VaultError::BelowMinRedeem
    );
    // the minimum is on the request as stored
    s.exit(&alice, USDC);
    s.exit(&alice, 1);
    assert_eq!(s.vault.pending_redeem_request(&alice), USDC + 1);
    // what a partial pick leaves may be smaller, and is still paid
    s.settle(SettleMode::Redeem, &[(&alice, USDC)]);
    s.settle(SettleMode::Redeem, &[(&alice, 1)]);
    assert_eq!(s.claim_assets(&alice), USDC + 1);
    s.vault.set_min_redeem(&(5 * USDC));
    fails!(
        s.vault.try_request_redeem(&(4 * USDC), &alice, &alice),
        VaultError::BelowMinRedeem
    );
    s.vault.set_min_redeem(&0);
    s.exit(&alice, 1);
    fails!(s.vault.try_set_min_redeem(&-1), VaultError::InvalidSetting);
}

#[test]
fn cap_and_minimum() {
    let s = setup();
    let alice = s.user(1_000 * USDC);
    s.vault.set_max_cap(&(100 * USDC));
    s.vault.set_min_deposit(&(10 * USDC));
    fails!(
        s.vault.try_request_deposit(&(9 * USDC), &alice, &alice),
        VaultError::BelowMinDeposit
    );
    s.request(&alice, 60 * USDC);
    // waiting deposits count
    fails!(
        s.vault.try_request_deposit(&(41 * USDC), &alice, &alice),
        VaultError::MaxCapReached
    );
    // the minimum is on the whole request
    s.request(&alice, USDC);
    s.settle(SettleMode::Deposit, &[]);
    fails!(
        s.vault.try_request_deposit(&(40 * USDC), &alice, &alice),
        VaultError::MaxCapReached
    );
    // 0 closes deposits, not exits
    s.vault.set_max_cap(&0);
    fails!(
        s.vault.try_request_deposit(&(10 * USDC), &alice, &alice),
        VaultError::MaxCapReached
    );
    s.claim_shares(&alice);
    s.exit(&alice, 10 * USDC);
    s.settle(SettleMode::Redeem, &[(&alice, 10 * USDC)]);
    assert_eq!(s.claim_assets(&alice), 10 * USDC);
}

// ---------------------------------------------------------------- redemptions

#[test]
fn redeem_cycle() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    assert_eq!(s.exit(&alice, 40 * USDC), 2);
    assert_eq!(s.vault.balance(&alice), 60 * USDC);
    assert_eq!(s.vault.pending_shares(), 40 * USDC);
    assert_eq!(s.vault.pending_redeem_request(&alice), 40 * USDC);
    assert_eq!(s.vault.max_redeem(&alice), 0);

    s.settle(SettleMode::Redeem, &[(&alice, 40 * USDC)]);
    assert_eq!(s.vault.pending_shares(), 0);
    assert_eq!(s.vault.total_supply(), 60 * USDC);
    assert_eq!(s.vault.total_assets(), 60 * USDC);
    assert_eq!(s.vault.reserved_assets(), 40 * USDC);
    assert_eq!(s.vault.liquid_assets(), 60 * USDC);
    assert_eq!(s.vault.claimable_redeem_request(&alice), 40 * USDC);
    assert_eq!(s.vault.max_redeem(&alice), 40 * USDC);
    assert_eq!(s.vault.max_withdraw(&alice), 40 * USDC);

    assert_eq!(
        s.vault.withdraw(&(15 * USDC), &alice, &alice, &alice),
        15 * USDC
    );
    assert_eq!(s.claim_assets(&alice), 25 * USDC);
    assert_eq!(s.usdc.balance(&alice), 40 * USDC);
    assert_eq!(s.vault.reserved_assets(), 0);
}

#[test]
fn a_whale_does_not_block_small_redemptions() {
    let s = setup();
    let whale = s.holder(1_000_000 * USDC);
    let small = s.holder(100 * USDC);
    s.engine.pull(&(1_000_000 * USDC));
    // 100 USDC liquid
    s.exit(&whale, 1_000_000 * USDC);
    s.exit(&small, 60 * USDC);
    // the whale whole: not covered, and everything reverts
    let v = s.propose();
    fails!(
        s.vault.try_settle(
            &v,
            &SettleMode::Redeem,
            &s.picks(&[(&whale, 1_000_000 * USDC), (&small, 60 * USDC)])
        ),
        VaultError::InsufficientLiquidity
    );
    assert_eq!(s.vault.proposed_valuation(), Some(v));
    // the small one whole and part of the whale
    s.vault.settle(
        &v,
        &SettleMode::Redeem,
        &s.picks(&[(&whale, 40 * USDC), (&small, 60 * USDC)]),
    );
    assert_eq!(s.claim_assets(&small), 60 * USDC);
    assert_eq!(s.claim_assets(&whale), 40 * USDC);
    assert_eq!(s.vault.pending_redeem_request(&whale), 999_960 * USDC);
    assert_eq!(s.vault.liquid_assets(), 0);
}

/// Two picks at two prices: each part is paid at the price of its own
/// settlement, and the claimable part can be taken while the rest waits.
#[test]
fn partial_picks_are_each_paid_at_their_own_price() {
    for claim_between in [false, true] {
        let s = setup();
        let alice = s.holder(1_000 * USDC);
        s.holder(1_000 * USDC);
        s.engine.pull(&(1_000 * USDC));
        s.exit(&alice, 1_000 * USDC);
        let first = s.vault.open_requests(&alice).1.unwrap();
        // 1.00
        s.settle(SettleMode::Redeem, &[(&alice, 400 * USDC)]);
        assert_eq!(s.vault.claimable_redeem_request(&alice), 400 * USDC);
        assert_eq!(s.vault.pending_redeem_request(&alice), 600 * USDC);
        // the rest keeps its place
        let rest = s.vault.open_requests(&alice).1.unwrap();
        assert_eq!(
            (rest.epoch, rest.requested_at, rest.seq),
            (first.epoch, first.requested_at, first.seq)
        );
        let mut got = 0;
        if claim_between {
            got += s.claim_assets(&alice);
            assert_eq!(got, 400 * USDC);
            assert_eq!(s.vault.pending_redeem_request(&alice), 600 * USDC);
        }
        // 1600 shares, value 1600 -> 1616: +1%
        s.pass(WEEK);
        s.engine.set_value(&(1_016 * USDC));
        s.settle(SettleMode::Redeem, &[(&alice, 500 * USDC)]);
        let claimable = if claim_between { 500 } else { 900 };
        assert_eq!(s.vault.claimable_redeem_request(&alice), claimable * USDC);
        assert_eq!(s.vault.pending_redeem_request(&alice), 100 * USDC);
        got += s.claim_assets(&alice);
        // 400 at 1.00 + 500 at 1.01
        assert!((905 * USDC - 1..=905 * USDC).contains(&got), "{got}");
        assert_eq!(s.usdc.balance(&alice), got);
    }
}

#[test]
fn a_claim_merging_two_prices_is_paid_whole_in_parts() {
    let s = setup();
    let alice = s.holder(1_000 * USDC);
    s.holder(1_000 * USDC);
    s.exit(&alice, 1_000 * USDC);
    s.settle(SettleMode::Redeem, &[(&alice, 333_333_333)]);
    s.pass(WEEK);
    s.usdc_admin.mint(&s.vault.address, &(7 * USDC));
    s.settle(SettleMode::Redeem, &[(&alice, 777_777_777)]);
    let owed = s.vault.max_withdraw(&alice);
    let mut got = 0;
    got += s.vault.redeem(&1, &alice, &alice, &alice);
    got += s.vault.redeem(&123_456_789, &alice, &alice, &alice);
    s.vault.withdraw(&98_765_432, &alice, &alice, &alice);
    got += 98_765_432;
    got += s.claim_assets(&alice);
    assert_eq!(got, owed);
    assert_eq!(s.usdc.balance(&alice), owed);
}

/// A Stellar account without a USDC trustline: a transfer to it fails.
#[test]
fn an_account_without_a_trustline_does_not_block_a_settlement() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    let bare = account(&s.e, 7);
    s.vault.transfer(&alice, &bare, &(100 * USDC));
    s.exit(&bare, 100 * USDC);
    s.exit(&bob, 100 * USDC);
    s.settle(
        SettleMode::Redeem,
        &[(&bare, 60 * USDC), (&bob, 100 * USDC)],
    );
    assert_eq!(s.claim_assets(&bob), 100 * USDC);
    let shares = s.vault.claimable_redeem_request(&bare);
    assert_eq!(shares, 60 * USDC);
    assert!(s.vault.try_redeem(&shares, &bare, &bare, &bare).is_err());
    // its USDC waits, and can go to another account
    let other = Address::generate(&s.e);
    assert_eq!(s.vault.redeem(&shares, &other, &bare, &bare), 60 * USDC);
    assert_eq!(s.usdc.balance(&other), 60 * USDC);
}

fn account(e: &Env, b: u8) -> Address {
    use soroban_sdk::xdr::{AccountId, PublicKey, ScAddress, Uint256};
    let a = AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([b; 32])));
    Address::try_from_val(e, &ScAddress::Account(a)).unwrap()
}

#[test]
fn picks_are_checked() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    let late = s.holder(100 * USDC);
    s.exit(&alice, 50 * USDC);
    s.exit(&bob, 50 * USDC);
    let v = s.propose();
    s.exit(&late, 50 * USDC);
    let sorted = s.picks(&[(&alice, USDC), (&bob, USDC)]);
    let mut reversed = s.none();
    reversed.push_back(sorted.get(1).unwrap());
    reversed.push_back(sorted.get(0).unwrap());
    let twice = s.picks(&[(&alice, USDC), (&alice, USDC)]);
    let redeem = SettleMode::Redeem;
    for p in [reversed, twice] {
        fails!(
            s.vault.try_settle(&v, &redeem, &p),
            VaultError::PicksNotSorted
        );
    }
    for p in [
        s.picks(&[(&alice, 50 * USDC + 1)]),
        s.picks(&[(&alice, 0)]),
        s.picks(&[(&alice, -1)]),
        s.picks(&[(&late, USDC)]),    // made after the proposal
        s.picks(&[(&s.owner, USDC)]), // no request
    ] {
        fails!(s.vault.try_settle(&v, &redeem, &p), VaultError::InvalidPick);
    }
    // picks only with a redeem side
    for mode in [SettleMode::Deposit, SettleMode::None] {
        fails!(
            s.vault.try_settle(&v, &mode, &sorted),
            VaultError::InvalidPick
        );
    }
    s.vault.settle(&v, &redeem, &sorted);
}

/// The order `settle` wants, as an off-chain settler must reproduce it:
/// accounts before contracts, then the raw 32 bytes. Not the order of the
/// strkeys, where contracts (`C..`) come before accounts (`G..`).
#[test]
fn picks_order_is_accounts_first_then_raw_bytes() {
    let e = Env::default();
    let account = |b| account(&e, b);
    let contract = |b: u8| {
        use soroban_sdk::xdr::{ContractId, Hash, ScAddress};
        Address::try_from_val(&e, &ScAddress::Contract(ContractId(Hash([b; 32])))).unwrap()
    };
    let order = [
        account(0),
        account(1),
        account(255),
        contract(0),
        contract(1),
        contract(255),
    ];
    for w in order.windows(2) {
        assert!(w[0] < w[1]);
    }
}

#[test]
fn deposits_fund_redemptions_in_the_same_settlement() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.exit(&alice, 80 * USDC);
    let bob = s.user(90 * USDC);
    s.request(&bob, 90 * USDC);
    assert_eq!(s.vault.liquid_assets(), 0);
    let v = s.propose();
    // alone, the redemption has no USDC
    fails!(
        s.vault
            .try_settle(&v, &SettleMode::Redeem, &s.picks(&[(&alice, 80 * USDC)])),
        VaultError::InsufficientLiquidity
    );
    s.vault
        .settle(&v, &SettleMode::Both, &s.picks(&[(&alice, 80 * USDC)]));
    assert_eq!(s.claim_assets(&alice), 80 * USDC);
    assert_eq!(s.claim_shares(&bob), 90 * USDC);
    assert_eq!(s.vault.liquid_assets(), 10 * USDC);
}

/// Cherry-pick off: the whole epoch or nothing, and the deposit side does not
/// wait for it.
#[test]
fn without_cherry_pick_an_epoch_is_paid_whole_or_not_at_all() {
    let s = setup();
    s.vault.set_redeem_cherry_pick(&false);
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    s.engine.pull(&(150 * USDC));
    s.exit(&alice, 40 * USDC);
    s.exit(&bob, 20 * USDC);
    let carol = s.user(5 * USDC);
    s.request(&carol, 5 * USDC);
    let v = s.propose();
    for mode in [SettleMode::Redeem, SettleMode::Both] {
        fails!(
            s.vault.try_settle(&v, &mode, &s.none()),
            VaultError::InsufficientLiquidity
        );
    }
    s.vault.settle(&v, &SettleMode::Deposit, &s.none());
    assert_eq!(s.vault.claimable_deposit_request(&carol), 5 * USDC);
    assert_eq!(s.vault.pending_redeem_request(&alice), 40 * USDC);
    s.return_capital(20 * USDC);
    // a later request joins the same settlement at the next proposal
    s.exit(&carol_with_shares(&s, &carol), 5 * USDC);
    s.settle(SettleMode::Both, &[]);
    assert_eq!(s.claim_assets(&alice), 40 * USDC);
    assert_eq!(s.claim_assets(&bob), 20 * USDC);
    assert_eq!(s.claim_assets(&carol), 5 * USDC);
    // a regular request cannot be picked
    s.exit(&alice, USDC);
    let v = s.propose();
    fails!(
        s.vault
            .try_settle(&v, &SettleMode::Redeem, &s.picks(&[(&alice, USDC)])),
        VaultError::InvalidPick
    );
}

fn carol_with_shares(s: &Setup, carol: &Address) -> Address {
    s.claim_shares(carol);
    carol.clone()
}

#[test]
fn switching_cherry_pick_keeps_the_requests_already_made() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    s.exit(&alice, 10 * USDC);
    s.vault.set_redeem_cherry_pick(&false);
    s.exit(&bob, 10 * USDC);
    // another kind of request: the first one goes first
    fails!(
        s.vault.try_request_redeem(&USDC, &alice, &alice),
        VaultError::OnlyOneRequest
    );
    // bob is settled with his epoch, alice needs a pick
    s.settle(SettleMode::Redeem, &[]);
    assert_eq!(s.vault.claimable_redeem_request(&bob), 10 * USDC);
    assert_eq!(s.vault.claimable_redeem_request(&alice), 0);
    s.settle(SettleMode::Redeem, &[(&alice, 10 * USDC)]);
    assert_eq!(s.vault.claimable_redeem_request(&alice), 10 * USDC);
}

// ---------------------------------------------------------------- cancelling

#[test]
fn a_request_is_cancelled_until_a_proposal_freezes_it() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.user(50 * USDC);
    s.exit(&alice, 30 * USDC);
    s.request(&bob, 50 * USDC);
    s.vault.cancel_request_redeem(&alice);
    s.vault.cancel_request_deposit(&bob);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
    assert_eq!(s.usdc.balance(&bob), 50 * USDC);
    assert_eq!((s.vault.pending_assets(), s.vault.pending_shares()), (0, 0));
    fails!(
        s.vault.try_cancel_request_deposit(&bob),
        VaultError::RequestNotFound
    );

    s.exit(&alice, 30 * USDC);
    s.request(&bob, 50 * USDC);
    let v = s.propose();
    fails!(
        s.vault.try_cancel_request_redeem(&alice),
        VaultError::RequestNotCancelable
    );
    fails!(
        s.vault.try_cancel_request_deposit(&bob),
        VaultError::RequestNotCancelable
    );
    // a request made after the proposal is not frozen by it
    let carol = s.user(USDC);
    s.request(&carol, USDC);
    s.vault.cancel_request_deposit(&carol);

    s.vault
        .settle(&v, &SettleMode::Both, &s.picks(&[(&alice, 30 * USDC)]));
    fails!(
        s.vault.try_cancel_request_redeem(&alice),
        VaultError::RequestNotCancelable
    );
    fails!(
        s.vault.try_cancel_request_deposit(&bob),
        VaultError::RequestNotCancelable
    );
}

#[test]
fn a_settlement_without_a_side_lets_its_requests_go() {
    for cherry in [true, false] {
        let s = setup();
        s.vault.set_redeem_cherry_pick(&cherry);
        let alice = s.holder(100 * USDC);
        let bob = s.user(50 * USDC);
        let carol = s.user(50 * USDC);
        s.exit(&alice, 30 * USDC);
        s.request(&bob, 50 * USDC);
        s.request(&carol, 50 * USDC);
        s.settle(SettleMode::None, &[]);
        s.vault.cancel_request_redeem(&alice);
        s.vault.cancel_request_deposit(&bob);
        assert_eq!(s.usdc.balance(&bob), 50 * USDC);
        // the next settlement counts only who stayed
        s.settle(SettleMode::Both, &[]);
        assert_eq!(s.vault.total_assets(), 150 * USDC);
        assert_eq!(s.vault.claimable_deposit_request(&carol), 50 * USDC);
        assert_eq!(s.vault.claimable_deposit_request(&bob), 0);
        assert_eq!(s.vault.pending_shares(), 0);
    }
}

#[test]
fn a_partly_picked_redemption_cancels_only_what_waits() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.exit(&alice, 100 * USDC);
    s.settle(SettleMode::Redeem, &[(&alice, 40 * USDC)]);
    s.vault.cancel_request_redeem(&alice);
    assert_eq!(s.vault.balance(&alice), 60 * USDC);
    assert_eq!(s.vault.claimable_redeem_request(&alice), 40 * USDC);
    assert_eq!(s.claim_assets(&alice), 40 * USDC);
}

// ---------------------------------------------------------------- claims

#[test]
fn anyone_claims_for_a_controller_but_only_to_it() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let keeper = Address::generate(&s.e);
    s.usdc_admin.mint(&alice, &(10 * USDC));
    s.request(&alice, 10 * USDC);
    s.exit(&alice, 50 * USDC);
    s.settle(SettleMode::Both, &[(&alice, 50 * USDC)]);
    fails!(
        s.vault.try_deposit(&(10 * USDC), &keeper, &alice, &keeper),
        VaultError::NotOperator
    );
    fails!(
        s.vault.try_redeem(&(50 * USDC), &keeper, &alice, &keeper),
        VaultError::NotOperator
    );
    fails!(
        s.vault.try_withdraw(&USDC, &keeper, &alice, &keeper),
        VaultError::NotOperator
    );
    s.vault.deposit(&(10 * USDC), &alice, &alice, &keeper);
    s.vault.redeem(&(20 * USDC), &alice, &alice, &keeper);
    assert_eq!(s.usdc.balance(&alice), 20 * USDC);
    // an operator chooses the receiver
    s.vault.set_operator(&alice, &keeper, &true);
    assert!(s.vault.is_operator(&alice, &keeper));
    s.vault.redeem(&(10 * USDC), &keeper, &alice, &keeper);
    assert_eq!(s.usdc.balance(&keeper), 10 * USDC);
    s.vault.set_operator(&alice, &keeper, &false);
    fails!(
        s.vault.try_redeem(&(10 * USDC), &keeper, &alice, &keeper),
        VaultError::NotOperator
    );
}

#[test]
fn a_claim_needs_the_signature_of_its_operator() {
    let s = setup();
    let alice = s.user(10 * USDC);
    s.request(&alice, 10 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    let mallory = Address::generate(&s.e);
    // mallory signs, and names alice as the operator
    let args = (10 * USDC, mallory.clone(), alice.clone(), alice.clone()).into_val(&s.e);
    s.only(&mallory, "deposit", args);
    assert!(s
        .vault
        .try_deposit(&(10 * USDC), &mallory, &alice, &alice)
        .is_err());
}

#[test]
fn requests_and_cancels_need_the_right_signature() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.exit(&alice, 10 * USDC);
    let mallory = Address::generate(&s.e);
    let args = (USDC, mallory.clone(), alice.clone()).into_val(&s.e);
    s.only(&mallory, "request_redeem", args);
    assert!(s.vault.try_request_redeem(&USDC, &mallory, &alice).is_err());
    s.only(
        &mallory,
        "cancel_request_redeem",
        (alice.clone(),).into_val(&s.e),
    );
    assert!(s.vault.try_cancel_request_redeem(&alice).is_err());
    let args = (alice.clone(), mallory.clone(), true).into_val(&s.e);
    s.only(&mallory, "set_operator", args);
    assert!(s.vault.try_set_operator(&alice, &mallory, &true).is_err());
}

#[test]
fn previews_are_disabled_and_max_views_are_the_claimable_amounts() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    fails!(s.vault.try_preview_deposit(&1), VaultError::PreviewDisabled);
    fails!(s.vault.try_preview_mint(&1), VaultError::PreviewDisabled);
    fails!(s.vault.try_preview_redeem(&1), VaultError::PreviewDisabled);
    fails!(
        s.vault.try_preview_withdraw(&1),
        VaultError::PreviewDisabled
    );
    s.usdc_admin.mint(&alice, &(10 * USDC));
    s.request(&alice, 10 * USDC);
    s.exit(&alice, 20 * USDC);
    let max = || {
        (
            s.vault.max_deposit(&alice),
            s.vault.max_mint(&alice),
            s.vault.max_withdraw(&alice),
            s.vault.max_redeem(&alice),
        )
    };
    assert_eq!(max(), (0, 0, 0, 0));
    s.settle(SettleMode::Both, &[(&alice, 20 * USDC)]);
    assert_eq!(max(), (10 * USDC, 10 * USDC, 20 * USDC, 20 * USDC));
    s.vault.pause(&s.owner);
    assert_eq!(max(), (0, 0, 0, 0));
    assert_eq!(s.vault.claimable_redeem_request(&alice), 20 * USDC);
}

// ---------------------------------------------------------------- valuation

#[test]
fn total_assets_is_the_settled_number() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.engine.pull(&(60 * USDC));
    assert_eq!(s.vault.total_assets(), 100 * USDC);
    s.pass(WEEK);
    s.engine.set_value(&(61 * USDC));
    // the price moved: the live view sees it, the vault waits
    assert_eq!(s.vault.live_valuation(), 101 * USDC);
    assert_eq!(s.vault.total_assets(), 100 * USDC);
    assert_eq!(s.vault.convert_to_assets(&(100 * USDC)), 100 * USDC);
    s.settle(SettleMode::None, &[]);
    assert_eq!(s.vault.total_assets(), 101 * USDC);
    assert_eq!(s.vault.last_settlement(), s.e.ledger().timestamp());
    let _ = alice;
}

#[test]
fn a_proposal_far_from_the_live_valuation_is_refused() {
    let s = setup();
    s.holder(1_000 * USDC);
    s.pass(WEEK);
    // 50 bps of 1000 = 5
    for v in [1_005 * USDC + 1, 995 * USDC - 1, 0, 2_000 * USDC] {
        fails!(
            s.vault.try_propose_valuation(&v),
            VaultError::NavGapExceeded
        );
        // the owner neither
        fails!(
            s.vault.try_owner_propose_valuation(&v),
            VaultError::NavGapExceeded
        );
    }
    s.vault.propose_valuation(&(1_005 * USDC));
    s.vault.propose_valuation(&(995 * USDC));
    // off: the engine is not even read
    s.vault.set_max_nav_gap_bps(&10_000);
    s.vault.set_guardrails_active(&false);
    s.engine.set_halted(&true);
    s.vault.propose_valuation(&(2_000 * USDC));
    fails!(
        s.vault.try_set_max_nav_gap_bps(&10_001),
        VaultError::InvalidSetting
    );
    fails!(
        s.vault.try_propose_valuation(&-1),
        VaultError::InvalidAmount
    );
    fails!(
        s.vault.try_propose_valuation(&i128::MAX),
        VaultError::InvalidAmount
    );
}

#[test]
fn a_stale_price_stops_proposals_and_settlements_only() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.exit(&alice, 10 * USDC);
    s.settle(SettleMode::Redeem, &[(&alice, 10 * USDC)]);
    let v = s.propose();
    s.engine.set_halted(&true);
    assert!(s.vault.try_live_valuation().is_err());
    assert!(s.vault.try_propose_valuation(&v).is_err());
    assert!(s
        .vault
        .try_settle(&v, &SettleMode::None, &s.none())
        .is_err());
    assert_eq!(s.claim_assets(&alice), 10 * USDC);
    s.exit(&alice, 10 * USDC);
    assert_eq!(s.vault.total_assets(), 90 * USDC);
}

/// The settler alone cannot keep a proposal for the day its price is wrong.
#[test]
fn a_stale_proposal_is_not_settled() {
    let s = setup();
    s.holder(100 * USDC);
    s.engine.pull(&(100 * USDC));
    let v = s.propose();
    s.engine.set_value(&(90 * USDC));
    fails!(
        s.vault.try_settle(&v, &SettleMode::None, &s.none()),
        VaultError::NavGapExceeded
    );
}

#[test]
fn settle_needs_the_proposed_number() {
    let s = setup();
    s.holder(100 * USDC);
    fails!(
        s.vault
            .try_settle(&(100 * USDC), &SettleMode::None, &s.none()),
        VaultError::NoProposal
    );
    let v = s.propose();
    fails!(
        s.vault.try_settle(&(v + 1), &SettleMode::None, &s.none()),
        VaultError::WrongValuation
    );
    s.vault.settle(&v, &SettleMode::None, &s.none());
    // once
    fails!(
        s.vault.try_settle(&v, &SettleMode::None, &s.none()),
        VaultError::NoProposal
    );
}

#[test]
fn each_role_signs_its_own_call_only() {
    let s = setup();
    s.holder(100 * USDC);
    let v = 100 * USDC;
    let settle_args = |s: &Setup| (v, SettleMode::None, s.none()).into_val(&s.e);
    for (who, propose, settle) in [
        (s.manager.clone(), true, false),
        (s.settler.clone(), false, true),
        (s.owner.clone(), false, false),
        (Address::generate(&s.e), false, false),
    ] {
        s.only(&who, "propose_valuation", (v,).into_val(&s.e));
        assert_eq!(s.vault.try_propose_valuation(&v).is_ok(), propose);
        s.only(&who, "settle", settle_args(&s));
        let r = s.vault.try_settle(&v, &SettleMode::None, &s.none());
        assert_eq!(r.is_ok(), settle);
    }
    s.only(&s.manager, "owner_propose_valuation", (v,).into_val(&s.e));
    assert!(s.vault.try_owner_propose_valuation(&v).is_err());
    s.only(&s.owner, "owner_propose_valuation", (v,).into_val(&s.e));
    assert!(s.vault.try_owner_propose_valuation(&v).is_ok());
}

#[test]
fn settings_are_the_owners() {
    let s = setup();
    let who = s.settler.clone();
    macro_rules! refused {
        ($f:ident, $try:ident, $($a:expr),*) => {
            s.only(&who, stringify!($f), ($($a.clone(),)*).into_val(&s.e));
            assert!(s.vault.$try($(&$a),*).is_err(), stringify!($f));
        };
    }
    refused!(set_valuation_manager, try_set_valuation_manager, who);
    refused!(set_settler, try_set_settler, who);
    refused!(set_sync_mode, try_set_sync_mode, SyncMode::Both);
    refused!(
        set_total_assets_lifespan,
        try_set_total_assets_lifespan,
        1u64
    );
    refused!(set_guardrails, try_set_guardrails, 1u32, 0i32);
    refused!(set_guardrails_active, try_set_guardrails_active, false);
    refused!(set_fee_rates, try_set_fee_rates, FeeRates::default());
    refused!(set_fee_receiver, try_set_fee_receiver, who);
    refused!(set_max_cap, try_set_max_cap, 1i128);
    refused!(set_min_deposit, try_set_min_deposit, 1i128);
    refused!(set_min_redeem, try_set_min_redeem, 1i128);
    refused!(set_max_nav_gap_bps, try_set_max_nav_gap_bps, 1u32);
    refused!(set_redeem_cherry_pick, try_set_redeem_cherry_pick, false);
    refused!(set_engine, try_set_engine, who);
    refused!(set_guardian, try_set_guardian, Some(who.clone()));
    s.only(&who, "set_async_only", ().into_val(&s.e));
    assert!(s.vault.try_set_async_only().is_err());
    s.only(&who, "initiate_closing", ().into_val(&s.e));
    assert!(s.vault.try_initiate_closing().is_err());
}

// ---------------------------------------------------------------- guardrails

#[test]
fn guardrails_bound_the_price_change_over_time() {
    let s = setup();
    s.holder(1_000 * USDC);
    s.vault.set_guardrails(&1_000, &-500); // +10% / -5% a year
    s.engine.pull(&(1_000 * USDC));
    // no time elapsed: no change
    s.engine.set_value(&(1_000 * USDC + 1_000));
    fails!(
        s.vault.try_propose_valuation(&s.vault.live_valuation()),
        VaultError::GuardrailsViolated
    );
    s.vault.propose_valuation(&(1_000 * USDC));
    // a year / 73 = 5 days: +0.13698% and -0.06849%
    s.pass(5 * DAY);
    let try_at = |v: i128| {
        s.engine.set_value(&v);
        s.vault.try_propose_valuation(&v)
    };
    let up = 1_000 * USDC + 1_000 * USDC / 730;
    let down = 1_000 * USDC - 1_000 * USDC / 1_460;
    assert!(try_at(up).is_ok());
    assert!(try_at(down).is_ok());
    fails!(try_at(up + 100), VaultError::GuardrailsViolated);
    fails!(try_at(down - 100), VaultError::GuardrailsViolated);
    s.vault.set_guardrails_active(&false);
    assert!(try_at(up + 100).is_ok());
    fails!(
        s.vault.try_set_guardrails(&100, &101),
        VaultError::InvalidSetting
    );
}

/// The launch bounds let a weekly NAV step through even one day after the
/// last settlement, and stop a 1% loss that same day.
#[test]
fn the_launch_guardrails_fit_a_weekly_nav() {
    let s = setup();
    s.holder(1_000 * USDC);
    s.engine.pull(&(1_000 * USDC));
    s.pass(DAY);
    s.engine.set_value(&(10_019 * USDC / 10)); // +0.19%
    s.settle(SettleMode::None, &[]);
    s.pass(DAY);
    s.engine.set_value(&(10_009 * USDC / 10)); // -10 bps of swap cost
    s.settle(SettleMode::None, &[]);
    s.pass(DAY);
    s.engine.set_value(&(991 * USDC));
    fails!(
        s.vault.try_propose_valuation(&(991 * USDC)),
        VaultError::GuardrailsViolated
    );
}

#[test]
fn a_real_loss_beyond_the_guardrails_settles_through_the_owner() {
    let s = setup();
    let alice = s.holder(1_000 * USDC);
    s.engine.pull(&(900 * USDC));
    s.exit(&alice, 100 * USDC);
    s.pass(DAY);
    s.engine.set_value(&(700 * USDC)); // a credit loss of 200
    fails!(
        s.vault.try_propose_valuation(&(800 * USDC)),
        VaultError::GuardrailsViolated
    );
    s.vault.owner_propose_valuation(&(800 * USDC));
    s.vault.settle(
        &(800 * USDC),
        &SettleMode::Redeem,
        &s.picks(&[(&alice, 100 * USDC)]),
    );
    assert_eq!(s.claim_assets(&alice), 80 * USDC);
    assert_eq!(s.vault.total_assets(), 720 * USDC);
}

// ---------------------------------------------------------------- synchronous

#[test]
fn a_proposal_waits_for_the_end_of_a_fresh_valuation() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.sync_on();
    assert!(s.vault.is_total_assets_valid());
    assert_eq!(
        s.vault.total_assets_expiration(),
        s.e.ledger().timestamp() + DAY
    );
    let v = 100 * USDC;
    fails!(
        s.vault.try_propose_valuation(&v),
        VaultError::ValuationFresh
    );
    fails!(
        s.vault.try_owner_propose_valuation(&v),
        VaultError::ValuationFresh
    );
    fails!(
        s.vault.try_expire_total_assets(&alice),
        VaultError::NotSettler
    );
    fails!(
        s.vault.try_expire_total_assets(&s.manager),
        VaultError::NotSettler
    );
    for who in [&s.settler, &s.owner] {
        s.vault.expire_total_assets(who);
        assert!(!s.vault.is_total_assets_valid());
        s.settle(SettleMode::None, &[]);
        assert!(s.vault.is_total_assets_valid());
    }
    // or by itself
    s.pass(DAY);
    assert!(!s.vault.is_total_assets_valid());
    s.propose();
}

/// A synchronous deposit between a proposal and its settlement would be
/// erased from `total_assets`: neither order can happen.
#[test]
fn a_settlement_cannot_erase_a_synchronous_deposit() {
    let s = setup();
    s.holder(100 * USDC);
    s.sync_on();
    let bob = s.user(50 * USDC);
    s.vault.sync_deposit(&(50 * USDC), &bob, &bob);
    assert_eq!(s.vault.total_assets(), 150 * USDC);
    fails!(
        s.vault.try_propose_valuation(&(100 * USDC)),
        VaultError::ValuationFresh
    );
    s.vault.expire_total_assets(&s.settler);
    let v = s.propose();
    assert_eq!(v, 150 * USDC);
    let carol = s.user(50 * USDC);
    fails!(
        s.vault.try_sync_deposit(&(50 * USDC), &carol, &carol),
        VaultError::ValuationExpired
    );
    s.vault.settle(&v, &SettleMode::None, &s.none());
    assert_eq!(s.vault.total_assets(), 150 * USDC);
    s.vault.sync_deposit(&(50 * USDC), &carol, &carol);
    assert_eq!(s.vault.total_assets(), 200 * USDC);
    assert_eq!(s.vault.live_valuation(), 200 * USDC);
}

#[test]
fn synchronous_operations_follow_the_mode_and_the_expiry() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.user(100 * USDC);
    let dep = || s.vault.try_sync_deposit(&USDC, &bob, &bob);
    let red = || s.vault.try_sync_redeem(&USDC, &alice, &alice, &0);
    fails!(dep(), VaultError::SyncNotAllowed);
    fails!(red(), VaultError::SyncNotAllowed);
    s.sync_on();
    for (mode, d, r) in [
        (SyncMode::Both, true, true),
        (SyncMode::SyncDeposit, true, false),
        (SyncMode::SyncRedeem, false, true),
        (SyncMode::None, false, false),
    ] {
        s.vault.set_sync_mode(&mode);
        assert_eq!(s.vault.is_sync_deposit_allowed(), d);
        assert_eq!(s.vault.is_sync_redeem_allowed(), r);
        assert_eq!(s.vault.preview_sync_deposit(&USDC) > 0, d);
        assert_eq!(s.vault.preview_sync_redeem(&USDC) > 0, r);
        assert_eq!(dep().is_ok(), d);
        assert_eq!(red().is_ok(), r);
    }
    s.vault.set_sync_mode(&SyncMode::Both);
    s.pass(DAY - 1);
    assert!(dep().is_ok());
    s.pass(1);
    assert!(!s.vault.is_sync_deposit_allowed());
    assert_eq!(s.vault.preview_sync_redeem(&USDC), 0);
    fails!(dep(), VaultError::ValuationExpired);
    fails!(red(), VaultError::ValuationExpired);
}

#[test]
fn a_synchronous_redemption_takes_only_the_liquid_usdc() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.engine.pull(&(70 * USDC));
    let bob = s.user(500 * USDC);
    s.sync_on();
    s.request(&bob, 500 * USDC); // pending: not liquid
    fails!(
        s.vault
            .try_sync_redeem(&(30 * USDC + 1), &alice, &alice, &0),
        VaultError::InsufficientLiquidity
    );
    fails!(
        s.vault
            .try_sync_redeem(&(30 * USDC), &alice, &alice, &(30 * USDC + 1)),
        VaultError::BelowMinAssets
    );
    assert_eq!(
        s.vault
            .sync_redeem(&(30 * USDC), &alice, &alice, &(30 * USDC)),
        30 * USDC
    );
    assert_eq!(s.vault.total_assets(), 70 * USDC);
    assert_eq!(s.vault.live_valuation(), 70 * USDC);
    assert_eq!(s.vault.pending_assets(), 500 * USDC);
}

#[test]
fn async_only_is_for_good() {
    let s = setup();
    s.holder(100 * USDC);
    s.sync_on();
    s.vault.set_async_only();
    assert!(s.vault.is_async_only());
    assert!(!s.vault.is_total_assets_valid());
    assert_eq!(s.vault.sync_mode(), SyncMode::None);
    fails!(
        s.vault.try_set_sync_mode(&SyncMode::Both),
        VaultError::AsyncOnly
    );
    fails!(
        s.vault.try_set_total_assets_lifespan(&DAY),
        VaultError::AsyncOnly
    );
    s.settle(SettleMode::None, &[]);
    assert!(!s.vault.is_total_assets_valid());
    assert_eq!(s.vault.total_assets_expiration(), 0);
}

#[test]
fn a_written_off_vault_takes_no_synchronous_deposit() {
    let s = setup();
    s.holder(100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.vault.set_sync_mode(&SyncMode::Both);
    s.vault.set_total_assets_lifespan(&DAY);
    s.pass(DAY);
    s.engine.set_value(&(USDC / 2)); // 0.5% of par
    let v = s.vault.live_valuation();
    s.vault.owner_propose_valuation(&v);
    s.vault.settle(&v, &SettleMode::None, &s.none());
    let bob = s.user(10 * USDC);
    assert!(!s.vault.is_sync_deposit_allowed());
    fails!(
        s.vault.try_sync_deposit(&(10 * USDC), &bob, &bob),
        VaultError::NoAssets
    );
}

/// A vault with `holder` in it, worth half a percent of par.
fn written_off<'a>() -> (Setup<'a>, Address, Address, i128) {
    let s = setup();
    let holder = s.holder(100 * USDC);
    s.engine.pull(&(100 * USDC));
    let bob = s.user(10 * USDC);
    s.request(&bob, 10 * USDC);
    s.pass(DAY);
    s.engine.set_value(&(USDC / 2));
    let v = s.vault.live_valuation();
    (s, holder, bob, v)
}

/// Deposits settled at almost nothing would take the recovery.
#[test]
fn a_written_off_vault_settles_no_deposit() {
    let (s, holder, bob, v) = written_off();
    s.vault.owner_propose_valuation(&v);
    for mode in [SettleMode::Deposit, SettleMode::Both] {
        fails!(
            s.vault.try_settle(&v, &mode, &s.none()),
            VaultError::NoAssets
        );
    }
    // settled without them, and they leave whole
    s.vault.settle(&v, &SettleMode::None, &s.none());
    s.vault.cancel_request_deposit(&bob);
    assert_eq!(s.usdc.balance(&bob), 10 * USDC);
    // the recovery is the holder's
    s.engine.set_value(&(60 * USDC));
    let v = s.vault.live_valuation();
    s.vault.owner_propose_valuation(&v);
    s.vault.settle(&v, &SettleMode::None, &s.none());
    let worth = s.vault.convert_to_assets(&s.vault.balance(&holder));
    near(worth, 60 * USDC, 1);
}

/// A closing vault cannot settle without its deposits: a written-off one
/// leaves them out rather than never closing.
#[test]
fn a_written_off_vault_still_closes() {
    let (s, holder, bob, v) = written_off();
    s.vault.initiate_closing();
    s.vault.owner_propose_valuation(&v);
    s.return_capital(USDC / 2);
    s.vault.close(&v);
    s.vault.cancel_request_deposit(&bob);
    assert_eq!(s.usdc.balance(&bob), 10 * USDC);
    near(
        s.vault.redeem(&(100 * USDC), &holder, &holder, &holder),
        USDC / 2,
        1,
    );
}

#[test]
fn lifespan_is_bounded() {
    let s = setup();
    s.vault.set_total_assets_lifespan(&crate::MAX_LIFESPAN);
    fails!(
        s.vault
            .try_set_total_assets_lifespan(&(crate::MAX_LIFESPAN + 1)),
        VaultError::InvalidSetting
    );
}

// ---------------------------------------------------------------- fees

fn rates(management: u32, performance: u32, entry: u32, exit: u32, haircut: u32) -> FeeRates {
    FeeRates {
        management,
        performance,
        entry,
        exit,
        haircut,
    }
}

fn near(a: i128, b: i128, tolerance: i128) {
    assert!((a - b).abs() <= tolerance, "{a} vs {b}");
}

#[test]
fn management_fee_is_a_yearly_rate_on_the_assets() {
    let s = setup_with(rates(500, 0, 0, 0, 0));
    s.holder(1_000 * USDC);
    s.pass(73 * DAY); // a fifth of a year
    s.settle(SettleMode::None, &[]);
    let fee = s.vault.convert_to_assets(&s.vault.balance(&s.fees));
    near(fee, 10 * USDC, 2); // 1% of 1000
    assert!(fee <= 10 * USDC);
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);
}

#[test]
fn performance_fee_is_on_the_gain_above_the_mark() {
    let s = setup_with(rates(0, 2_000, 0, 0, 0));
    s.holder(1_000 * USDC);
    s.engine.pull(&(1_000 * USDC));
    let fees_after = |value: i128| {
        s.pass(60 * DAY);
        s.engine.set_value(&value);
        s.settle(SettleMode::None, &[]);
        s.vault.balance(&s.fees)
    };
    let first = fees_after(1_100 * USDC);
    near(s.vault.convert_to_assets(&first), 20 * USDC, 1_000);
    // down and back up to the mark: nothing more
    assert_eq!(fees_after(1_050 * USDC), first);
    assert_eq!(fees_after(1_100 * USDC), first);
    // above it: only the part above
    fees_after(1_110 * USDC);
    near(
        s.vault.convert_to_assets(&s.vault.balance(&s.fees)),
        20 * USDC * 1_108 / 1_100 + 2 * USDC,
        USDC / 100,
    );
}

#[test]
fn a_rate_set_later_never_reaches_back() {
    let s = setup();
    s.holder(1_000 * USDC);
    s.engine.pull(&(1_000 * USDC));
    s.pass(73 * DAY);
    s.engine.set_value(&(1_050 * USDC));
    s.settle(SettleMode::None, &[]);
    s.pass(73 * DAY);
    s.vault.set_fee_rates(&rates(500, 3_000, 0, 0, 0));
    // the 73 days before the change and the gain already settled are free
    s.settle(SettleMode::None, &[]);
    assert_eq!(s.vault.balance(&s.fees), 0);
}

#[test]
fn entry_and_exit_fees_come_out_of_the_claims() {
    let s = setup_with(rates(0, 0, 100, 200, 0));
    let alice = s.holder(1_000 * USDC);
    assert_eq!(s.vault.balance(&alice), 990 * USDC);
    assert_eq!(s.vault.balance(&s.fees), 10 * USDC);
    s.exit(&alice, 500 * USDC);
    s.settle(SettleMode::Redeem, &[(&alice, 500 * USDC)]);
    assert_eq!(s.claim_assets(&alice), 490 * USDC);
    assert_eq!(s.vault.balance(&s.fees), 20 * USDC);
    // the price did not move
    assert_eq!(s.vault.convert_to_assets(&USDC), USDC);
}

#[test]
fn a_haircut_goes_to_the_other_holders() {
    let s = setup_with(rates(0, 0, 0, 100, 200));
    let alice = s.holder(1_000 * USDC);
    s.holder(1_000 * USDC);
    s.sync_on();
    let before = s.vault.convert_to_assets(&USDC);
    let got = s.vault.sync_redeem(&(100 * USDC), &alice, &alice, &0);
    // 1% exit, then 2% of the rest
    assert_eq!(got, 99 * USDC * 98 / 100);
    assert_eq!(s.vault.balance(&s.fees), USDC);
    assert_eq!(s.vault.convert_to_assets(&USDC), before);
    let haircut = s.vault.live_valuation() - s.vault.total_assets();
    assert_eq!(haircut, 99 * USDC * 2 / 100);
    s.pass(DAY);
    s.settle(SettleMode::None, &[]);
    assert!(s.vault.convert_to_assets(&USDC) > before);
}

#[test]
fn rates_are_capped_and_the_exit_rate_only_decreases() {
    let s = setup_with(rates(0, 0, 0, 100, 0));
    for r in [
        rates(501, 0, 0, 0, 0),
        rates(0, 3_001, 0, 0, 0),
        rates(0, 0, 201, 0, 0),
        rates(0, 0, 0, 201, 0),
        rates(0, 0, 0, 0, 201),
    ] {
        fails!(s.vault.try_set_fee_rates(&r), VaultError::InvalidSetting);
    }
    fails!(
        s.vault.try_set_fee_rates(&rates(0, 0, 0, 101, 0)),
        VaultError::ExitRateIncrease
    );
    s.vault.set_fee_rates(&rates(500, 3_000, 200, 50, 200));
    s.vault.set_fee_rates(&rates(0, 0, 0, 0, 0));
    fails!(
        s.vault.try_set_fee_rates(&rates(0, 0, 0, 1, 0)),
        VaultError::ExitRateIncrease
    );
    fails!(
        s.vault.try_set_fee_receiver(&s.vault.address),
        VaultError::InvalidSetting
    );
}

// ---------------------------------------------------------------- liquidity

#[test]
fn the_engine_never_sees_pending_or_reserved_usdc() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.user(1_000 * USDC);
    s.request(&bob, 1_000 * USDC);
    s.exit(&alice, 30 * USDC);
    // 100 liquid, 30 of it wanted by alice
    assert_eq!(s.vault.liquid_assets(), 100 * USDC);
    assert_eq!(s.vault.free_liquidity_given(&0), 70 * USDC);
    fails!(
        s.vault
            .mock_all_auths()
            .try_release(&(70 * USDC + 1), &s.engine.address, &0),
        VaultError::RedemptionsPending
    );
    s.settle(SettleMode::Redeem, &[(&alice, 30 * USDC)]);
    assert_eq!(s.vault.liquid_assets(), 70 * USDC);
    s.engine.pull(&(70 * USDC));
    fails!(
        s.vault.try_release(&1, &s.engine.address, &(70 * USDC)),
        VaultError::InsufficientLiquidity
    );
    assert_eq!(s.usdc.balance(&s.vault.address), 1_030 * USDC);
    assert_eq!(s.claim_assets(&alice), 30 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    s.engine.pull(&(1_000 * USDC));
}

#[test]
fn the_shortfall_is_what_requests_need_beyond_the_liquid_usdc() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.engine.pull(&(90 * USDC));
    assert_eq!(s.vault.queue_shortfall_given(&(90 * USDC)), 0);
    s.exit(&alice, 30 * USDC);
    assert_eq!(s.vault.queue_shortfall_given(&(90 * USDC)), 20 * USDC);
    assert_eq!(s.vault.free_liquidity_given(&(90 * USDC)), 0);
}

#[test]
fn only_the_engine_releases() {
    let s = setup();
    s.holder(100 * USDC);
    let args = (USDC, s.owner.clone(), 0i128).into_val(&s.e);
    s.only(&s.owner, "release", args);
    assert!(s.vault.try_release(&USDC, &s.owner, &0).is_err());
}

#[test]
fn replacing_the_engine_needs_a_pause() {
    let s = setup();
    let other = Address::generate(&s.e);
    fails!(s.vault.try_set_engine(&other), VaultError::VaultNotPaused);
    s.vault.pause(&s.owner);
    s.vault.set_engine(&other);
    assert_eq!(s.vault.engine(), Some(other));
}

// ---------------------------------------------------------------- donations

#[test]
fn a_donation_moves_no_price_until_a_settlement() {
    let s = setup();
    s.holder(100 * USDC);
    s.sync_on();
    let mallory = s.user(200 * USDC);
    s.usdc.transfer(&mallory, &s.vault.address, &(100 * USDC));
    assert_eq!(s.vault.convert_to_assets(&USDC), USDC);
    let bob = s.user(10 * USDC);
    assert_eq!(s.vault.sync_deposit(&(10 * USDC), &bob, &bob), 10 * USDC);
    // agUSD sent to the vault is not taken for a request
    s.vault.transfer(&bob, &s.vault.address, &USDC);
    assert_eq!(s.vault.pending_shares(), 0);
}

/// USDC sent to an empty vault cannot set the price of the first deposit.
#[test]
fn a_donation_before_the_first_deposit_is_ignored() {
    let s = setup();
    let mallory = s.user(100 * USDC);
    s.usdc.transfer(&mallory, &s.vault.address, &(100 * USDC));
    assert_eq!(s.vault.live_valuation(), 0);
    fails!(
        s.vault.try_propose_valuation(&(100 * USDC)),
        VaultError::NavGapExceeded
    );
    let alice = s.user(100 * USDC);
    s.request(&alice, 100 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    assert_eq!(s.claim_shares(&alice), 100 * USDC);
}

/// With the deployment seed, burning and donating to inflate the share price
/// costs the attacker far more than the next depositor loses.
#[test]
fn inflating_the_price_does_not_pay() {
    let s = setup();
    s.holder(100 * USDC); // seed, never redeemed
    s.sync_on();
    let mallory = s.user(100_000 * USDC);
    let shares = s.vault.sync_deposit(&(50_000 * USDC), &mallory, &mallory);
    s.vault.burn(&mallory, &(shares - 1));
    s.usdc
        .transfer(&mallory, &s.vault.address, &(50_000 * USDC));
    let bob = s.user(1_000 * USDC);
    let got = s.vault.sync_deposit(&(1_000 * USDC), &bob, &bob);
    let worth = s.vault.convert_to_assets(&got);
    assert!(1_000 * USDC - worth < USDC / 1_000, "{worth}");
    assert!(s.vault.convert_to_assets(&1) < 1_000);
}

// ---------------------------------------------------------------- closing

#[test]
fn closing_pays_every_request_and_then_every_holder() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    let carol = s.user(50 * USDC);
    s.engine.pull(&(150 * USDC));
    s.exit(&alice, 60 * USDC);
    let v = s.propose();
    // made after the proposal: taken in by the closing
    s.request(&carol, 50 * USDC);
    s.vault.initiate_closing();
    assert_eq!(s.vault.state(), State::Closing);
    fails!(
        s.vault.try_request_redeem(&USDC, &bob, &bob),
        VaultError::VaultNotOpen
    );
    fails!(
        s.vault.try_request_deposit(&USDC, &bob, &bob),
        VaultError::VaultNotOpen
    );
    fails!(
        s.vault.try_settle(&v, &SettleMode::Both, &s.none()),
        VaultError::VaultNotOpen
    );
    fails!(s.vault.try_initiate_closing(), VaultError::VaultNotOpen);
    fails!(
        s.vault.try_release(&1, &s.engine.address, &(150 * USDC)),
        VaultError::VaultNotOpen
    );
    // 100 liquid with carol's: pays alice, not everyone
    fails!(s.vault.try_close(&v), VaultError::InsufficientLiquidity);
    s.return_capital(150 * USDC);
    s.vault.close(&v);
    assert_eq!(s.vault.state(), State::Closed);
    assert_eq!(s.vault.total_assets(), 190 * USDC);
    assert_eq!(s.claim_assets(&alice), 60 * USDC);
    assert_eq!(s.vault.balance(&alice), 40 * USDC);
    assert_eq!(s.claim_shares(&carol), 50 * USDC);
    // then any holder, without a request
    for (u, shares) in [(&alice, 40), (&bob, 100), (&carol, 50)] {
        assert_eq!(s.vault.max_redeem(u), shares * USDC);
        assert_eq!(s.vault.max_withdraw(u), shares * USDC);
    }
    assert_eq!(
        s.vault.redeem(&(40 * USDC), &alice, &alice, &alice),
        40 * USDC
    );
    assert_eq!(s.vault.withdraw(&(30 * USDC), &bob, &bob, &bob), 30 * USDC);
    // USDC that comes home late reaches who is left: 70 + 50 shares
    s.usdc_admin.mint(&s.vault.address, &(12 * USDC));
    near(s.vault.redeem(&(70 * USDC), &bob, &bob, &bob), 77 * USDC, 1);
    near(
        s.vault.redeem(&(50 * USDC), &carol, &carol, &carol),
        55 * USDC,
        1,
    );
    assert_eq!(s.vault.total_supply(), 0);
    fails!(s.vault.try_propose_valuation(&0), VaultError::VaultClosed);
    fails!(s.vault.try_close(&0), VaultError::VaultNotClosing);
}

#[test]
fn a_closed_vault_pays_a_holder_only_with_its_consent() {
    let s = setup_with(rates(0, 0, 0, 100, 0));
    let alice = s.holder(100 * USDC);
    s.vault.initiate_closing();
    let v = s.propose();
    s.vault.close(&v);
    let mallory = Address::generate(&s.e);
    // not a claim: anyone redeeming alice's own balance is refused
    assert!(s.vault.try_redeem(&USDC, &alice, &alice, &mallory).is_err());
    assert!(s
        .vault
        .try_withdraw(&USDC, &alice, &alice, &mallory)
        .is_err());
    s.vault.approve(&alice, &mallory, &(10 * USDC), &1_000_000);
    assert_eq!(
        s.vault.redeem(&(10 * USDC), &mallory, &alice, &mallory),
        99 * USDC / 10
    );
    assert_eq!(s.vault.allowance(&alice, &mallory), 0);
    s.vault.set_operator(&alice, &mallory, &true);
    // 49.5 net of the 1% fee: 50 shares
    let burned = s
        .vault
        .withdraw(&(495 * USDC / 10), &alice, &alice, &mallory);
    near(burned, 50 * USDC, 1);
    near(s.vault.balance(&alice), 40 * USDC, 1);
}

// ---------------------------------------------------------------- pause

#[test]
fn a_pause_stops_everything_but_the_settings() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    s.usdc_admin.mint(&alice, &(20 * USDC));
    s.request(&alice, 10 * USDC);
    s.exit(&alice, 20 * USDC);
    s.settle(SettleMode::Both, &[(&alice, 10 * USDC)]);
    let v = s.propose();
    s.vault.pause(&s.owner);
    let paused = stellar_contract_utils::pausable::PausableError::EnforcedPause;
    let a = &alice;
    fails!(s.vault.try_request_deposit(&USDC, a, a), paused);
    fails!(s.vault.try_request_redeem(&USDC, a, a), paused);
    fails!(s.vault.try_cancel_request_deposit(a), paused);
    fails!(s.vault.try_cancel_request_redeem(a), paused);
    fails!(s.vault.try_deposit(&USDC, a, a, a), paused);
    fails!(s.vault.try_mint(&USDC, a, a, a), paused);
    fails!(s.vault.try_redeem(&USDC, a, a, a), paused);
    fails!(s.vault.try_withdraw(&USDC, a, a, a), paused);
    fails!(s.vault.try_propose_valuation(&v), paused);
    fails!(s.vault.try_owner_propose_valuation(&v), paused);
    fails!(s.vault.try_settle(&v, &SettleMode::None, &s.none()), paused);
    fails!(s.vault.try_close(&v), paused);
    fails!(s.vault.try_sync_deposit(&USDC, a, a), paused);
    fails!(s.vault.try_sync_redeem(&USDC, a, a, &0), paused);
    fails!(s.vault.try_release(&USDC, a, &0), paused);
    s.vault.unpause(&s.owner);
    assert_eq!(s.claim_assets(&alice), 10 * USDC);
}

#[test]
fn guardian_pauses_but_only_the_owner_unpauses() {
    let s = setup();
    let guardian = Address::generate(&s.e);
    fails!(
        s.vault.try_guardian_pause(&guardian),
        VaultError::NotGuardian
    );
    s.vault.set_guardian(&Some(guardian.clone()));
    s.only(
        &guardian,
        "guardian_pause",
        (guardian.clone(),).into_val(&s.e),
    );
    s.vault.guardian_pause(&guardian);
    assert!(s.vault.paused());
    s.only(&guardian, "unpause", (guardian.clone(),).into_val(&s.e));
    assert!(s.vault.try_unpause(&guardian).is_err());
    s.e.mock_all_auths();
    s.vault.guardian_pause(&guardian); // again: not an error
    s.vault.unpause(&s.owner);
    s.vault.set_guardian(&None);
    fails!(
        s.vault.try_guardian_pause(&guardian),
        VaultError::NotGuardian
    );
}

#[test]
fn the_owner_cannot_renounce() {
    let s = setup();
    fails!(
        s.vault.try_renounce_ownership(),
        VaultError::RenounceDisabled
    );
}

// ---------------------------------------------------------------- SEP-41

#[test]
fn burn_is_a_gift_and_cannot_reach_the_custody() {
    let s = setup();
    let alice = s.holder(100 * USDC);
    let bob = s.holder(100 * USDC);
    s.exit(&bob, 50 * USDC);
    s.vault.burn(&alice, &(50 * USDC));
    assert_eq!(s.vault.total_supply(), 150 * USDC);
    assert_eq!(s.vault.pending_shares(), 50 * USDC);
    near(s.vault.convert_to_assets(&(3 * USDC)), 4 * USDC, 1);
    assert!(s.vault.try_burn(&alice, &(50 * USDC + 1)).is_err());
    assert!(s.vault.try_burn_from(&alice, &s.vault.address, &1).is_err());
    s.vault.approve(&alice, &bob, &(5 * USDC), &1_000_000);
    s.vault.burn_from(&bob, &alice, &(5 * USDC));
    assert_eq!(s.vault.allowance(&alice, &bob), 0);
}

// ---------------------------------------------------------------- listing

fn listed(s: &Setup) -> std::vec::Vec<Address> {
    let (first, end) = s.vault.redeem_request_bounds();
    (first..end)
        .filter_map(|i| s.vault.redeem_request_at(&i))
        .map(|r| r.controller)
        .collect()
}

#[test]
fn open_requests_are_listed_oldest_first() {
    let s = setup();
    let [a, b, c] = [0; 3].map(|_| s.holder(100 * USDC));
    assert_eq!(s.vault.redeem_request_bounds(), (0, 0));
    for u in [&a, &b, &c] {
        s.pass(HOUR);
        s.exit(u, 10 * USDC);
    }
    assert_eq!(s.vault.redeem_request_bounds(), (0, 3));
    let r = s.vault.redeem_request_at(&2).unwrap();
    assert_eq!(
        (r.controller, r.epoch, r.requested_at),
        (c.clone(), 2, s.e.ledger().timestamp())
    );
    assert_eq!(listed(&s), [a.clone(), b.clone(), c.clone()]);
    // a partial pick keeps the place, a whole one leaves the list
    s.settle(SettleMode::Redeem, &[(&a, USDC), (&b, 10 * USDC)]);
    assert_eq!(listed(&s), [a.clone(), c.clone()]);
    // more shares, more waiting: to the back
    s.exit(&a, USDC);
    assert_eq!(listed(&s), [c.clone(), a.clone()]);
    assert_eq!(s.vault.redeem_request_bounds(), (2, 4));
    s.vault.cancel_request_redeem(&c);
    s.vault.cancel_request_redeem(&a);
    assert_eq!(listed(&s), []);
    assert_eq!(s.vault.redeem_request_bounds(), (4, 4));
}

#[test]
fn a_settled_deposit_stays_listed_until_it_is_claimed() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.request(&alice, 10 * USDC);
    s.request(&bob, 10 * USDC);
    s.settle(SettleMode::Deposit, &[]);
    assert_eq!(s.vault.deposit_request_at(&0).unwrap().controller, alice);
    s.claim_shares(&alice);
    assert_eq!(s.vault.deposit_request_at(&0), None);
    assert_eq!(s.vault.deposit_request_bounds(), (1, 2));
    // the next request claims the last one and takes its own number
    s.request(&bob, 10 * USDC);
    assert_eq!(s.vault.deposit_request_bounds(), (2, 3));
}

/// Someone opening and cancelling requests behind one that waits leaves
/// gaps. No call pays for them, and the first bound catches up.
#[test]
fn gaps_never_make_a_call_expensive() {
    let s = setup();
    s.e.cost_estimate().budget().reset_unlimited();
    let whale = s.holder(100 * USDC);
    let mallory = s.holder(100 * USDC);
    s.exit(&whale, 10 * USDC);
    let gaps = 40 * crate::index::PAGE;
    for _ in 0..gaps {
        s.exit(&mallory, USDC);
        s.vault.cancel_request_redeem(&mallory);
    }
    assert_eq!(s.vault.redeem_request_bounds(), (0, gaps + 1));
    s.vault.cancel_request_redeem(&whale);
    let r = s.e.cost_estimate().resources();
    assert!(r.instructions < 5_000_000, "{r:?}");
    assert!(r.disk_read_entries + r.memory_read_entries <= 20, "{r:?}");
    // each call skips up to four pages: a dozen calls for 1,280 gaps
    let mut calls = 0;
    while s.vault.redeem_request_bounds().0 < gaps {
        s.exit(&mallory, USDC);
        s.vault.cancel_request_redeem(&mallory);
        calls += 1;
    }
    assert!(calls <= 6, "{calls}");
}

// ---------------------------------------------------------------- cost

/// A settlement walks its picks: this is what one with 40 picks costs, to
/// size what the settler sends in one transaction.
#[test]
fn a_settlement_of_40_picks_fits_a_transaction() {
    let s = setup();
    s.e.cost_estimate().budget().reset_unlimited();
    let users: std::vec::Vec<Address> = (0..40).map(|_| s.user(100 * USDC)).collect();
    for u in &users {
        s.request(u, 100 * USDC);
    }
    s.settle(SettleMode::Deposit, &[]);
    for u in &users {
        s.claim_shares(u);
        s.exit(u, 100 * USDC);
    }
    let v = s.propose();
    let picks: std::vec::Vec<(&Address, i128)> = users.iter().map(|u| (u, 50 * USDC)).collect();
    let picks = s.picks(&picks);
    s.vault.settle(&v, &SettleMode::Redeem, &picks);
    let r = s.e.cost_estimate().resources();
    std::println!("40 picks: {r:?}");
    assert!(r.instructions < 100_000_000);
    assert!(r.write_entries <= 100);
    assert!(r.contract_events_size_bytes <= 16_384);
}
