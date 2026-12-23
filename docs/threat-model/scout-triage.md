# Scout triage

This run (2026-12-10) predates the asynchronous vault and the Etherfuse adapter: its vault rows describe the former redeem
queue, `queue.rs` no longer exists, and the source links and line numbers of the raw report point at the code of that day.
Scout has to be run again on the deployed code.

`cargo scout-audit` (CoinFabrik Scout 0.3.17, 39 detectors, all loaded) on the whole workspace. Raw report:
[`scout-report.md`](scout-report.md).

Earlier runs reported 0 findings because the integration-test crate failed to build for `wasm32v1-none`
(no `#![no_std]`), which aborted the analysis while the summary still printed "Analyzed". The crate is now
`no_std` and every crate is analysed. Note also that Scout's `known_vulnerabilities` detector cannot parse
the current RustSec database (CVSS 4.0 entries) and reports nothing; `cargo audit` is used instead.

| Detector | Hits | Verdict |
| --- | --- | --- |
| integer_overflow_or_underflow | 51 | False positives. The release profile sets `overflow-checks = true`: an overflow reverts the transaction, never wraps. Each operand was checked: bounded (supply, BPS, ledger sequence) or set by a trusted role, so at worst a caller reverts their own call. Price math uses checked operations (`value_of`). |
| storage_change_events | 9 | False positives. Every flagged function emits an event, some through a helper (`queue::cancel`, `queue::claim`, oracle `write`). The silent writes are the decimals cache and the oracle anchor rotation, which are not configuration. |
| unsafe_unwrap | 8 | False positives: every key is written in the constructor. |
| soroban_version | 6 | Informational: soroban-sdk 28 while 30 exists. OpenZeppelin Stellar Contracts 0.8 requires `^28`; the wasm targets protocol 28 and deploys on protocol 30. |
| dos_unexpected_revert_with_storage | 4 | False positives: owner-only (`#[only_owner]` not recognised) and capped at 10 adapters, or a local `Map`/`Vec`. |
| divide_before_multiply | 2 | Intended: `/ 10 * 10` rounds to CCTP's 6-decimal unit. |
| front_running | 1 | False positive: `claim` pays an amount fixed at processing. |
| dynamic_storage | 1 | Real, low: the oracle feed list in instance storage has no cap (owner-only). Capped: `MAX_FEEDS = 16`. |
| dos_unbounded_operation | 1 | False positive: the loop is bounded by the 32-record history. |

## Supply chain (`cargo audit`, `cargo deny`)

- Advisories hit only host-side crates (curve25519-dalek, crypto-bigint, serde_json) pulled by
  soroban-env-host under `testutils` or by proc-macros: none is compiled into the contracts.
- heapless 0.8 is in the wasm (through stellar-strkey) with "unsound" advisories in code paths stellar-strkey
  does not use (Spsc, Deque, IndexMap).
- No git dependencies; 249 crates.io packages with checksums; `Cargo.lock` committed. Toolchain pinned to
  1.99.1, soroban-sdk and OpenZeppelin crates pinned exactly, CI builds `--locked`.
- Release profile matches Stellar's recommendation (`opt-level = "z"`, `overflow-checks`, `lto`,
  `panic = "abort"`, `codegen-units = 1`, symbols stripped).

## Wasm artifacts (deployed on mainnet, 2026-12-23)

| Contract | Size | of 128 KiB |
| --- | --- | --- |
| vault | 87.2 KB | 68.2% |
| private-credit adapter | 35.0 KB | 27.3% |
| oracle | 32.1 KB | 25.1% |
| Etherfuse adapter | 24.8 KB | 19.3% |
| allocation engine | 17.7 KB | 13.8% |

No test, mock or debug function is exported; exports match the contract specs.
