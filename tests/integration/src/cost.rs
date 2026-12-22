//! What one settlement costs on the compiled contracts, against mainnet's
//! limits for a transaction (protocol 25, read with `stellar network settings`
//! on 2026-12-22). Reads the Wasm of `stellar contract build`, which CI runs
//! before the tests; without it the test does nothing.
extern crate std;

use agama_interfaces::Asset;
use agama_oracle::testutils::open_guard;
use agama_oracle::AgamaOracleClient;
use agama_private_credit_adapter::{Config as PcConfig, PrivateCreditAdapterClient};
use agama_vault::{AgamaVaultContractClient, FeeRates, SettleMode};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, EnvTestConfig, Ledger},
    token::StellarAssetClient,
    xdr::{AccountId, PublicKey, ScAddress, Uint256},
    Address, Env, IntoVal, String, TryFromVal, Val, Vec,
};

const USDC: i128 = 10_000_000;
const DAY: u64 = 86_400;

/// Picks known to fit. The events bind first (about 276 bytes a pick): the
/// ceiling is 55 without fees, a few less with every fee on.
const PICKS: usize = 50;

/// Same with every fee on.
const PICKS_WITH_FEES: usize = 45;

const TX_INSTRUCTIONS: i64 = 400_000_000;
const TX_MEMORY: i64 = 41_943_040;
const TX_FOOTPRINT: u32 = 400;
const TX_WRITE_ENTRIES: u32 = 200;
const TX_WRITE_BYTES: u32 = 132_096;
const TX_EVENTS_BYTES: u32 = 16_384;

fn wasm(name: &str) -> Option<std::vec::Vec<u8>> {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/wasm32v1-none/release/"
    );
    std::fs::read(std::format!("{dir}{name}.wasm")).ok()
}

fn deploy(e: &Env, name: &str, args: Vec<Val>) -> Option<Address> {
    let code = wasm(name)?;
    Some(e.register(code.as_slice(), args))
}

/// `COST_PICKS` measures another number.
fn picks(default: usize) -> usize {
    std::env::var("COST_PICKS").map_or(default, |v| v.parse().unwrap())
}

#[test]
fn a_full_settlement_fits_a_mainnet_transaction() {
    settle_cost(picks(PICKS), FeeRates::default());
}

/// Every fee taken in the same settlement: four mints and their events more.
#[test]
fn a_full_settlement_with_fees_fits_a_mainnet_transaction() {
    settle_cost(
        picks(PICKS_WITH_FEES),
        FeeRates {
            management: 100,
            performance: 1_000,
            entry: 10,
            exit: 10,
            haircut: 0,
        },
    );
}

fn settle_cost(picks: usize, rates: FeeRates) {
    let with_fees = rates != FeeRates::default();
    let e = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    e.cost_estimate().budget().reset_unlimited();
    e.mock_all_auths();
    e.ledger().set_timestamp(100 * DAY);
    let owner = Address::generate(&e);
    let sac = e.register_stellar_asset_contract_v2(owner.clone());
    let usdc = sac.address();
    let (name, symbol) = (
        String::from_str(&e, "Agama USD"),
        String::from_str(&e, "agUSD"),
    );
    let Some(vault_id) = deploy(
        &e,
        "agama_vault",
        soroban_sdk::vec![
            &e,
            owner.into_val(&e),
            usdc.into_val(&e),
            name.into_val(&e),
            symbol.into_val(&e),
            owner.into_val(&e),
            owner.into_val(&e),
            owner.into_val(&e),
            rates.into_val(&e),
        ],
    ) else {
        std::println!("no Wasm: run `stellar contract build` first");
        return;
    };
    let engine_id = deploy(
        &e,
        "agama_allocation_engine",
        (&owner, &owner, &vault_id, &usdc).into_val(&e),
    )
    .unwrap();
    let base = Asset::Stellar(usdc.clone());
    let oracle_id = deploy(
        &e,
        "agama_oracle",
        (&owner, base, 7u32, 2 * DAY as u32).into_val(&e),
    )
    .unwrap();
    let feed = Asset::Other(symbol_short!("FSHARE"));
    let oracle = AgamaOracleClient::new(&e, &oracle_id);
    oracle.add_feed(&feed, &30, &(7 * DAY));
    open_guard(&e, &oracle, &feed);
    oracle.force_price(&feed, &USDC, &(100 * DAY));
    let config = PcConfig {
        engine: engine_id.clone(),
        asset: usdc.clone(),
        operator: owner.clone(),
        oracle: oracle_id,
        feed,
        unit_decimals: 6,
        max_age: 14 * DAY,
        max_slippage_bps: 100,
    };
    let partner_id = deploy(
        &e,
        "agama_private_credit_adapter",
        (&owner, config).into_val(&e),
    )
    .unwrap();
    let vault = AgamaVaultContractClient::new(&e, &vault_id);
    vault.set_engine(&engine_id);
    let engine = agama_allocation_engine::AllocationEngineClient::new(&e, &engine_id);
    let (p, lu) = (symbol_short!("PARTNER"), symbol_short!("LU"));
    engine.register_adapter(&partner_id, &p, &lu, &10_000);

    // accounts, as holders are: their redemptions, some invested capital, and
    // a deposit epoch settled in the same call
    let users: std::vec::Vec<Address> = (0..picks as u32)
        .map(|i| {
            let mut key = [9u8; 32];
            key[..4].copy_from_slice(&i.to_be_bytes());
            let a = AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(key)));
            Address::try_from_val(&e, &ScAddress::Account(a)).unwrap()
        })
        .collect();
    let mint = StellarAssetClient::new(&e, &usdc);
    let whale = Address::generate(&e);
    mint.mint(&whale, &(1_000_000 * USDC));
    crate::enter(&vault, &whale, 900_000 * USDC);
    for u in &users {
        vault.transfer(&whale, u, &(100 * USDC));
        vault.request_redeem(&(100 * USDC), u, u);
    }
    engine.allocate(&partner_id, &(500_000 * USDC));
    let partner = PrivateCreditAdapterClient::new(&e, &partner_id);
    partner.dispatch(&(500_000 * USDC));
    partner.confirm_subscription(
        &(500_000 * USDC),
        &(500_000 * 1_000_000),
        &crate::oid(&partner.env),
    );
    vault.request_deposit(&(1_000 * USDC), &whale, &whale);
    if with_fees {
        // a day and a small gain: management and performance are due
        e.ledger().set_timestamp(101 * DAY);
        mint.mint(&vault_id, &(900 * USDC));
    }
    let supply = vault.balance(&owner);
    let v = vault.live_valuation();
    vault.propose_valuation(&v);
    // partial picks: the request stays, and a claim is written beside it
    let list: std::vec::Vec<_> = users.iter().map(|u| (u.clone(), 50 * USDC)).collect();
    let list = crate::picks(&e, &list);
    vault.settle(&v, &SettleMode::Both, &list);

    let r = e.cost_estimate().resources();
    assert_eq!(vault.balance(&owner) > supply, with_fees);
    let footprint = r.disk_read_entries + r.memory_read_entries;
    std::println!("{picks} picks: {r:?}");
    assert!(r.instructions < TX_INSTRUCTIONS);
    assert!(r.mem_bytes < TX_MEMORY);
    assert!(footprint < TX_FOOTPRINT);
    assert!(r.write_entries < TX_WRITE_ENTRIES);
    assert!(r.write_bytes < TX_WRITE_BYTES);
    assert!(r.contract_events_size_bytes < TX_EVENTS_BYTES);
}
