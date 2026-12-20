# Formal verification: Certora Sunbeam, z3, property tests

Three layers check the same properties:

1. **Sunbeam rules** (`specs/*.rs`): Rust rules for the Certora Soroban
   prover, compiled into each contract's Wasm behind the `certora` cargo
   feature. They run on the Certora cloud and need a `CERTORAKEY`.
2. **z3 proofs** (`smt/prove.py`): unbounded proofs, over mathematical
   integers, of the arithmetic each rule depends on.
3. **Property tests** (`spec_props.rs` in each crate): proptest and
   exhaustive counterparts of the rules, run on the real contracts by
   `cargo test --workspace` (so by CI).

## Layout

```text
certora/
  specs/{vault,oracle,adapter,engine}.rs   Sunbeam rules
  confs/*.conf                             one prover conf per contract
  build_*.py                               build scripts the confs call
  justfile                                 build / check / prove / smt
  smt/prove.py                             z3 proofs
  vendor/cvlr, vendor/cvlr-soroban         Certora's rule libraries
```

Property tests: `contracts/vault/src/spec_props.rs`,
`contracts/oracle/src/spec_props.rs`,
`contracts/allocation-engine/src/spec_props.rs`,
`adapters/private-credit/src/spec_props.rs` (a child of `test.rs`, to share
its setup) and `crates/agama-interfaces/src/spec_props.rs`.

### How the specs are wired

Each contract crate has an optional `certora` feature that pulls in
`cvlr`, `cvlr-soroban` and `cvlr-soroban-derive` and adds the spec as a
child module (`#[cfg(feature = "certora")] #[path = "../../../certora/specs/<x>.rs"] pub mod certora_spec;`),
so the rules reach crate-private items (`Snapshot`, `queue`, `storage`,
`check_fill`, ...). Without the feature nothing changes: `cargo test`,
`cargo clippy --all-targets` and `stellar contract build` build exactly the
deployable contracts.

The cvlr crates are vendored because upstream `cvlr-soroban` pins
soroban-sdk 26.1; the copy here is bumped to 28. `certora/vendor` is
excluded from the workspace (`exclude` in the root `Cargo.toml`): the crates
are only path dependencies of the optional feature. They still appear in
`Cargo.lock` (Cargo locks optional dependencies too), so `--locked` works
with or without the feature. `agama-interfaces` has no contract, so its
`value_of` rules are compiled into the adapter, which calls it.

## Running Sunbeam

Needs `stellar` CLI 28, the pinned toolchain (`rust-toolchain.toml`) with
`wasm32v1-none`, and `certora-cli` (`pip install certora-cli`, which provides
`certoraSorobanProver`).

Soroban SDK 28 refuses `wasm32-unknown-unknown` and plain `cargo build` for
Wasm, so the build scripts call `stellar contract build --features certora
--optimize=false` with symbols kept (the prover finds rules by export name),
into `target/certora` so the deployable Wasm in `target/` is untouched.

Build only, no key needed:

```sh
cd certora/confs
certoraSorobanProver vault.conf   --compilation_steps_only
certoraSorobanProver oracle.conf  --compilation_steps_only
certoraSorobanProver adapter.conf --compilation_steps_only
certoraSorobanProver engine.conf  --compilation_steps_only
```

Full verification (submits to the Certora cloud):

```sh
export CERTORAKEY=<your key>
cd certora/confs
certoraSorobanProver vault.conf
certoraSorobanProver oracle.conf
certoraSorobanProver adapter.conf
certoraSorobanProver engine.conf
```

One rule: `certoraSorobanProver vault.conf --rule process_pays_at_most_quoted`
(`--rule` takes several names; wildcards match nothing for Soroban). Add
`--wait_for_results all` to get the results in the terminal. Needs
certora-cli >= 8.20 and Java 21 on `PATH`.

Vacuity check: `CERTORA_VACUITY=1 certoraSorobanProver <conf> --rule ...`
builds with the `certora-vacuity` feature, which ends every rule with
`assert(false)`. A rule that still passes never reaches its end: it is
vacuous. (The CLI does not report the prover's own sanity check.)
With `just`: `just -f certora/justfile check` (build only), `prove` (all
confs), `smt`, `build`, `clean`.

## Running the z3 proofs and the property tests

```sh
pip install z3-solver
python3 certora/smt/prove.py          # exits 0 only if every property is PROVED

cargo test --locked --workspace spec_props   # property tests only
cargo test --locked --workspace              # everything (CI)
```

## Rules

Bounds: vault amounts are assumed in `[0, 10^17]` stroops (10^10 USDC),
so no product in `mul_div_with_rounding` leaves i128 (the prover does not
model its I256 fallback); adapter amounts in `[0, 10^30]`; prices in
`(0, 10^25]`. A rule passes when every non-panicking path
satisfies its asserts; `cvlr_satisfy` rules are reachability checks that
guard the others against vacuity. Rules that read the USDC balance, the
engine or the oracle through a cross-contract call assume the prover returns
the same value for the same read when no state changed in between.

### Vault (`specs/vault.rs`, `confs/vault.conf`)

Every entry point takes one `Snapshot` (liquid, deployed, supply, held) per
call and prices every conversion and limit in that call with it, so the share
math rules are stated on a `Snapshot`. `held` is the unreleased queue
surplus capped at half the gross, `min(raw, gross / 2)`, for any `raw >= 0`;
the deposit rules re-cap it on the gross after the deposit, as the contract
does.

| Rule | States |
|---|---|
| `to_shares_floor_le_ceil` | `to_shares(Floor) <= to_shares(Ceil) <= to_shares(Floor) + 1` |
| `to_assets_floor_le_ceil` | same for `to_assets` |
| `round_trip_assets_never_grows` | assets -> shares -> assets (floor) never grows |
| `round_trip_shares_never_grows` | shares -> assets -> shares (floor) never grows |
| `deposit_then_redeem_never_profits` | `deposit(a)` then redeeming the minted shares returns at most `a` |
| `mint_then_redeem_never_profits` | `mint` (pays ceil) then `redeem` returns at most what was paid |
| `withdraw_burns_at_least_fair_shares` | `withdraw` burns at least the floor share count |
| `impaired_monotonic_in_total` | less assets, same supply: still impaired |
| `impaired_monotonic_in_supply` | more supply, same assets: still impaired |
| `deposit_never_impairs` | a deposit into a healthy vault leaves it healthy |
| `held_surplus_capped` | **new**: `0 <= held_surplus <= max(gross, 0) / 2` |
| `impaired_reachable` | (satisfy) the vault can be impaired |
| `request_refuses_dust` | `request` refuses a request worth `< MIN_REQUEST_ASSETS` |
| `request_updates_pending` | `request` adds exactly `shares` to `pending_shares` and records `assets` = the floor value of the shares at request time (the quote) and `unlock_ledger` = now + the cancel delay |
| `process_never_pays_more_than_liquid` | one `process` call sets aside at most the liquid USDC it started with; liquid stays `>= 0` |
| `process_keeps_pending_nonneg` | inductive step: `pending_shares >= 0` after `process` |
| `cancel_keeps_pending_nonneg` | inductive step: `pending_shares >= 0` after `cancel` |
| `process_pays_at_most_quoted` | **new**: the head request is paid at most its quoted `assets` and at most its shares' value at processing, all of it credited to its owner |
| `process_can_pay_below_quote` | (satisfy) a request can be paid less than its quote (a loss reaches queued shares) |
| `cancel_refused_before_delay` | **new**: `cancel` panics while `ledger < unlock_ledger` |
| `cancel_possible_after_delay` | (satisfy) a request can be cancelled |
| `cancel_delay_bounded` | the owner cannot set a delay above `MAX_CANCEL_DELAY_LEDGERS` (one day) |
| `max_views_zero_when_paused` | while paused, `max_deposit`, `max_mint`, `max_withdraw`, `max_redeem` return 0 |
| `burn_lowers_supply_by_amount` | SEP-41 `burn` lowers the supply by exactly the amount and leaves the escrowed shares and the claims untouched |
| `burn_from_lowers_supply_by_amount` | the same for `burn_from` |
| `burn_reachable` | vacuity guard: `burn` can succeed |
| `sync_exits_closed` | `max_withdraw` and `max_redeem` are always 0: exits are queue-only (since 2026-12-20; replaces `max_withdraw_within_free`) |
| `request_readable`, `request_reachable`, `cancel_reachable`, `process_pays_reachable` | (satisfy) vacuity guards: a stored request can be read, `request` / `cancel` can succeed, `process` can pay |

### Oracle (`specs/oracle.rs`, `confs/oracle.conf`)

| Rule | States |
|---|---|
| `reporter_push_bounded_or_halts` | a reporter push either halts the feed (price unchanged) or records a price within `max_deviation_bps` of both anchors |
| `within_bound_means_relative_move` | the bound is `anchor*(1-bps) <= price <= anchor*(1+bps)` |
| `halted_feed_reads_none` | a halted feed reads `None` through `lastprice`, `price`, `prices` and `unlocked_price` |
| `reporter_cannot_write_halted_feed` | a reporter push to a halted feed panics |
| `reporter_never_unhalts` | only `force_price` clears a halt |
| `push_can_halt` | (satisfy) a push can halt the feed |
| `within_bound_overflow_is_out_of_bound` | **new**: a move too large for i128 is out of bound (checked `within_bound`, no trap) |
| `overflowing_push_halts` | **new**: such a push halts the feed and records nothing (the old O-1 finding, fixed) |
| `unlocked_le_raw` | **new**: `unlocked_price` is `None` exactly when `lastprice` is, never above it, same timestamp |
| `unlock_between_base_and_target` | **new**: an unlock stays in `[base, target]`, rises with time; a fall (`target <= base`) is the target at once |
| `push_fall_applies_at_once` | **new**: after any recorded push or forced price, `unlocked_price <= price`, and `== price` when the push is at or below the price released before it |
| `add_feed_respects_max_feeds` | **new**: `add_feed` never takes the oracle past `MAX_FEEDS` |
| `unlock_secs_bounded` | `set_unlock_secs` never stores more than `MAX_UNLOCK_SECS` |
| `set_unlock_secs_never_speeds_up` | **new**: after `set_unlock_secs`, the released price at any later time is never above the old schedule's; target unchanged |
| `target_drop_dates_last_fall` | **new**: a recorded push below the target sets `last_fall` to now; otherwise `last_fall` is unchanged |

### Adapter (`specs/adapter.rs`, `confs/adapter.conf`)

| Rule | States |
|---|---|
| `value_of_no_overflow_realistic` | `value_of` never overflows at 7 dp (units up to 10^12 fund share, price up to 100) |
| `value_of_no_overflow_realistic_14dp` | same with a 14 dp (Reflector-style) price |
| `value_of_monotonic_in_units` | more units never value lower (and overflow is monotonic) |
| `value_of_monotonic_in_price` | a higher price never values lower |
| `value_of_rounds_down` | the value is the exact floor |
| `total_value_excludes_unbooked` | `total_value = min(cash + units x unlocked price - deferred, cash + units x raw price)` with `cash = balance - unbooked + in_transit`; `available = max(balance - unbooked - max(deferred, 0), 0)` |
| `hold_received_lowers_value` | **new**: holding `x` unbooked lowers `total_value` by exactly `x` |
| `book_received_moves_unbooked_to_idle` | **new**: booking moves `usdc` from unbooked to idle and removes the units, within the held amounts |
| `withdraw_never_spends_unbooked` | the engine cannot withdraw more than `withdrawable` (idle less a positive deferral, never above idle: unbooked USDC is not withdrawable) |
| `deferred_void_after_fall_or_end` | **new**: a subscription deferral is 0 once `last_fall > start`, any deferral is 0 after its end, and otherwise stays between 0 and its stored amount |
| `fill_respects_loss_budget` | **new**: every fill goes through `check_fill`; an accepted one keeps `carried + window loss` within `loss_budget_bps` of its base (today's value less `uncounted`, at least the window's stored base, and the previous window's base while a loss is carried), same window start, adds exactly its loss against the raw price, never nets a gain |
| `fill_loss_reachable` | (satisfy) a fill can book a loss |
| `loss_budget_bounded` | the owner cannot set a budget above `MAX_LOSS_BUDGET_BPS` |

### Allocation Engine (`specs/engine.rs`, `confs/engine.conf`)

| Rule | States |
|---|---|
| `within_matches_division` | `within(v, cap, total)` is exactly `v <= floor(cap * total / BPS)` |
| `within_extremes` | a 100% cap admits everything up to the total, 0% only zero |
| `within_monotonic` | a smaller value, a higher cap stay within |

## Results

First cloud runs: 2026-12-10, certora-cli 8.21.0 (prover 8.21.0), Java 21,
from `audit/hardening` at `77a0697` plus the spec updates on
`test/sunbeam-run`. Reports are private to the org that ran them.

### Read this first: most contract-level rules are vacuous

The prover cannot read or write a storage entry whose key is a
`#[contracttype]` enum variant with a name of 9 characters or fewer
(a `SymbolSmall` inside the key `Vec`), as generated by soroban-sdk 28:
the path is dropped as if it reverted. Probes (job
`9867659f-e509-4e81-b82b-a09eb921034e`): `set(&Key::Short, ..)` and
`set(&Key::ShortU(n), ..)` unreachable, `set(&Key::LongerThanNine, ..)`,
`set(&Key::LongerThanNineU(n), ..)` and a bare `symbol_short!` key reachable.
Nearly every key of the four contracts is short (`Config`, `Feed`, `Request`,
`Engine`, `QueueHead`, `Claimable`, `Paused`, token `Balance`, ...), so every
rule that touches them only checks the paths where nothing is read or
written: they "pass" without proving anything. The vacuity build
(`CERTORA_VACUITY=1`) confirms it rule by rule, and the `cvlr_satisfy`
guards (`request_readable`, `request_reachable`, `cancel_reachable`,
`process_pays_reachable`, `push_can_halt`, `fill_loss_reachable`,
`process_can_pay_below_quote`, `cancel_possible_after_delay`) are all
unsatisfiable. This is a prover limitation, not a contract property; it
needs a Certora fix (or keys longer than 9 characters, a contract change not
made here). Those rules stay covered by the property tests.

Other prover settings found on the way: `precise_bitwise_ops` makes every
i128 multiplication rule time out (now off in all confs); a folded i128
constant `10^20` crashed the prover ("Expected 100000000000000 to be an
Int", now a pinned nondet); the vault bound was lowered to 10^17 because
the prover does not model the I256 fallback of `mul_div_with_rounding`
(with 10^30, `to_shares_floor_le_ceil` and
`withdraw_burns_at_least_fair_shares` got spurious counterexamples).

Legend: **verified** = passed and not vacuous (the vacuity build reaches the
end); **vacuous** = passed, but the vacuity build shows no path reaches the
end; **unsat** = a `cvlr_satisfy` guard with no witness; **timeout** = no
answer within the prover's 600 s per rule (z3 and property tests cover it).

### Allocation Engine

| Rule | Result | Report |
|---|---|---|
| `within_matches_division` | verified | [982a811c](https://app.certora.com/orgs/l9g9lv2372/jobs/982a811c-cff7-4432-b933-70cbe56de75d/report), vacuity [05dfd02d](https://app.certora.com/orgs/l9g9lv2372/jobs/05dfd02d-eb11-4341-b548-6d0ae8983a8e/report) |
| `within_extremes` | verified | same |
| `within_monotonic` | verified | same |

(With `precise_bitwise_ops` all three timed out:
[04dfcca3](https://app.certora.com/orgs/l9g9lv2372/jobs/04dfcca3-63b5-424e-a144-f3e658b50ea4/report).)

### Vault

| Rule | Result | Report |
|---|---|---|
| `to_shares_floor_le_ceil`, `to_assets_floor_le_ceil` | verified | [0f7c0c07](https://app.certora.com/orgs/l9g9lv2372/jobs/0f7c0c07-40ef-4e62-8d85-0a8cd565a814/report), vacuity [b273623e](https://app.certora.com/orgs/l9g9lv2372/jobs/b273623e-1767-4dad-a084-5d1529c251b9/report) |
| `withdraw_burns_at_least_fair_shares` | verified | same |
| `held_surplus_capped` | verified | same |
| `impaired_monotonic_in_total`, `impaired_monotonic_in_supply` | verified | same, vacuity [b58c6d79](https://app.certora.com/orgs/l9g9lv2372/jobs/b58c6d79-9d6a-45a2-923f-10b6548bb8a8/report) |
| `impaired_reachable` | satisfied | [0f7c0c07](https://app.certora.com/orgs/l9g9lv2372/jobs/0f7c0c07-40ef-4e62-8d85-0a8cd565a814/report) |
| `deposit_never_impairs` | **violated** (real, see below) | same |
| `round_trip_shares_never_grows` | verified | same |
| `round_trip_assets_never_grows` | timeout | same |
| `deposit_then_redeem_never_profits`, `mint_then_redeem_never_profits` | timeout | same |
| `request_updates_pending`, `process_never_pays_more_than_liquid`, `process_keeps_pending_nonneg`, `cancel_keeps_pending_nonneg`, `process_pays_at_most_quoted`, `cancel_delay_bounded`, `max_views_zero_when_paused`, `max_withdraw_within_free` | vacuous | [76d0ab7e](https://app.certora.com/orgs/l9g9lv2372/jobs/76d0ab7e-2516-42d3-9eca-a53c8a10fda2/report), vacuity [b58c6d79](https://app.certora.com/orgs/l9g9lv2372/jobs/b58c6d79-9d6a-45a2-923f-10b6548bb8a8/report) |
| `request_refuses_dust`, `cancel_refused_before_delay` | passed, not meaningful (must-revert rules whose setup reads short keys) | [76d0ab7e](https://app.certora.com/orgs/l9g9lv2372/jobs/76d0ab7e-2516-42d3-9eca-a53c8a10fda2/report) |
| `process_can_pay_below_quote`, `cancel_possible_after_delay`, `request_readable`, `request_reachable`, `cancel_reachable`, `process_pays_reachable` | unsat | [76d0ab7e](https://app.certora.com/orgs/l9g9lv2372/jobs/76d0ab7e-2516-42d3-9eca-a53c8a10fda2/report), [d3ea8cab](https://app.certora.com/orgs/l9g9lv2372/jobs/d3ea8cab-2031-4596-8bb4-6b7f7be19183/report) |

**`deposit_never_impairs` counterexample** (checked on the real `Snapshot`
code with a unit test): liquid 100, deployed 0, raw held surplus 100, supply
5,000. Held = min(100, 100/2) = 50, total 50, not impaired (50 x 100 =
5,000, not < 5,000). Deposit 100: 9,805 shares minted. After: gross 200,
held re-capped to min(100, 200/2) = 100, total 100, supply 14,805, and
100 x 100 < 14,805: impaired. Cause: while the `gross / 2` cap binds, a
deposit of `a` raises the held surplus by `a / 2`, so total assets rise by
only half the deposit while shares are minted at the old price. Reachable
only with the share price near the 1% impairment line and the cap binding
(a held surplus above half the gross, i.e. after a large queued exit with a
gain followed by a loss); the impairment then lifts as the surplus is
released. The same mechanism makes such a depositor's shares worth less
right after the deposit (about half of it, regained over the release).
Low severity; the contract was not changed.

### Oracle

| Rule | Result | Report |
|---|---|---|
| `within_bound_overflow_is_out_of_bound` | verified | [47ef93b6](https://app.certora.com/orgs/l9g9lv2372/jobs/47ef93b6-4a35-4f8e-aac3-e1f4baa4bf20/report), vacuity [f7a15ecc](https://app.certora.com/orgs/l9g9lv2372/jobs/f7a15ecc-02d9-4230-892b-c889bd32efc4/report) |
| `within_bound_means_relative_move`, `unlock_between_base_and_target` | timeout (with and without precise bitwise ops) | [47ef93b6](https://app.certora.com/orgs/l9g9lv2372/jobs/47ef93b6-4a35-4f8e-aac3-e1f4baa4bf20/report), [cba4aead](https://app.certora.com/orgs/l9g9lv2372/jobs/cba4aead-f277-40db-aa48-4c23a0ea9ed7/report) |
| `reporter_push_bounded_or_halts`, `halted_feed_reads_none`, `reporter_never_unhalts`, `overflowing_push_halts`, `unlocked_le_raw`, `add_feed_respects_max_feeds`, `unlock_secs_bounded`, `set_unlock_secs_never_speeds_up`, `target_drop_dates_last_fall` | vacuous | [47ef93b6](https://app.certora.com/orgs/l9g9lv2372/jobs/47ef93b6-4a35-4f8e-aac3-e1f4baa4bf20/report), vacuity [f7a15ecc](https://app.certora.com/orgs/l9g9lv2372/jobs/f7a15ecc-02d9-4230-892b-c889bd32efc4/report), [8de5f61b](https://app.certora.com/orgs/l9g9lv2372/jobs/8de5f61b-ba88-47a3-b52a-06ffe74974ea/report) |
| `reporter_cannot_write_halted_feed` | passed, not meaningful (must-revert, reads short keys) | [47ef93b6](https://app.certora.com/orgs/l9g9lv2372/jobs/47ef93b6-4a35-4f8e-aac3-e1f4baa4bf20/report) |
| `push_can_halt` | unsat | same |
| `push_fall_applies_at_once` | not run: exceeds the prover's 1,000,000 command limit (and 100,000 blocks without the conf's `maxBlockCount`) | [8de5f61b](https://app.certora.com/orgs/l9g9lv2372/jobs/8de5f61b-ba88-47a3-b52a-06ffe74974ea/report) |

### Adapter

| Rule | Result | Report |
|---|---|---|
| `value_of_no_overflow_realistic`, `value_of_no_overflow_realistic_14dp`, `value_of_rounds_down` | verified | [982f8e3a](https://app.certora.com/orgs/l9g9lv2372/jobs/982f8e3a-4388-4e33-85c7-0faae89093c4/report), vacuity [168cf375](https://app.certora.com/orgs/l9g9lv2372/jobs/168cf375-2e12-457e-a70a-e16c808147ff/report) |
| `loss_budget_bounded` | verified | same |
| `value_of_monotonic_in_units`, `value_of_monotonic_in_price` | inconclusive: violated with bitwise ops over-approximated (the `checked_mul` overflow flag is then free, so `Some`/`None` can disagree), timeout with them precise | [982f8e3a](https://app.certora.com/orgs/l9g9lv2372/jobs/982f8e3a-4388-4e33-85c7-0faae89093c4/report), [65f68334](https://app.certora.com/orgs/l9g9lv2372/jobs/65f68334-d024-4c21-8f49-cbe7b7c1c0f5/report) |
| `total_value_excludes_unbooked`, `hold_received_lowers_value`, `book_received_moves_unbooked_to_idle`, `deferred_void_after_fall_or_end`, `fill_respects_loss_budget` | vacuous | [982f8e3a](https://app.certora.com/orgs/l9g9lv2372/jobs/982f8e3a-4388-4e33-85c7-0faae89093c4/report), vacuity [168cf375](https://app.certora.com/orgs/l9g9lv2372/jobs/168cf375-2e12-457e-a70a-e16c808147ff/report) |
| `withdraw_never_spends_unbooked` | passed, not meaningful (must-revert, reads `Config`) | [982f8e3a](https://app.certora.com/orgs/l9g9lv2372/jobs/982f8e3a-4388-4e33-85c7-0faae89093c4/report) |
| `fill_loss_reachable` | unsat | same |

The monotonicity of `value_of` is proved by z3 (`smt/prove.py`) at any
scale and by the property tests; the violation is read as a modelling
artifact, not a finding.

## What was proved locally

Before the first cloud run (see Results below for the prover). Locally:

- **Sunbeam build**: all four confs pass `certoraSorobanProver <conf>
  --compilation_steps_only`; every rule is exported from its Wasm.
- **z3** (`smt/prove.py`, z3 4.x/5.x), 24 properties, all PROVED, each with
  a vacuity check of its premises:
  share math (floor/ceil, round trips, deposit/mint then redeem, withdraw,
  impairment), queue (paid `<= quote`, `<=` value now, `<=` liquid;
  processing never lowers the remaining holders' share price; cancel only
  after the delay), `value_of` (monotonic at any scale, no overflow at
  realistic bounds), engine `within`, oracle checked `within_bound` (sound
  on all of i128, equal to the relative band when nothing overflows, exact up
  to 10^25, an overflowing move is out of bound), unlocking (stays in
  `[base, target]`, monotone in time, after a push `unlocked <= price` and a
  fall applies at once), adapter loss budget (one fill never takes the
  window past its budget; a window's losses stay within the budget of its
  largest value) and the unbooked bucket (outside `total_value`; a hold
  lowers it by its amount, an unbooked receipt leaves it unchanged).
- **Property tests** (`cargo test --workspace`, all pass):
  - vault: every `Snapshot` rule exhaustively on a small domain and by
    proptest up to 10^30 and at realistic magnitudes, `mul_div` exactness,
    impairment monotonicity, the queue step (paid `<=` quote and value, share
    price never falls, in 256 bits); on the contract: `request` refuses
    exactly the dust and records the quote, `process` pays every entry
    exactly `min(value as process reaches it, quote)` and never more than
    the liquid USDC, cancel refused before the owner-set delay and allowed
    after, the delay capped at a day, every `max_*` 0 while paused and
    within free liquidity otherwise;
  - oracle: random push / force sequences (bounded or halts, halted reads
    `None` everywhere, `unlocked <= lastprice`), the greedy-walk rate limit,
    checked `within_bound` sound on all of i128 (against a 256-bit exact
    check), unlock range and monotonicity, a fall applies at once, `MAX_FEEDS`,
    and an overflowing push now halts the feed;
  - adapter: random sequences of redemptions, subscriptions, CCTP receipts
    (with and without a halted feed), holds, bookings, relayed mints,
    withdrawals and price moves, with `total_value` / `available` restated
    after every step and every fill checked against the loss-budget contract;
    and one-window sequences where the window's loss never exceeds the budget
    of its largest value;
  - engine `within` and `value_of` as before.

No property fails on the current code.

### Notes (not failures)

- `Unlock::at` now computes `(target - base) * elapsed` checked: a rise too
  large to interpolate is released at once instead of trapping (only an
  absurd forced price gets there). The rules and tests bound prices to 10^25.
- The loss window is a fixed 7-day window opened by the first fill after
  the previous one closed (`adapters/private-credit/src/lib.rs:469`), not a
  sliding one: fills just before and just after a window boundary can lose
  up to two budgets within a short time. Each window, on its own, is within
  budget (proved).
- The budget is measured at each fill on the value at that time; a window's
  total is bounded by the budget of the largest value seen in it, not of the
  current one (proved), so a later drop in value (withdrawal, write-down)
  can leave the window's total above the current budget without any fill
  breaking the rule.
