//! The production layout: no reserve, 100% to the private-credit partner, the
//! Etherfuse adapter registered at a 0% cap that the owner (the multisig) can
//! raise; and the guardian, which can only stop things.
extern crate std;

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_etherfuse_adapter::{Config as EfConfig, EtherfuseAdapter, EtherfuseAdapterClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env, String,
};

const USDC: i128 = 10_000_000;
const ONE: i128 = 10_000_000;
const TK: i128 = 1_000_000;
const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;

struct System<'a> {
    e: Env,
    operator: Address,
    reporter: Address,
    guardian: Address,
    mint: StellarAssetClient<'a>,
    mint_bond: StellarAssetClient<'a>,
    bond: Address,
    vault: AgamaVaultContractClient<'a>,
    engine: AllocationEngineClient<'a>,
    oracle: AgamaOracleClient<'a>,
    partner: PrivateCreditAdapterClient<'a>,
    bonds: EtherfuseAdapterClient<'a>,
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

/// As deployed: oracle resolution one week, fund share bound 30 bps per
/// window, reserve floor 0, partner cap 100%, Etherfuse cap 0%.
fn deploy<'a>() -> System<'a> {
    let e = Env::default();
    e.cost_estimate().budget().reset_unlimited();
    e.mock_all_auths();
    e.ledger().set_timestamp(100 * DAY);
    let owner = Address::generate(&e);
    let curator = Address::generate(&e);
    let operator = Address::generate(&e);
    let reporter = Address::generate(&e);
    let guardian = Address::generate(&e);
    let usdc_id = e
        .register_stellar_asset_contract_v2(owner.clone())
        .address();
    let bond_id = e
        .register_stellar_asset_contract_v2(owner.clone())
        .address();
    let vault_id = e.register(
        AgamaVaultContract,
        (
            owner.clone(),
            usdc_id.clone(),
            String::from_str(&e, "Agama USD"),
            String::from_str(&e, "agUSD"),
            owner.clone(),
            owner.clone(),
            owner.clone(),
            agama_vault::FeeRates::default(),
        ),
    );
    let engine_id = e.register(
        AllocationEngine,
        (owner.clone(), curator, vault_id.clone(), usdc_id.clone()),
    );
    let oracle_id = e.register(
        AgamaOracle,
        (
            owner.clone(),
            Asset::Stellar(usdc_id.clone()),
            7u32,
            WEEK as u32,
        ),
    );
    let oracle = AgamaOracleClient::new(&e, &oracle_id);
    oracle.set_reporter(&reporter, &true);
    oracle.add_feed(&fshare(), &30, &0);
    oracle.force_price(&fshare(), &ONE, &(100 * DAY));
    oracle.add_feed(&Asset::Stellar(bond_id.clone()), &30, &0);
    open_guard(&e, &oracle, &fshare());
    open_guard(&e, &oracle, &Asset::Stellar(bond_id.clone()));
    oracle.force_price(&Asset::Stellar(bond_id.clone()), &ONE, &(100 * DAY));

    let partner_id = e.register(
        PrivateCreditAdapter,
        (
            owner.clone(),
            PcConfig {
                engine: engine_id.clone(),
                asset: usdc_id.clone(),
                operator: operator.clone(),
                oracle: oracle_id.clone(),
                feed: fshare(),
                unit_decimals: 6,
                max_age: 14 * DAY,
                max_slippage_bps: 100,
            },
        ),
    );
    let bonds_id = e.register(
        EtherfuseAdapter,
        (
            owner.clone(),
            EfConfig {
                engine: engine_id.clone(),
                asset: usdc_id.clone(),
                bond: bond_id.clone(),
                operator: operator.clone(),
                oracle: oracle_id.clone(),
                feed: Asset::Stellar(bond_id.clone()),
                max_age: 14 * DAY,
                max_slippage_bps: 50,
            },
        ),
    );

    let vault = AgamaVaultContractClient::new(&e, &vault_id);
    vault.set_engine(&engine_id);
    let engine = AllocationEngineClient::new(&e, &engine_id);
    engine.register_adapter(
        &partner_id,
        &symbol_short!("PARTNER"),
        &symbol_short!("LU"),
        &10_000,
    );
    engine.register_adapter(&bonds_id, &symbol_short!("EFUSE"), &symbol_short!("MX"), &0);
    engine.set_reserve_floor(&0);
    vault.set_guardian(&Some(guardian.clone()));
    engine.set_guardian(&Some(guardian.clone()));
    oracle.set_guardian(&Some(guardian.clone()));

    System {
        operator,
        reporter,
        guardian,
        mint: StellarAssetClient::new(&e, &usdc_id),
        mint_bond: StellarAssetClient::new(&e, &bond_id),
        bond: bond_id,
        vault,
        engine,
        oracle,
        partner: PrivateCreditAdapterClient::new(&e, &partner_id),
        bonds: EtherfuseAdapterClient::new(&e, &bonds_id),
        e,
    }
}

impl System<'_> {
    fn user(&self, usdc: i128) -> Address {
        let u = Address::generate(&self.e);
        self.mint.mint(&u, &usdc);
        u
    }
}

#[test]
fn everything_goes_to_the_partner_until_the_owner_opens_etherfuse() {
    let s = deploy();
    let alice = s.user(1_000 * USDC);
    crate::enter(&s.vault, &alice, 1_000 * USDC);

    // 0% Etherfuse: not a single unit can go there.
    assert!(s.engine.try_allocate(&s.bonds.address, &1).is_err());
    // No reserve: 100% can go to the partner.
    s.engine.allocate(&s.partner.address, &(1_000 * USDC));
    assert_eq!(s.vault.liquid_assets(), 0);

    // The multisig moves the split to 80/20: the partner returns 200 first.
    s.engine.set_adapter_cap(&s.bonds.address, &2_000);
    s.engine.deallocate(&s.partner.address, &(200 * USDC));
    s.engine.allocate(&s.bonds.address, &(200 * USDC));
    assert!(s.engine.try_allocate(&s.bonds.address, &1).is_err()); // 20% cap

    // and opens the Etherfuse operator's custody: 0 until then, nothing leaves
    assert!(s.bonds.try_dispatch(&(200 * USDC)).is_err());
    s.bonds.set_max_transit(&(200 * USDC));
    s.bonds.dispatch(&(200 * USDC));
    s.mint_bond.mint(&s.operator, &(200 * ONE));
    s.bonds.confirm_purchase(&(200 * USDC), &(200 * ONE));
    assert_eq!(s.vault.live_valuation(), 1_000 * USDC);

    // The multisig closes Etherfuse again: cap 0 blocks new money, what is
    // there can still come back.
    s.engine.set_adapter_cap(&s.bonds.address, &0);
    assert!(s.engine.try_allocate(&s.bonds.address, &1).is_err());
    s.bonds.dispatch_bonds(&(200 * ONE));
    s.mint.mint(&s.operator, &(200 * USDC));
    s.bonds.settle_sale(&(200 * ONE), &(200 * USDC));
    s.engine.deallocate(&s.bonds.address, &(200 * USDC));
    assert_eq!(s.vault.liquid_assets(), 200 * USDC);
    let _ = &s.bond;
}

#[test]
fn a_week_of_yield_passes_the_weekly_bound_a_jump_halts() {
    let s = deploy();
    let alice = s.user(1_000 * USDC);
    crate::enter(&s.vault, &alice, 1_000 * USDC);
    s.engine.allocate(&s.partner.address, &(1_000 * USDC));
    s.partner.dispatch(&(1_000 * USDC));
    s.partner
        .confirm_subscription(&(1_000 * USDC), &(1_000 * TK), &crate::oid(&s.partner.env));

    // A week at 12%/year (~23 bps) is inside the 30 bps window.
    let t = 100 * DAY + WEEK;
    s.e.ledger().set_timestamp(t);
    let p1 = ONE * 10_023 / 10_000;
    s.oracle.push(&s.reporter, &fshare(), &p1, &t);
    assert!(!s.oracle.is_halted(&fshare()));

    // A stolen reporter key cannot walk the price inside the window: chained
    // small steps add up against the window's anchor and halt the feed.
    s.e.ledger().set_timestamp(t + DAY);
    s.oracle
        .push(&s.reporter, &fshare(), &(p1 * 10_020 / 10_000), &(t + DAY));
    assert!(s.oracle.is_halted(&fshare()));
    assert!(s.vault.try_live_valuation().is_err());
}

#[test]
fn the_guardian_freezes_everything_and_only_the_owner_resumes() {
    let s = deploy();
    let alice = s.user(1_000 * USDC);
    crate::enter(&s.vault, &alice, 500 * USDC);
    s.engine.allocate(&s.partner.address, &(400 * USDC));

    // Monitoring sees the Ethereum holdings drift from the adapter's claim.
    s.oracle.halt(&s.guardian, &fshare());
    s.engine.guardian_pause(&s.guardian);
    s.vault.guardian_pause(&s.guardian);
    assert!(s.vault.try_request_deposit(&USDC, &alice, &alice).is_err());
    assert!(s.engine.try_allocate(&s.partner.address, &1).is_err());
    // Capital can still come home.
    s.engine.deallocate(&s.partner.address, &(100 * USDC));

    // The owner checks and resumes.
    s.e.ledger().set_timestamp(100 * DAY + 60);
    s.oracle.force_price(&fshare(), &ONE, &(100 * DAY + 60));
    s.engine.unpause(&s.guardian); // mock_all_auths: the owner signs
    s.vault.unpause(&s.guardian);
    crate::enter(&s.vault, &alice, 100 * USDC);
}
