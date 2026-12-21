#![cfg(test)]
extern crate std;

use agama_interfaces::{AllocationEngineView, Side, VaultLiquidityClient};
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke},
    token::{StellarAssetClient, TokenClient},
    Address, Env, IntoVal, String,
};

pub(crate) use crate::{AgamaVaultContract, AgamaVaultContractClient};

const USDC: i128 = 10_000_000; // 7 decimals

// ---------------------------------------------------------------- mock engine

#[contracttype]
enum MockKey {
    Value,
    Vault,
    PriceAge,
    EntryExtra,
}

/// Stands in for the Allocation Engine: reports a value and pulls liquidity.
#[contract]
pub struct MockEngine;

#[contractimpl]
impl MockEngine {
    pub fn set_vault(e: Env, vault: Address) {
        e.storage().instance().set(&MockKey::Vault, &vault);
    }
    pub fn set_price_age(e: Env, age: u64) {
        e.storage().instance().set(&MockKey::PriceAge, &age);
    }
    pub fn set_entry_extra(e: Env, extra: i128) {
        e.storage().instance().set(&MockKey::EntryExtra, &extra);
    }
    pub fn set_value(e: Env, value: i128) {
        e.storage().instance().set(&MockKey::Value, &value);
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
        e.storage().instance().get(&MockKey::Value).unwrap_or(0)
    }
    /// Entry adds `EntryExtra` (the entry floor's premium); a price older than
    /// `max_age` (`PriceAge`) refuses to value, as the adapters do.
    fn value_for(e: Env, side: Side, max_age: u64) -> i128 {
        let age: u64 = e.storage().instance().get(&MockKey::PriceAge).unwrap_or(0);
        if age > max_age {
            panic!("stale price");
        }
        let v = Self::total_value(e.clone());
        match side {
            Side::Exit => v,
            Side::Entry => {
                v + e
                    .storage()
                    .instance()
                    .get::<_, i128>(&MockKey::EntryExtra)
                    .unwrap_or(0)
            }
        }
    }
}

// ---------------------------------------------------------------- setup

struct Setup<'a> {
    e: Env,
    owner: Address,
    usdc: TokenClient<'a>,
    usdc_admin: StellarAssetClient<'a>,
    vault: AgamaVaultContractClient<'a>,
    engine: MockEngineClient<'a>,
}

fn setup<'a>() -> Setup<'a> {
    let e = Env::default();
    e.mock_all_auths();
    let owner = Address::generate(&e);
    let sac = e.register_stellar_asset_contract_v2(owner.clone());
    let usdc = TokenClient::new(&e, &sac.address());
    let usdc_admin = StellarAssetClient::new(&e, &sac.address());
    let vault_id = e.register(
        AgamaVaultContract,
        (
            owner.clone(),
            sac.address(),
            String::from_str(&e, "Agama USD"),
            String::from_str(&e, "agUSD"),
        ),
    );
    let vault = AgamaVaultContractClient::new(&e, &vault_id);
    vault.set_limits(&crate::OPEN_LIMITS);
    let engine_id = e.register(MockEngine, ());
    let engine = MockEngineClient::new(&e, &engine_id);
    engine.set_vault(&vault_id);
    vault.set_engine(&engine_id);
    Setup {
        e,
        owner,
        usdc,
        usdc_admin,
        vault,
        engine,
    }
}

impl Setup<'_> {
    fn user(&self, usdc: i128) -> Address {
        let u = Address::generate(&self.e);
        self.usdc_admin.mint(&u, &usdc);
        u
    }
    fn deposit(&self, u: &Address, assets: i128) -> i128 {
        self.vault.deposit(&assets, u, u, u)
    }
    /// Leaves through the queue with liquidity on hand: request, process,
    /// claim. Returns the USDC received.
    fn exit(&self, u: &Address, shares: i128) -> i128 {
        self.vault.request_redeem(&shares, u);
        self.vault.process_redeems(&100);
        self.vault.claim(u)
    }
    /// Simulates an adapter sending capital back to the vault.
    fn return_capital(&self, amount: i128) {
        self.usdc_admin.mint(&self.vault.address, &amount);
        let v = self.engine.total_value();
        self.engine.set_value(&(v - amount));
    }
}

// ---------------------------------------------------------------- SEP-56 basics

#[test]
fn metadata_and_asset() {
    let s = setup();
    assert_eq!(s.vault.query_asset(), s.usdc.address);
    assert_eq!(s.vault.decimals(), 7);
    assert_eq!(s.vault.symbol(), String::from_str(&s.e, "agUSD"));
    assert_eq!(s.vault.get_owner(), Some(s.owner.clone()));
}

#[test]
fn first_deposit_is_one_to_one() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let shares = s.deposit(&alice, 100 * USDC);
    assert_eq!(shares, 100 * USDC);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
    assert_eq!(s.vault.total_supply(), 100 * USDC);
    assert_eq!(s.vault.total_assets(), 100 * USDC);
    assert_eq!(s.usdc.balance(&s.vault.address), 100 * USDC);
}

#[test]
fn deployed_capital_counts_in_total_assets() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(60 * USDC));
    assert_eq!(s.usdc.balance(&s.vault.address), 40 * USDC);
    assert_eq!(s.vault.liquid_assets(), 40 * USDC);
    assert_eq!(s.vault.total_assets(), 100 * USDC);
    assert_eq!(s.vault.convert_to_assets(&(100 * USDC)), 100 * USDC);
}

#[test]
fn yield_raises_the_share_price() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(50 * USDC));
    // the credit book earns 10 USDC
    s.engine.set_value(&(60 * USDC));
    assert_eq!(s.vault.total_assets(), 110 * USDC);
    // a later depositor pays the new price
    let bob = s.user(110 * USDC);
    let bob_shares = s.deposit(&bob, 110 * USDC);
    assert!(bob_shares <= 100 * USDC && bob_shares > 99 * USDC);
    // alice's 100 shares are worth ~110 USDC
    let alice_assets = s.vault.preview_redeem(&(100 * USDC));
    assert!(alice_assets > 109 * USDC && alice_assets <= 110 * USDC);
}

#[test]
fn synchronous_exits_always_refuse() {
    // Exits are queue-only: even a vault full of cash pays nobody at once.
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    assert_eq!(s.vault.max_withdraw(&alice), 0);
    assert_eq!(s.vault.max_redeem(&alice), 0);
    let queue_only = Some(Ok(crate::VaultError::QueueOnly.into()));
    assert_eq!(
        s.vault.try_withdraw(&USDC, &alice, &alice, &alice).err(),
        queue_only
    );
    assert_eq!(
        s.vault.try_redeem(&USDC, &alice, &alice, &alice).err(),
        queue_only
    );
    assert_eq!(s.usdc.balance(&alice), 0);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
    // the previews still quote what a queued request is worth today
    assert_eq!(s.vault.preview_redeem(&(10 * USDC)), 10 * USDC);
    assert_eq!(s.vault.preview_withdraw(&(10 * USDC)), 10 * USDC);
}

#[test]
fn queue_round_trip_without_deployment() {
    let s = setup();
    let alice = s.user(50 * USDC);
    let shares = s.deposit(&alice, 50 * USDC);
    assert_eq!(s.exit(&alice, shares), 50 * USDC);
    assert_eq!(s.usdc.balance(&alice), 50 * USDC);
    assert_eq!(s.vault.total_supply(), 0);
}

// ---------------------------------------------------------------- queue

#[test]
fn queued_redemption_lifecycle() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(180 * USDC)); // 20 liquid

    let id = s.vault.request_redeem(&(50 * USDC), &alice);
    assert_eq!(id, 0);
    assert_eq!(s.vault.balance(&alice), 50 * USDC);
    assert_eq!(s.vault.pending_shares(), 50 * USDC);
    // supply unchanged: queued shares still earn
    assert_eq!(s.vault.total_supply(), 200 * USDC);

    // synchronous exits stay closed
    assert_eq!(s.vault.max_withdraw(&bob), 0);
    assert_eq!(s.vault.max_redeem(&bob), 0);

    // not enough liquidity: nothing processed
    assert_eq!(s.vault.process_redeems(&10), 0);

    // capital comes back from the book
    s.return_capital(40 * USDC);
    assert_eq!(s.vault.process_redeems(&10), 1);
    assert_eq!(s.vault.pending_shares(), 0);
    assert_eq!(s.vault.total_supply(), 150 * USDC);
    assert_eq!(s.vault.claimable(&alice), 50 * USDC);
    assert_eq!(s.vault.reserved_assets(), 50 * USDC);
    // reserved USDC is not part of the vault's assets
    assert_eq!(s.vault.total_assets(), 150 * USDC);
    assert_eq!(s.vault.liquid_assets(), 10 * USDC);

    assert_eq!(s.vault.claim(&alice), 50 * USDC);
    assert_eq!(s.usdc.balance(&alice), 50 * USDC);
    assert_eq!(s.vault.reserved_assets(), 0);
    assert!(s.vault.try_claim(&alice).is_err());
}

#[test]
fn queue_is_first_in_first_out() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(200 * USDC));
    s.vault.request_redeem(&(80 * USDC), &alice);
    s.vault.request_redeem(&(10 * USDC), &bob);
    // 50 back: covers bob's 10 but not alice's 80 at the head
    s.return_capital(50 * USDC);
    assert_eq!(s.vault.process_redeems(&10), 0);
    assert_eq!(s.vault.claimable(&bob), 0);
    s.return_capital(40 * USDC);
    assert_eq!(s.vault.process_redeems(&10), 2);
    assert_eq!(s.vault.claimable(&alice), 80 * USDC);
    assert_eq!(s.vault.claimable(&bob), 10 * USDC);
}

#[test]
fn queued_shares_take_a_loss_but_not_a_gain() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(200 * USDC));
    s.vault.request_redeem(&(50 * USDC), &alice);
    s.vault.request_redeem(&(50 * USDC), &bob);
    // the book loses 10% while they wait: the loss reaches the queue
    s.engine.set_value(&(180 * USDC));
    s.return_capital(45 * USDC);
    assert_eq!(s.vault.process_redeems(&1), 1);
    let claim = s.vault.claimable(&alice);
    assert!((45 * USDC - 1..=45 * USDC).contains(&claim));
    // then gains 20%: bob is still paid what he asked for, no more
    s.engine.set_value(&(162 * USDC));
    s.return_capital(60 * USDC);
    assert_eq!(s.vault.process_redeems(&1), 1);
    assert_eq!(s.vault.claimable(&bob), 50 * USDC);
}

#[test]
fn cancel_returns_the_shares() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(100 * USDC));
    let id = s.vault.request_redeem(&(40 * USDC), &alice);
    // Audit case: an immediate cancel let a request/cancel loop fill the
    // queue with dead slots for free.
    assert!(s.vault.try_cancel_redeem(&id).is_err());
    s.e.ledger()
        .with_mut(|l| l.sequence_number += crate::queue::CANCEL_DELAY_LEDGERS);
    s.vault.cancel_redeem(&id);
    assert_eq!(s.vault.balance(&alice), 100 * USDC);
    assert_eq!(s.vault.pending_shares(), 0);
    assert!(s.vault.redeem_request(&id).is_none());
    assert!(s.vault.try_cancel_redeem(&id).is_err());
    // cancelled ids are skipped by processing, and count as a step
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.return_capital(10 * USDC);
    assert_eq!(s.vault.process_redeems(&5), 2);
    assert_eq!(s.vault.queue_bounds(), (2, 2));
}

#[test]
fn cannot_queue_more_than_owned() {
    let s = setup();
    let alice = s.user(10 * USDC);
    s.deposit(&alice, 10 * USDC);
    assert!(s.vault.try_request_redeem(&(11 * USDC), &alice).is_err());
    assert!(s.vault.try_request_redeem(&0, &alice).is_err());
}

// ---------------------------------------------------------------- engine access

#[test]
fn release_is_blocked_while_redemptions_are_pending() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(50 * USDC));
    s.vault.request_redeem(&(60 * USDC), &alice);
    assert!(s.engine.try_pull(&(10 * USDC)).is_err());
}

#[test]
fn release_cannot_touch_reserved_assets() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.vault.request_redeem(&(50 * USDC), &alice);
    s.return_capital(50 * USDC);
    s.vault.process_redeems(&1);
    assert_eq!(s.vault.liquid_assets(), 0);
    assert!(s.engine.try_pull(&1).is_err());
}

#[test]
#[should_panic]
fn release_requires_the_engine() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.e.set_auths(&[]);
    // a direct call is not authorized by the engine
    s.vault.release(&(10 * USDC), &alice, &0);
}

#[test]
#[should_panic]
fn only_owner_sets_the_engine() {
    let s = setup();
    s.e.set_auths(&[]);
    s.vault.set_engine(&Address::generate(&s.e));
}

// ---------------------------------------------------------------- pause

#[test]
fn pause_stops_entries_and_exits_but_not_claims() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.vault.request_redeem(&(20 * USDC), &alice);
    s.return_capital(20 * USDC);
    s.vault.process_redeems(&1);

    s.vault.pause(&s.owner);
    assert_eq!(s.vault.max_deposit(&alice), 0);
    assert_eq!(s.vault.max_withdraw(&alice), 0);
    let bob = s.user(10 * USDC);
    assert!(s.vault.try_deposit(&(10 * USDC), &bob, &bob, &bob).is_err());
    assert!(s.vault.try_request_redeem(&USDC, &alice).is_err());
    assert!(s.vault.try_process_redeems(&1).is_err());
    assert_eq!(s.vault.claim(&alice), 20 * USDC);

    s.vault.unpause(&s.owner);
    s.deposit(&bob, 10 * USDC);
}

// ---------------------------------------------------------------- inflation

#[test]
fn donation_attack_is_unprofitable_after_seed_deposit() {
    let s = setup();
    // deployment seeds the vault; the seed shares are never redeemed
    let seeder = s.user(USDC);
    s.deposit(&seeder, USDC);

    let attacker = s.user(1_000 * USDC + 1);
    s.deposit(&attacker, 1);
    // attacker donates to inflate the price
    s.usdc
        .transfer(&attacker, &s.vault.address, &(1_000 * USDC));

    let victim = s.user(500 * USDC);
    s.deposit(&victim, 500 * USDC);

    let attacker_out = s.vault.preview_redeem(&s.vault.balance(&attacker));
    assert!(
        attacker_out < 1_000 * USDC,
        "attacker must lose part of the donation"
    );
    let victim_out = s.vault.preview_redeem(&s.vault.balance(&victim));
    assert!(victim_out > 499 * USDC);
}

#[test]
fn a_dust_request_does_not_close_allocation() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(10 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 10 * USDC);
    s.engine.pull(&(50 * USDC));
    s.vault.request_redeem(&USDC, &bob);
    // liquidity is 60 USDC, one of it is owed to the queue: 59 may leave
    s.engine.pull(&(59 * USDC));
    assert!(s.engine.try_pull(&1).is_err());
    // the queue is still fully covered and is paid first
    assert_eq!(s.vault.process_redeems(&1), 1);
    assert_eq!(s.vault.claimable(&bob), USDC);
}

#[test]
fn a_large_request_keeps_its_place() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(150 * USDC));
    s.vault.request_redeem(&(80 * USDC), &bob);
    // 50 liquid, 80 owed: nothing may leave ahead of bob
    assert!(s.engine.try_pull(&USDC).is_err());
}

#[test]
fn a_run_of_cancelled_requests_cannot_pin_the_head() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    for _ in 0..300 {
        let id = s.vault.request_redeem(&USDC, &alice);
        s.e.ledger()
            .with_mut(|l| l.sequence_number += crate::queue::CANCEL_DELAY_LEDGERS);
        s.vault.cancel_redeem(&id);
    }
    let live = s.vault.request_redeem(&(10 * USDC), &alice);
    let mut calls = 0;
    while s.vault.queue_bounds().0 <= live {
        s.e.cost_estimate().budget().reset_default();
        assert!(s.vault.process_redeems(&50) > 0);
        calls += 1;
    }
    assert_eq!(calls, 7);
    assert_eq!(s.vault.claimable(&alice), 10 * USDC);
}

#[test]
fn deposits_close_after_a_total_write_down() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(100 * USDC));
    s.engine.set_value(&0);
    assert!(s.vault.try_deposit(&USDC, &bob, &bob, &bob).is_err());
    assert!(s.vault.try_mint(&USDC, &bob, &bob, &bob).is_err());
}

#[test]
fn the_queue_refuses_dust_even_as_a_whole_position() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, USDC / 2);
    // below 1 USDC: refused (every entry costs a full valuation to process)
    assert!(s.vault.try_request_redeem(&(USDC - 1), &alice).is_err());
    s.vault.request_redeem(&USDC, &alice);
    // Audit case: the whole-balance exception let one contract refill a
    // 1-stroop balance and queue it ~30 times per transaction.
    assert!(s.vault.try_request_redeem(&(USDC / 2), &bob).is_err());
    assert!(s.vault.try_request_redeem(&1, &bob).is_err());
    // a position under the minimum leaves through the market (Soroswap) or
    // a transfer, never synchronously
    assert!(s.vault.try_redeem(&(USDC / 2), &bob, &bob, &bob).is_err());
}

#[test]
fn nothing_is_processed_at_a_zero_nav() {
    // Audit case: queued shares must not burn for 0 after a total write-down,
    // leaving the recovery to the other holders.
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(200 * USDC));
    s.vault.request_redeem(&(100 * USDC), &bob);
    s.engine.set_value(&0);
    assert_eq!(
        s.vault.max_deposit(&alice),
        0,
        "deposits are closed and say so"
    );
    assert_eq!(s.vault.max_mint(&alice), 0);
    assert_eq!(s.vault.process_redeems(&1), 0);
    assert_eq!(s.vault.pending_shares(), 100 * USDC);
    // bob is still in line with his shares
    // value comes back as USDC in the vault
    s.usdc_admin.mint(&s.vault.address, &(200 * USDC));
    assert_eq!(s.vault.process_redeems(&1), 1);
    assert_eq!(s.vault.claimable(&bob), 100 * USDC);
}

#[test]
fn the_owner_cannot_renounce() {
    let s = setup();
    assert!(s.vault.try_renounce_ownership().is_err());
}

#[test]
fn a_one_stroop_donation_does_not_reopen_a_written_off_vault() {
    // Review case: the zero-NAV guard used to reopen on any donation.
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    let mallory = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(200 * USDC));
    s.vault.request_redeem(&(100 * USDC), &bob);
    s.engine.set_value(&0);
    s.usdc_admin.mint(&s.vault.address, &1);
    assert_eq!(s.vault.process_redeems(&1), 0);
    assert!(s
        .vault
        .try_deposit(&(10 * USDC), &mallory, &mallory, &mallory)
        .is_err());
    assert_eq!(s.vault.max_deposit(&mallory), 0);
}

#[test]
fn deposits_and_exits_leave_a_sep41_trail() {
    use soroban_sdk::testutils::Events as _;
    let s = setup();
    let alice = s.user(100 * USDC);
    // events of the last invocation, as XDR debug text
    let last = |s: &Setup| std::format!("{:?}", s.e.events().all().events());
    s.deposit(&alice, 100 * USDC);
    assert!(last(&s).contains("StringM(mint)"));
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.vault.process_redeems(&1);
    assert!(last(&s).contains("StringM(burn)"));
}

#[test]
fn one_call_pays_at_most_max_paid_requests() {
    // Mainnet's 16 KiB event limit: each paid request emits up to three events.
    let s = setup();
    let mut users = std::vec::Vec::new();
    for _ in 0..45 {
        let u = s.user(2 * USDC);
        s.deposit(&u, 2 * USDC);
        s.vault.request_redeem(&USDC, &u);
        users.push(u);
    }
    s.e.cost_estimate().budget().reset_unlimited();
    let max = crate::queue::MAX_PAID_PER_CALL;
    assert_eq!(s.vault.process_redeems(&100), max);
    assert_eq!(s.vault.process_redeems(&100), 45 - max);
}

#[test]
fn replacing_the_engine_needs_a_pause() {
    // Audit case: a new engine changes total_assets in one call.
    let s = setup();
    let other = Address::generate(&s.e);
    assert!(s.vault.try_set_engine(&other).is_err());
    s.vault.pause(&s.owner);
    s.vault.set_engine(&other);
    assert_eq!(s.vault.engine(), Some(other));
}

#[test]
fn processing_a_capped_request_does_not_move_the_share_price() {
    // Audit case: a holder parked at the head of the queue kept earning while
    // blocking every other exit. Payment is the lower of the value when
    // requested and the value when processed; the gap goes to the remaining
    // holders over a week, so processing never steps the share price.
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.engine.pull(&(200 * USDC));
    s.vault.request_redeem(&(100 * USDC), &alice);
    s.engine.set_value(&(220 * USDC)); // +10% while she waits
    s.return_capital(150 * USDC);
    let price = |s: &Setup| s.vault.preview_redeem(&(1_000 * USDC));
    let before = price(&s);
    assert_eq!(s.vault.process_redeems(&5), 1);
    assert_eq!(s.vault.claimable(&alice), 100 * USDC);
    // no jump for anyone to sandwich (full-review F1)
    let after = price(&s);
    // (only rounding, in the remaining holders' favour)
    assert!(
        after >= before && after - before <= before / 100_000_000,
        "{before} -> {after}"
    );
    // Alice keeps nothing more; the 10 USDC gap reaches Bob over a week
    assert_eq!(s.vault.balance(&alice), 0);
    assert_eq!(s.vault.pending_shares(), 0);
    assert!((s.vault.held_surplus() - 10 * USDC).abs() <= 2);
    s.e.ledger()
        .with_mut(|l| l.timestamp += crate::accounting::SURPLUS_RELEASE_SECS);
    assert_eq!(s.vault.held_surplus(), 0);
    let bob_value = s.vault.preview_redeem(&s.vault.balance(&bob));
    assert!((bob_value - 120 * USDC).abs() <= 2, "{bob_value}");
}

#[test]
fn the_owner_sets_the_cancel_delay_within_a_day() {
    let s = setup();
    assert_eq!(s.vault.cancel_delay(), crate::queue::CANCEL_DELAY_LEDGERS);
    assert!(s.vault.try_set_cancel_delay(&17_281).is_err());
    s.vault.set_cancel_delay(&12);
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.engine.pull(&(100 * USDC));
    let id = s.vault.request_redeem(&(10 * USDC), &alice);
    s.e.ledger().with_mut(|l| l.sequence_number += 11);
    assert!(s.vault.try_cancel_redeem(&id).is_err());
    s.e.ledger().with_mut(|l| l.sequence_number += 1);
    s.vault.cancel_redeem(&id);
    // the delay is fixed per request: changing it later neither unlocks nor
    // locks requests already queued (full review)
    let id = s.vault.request_redeem(&(10 * USDC), &alice);
    s.vault.set_cancel_delay(&0);
    assert!(s.vault.try_cancel_redeem(&id).is_err());
    let id2 = s.vault.request_redeem(&(10 * USDC), &alice);
    s.vault.cancel_redeem(&id2);
    s.vault.set_cancel_delay(&100);
    s.e.ledger().with_mut(|l| l.sequence_number += 12);
    s.vault.cancel_redeem(&id);
}

#[test]
fn closing_deposits_leaves_exits_open() {
    // Runbook gap: pausing to stop deposits also locked holders in.
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 50 * USDC);
    assert!(s.vault.try_set_deposits_closed(&true).is_ok());
    assert_eq!(s.vault.max_deposit(&alice), 0);
    assert_eq!(s.vault.max_mint(&alice), 0);
    assert!(s.vault.try_deposit(&USDC, &alice, &alice, &alice).is_err());
    assert!(s.vault.try_mint(&USDC, &alice, &alice, &alice).is_err());
    assert_eq!(s.exit(&alice, 10 * USDC), 10 * USDC);
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.vault.set_deposits_closed(&false);
    s.vault.deposit(&USDC, &alice, &alice, &alice);
}

#[test]
fn tiny_capped_requests_cannot_keep_postponing_the_surplus() {
    // Tenth-pass review: each capped payment restarted the whole 7-day
    // release, so 1 USDC requests every day kept the surplus held.
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(1_000 * USDC);
    let mallory = s.user(20 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 1_000 * USDC);
    s.deposit(&mallory, 20 * USDC);
    s.engine.pull(&(1_120 * USDC));
    s.vault.request_redeem(&(100 * USDC), &alice);
    s.engine.set_value(&(1_232 * USDC)); // +10% while she waits
    s.return_capital(150 * USDC);
    s.vault.process_redeems(&5);
    let h0 = s.vault.held_surplus();
    assert!((h0 - 10 * USDC).abs() <= 2, "{h0}");
    for _ in 0..8 {
        let shares = s.vault.convert_to_shares(&USDC) + 2;
        s.vault.request_redeem(&shares, &mallory);
        s.e.ledger().with_mut(|l| l.timestamp += 86_400);
        let v = s.engine.total_value();
        s.engine.set_value(&(v + v * 5 / 100 / 365));
        assert_eq!(s.vault.process_redeems(&1), 1);
    }
    // eight days on, the original surplus is out (only the tiny additions,
    // each on its own week, remain)
    assert!(
        s.vault.held_surplus() < h0 / 100,
        "{}",
        s.vault.held_surplus()
    );
}

#[test]
fn a_held_surplus_does_not_make_a_solvent_vault_look_written_off() {
    // Tenth-pass review: after a large capped exit and a loss, the held
    // surplus floored total_assets at 0 and closed the vault.
    let s = setup();
    let alice = s.user(990 * USDC);
    let bob = s.user(10 * USDC);
    s.deposit(&alice, 990 * USDC);
    s.deposit(&bob, 10 * USDC);
    s.engine.pull(&(1_000 * USDC));
    s.vault.request_redeem(&(990 * USDC), &alice);
    s.engine.set_value(&(1_100 * USDC)); // +10% while she waits
    s.return_capital(1_000 * USDC);
    s.vault.process_redeems(&5);
    s.engine.set_value(&(85 * USDC)); // a 15% loss on what is deployed
                                      // the held part is at most half the gross: never read as written off
    assert!(s.vault.total_assets() >= 95 * USDC / 2);
    s.vault.request_redeem(&s.vault.balance(&bob), &bob);
    let carol = s.user(USDC);
    s.vault.deposit(&USDC, &carol, &carol, &carol);
}

#[test]
fn a_deposit_while_the_surplus_cap_binds_is_worth_what_was_paid() {
    // Certora Sunbeam `deposit_never_impairs`: with the held surplus capped at
    // half the gross, a deposit raised the cap, so the held part grew by half
    // the deposit and the depositor read as worth about half of it.
    let s = setup();
    let alice = s.user(990 * USDC);
    let bob = s.user(10 * USDC);
    s.deposit(&alice, 990 * USDC);
    s.deposit(&bob, 10 * USDC);
    s.engine.pull(&(1_000 * USDC));
    s.vault.request_redeem(&(990 * USDC), &alice);
    s.engine.set_value(&(1_100 * USDC));
    s.return_capital(1_000 * USDC);
    s.vault.process_redeems(&5);
    s.engine.set_value(&(85 * USDC)); // the cap binds
    let bob_before = s.vault.preview_redeem(&s.vault.balance(&bob));
    let ta0 = s.vault.total_assets();
    let carol = s.user(100 * USDC);
    let shares = s.vault.deposit(&(100 * USDC), &carol, &carol, &carol);
    let ta1 = s.vault.total_assets();
    assert!((ta1 - ta0 - 100 * USDC).abs() <= 1, "{ta0} -> {ta1}");
    // Priced gross of the held surplus (audit 2026-12-21): carol pays for her
    // part of what is still being released, and reads that part back as it
    // releases. She never gets it from bob, and is whole once it is out.
    assert!(s.vault.preview_redeem(&s.vault.balance(&bob)) >= bob_before - 1);
    let now = s.e.ledger().timestamp();
    s.e.ledger()
        .set_timestamp(now + crate::accounting::SURPLUS_RELEASE_SECS + 1);
    // floor rounding on the gross price: a few stroops
    assert!(s.vault.preview_redeem(&shares) >= 100 * USDC - 10);
}

#[test]
fn a_deposit_after_processing_buys_into_the_held_surplus() {
    // Audit 2026-12-21: entry was priced net of the held surplus, so a
    // deposit right after a capped payment collected part of its release
    // from the holders who carried the request.
    let s = setup();
    let alice = s.user(500 * USDC);
    let bob = s.user(500 * USDC);
    s.deposit(&alice, 500 * USDC);
    s.deposit(&bob, 500 * USDC);
    s.engine.pull(&(1_000 * USDC));
    s.vault.request_redeem(&(500 * USDC), &alice);
    s.engine.set_value(&(1_010 * USDC)); // +1% while she waits
    s.return_capital(505 * USDC);
    s.engine.set_value(&(505 * USDC));
    s.vault.process_redeems(&5);
    let held = s.vault.held_surplus();
    assert!(held > 4 * USDC, "{held}");
    let shares_for = s.vault.preview_deposit(&(1_000 * USDC));
    let carol = s.user(1_000 * USDC);
    let shares = s.vault.deposit(&(1_000 * USDC), &carol, &carol, &carol);
    assert_eq!(shares, shares_for);
    let now = s.e.ledger().timestamp();
    s.e.ledger()
        .set_timestamp(now + crate::accounting::SURPLUS_RELEASE_SECS + 1);
    // carol is whole and no more; bob keeps the whole surplus
    let c = s.vault.preview_redeem(&shares);
    assert!((1_000 * USDC - 2..=1_000 * USDC).contains(&c), "{c}");
    let b = s.vault.preview_redeem(&s.vault.balance(&bob));
    assert!(b >= 505 * USDC + held - 2, "{b}");
}

// ---------------------------------------------------------------- settler

#[test]
fn only_the_settler_processes_and_anyone_pays_overdue_requests() {
    let s = setup();
    let keeper = Address::generate(&s.e);
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    s.vault.set_settler(&Some(keeper.clone()));
    assert_eq!(s.vault.settler(), Some(keeper.clone()));
    assert_eq!(s.vault.open_after(), crate::storage::OPEN_AFTER_SECS);
    s.e.ledger().set_timestamp(1_000);
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.e.ledger().set_timestamp(1_000 + 3_600);
    s.vault.request_redeem(&(10 * USDC), &bob);

    // nobody but the settler: no auth at all is refused
    s.e.set_auths(&[]);
    assert!(s.vault.try_process_redeems(&10).is_err());
    // the overdue path is open to anyone, but nothing is old enough yet
    assert_eq!(s.vault.process_overdue(&10), 0);
    assert_eq!(s.vault.pending_shares(), 20 * USDC);

    // three days after alice's request: hers only (bob's is an hour younger)
    s.e.ledger()
        .set_timestamp(1_000 + crate::storage::OPEN_AFTER_SECS);
    assert_eq!(s.vault.process_overdue(&10), 1);
    assert_eq!(s.vault.claimable(&alice), 10 * USDC);
    assert_eq!(s.vault.claimable(&bob), 0);

    // the settler pays any request, authorized by its own key only
    s.e.mock_auths(&[MockAuth {
        address: &keeper,
        invoke: &MockAuthInvoke {
            contract: &s.vault.address,
            fn_name: "process_redeems",
            args: (10u32,).into_val(&s.e),
            sub_invokes: &[],
        },
    }]);
    assert_eq!(s.vault.process_redeems(&10), 1);
    assert_eq!(s.e.auths()[0].0, keeper);
    assert_eq!(s.vault.claimable(&bob), 10 * USDC);

    // bounds on open_after
    s.e.mock_all_auths();
    assert!(s
        .vault
        .try_set_open_after(&(crate::MIN_OPEN_AFTER - 1))
        .is_err());
    assert!(s
        .vault
        .try_set_open_after(&(crate::MAX_OPEN_AFTER + 1))
        .is_err());
    s.vault.set_open_after(&crate::MIN_OPEN_AFTER);
    assert_eq!(s.vault.open_after(), crate::MIN_OPEN_AFTER);
}

#[test]
fn without_a_settler_the_owner_processes() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.e.mock_auths(&[MockAuth {
        address: &s.owner,
        invoke: &MockAuthInvoke {
            contract: &s.vault.address,
            fn_name: "process_redeems",
            args: (10u32,).into_val(&s.e),
            sub_invokes: &[],
        },
    }]);
    assert_eq!(s.vault.process_redeems(&10), 1);
    assert_eq!(s.e.auths()[0].0, s.owner);
}

#[test]
fn overdue_processing_stops_while_paused() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.vault.request_redeem(&(10 * USDC), &alice);
    s.e.ledger()
        .set_timestamp(crate::storage::OPEN_AFTER_SECS + 1);
    s.vault.pause(&s.owner);
    assert!(s.vault.try_process_overdue(&10).is_err());
    s.vault.unpause(&s.owner);
    assert_eq!(s.vault.process_overdue(&10), 1);
}

// ---------------------------------------------------------------- guardian

#[test]
fn guardian_pauses_but_only_the_owner_unpauses() {
    let s = setup();
    let g = Address::generate(&s.e);
    assert_eq!(s.vault.guardian(), None);
    // No guardian yet: nobody can use guardian_pause.
    assert!(s.vault.try_guardian_pause(&g).is_err());
    s.vault.set_guardian(&Some(g.clone()));
    assert_eq!(s.vault.guardian(), Some(g.clone()));
    let u = s.user(100 * USDC);
    s.deposit(&u, 50 * USDC);
    // Someone else is refused.
    let other = Address::generate(&s.e);
    assert!(s.vault.try_guardian_pause(&other).is_err());
    s.vault.guardian_pause(&g);
    assert!(s.vault.paused());
    // Idempotent: a repeated alarm does not fail.
    s.vault.guardian_pause(&g);
    assert!(s.vault.try_deposit(&(USDC), &u, &u, &u).is_err());
    // Only the guardian signs: unpause (owner-only) is refused.
    s.e.mock_auths(&[MockAuth {
        address: &g,
        invoke: &MockAuthInvoke {
            contract: &s.vault.address,
            fn_name: "unpause",
            args: (g.clone(),).into_val(&s.e),
            sub_invokes: &[],
        },
    }]);
    assert!(s.vault.try_unpause(&g).is_err());
    s.e.mock_all_auths();
    s.vault.unpause(&s.owner);
    s.deposit(&u, 10 * USDC);
    // Clearing the guardian removes the power.
    s.vault.set_guardian(&None);
    assert!(s.vault.try_guardian_pause(&g).is_err());
}

#[test]
fn guardian_pause_needs_the_guardian_signature() {
    let s = setup();
    let g = Address::generate(&s.e);
    s.vault.set_guardian(&Some(g.clone()));
    s.e.set_auths(&[]);
    assert!(s.vault.try_guardian_pause(&g).is_err());
    assert!(!s.vault.paused());
}

// ---------------------------------------------------------------- NAV protection (docs/NAV_PROTECTION.md)

fn guarded<'a>() -> Setup<'a> {
    let s = setup();
    s.vault.set_limits(&crate::DEFAULT_LIMITS);
    s
}

#[test]
fn default_limits_and_bounds() {
    let s = setup();
    s.vault.set_limits(&crate::DEFAULT_LIMITS);
    assert_eq!(s.vault.limits(), crate::DEFAULT_LIMITS);
    let ok = crate::DEFAULT_LIMITS;
    let bad = [
        crate::Limits {
            trade_max_age: 0,
            ..ok.clone()
        },
        crate::Limits {
            queue_max_age: 0,
            ..ok.clone()
        },
        crate::Limits {
            trade_max_age: crate::MAX_LIMIT_AGE + 1,
            ..ok.clone()
        },
        crate::Limits {
            queue_max_age: crate::MAX_LIMIT_AGE + 1,
            ..ok.clone()
        },
    ];
    for l in bad.iter() {
        assert_eq!(
            s.vault.try_set_limits(l).err(),
            Some(Ok(crate::VaultError::InvalidLimits.into()))
        );
    }
    s.e.set_auths(&[]);
    assert!(s.vault.try_set_limits(&ok).is_err());
}

#[test]
fn deposits_pay_the_entry_price_exits_get_the_exit_price() {
    let s = setup();
    let alice = s.user(1_000 * USDC);
    s.deposit(&alice, 1_000 * USDC);
    s.engine.pull(&(900 * USDC));
    // the NAV fell 10 USDC, the entry side still holds the price before it
    s.engine.set_value(&(890 * USDC));
    s.engine.set_entry_extra(&(10 * USDC));
    let bob = s.user(100 * USDC);
    let shares = s.deposit(&bob, 99 * USDC);
    // bob paid the pre-fall price: 99 USDC buy 99 shares, not 100
    assert_eq!(shares, 99 * USDC);
    assert_eq!(s.vault.preview_deposit(&(99 * USDC)), 99 * USDC);
    // alice exits at the fallen price
    assert_eq!(
        s.vault.preview_redeem(&(10 * USDC)),
        10 * USDC * 1_089 / 1_099
    );
}

#[test]
fn a_stale_price_stops_trades_but_not_the_queue_quote() {
    let s = guarded();
    let alice = s.user(1_000 * USDC);
    s.deposit(&alice, 1_000 * USDC);
    s.engine.pull(&(900 * USDC));
    let l = s.vault.limits();
    s.engine.set_price_age(&(l.trade_max_age + 1));
    // the views say no instead of reverting
    assert_eq!(s.vault.max_deposit(&alice), 0);
    assert_eq!(s.vault.max_redeem(&alice), 0);
    assert_eq!(s.vault.max_withdraw(&alice), 0);
    // the trades revert
    let bob = s.user(10 * USDC);
    assert!(s.vault.try_deposit(&(10 * USDC), &bob, &bob, &bob).is_err());
    // a request still queues; it is paid once the price is fresh enough
    let id = s.vault.request_redeem(&(50 * USDC), &alice);
    s.engine.set_price_age(&(l.queue_max_age + 1));
    assert!(s.vault.try_process_redeems(&10).is_err());
    assert!(s.vault.redeem_request(&id).is_some());
    s.engine.set_price_age(&l.queue_max_age);
    s.vault.process_redeems(&10);
    assert!(s.vault.claimable(&alice) > 0);
}

// ---------------------------------------------------------------- SEP-41 burn

#[test]
fn burn_destroys_shares_and_gifts_the_remaining_holders() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.deposit(&bob, 100 * USDC);
    let supply = s.vault.total_supply();
    let total = s.vault.total_assets();
    let bob_worth = s.vault.preview_redeem(&s.vault.balance(&bob));
    s.vault.burn(&alice, &(50 * USDC));
    assert_eq!(s.vault.balance(&alice), 50 * USDC);
    assert_eq!(s.vault.total_supply(), supply - 50 * USDC);
    // the USDC stays: the remaining shares are worth more
    assert_eq!(s.vault.total_assets(), total);
    let after = s.vault.preview_redeem(&s.vault.balance(&bob));
    assert!(after > bob_worth + 33 * USDC, "{bob_worth} -> {after}");
    // and the gift is paid out through the queue like any value
    assert!(s.exit(&bob, s.vault.balance(&bob)) > 133 * USDC);
}

#[test]
fn burn_needs_the_holders_signature_and_balance() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    assert!(s.vault.try_burn(&alice, &(101 * USDC)).is_err());
    assert!(s.vault.try_burn(&alice, &-1).is_err());
    // signed by someone else: refused
    let mallory = Address::generate(&s.e);
    s.e.mock_auths(&[MockAuth {
        address: &mallory,
        invoke: &MockAuthInvoke {
            contract: &s.vault.address,
            fn_name: "burn",
            args: (alice.clone(), USDC).into_val(&s.e),
            sub_invokes: &[],
        },
    }]);
    assert!(s.vault.try_burn(&alice, &USDC).is_err());
    s.e.mock_all_auths();
    s.vault.burn(&alice, &USDC);
    assert_eq!(s.vault.balance(&alice), 99 * USDC);
}

#[test]
fn burn_from_spends_the_allowance() {
    let s = setup();
    let alice = s.user(100 * USDC);
    let bob = Address::generate(&s.e);
    s.deposit(&alice, 100 * USDC);
    assert!(s.vault.try_burn_from(&bob, &alice, &USDC).is_err());
    let ledger = s.e.ledger().sequence();
    s.vault.approve(&alice, &bob, &(10 * USDC), &(ledger + 100));
    s.vault.burn_from(&bob, &alice, &(4 * USDC));
    assert_eq!(s.vault.allowance(&alice, &bob), 6 * USDC);
    assert_eq!(s.vault.balance(&alice), 96 * USDC);
    assert!(s.vault.try_burn_from(&bob, &alice, &(7 * USDC)).is_err());
}

#[test]
fn queued_shares_cannot_be_burned() {
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.vault.request_redeem(&(60 * USDC), &alice);
    // the escrow is the vault's balance, and the vault grants no allowance
    assert!(s
        .vault
        .try_burn_from(&alice, &s.vault.address, &USDC)
        .is_err());
    assert!(s.vault.try_burn(&alice, &(41 * USDC)).is_err());
    s.vault.burn(&alice, &(40 * USDC));
    assert_eq!(s.vault.pending_shares(), 60 * USDC);
    s.vault.process_redeems(&10);
    // her queued shares are paid their quote at request; what the burn added
    // stays with the vault (held, released to the holders over time)
    assert_eq!(s.vault.claim(&alice), 60 * USDC);
}

#[test]
fn burn_leaves_a_sep41_burn_event() {
    use soroban_sdk::testutils::Events as _;
    let s = setup();
    let alice = s.user(100 * USDC);
    s.deposit(&alice, 100 * USDC);
    s.vault.burn(&alice, &USDC);
    let ev = std::format!("{:?}", s.e.events().all().events());
    assert!(ev.contains("StringM(burn)"), "{ev}");
}
