//! End-to-end tests: vault, engine, oracle and the private-credit and Etherfuse adapters wired together.
#![no_std]
#[cfg(test)]
extern crate std;
#[cfg(test)]
mod audit;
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
