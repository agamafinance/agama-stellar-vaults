//! End-to-end tests: vault, engine, oracle and the private-credit and Etherfuse adapters wired together.
#![no_std]
#[cfg(test)]
extern crate std;
#[cfg(test)]
mod flow;
#[cfg(test)]
mod fuzz;
#[cfg(test)]
mod split;
