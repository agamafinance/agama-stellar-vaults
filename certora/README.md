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

One rule: `certoraSorobanProver vault.conf --rule process_pays_at_most_quoted`.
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

Bounds: amounts are assumed in `[0, 10^30]` stroops (10^23 USDC) and
prices in `(0, 10^25]`, far above any real value, so no rule is vacuous
because of an overflow panic. A rule passes when every non-panicking path
satisfies its asserts; `cvlr_satisfy` rules are reachability checks that
guard the others against vacuity. Rules that read the USDC balance, the
engine or the oracle through a cross-contract call assume the prover returns
the same value for the same read when no state changed in between.

### Vault (`specs/vault.rs`, `confs/vault.conf`)

Every entry point takes one `Snapshot` (liquid, deployed, supply) per call
and prices every conversion and limit in that call with it, so the share
math rules are stated on a `Snapshot`.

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
| `impaired_reachable` | (satisfy) the vault can be impaired |
| `request_refuses_dust` | `request` refuses a request worth `< MIN_REQUEST_ASSETS` |
| `request_updates_pending` | `request` adds exactly `shares` to `pending_shares` and records `assets` = the floor value of the shares at request time (the quote) and the ledger |
| `process_never_pays_more_than_liquid` | one `process` call sets aside at most the liquid USDC it started with; liquid stays `>= 0` |
| `process_keeps_pending_nonneg` | inductive step: `pending_shares >= 0` after `process` |
| `cancel_keeps_pending_nonneg` | inductive step: `pending_shares >= 0` after `cancel` |
| `process_pays_at_most_quoted` | **new**: the head request is paid at most its quoted `assets` and at most its shares' value at processing, all of it credited to its owner |
| `process_can_pay_below_quote` | (satisfy) a request can be paid less than its quote (a loss reaches queued shares) |
| `cancel_refused_before_delay` | **new**: `cancel` panics while `ledger < requested + cancel_delay` |
| `cancel_possible_after_delay` | (satisfy) a request can be cancelled |
| `cancel_delay_bounded` | the owner cannot set a delay above `MAX_CANCEL_DELAY_LEDGERS` (one day) |
| `max_views_zero_when_paused` | while paused, `max_deposit`, `max_mint`, `max_withdraw`, `max_redeem` return 0 |
| `max_withdraw_within_free` | `max_withdraw` is `>= 0` and never above the snapshot's free liquidity (queue served first) |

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

### Adapter (`specs/adapter.rs`, `confs/adapter.conf`)

| Rule | States |
|---|---|
| `value_of_no_overflow_realistic` | `value_of` never overflows at 7 dp (units up to 10^12 tkUSD, price up to 100) |
| `value_of_no_overflow_realistic_14dp` | same with a 14 dp (Reflector-style) price |
| `value_of_monotonic_in_units` | more units never value lower (and overflow is monotonic) |
| `value_of_monotonic_in_price` | a higher price never values lower |
| `value_of_rounds_down` | the value is the exact floor |
| `total_value_excludes_unbooked` | **new**: `total_value = balance - unbooked + in_transit + units x unlocked price`, `available = balance - unbooked` |
| `hold_received_lowers_value` | **new**: holding `x` unbooked lowers `total_value` by exactly `x` |
| `book_received_moves_unbooked_to_idle` | **new**: booking moves `usdc` from unbooked to idle and removes the units, within the held amounts |
| `withdraw_never_spends_unbooked` | **new**: the engine cannot withdraw more than idle (unbooked USDC is not withdrawable) |
| `fill_respects_loss_budget` | **new**: every fill goes through `check_fill`; an accepted one keeps the window (same start) within `loss_budget_bps` of the value it was measured on, adds exactly its loss against the raw price, never nets a gain |
| `fill_loss_reachable` | (satisfy) a fill can book a loss |
| `loss_budget_bounded` | the owner cannot set a budget above `MAX_LOSS_BUDGET_BPS` |

### Allocation Engine (`specs/engine.rs`, `confs/engine.conf`)

| Rule | States |
|---|---|
| `within_matches_division` | `within(v, cap, total)` is exactly `v <= floor(cap * total / BPS)` |
| `within_extremes` | a 100% cap admits everything up to the total, 0% only zero |
| `within_monotonic` | a smaller value, a higher cap stay within |

## What was proved locally

The prover itself was not run (no `CERTORAKEY`). Locally:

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

- `Unlock::at` (`contracts/oracle/src/lib.rs:118`) computes
  `(target - base) * elapsed` unchecked: with a rise above ~6.5e31 (a 7 dp
  price of ~6.5e24 USDC, reachable only after an owner `force_price` that
  large) it overflows and `unlocked_price` traps instead of returning a
  price. The effect is the same as a halt (valuation stops). The rules and
  tests bound prices to 10^25.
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
