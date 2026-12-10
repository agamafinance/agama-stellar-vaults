# Agama Stellar Vaults — STRIDE Threat Model

Scope: the Soroban contracts in `agamafinance/agama-stellar-vaults` (vault, allocation engine, oracle with the
`TKUSD` feed, Tenka private-credit adapter with its Circle CCTP V2 route, shared interfaces) and the off-chain
keeper (`scripts/keeper.py`). 2,510 lines of Rust outside tests, about 1,850 of them code (no blank or comment
lines). Version: branch `audit/hardening`, December 2026. Network: Stellar testnet (live), mainnet not yet
deployed. Status markers: ✅ implemented (with code pointer) · ❌ open · ☑️ accepted risk.

## 1. What are we working on?

Agama issues **agUSD**, a SEP-56 tokenized vault share on Stellar backed by USDC. Deposited USDC is routed,
through an allocation engine with hard caps, to **Tenka tkUSD** (tokenized private credit, an ERC-4626 fund
share on Ethereum), 100% of the book today. USDC leaves Stellar through **Circle CCTP V2** (burn on Stellar,
standard finality 2000, zero fee, minted on Ethereum to a fixed Agama Safe), and comes back the same way. The
share price (`total_assets / total_supply`) follows the tkUSD share price relayed to an Agama SEP-40 oracle.

| Component | Lines (code) | Role | Key controls |
| --- | --- | --- | --- |
| Vault (`contracts/vault`) | 914 (676) | SEP-56 deposit / mint / withdraw / redeem of agUSD against USDC; FIFO redemption queue (`request_redeem`, `cancel_redeem`, `process_redeems`, `claim`) | OpenZeppelin Stellar 0.8 vault math with virtual offset; seed deposit; one valuation `Snapshot` per entry point; exits bounded by free liquidity (liquid minus what the queue is owed); `reserved_assets` for processed claims; 1 USDC minimum partial request; at most 40 requests paid per call; impaired state (< 1% of par) closes deposits and queue processing; pausable, claims still pay while paused |
| Allocation engine (`contracts/allocation-engine`) | 428 (334) | Moves liquid USDC between the vault and up to 10 adapters (one today) | Curator-only `allocate` / `deallocate`; adapter, originator and jurisdiction caps (bps); reserve floor on free liquidity; `release` can never touch `reserved_assets` or USDC owed to the queue; pause stops `allocate` only |
| Oracle (`contracts/oracle`) | 461 (354) | SEP-40 push oracle, one feed `Other("TKUSD")` | Allow-listed reporters; first price is the owner's; push bounded by `max_deviation_bps` against the current and previous window anchors; a push past the bound halts the feed (reads `None`) until the owner's `force_price`; timestamps strictly increasing and not in the future; 32-entry history |
| Tenka adapter (`adapters/private-credit`) | 574 (421) | Holds idle USDC, `dispatch`es it through CCTP `deposit_for_burn`, books `in_transit` and tkUSD `units`; values `idle + in_transit + units × price` | Operator-only flows; bridge route fixed by the owner (`set_bridge`, fee 0, finality 1000/2000, non-zero recipient); `dispatch` keeps idle the queue's shortfall; fills within `max_slippage_bps` (≤ 5%) of the oracle; price refused past `max_age`; write-offs only with the vault paused; decimals cached |
| Interfaces (`crates/agama-interfaces`) | 133 (68) | SEP-40, `StrategyAdapter`, engine and vault clients, `value_of` | Checked arithmetic (`None` on overflow) |
| Keeper (`scripts/keeper.py`, off-chain) | 181 | Every 5 min: relays `MasterVault.convertToAssets(1e6)` to `TKUSD`, processes the queue, checks valuation; daily TTL extension of every contract instance | Never pushes past the bound (alerts); simulates before sending |

Roles: **Owner** (multisig in production): configuration, pause, engine, adapter registry and caps, bridge
route, operator, limits, write-offs, feeds, reporters, forced price. **Curator**: allocate / deallocate within
caps. **Operator**: dispatch, and the off-chain legs (Tenka subscription and redemption from the Safe, CCTP
return), booked on-chain with `confirm_subscription`, `settle_redemption`, `cancel_transit`. **Reporter** (the
keeper's key): pushes prices within the bound. **Anyone**: deposit, exit, queue, `process_redeems`.
`renounce_ownership` is disabled on all four contracts.

### Data flow

![Data flow](dataflow.png)

Life of a dollar: (1) a user deposits USDC and receives agUSD at the current price; (2) the curator allocates
liquid USDC to the Tenka adapter, within caps and the reserve floor; (3) the operator calls `dispatch`: the
adapter approves the CCTP TokenMessengerMinter for exactly the amount and burns it, Circle attests, USDC is
minted on Ethereum (domain 0) to the Agama Safe; (4) the Safe subscribes tkUSD at Tenka, the operator books the
units (`confirm_subscription`, checked against the oracle); (5) the keeper relays the tkUSD share price, the
adapter values the units, the share price follows; (6) exits are paid instantly from free liquidity, otherwise
queued; (7) for a queued exit the Safe redeems tkUSD, CCTP returns USDC to the operator's Stellar account, the
operator pays it into the adapter in the booking call (`settle_redemption`), the curator deallocates, anyone
processes the queue and the user claims.

Trust boundaries: **TB1** user ↔ vault (untrusted input, the only public write surface); **TB2** privileged
keys (owner, curator, operator, reporter/keeper) ↔ contracts; **TB3** adapter ↔ Circle contracts on Stellar
(TokenMessengerMinter, USDC SAC); **TB4** Circle Iris attestation (off-chain); **TB5** Ethereum (Agama Safe,
Tenka, the RPC the keeper reads). A sixth, implicit boundary is the Soroban host itself: per-transaction
resource limits and state archival (TTL).

## 2. What can go wrong?

| Threat | Issues |
| --- | --- |
| **S**poofing | **Spoof.1** (TB2) A caller impersonates the owner, curator, operator or engine (`allocate`, `release`, adapter `deposit`/`withdraw`, `dispatch`, `settle_redemption`, `write_off_transit`). **Spoof.2** (TB2) A forged or stolen reporter key pushes a false tkUSD price; one reporter is enough, there is no quorum. **Spoof.3** (TB5) The keeper reads the price from a single public Ethereum RPC at the `latest` block: a spoofed or faulty endpoint feeds the reporter a wrong price, which the reporter then signs. **Spoof.4** (TB1) A third party cancels, claims or queues someone else's shares (`cancel_redeem`, `claim`, `request_redeem`, operator/allowance paths of `withdraw`/`redeem`). **Spoof.5** (TB2) A contract registered as an adapter, or set as the engine, reports a fake `total_value`. **Spoof.6** (TB3/TB4) A fake TokenMessenger, or a CCTP message to a recipient other than the Safe. |
| **T**ampering | **Tamper.1** First-depositor inflation / donation to the vault or the adapter (USDC sent directly raises `idle`). **Tamper.2** A compromised reporter walks the price inside the bound: with `max_deviation_bps = 500` and a 1-day `resolution` (deploy script), the window rule still allows about +5% every two windows, while tkUSD really moves ~0.1% a week; combined with a deposit and an instant exit from free liquidity, the step is taken from other holders. **Tamper.3** The oracle's `resolution` is 0, or `max_deviation_bps` is 0: the window rule collapses to "per push" and chained pushes walk freely. **Tamper.4** The bridge route (`token_messenger`, `domain`, `mint_recipient`) is changed, or cleared (`set_bridge(None)` sends the next dispatches to the operator). **Tamper.5** Operator books fills off the market: `confirm_subscription` with too few units, `settle_redemption` with too little USDC, each up to `max_slippage_bps`, repeatable on every cycle. **Tamper.6** Rounding in share/asset conversion, in the queue's owed value, in the 7→6 decimal CCTP amount. **Tamper.7** Timed entry/exit around a known NAV step (price push, subscription spread booked at confirmation, write-off): no exit fee. **Tamper.8** Owner changes the engine (`set_engine`) or registers an adapter with value: an instant revaluation with no pause, unlike write-offs. |
| **R**epudiation | **Repudiate.1** The operator denies a dispatch, or claims funds were lost between the Stellar burn, the Ethereum mint and Tenka; units reported on-chain are not proven on-chain. **Repudiate.2** An owner change is disputed after the fact; several owner setters emit no event (engine caps, floor, curator; oracle `add_feed`, `set_max_deviation`). **Repudiate.3** A holder disputes the price a queued request was paid at. **Repudiate.4** A reporter denies a push that halted the feed. |
| **I**nformation Disclosure | **Info.1** Balances, positions and queue entries are public (expected on a public ledger). **Info.2** Key material on operator infrastructure: the keeper host holds the reporter key and, by default, the curator key as fee payer (`--caller agv-curator`); Tenka KYC data of the Agama account. **Info.3** A large queued exit, a `FeedHalted` event (it carries the reported price) or a pending write-off is visible before the vault reprices, while the Soroswap USDC/agUSD pool still trades at the old price: informed sellers exit through the pool and LPs take the loss. |
| **D**enial of Service | **DoS.1** (TB1) Queue griefing: dust or cancelled requests exhaust a `process_redeems` call or pin the head; a holder requests then cancels for free to hold liquidity back (and, at 0% reserve, to keep USDC from being dispatched). **DoS.2** (Soroban limits) One call exceeds the per-transaction limits (events 16 KiB, 400 footprint entries, 200 writes, memory, instructions) at 10 adapters or a long queue, so no call can make progress. **DoS.3** A missing, stale or halted price makes `total_assets` panic: deposits, exits, queue processing, `allocate`, `dispatch` (once units exist) and `settle_redemption` all stop. A compromised reporter can trigger this at will with one out-of-bound push. **DoS.4** (TTL) Instance, code or persistent entries (requests, claimables, oracle records, the halt flag) archive and calls fail until restored. **DoS.5** (TB3–TB5) CCTP paused, attestation delayed, Tenka redemption window or KYC desk unavailable, Ethereum outage: the return leg stalls and, at 0% reserve, queued exits wait. **DoS.6** The operator key is lost or withholds: dispatched USDC and units cannot be booked back. |
| **E**levation of Privilege | **Elevation.1** A compromised owner registers a malicious adapter, swaps the engine, re-routes the bridge, raises `max_age`, zeroes the deviation bound or forces a price, and drains capital. **Elevation.2** The curator moves USDC owed to claims or to the queue, or breaches caps. **Elevation.3** The operator redirects dispatched or returning USDC: returning USDC lands on the operator's own Stellar account before `settle_redemption` pulls it in. **Elevation.4** Re-entrancy or call ordering lets an adapter act with the engine's authority, or the vault's `release` be reached with a forged `deployed` value. **Elevation.5** A dangling allowance to the TokenMessenger after `dispatch`. |

## 3. What are we going to do about it?

| Threat | Remediations |
| --- | --- |
| **S**poofing | **Spoof.1.R.1** ✅ Every privileged entry point checks Soroban auth on the stored address: `#[only_owner]` setters; `require_curator` (`contracts/allocation-engine/src/lib.rs:167`); `engine.require_auth()` in `release` (`contracts/vault/src/lib.rs:191`) and adapter `deposit`/`withdraw` (`adapters/private-credit/src/lib.rs:551,557`); `operator.require_auth()` on every operator call (`lib.rs:395,466,484,501`). The testnet battery asserts each refusal. **Spoof.1.R.2** ❌ Owner and operator keys on multisig accounts in production. **Spoof.2.R.1** ✅ Allow-listed reporters (`set_reporter`, evented, `contracts/oracle/src/lib.rs:351`), a reporter cannot open a feed (`NoAnchor`, `lib.rs:244`), every push bounded (Tamper.2). **Spoof.2.R.2** ❌ A second reporter only adds liveness: integrity needs either a quorum / median of independent reporters on-chain or an off-chain cross-check that halts on disagreement. **Spoof.3.R.1** ❌ Keeper reads two independent RPCs (or a light client) at a finalized block and refuses to push on disagreement; mainnet reads the Ethereum mainnet MasterVault (the address and RPC are Sepolia constants today, `scripts/keeper.py:38-39`). **Spoof.4.R.1** ✅ `request_redeem` and `claim` require the holder's auth (`contracts/vault/src/lib.rs:122,142`), `cancel_redeem` the request owner's (`queue.rs:118`); third-party `withdraw`/`redeem` go through OpenZeppelin's allowance (`spend_allowance` in `withdraw_internal`). **Spoof.5.R.1** ✅ Only the owner registers adapters (max 10, asset checked, `allocation-engine/src/lib.rs:202-231`) or sets the engine; adapters are Agama code listed in the deployment file. ❌ Timelock on both (Elevation.1). **Spoof.6.R.1** ✅ The TokenMessenger and recipient come only from the owner's `set_bridge`; recipient non-zero (`adapters/private-credit/src/lib.rs:357-371`); `destination_caller` is open, which only lets anyone relay a message to the fixed recipient. |
| **T**ampering | **Tamper.1.R.1** ✅ OpenZeppelin virtual offset plus a never-redeemed seed deposit; `donation_attack_is_unprofitable_after_seed_deposit` (`contracts/vault/src/test.rs:369`). **Tamper.1.R.2** ✅ Deposits and queue processing close below 1% of par (`IMPAIRED_PRICE_DEN`, `accounting.rs:162-170`, `queue.rs:147`); a one-stroop donation no longer reopens a written-off vault (`test.rs:506`). A donation to the adapter is a gift to all holders. **Tamper.2.R.1** ✅ Window bound against current and previous anchors (`oracle/src/lib.rs:199-228,251-277`), a breach halts the feed instead of being refused (`the_walk_continues_window_by_window`, `a_move_past_the_bound_halts_the_feed_until_the_owner_prices_it`). **Tamper.2.R.2** ❌ Tighten the `TKUSD` bound to the asset (e.g. 50 bps per day instead of 500) and alert when the on-chain price diverges from Tenka's. **Tamper.3.R.1** ❌ Constructor accepts `resolution = 0` (`oracle/src/lib.rs:310-317`), and `set_max_deviation` accepts 0 for any feed: reject both for non-deterministic feeds (see New findings). **Tamper.4.R.1** ✅ Route set only by the owner, evented (`BridgeSet`), fee capped at 0 (`MAX_BRIDGE_FEE_BPS`, `lib.rs:158`), finality 1000/2000; the operator cannot pass a destination. **Tamper.4.R.2** ❌ Timelock on `set_bridge`; remove the no-bridge fallback (`lib.rs:454-457`) on mainnet so clearing the route cannot hand dispatches to the operator. **Tamper.5.R.1** ✅ Every fill within `max_slippage_bps` of the oracle (`check_fill`, `lib.rs:305-310`), ceiling 500 (`MAX_SLIPPAGE_BPS`); deployed at 100. ☑️ A dishonest operator can still lose up to the tolerance per cycle; detection is the reconciliation job (Repudiate.1.R.2). **Tamper.6.R.1** ✅ OpenZeppelin `mul_div_with_rounding` in the vault's favour (floor on what is paid, ceil on what is owed, `accounting.rs:81-115`); dispatch only whole CCTP units (`NotBridgeable`, `lib.rs:422`); proptests `invariants_hold_under_random_operations`, `everyone_can_exit_once_capital_is_home`. **Tamper.7.R.1** ✅ CCTP fee fixed at 0 so dispatch is not a price dip; queued exits priced at processing. ❌ Open decision: exit fee or asynchronous deposits; meanwhile frequent small pushes keep each step small. **Tamper.8.R.1** ❌ `set_engine` and `register_adapter` should require the vault paused (as write-offs do) and sit behind the timelock. |
| **R**epudiation | **Repudiate.1.R.1** ✅ Every flow is evented: `Bridged{amount, domain, mint_recipient, max_fee}`, `Dispatched`, `SubscriptionConfirmed`, `RedemptionSettled`, `TransitCancelled`, `WrittenOff`, `Allocated`, `Deallocated`, `Released`; the Stellar burn transaction is the key Circle Iris indexes the message by. **Repudiate.1.R.2** ❌ Reconciliation job: adapter `in_transit` + `units` vs. CCTP messages, the Safe's USDC and tkUSD balances, with alerting. **Repudiate.2.R.1** ✅ Evented: `EngineSet`, pause/unpause, `AdapterRegistered`/`Removed`, `OperatorSet`, `LimitsSet`, `BridgeSet`, `ReporterSet`, `PriceUpdated{forced}`, `FeedHalted`. ❌ Not evented: engine `set_curator`, `set_reserve_floor`, `set_adapter_cap`, `set_originator_cap`, `set_jurisdiction_cap`; oracle `add_feed`, `set_max_deviation` (New findings). **Repudiate.3.R.1** ✅ Pricing at processing is documented; `RedeemProcessed{id, shares, assets}` and `claimable` record the amount (`queue.rs:176-182`). **Repudiate.4.R.1** ✅ Pushes require the reporter's signature; `FeedHalted{last, reported, timestamp}` records the halting push. |
| **I**nformation Disclosure | **Info.1.R.1** ☑️ Public vault on a public ledger; no personal data on-chain. **Info.2.R.1** ✅ Keys outside the repository (stellar-cli keystore), never committed. ❌ Keeper runs with a dedicated, unprivileged fee payer instead of the curator key; production keys in hardware / multisig; operator infrastructure separate from the web front end. **Info.3.R.1** ✅ Queue priced at processing, NAV moves bounded per window. ☑️ The pool cannot be paused by the vault; the halt runbook pauses the vault, and LP risk is disclosed (Agama-provided liquidity sized accordingly). |
| **D**enial of Service | **DoS.1.R.1** ✅ `process_redeems(max)` reads at most `max` entries, cancelled ones included, and always saves the head (`queue.rs:154-186`); permissionless. **DoS.1.R.2** ✅ 1 USDC minimum per partial request (`MIN_REQUEST_ASSETS`, `queue.rs:75,86-90`, `the_queue_refuses_dust_unless_it_is_the_whole_position`). ☑️ Request-then-cancel is free; it costs the attacker real agUSD held for the duration. **DoS.1.R.3** ✅ `dispatch` keeps idle only the queue's shortfall beyond the vault's liquidity, not every pending share (`adapters/private-credit/src/lib.rs:405-416`). **DoS.2.R.1** ✅ At most `MAX_PAID_PER_CALL = 40` requests paid per call (2 events × 376 B each under 16 KiB, `queue.rs:80`, `one_call_pays_at_most_forty_requests`); one `Snapshot` per entry point (`accounting.rs:56-124`); decimals cached in the adapter (`lib.rs:270-280`); `MAX_ADAPTERS = 10` bounds every loop. Measured against protocol-30 limits at 10 adapters. **DoS.3.R.1** ☑️ Deliberate: nothing enters or leaves at an unpriced NAV; `claim`, `cancel_redeem`, `deallocate` and `cancel_transit` still work. ✅ Halt resumed only by `force_price` (`oracle/src/lib.rs:383`); keeper alerts on halt and on valuation failure (`keeper.py:84-114,137-143`). ❌ Runbook drill on mainnet keys. **DoS.4.R.1** ✅ Writes extend instance and persistent TTLs to 60 days (`vault/src/storage.rs:28-32,90-96`; adapter, engine, oracle `bump`); deposits and exits extend the vault instance; the keeper extends every instance daily (`keeper.py:145-152`). Archived persistent entries are restored automatically (protocol 23+), at a fee, never lost. ❌ Keeper does not extend the Wasm code entries or long-lived persistent entries (queued requests, unclaimed balances). **DoS.5.R.1** ✅ Standard finality, no fast-transfer fee dependency; `write_off_transit` (vault paused) if funds never return (`lib.rs:377-386`). ❌ Reserve buffer (`RESERVE_BPS`, 0 today), SLA with Tenka on redemption windows, CCTP outage runbook. ✅ Secondary exit through the Soroswap pool. **DoS.6.R.1** ✅ Owner rotates the operator (`set_operator`, evented). |
| **E**levation of Privilege | **Elevation.1.R.1** ❌ Owner = multisig with independent signers and a 24–72 h timelock on `set_engine`, `register_adapter`, cap increases, `set_bridge`, `set_limits`, `set_max_deviation`, `set_reporter`. **Elevation.1.R.2** ✅ Write-offs require the vault paused (`require_vault_paused`, `lib.rs:146-151`); `force_price` evented as forced; `renounce_ownership` disabled everywhere (`vault/src/lib.rs:228`, `allocation-engine/src/lib.rs:408`, `oracle/src/lib.rs:458`, `private-credit/src/lib.rs:571`); OpenZeppelin two-step ownership transfer. ❌ Upper bound on `max_age` (`validate`, `lib.rs:260-264`, only rejects 0). **Elevation.2.R.1** ✅ `release` bounded by free liquidity (`vault/src/lib.rs:196-201`); after every `allocate` free liquidity ≥ floor and every adapter / originator / jurisdiction within cap on post-move values (`allocation-engine/src/lib.rs:304-338`); invariant tests and battery. **Elevation.3.R.1** ✅ With a bridge set, the burn goes to the configured recipient only; the approval is for exactly `amount`. ✅ CCTP return straight to the adapter contract: burns name the adapter as `mintRecipient` and `destinationCaller`, and `receive_redemption` mints and books in one call (`adapters/private-credit/src/lib.rs`, see SECURITY.md); returning USDC is never on an operator Stellar account. ☑️ The Ethereum leg is still operator custody. **Elevation.4.R.1** ✅ Soroban forbids re-entry into a contract on the stack; the call graph is acyclic (`vault → engine → adapter → oracle`, `engine → vault.release`); `release` trusts `deployed` only from the authenticated engine; `queue_shortfall_given` and `free_liquidity_given` are views. **Elevation.5.R.1** ✅ Allowance exactly `amount`, expiring after 100 ledgers (`lib.rs:429-434`), consumed by `deposit_for_burn`. |

### New findings (this review)

No critical or high issue. Code is not changed by this document; each item is a proposed fix.

1. **Owner setters without events** — low (repudiation / monitoring). `contracts/allocation-engine/src/lib.rs:190-251`
   (`set_curator`, `set_reserve_floor`, `set_adapter_cap`, `set_originator_cap`, `set_jurisdiction_cap`) and
   `contracts/oracle/src/lib.rs:319-344` (`add_feed`, `set_max_deviation`) publish nothing. Scenario: a
   compromised owner key calls `set_max_deviation(TKUSD, 0)` and `set_reserve_floor(0)`; an event-driven monitor
   sees nothing, and the reporter key (or a later forced price) can then move the feed without a halt. The
   earlier model claimed every owner setter was evented; it was not.
2. **Oracle `resolution = 0` disables the window** — low (configuration). `contracts/oracle/src/lib.rs:310-317`
   accepts any `resolution`; with 0, both guards in `anchors` (`lib.rs:205,212`) are false, so every push resets
   both anchors to the last price and the bound applies per push. Scenario: an oracle deployed with resolution 0
   and a compromised reporter: pushes at timestamps `t+1, t+2, …` (all ≤ ledger time) each move the price 5%,
   compounding without limit inside one ledger, with no halt. Fix: require `resolution > 0` (and
   `max_deviation_bps > 0` except for feeds declared deterministic).
3. **`set_engine` revalues the vault without a pause** — low (owner-only). `contracts/vault/src/lib.rs:106-110`.
   Swapping the engine while capital is deployed drops (or, with a hostile engine, inflates) `total_assets` in
   one call. Scenario: owner points the vault to a new engine before the old adapters are empty; the share price
   falls by the deployed fraction, a watcher deposits at the depressed price and redeems after the owner switches
   back. Write-offs already require a paused vault for this reason; `set_engine` (and `register_adapter` of an
   adapter holding value) should too.
4. **Keeper timestamps the relay, not the NAV** — medium (off-chain, defeats `max_age`). `scripts/keeper.py:117-123`
   pushes `int(time.time()) - 5` and re-pushes an unchanged price every 6 h (`--refresh`). The adapter's
   `max_age` (14 days, chosen to match Tenka's one-missed-week staleness) therefore measures the relay, never the
   source. Scenario: Tenka's NAV stops updating for three weeks (oracle outage, fund issue); the keeper keeps
   refreshing the last value, the vault keeps admitting deposits and paying exits at a NAV Tenka itself would
   treat as stale. Fix: read the NAV's own timestamp on Ethereum and use it (or `min(source, now)`) as the
   SEP-40 timestamp; same read path also single-sources the price from one public Sepolia RPC at `latest`
   (Spoof.3).
5. **Single-reporter integrity with a loose bound** — medium (requires the reporter key, which lives on the keeper
   host). `scripts/deploy-testnet.sh:48,51` sets `resolution = 1 day`, `max_deviation_bps = 500`; the oracle has
   no quorum (`set_price`, `oracle/src/lib.rs:372-378`). Scenario: attacker with the reporter key and capital
   deposits D, pushes +5% (no halt), redeems D × ~1.05 × (deployed share) from free liquidity that includes
   their own deposit, repeats every two windows; holders pay. Fix: bound sized to the asset, divergence alert
   against Tenka, quorum or second signer for pushes.

Also noted (info): `set_bridge(None)` silently restores operator custody of dispatches
(`adapters/private-credit/src/lib.rs:366-368,454-457`); the adapter's oracle and feed are immutable and there is
no upgrade path, so replacing a compromised oracle means unwinding the Tenka position; returned USDC can be
re-booked after a write-off by a plain transfer to the adapter (it counts as idle), so no recovery function is
needed.

## 4. Did we do a good job?

- **Has the data flow diagram been referenced since it was created?** Yes. It was redrawn for the 100% tkUSD
  scope (a single adapter and a single feed; CCTP, Circle Iris, the Ethereum Safe, Tenka and the
  keeper's RPC are now explicit nodes) and each row of section 2 is tied to a trust boundary TB1–TB5 on it.
- **Did the STRIDE model reveal new design issues?** Yes. Walking the keeper ↔ oracle boundary showed that
  `max_age` checks the relay rather than Tenka's NAV (finding 4) and that a second reporter adds liveness, not
  integrity (finding 5); the Soroban host boundary drove the fifth-pass limits (`MAX_PAID_PER_CALL`, one
  `Snapshot` per call, cached decimals, daily TTL); the repudiation pass found un-evented owner setters
  (finding 1); the return leg through the operator's account (Elevation.3) is the largest custody gap left.
- **Are the treatments adequate?** On-chain: yes for user-facing threats; 79 unit, property and integration
  tests pass (`cargo test`), the testnet battery (separate owner, curator, operator and reporter accounts, 12 users) passes 102/102 (`deployments/testnet-battery.log`), and
  CoinFabrik Scout reports 0 findings (`scout-report.md`). Residual trust is concentrated in keys (owner,
  operator, reporter) and in the Ethereum leg; the ❌ items above (multisig + timelock, reconciliation, tighter
  bound with divergence alert, CCTP return to the contract, reserve buffer) are the mainnet gate.
- **Were additional issues found after threat modeling?** Five independent review passes (queue and vault,
  engine, adapter and CCTP, oracle, economics, Soroban resource limits) found and fixed: cancelled requests
  pinning the queue head (critical), queue processing at zero NAV, dust blocking dispatch, oracle window-boundary
  walk, reporter-opened feeds, the CCTP fee timing window, the stale price kept in force after an out-of-bound
  push (now a halt), write-offs outside a pause, event overflow in `process_redeems`, repeated valuation. Each has
  a regression test (`docs/SECURITY.md`). The five findings above are new and open.
