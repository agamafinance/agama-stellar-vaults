//! End-to-end tests: vault, engine, oracle and the private-credit and Etherfuse adapters wired together.
#![no_std]
#[cfg(test)]
extern crate std;
#[cfg(test)]
mod audit;
#[cfg(test)]
mod cost;
#[cfg(test)]
mod flow;
#[cfg(test)]
mod fuzz;
#[cfg(test)]
mod split;

/// A fresh fund order id for each test booking (`confirm_subscription`
/// refuses an order twice).
#[cfg(test)]
pub(crate) fn oid(e: &soroban_sdk::Env) -> soroban_sdk::BytesN<32> {
    static N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    let mut b = [0u8; 32];
    b[24..].copy_from_slice(&n.to_be_bytes());
    soroban_sdk::BytesN::from_array(e, &b)
}

#[cfg(test)]
use agama_vault::{AgamaVaultContractClient, SettleMode};
#[cfg(test)]
use soroban_sdk::{Address, Env, Vec};

/// Redeem picks in the order `settle` wants, zeros left out.
#[cfg(test)]
pub(crate) fn picks(e: &Env, picks: &[(Address, i128)]) -> Vec<(Address, i128)> {
    let mut p: std::vec::Vec<_> = picks.iter().filter(|x| x.1 > 0).cloned().collect();
    p.sort();
    Vec::from_slice(e, &p)
}

/// Proposes the live valuation and settles it.
#[cfg(test)]
pub(crate) fn settle(v: &AgamaVaultContractClient, mode: SettleMode, list: &[(Address, i128)]) {
    let live = v.live_valuation();
    v.propose_valuation(&live);
    v.settle(&live, &mode, &picks(&v.env, list));
}

/// Deposits `assets` of `u` through a settlement of its own.
#[cfg(test)]
pub(crate) fn enter(v: &AgamaVaultContractClient, u: &Address, assets: i128) {
    v.request_deposit(&assets, u, u);
    settle(v, SettleMode::Deposit, &[]);
    v.deposit(&assets, u, u, u);
}

/// Claims everything settled for `u`. Returns the USDC.
#[cfg(test)]
pub(crate) fn claim_assets(v: &AgamaVaultContractClient, u: &Address) -> i128 {
    match v.max_redeem(u) {
        0 => 0,
        shares => v.redeem(&shares, u, u, u),
    }
}

/// Claims every share settled for `u`.
#[cfg(test)]
pub(crate) fn claim_shares(v: &AgamaVaultContractClient, u: &Address) -> i128 {
    v.deposit(&v.claimable_deposit_request(u), u, u, u)
}
