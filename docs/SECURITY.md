# Security notes

## Invariants

The vault's interface and rules are in [ASYNC_VAULT.md](ASYNC_VAULT.md).

1. The vault's USDC has three owners, counted apart: `balance = liquid_assets + pending_assets + reserved_assets`.
   `pending_assets` is the sum of the waiting deposit requests. `reserved_assets` covers every settled redemption not
   claimed yet, and exceeds their sum only by rounding.
2. The agUSD held by the vault covers the waiting redemption requests (`pending_shares`) and the settled deposits not
   claimed yet. agUSD sent to the vault address directly is stuck, not counted.
3. The claims of a settlement never add up to more than it minted or reserved, entry and exit fees included.
4. `total_assets` changes only in a settlement, in a synchronous operation, or in an exit from a closed vault. A price
   move or a donation waits for the next settlement.
5. Settling requests never lowers the share price, and neither does a synchronous operation. Only the valuation and the
   management and performance fees do.
6. A settled valuation was proposed by the valuation manager (or the owner), was within `max_nav_gap_bps` of the live
   valuation both when proposed and when settled, and moved the share price within the guardrails (the owner excepted).
7. No synchronous operation can happen between a proposal and its settlement.
8. No capital leaves the vault beyond the liquid USDC the redemption requests do not need, and none at all once the vault
   is closing.
9. After every `allocate`: free liquidity (liquid USDC minus what the redemption requests are worth) ≥ floor, and each
   adapter / originator / jurisdiction is within its cap. Caps are allocation-time limits: exits shrink the total and can
   push an adapter's share above its cap without any allocation; the curator rebalances, nothing is forced.
10. A missing or stale price stops proposals and settlements while an adapter holds units. Requests, cancellations and
    claims go on: they need no price.
11. A settlement moves no USDC out and costs the same whatever the number of deposits. Only picks are walked, and the
    settler chooses how many.
12. The adapters' `dispatch` keeps idle what the redemption requests need beyond the vault's liquidity.
13. An adapter's value is `min(idle + in_transit + units × unlocked price - deferred fill differences, idle + in_transit
    + units × raw)`.

## Trust assumptions

- **Owner** (a 2-of-3 multisig, on testnet and mainnet) can change the engine, register adapters, set caps, pause, change the
  adapter operator and force an oracle price. A compromised owner can redirect capital via a malicious adapter.
- **Valuation manager** (keeper key) proposes the valuation. Alone it can freeze requests and block settlements by
  proposing wrong numbers, never settle one. A frozen request cannot be cancelled until a settlement.
- **Settler** (testnet: the watchdog's key; mainnet: a 2-of-3 multisig that signs what the watchdog verified) settles the proposed number or nothing. Alone it can refuse to settle, and choose which
  redemptions are paid and in what order.
- **Both together** can bias a settlement by at most `max_nav_gap_bps` from the live valuation, within the guardrails.
  Repeated, the bias does not add up: each proposal is compared with the live valuation, not with the last one.
- **Curator** decides allocations, bounded by caps and the reserve floor.
- **Bridge route** (`set_bridge`, owner): decides the Ethereum account bridged USDC is minted to. With the owner
  compromised it can be pointed elsewhere; production puts it behind the owner multisig, and the recipient must
  be the Agama Safe that holds the fund share, not an EOA (it is, on testnet and mainnet).
- **Private credit operator** triggers dispatches (it cannot redirect them when a bridge is set), holds the
  off-chain fund share position and reports unit counts. Fills are bounded by
  the oracle price (`max_slippage_bps`); the position itself must be reconciled against Ethereum from events.
- **Reporters** set prices within the deviation bound per `resolution` window; larger moves need the owner.
- **Owner write-offs**: `write_off_transit` recognises a loss on amounts handed to the operator that will not
  come back; it requires the vault paused. `max_slippage_bps` is capped at 500.

## Design choices

- Built on OpenZeppelin Stellar Contracts 0.8 (`stellar-tokens` vault and fungible, `stellar-access`
  ownable, `stellar-contract-utils` pausable and fixed-point math).
- Decimals offset 0: agUSD has USDC's 7 decimals. The OpenZeppelin virtual share still applies, and
  **deployment must seed the vault with a first deposit that is never redeemed** (inflation / donation attack;
  see `inflating_the_price_does_not_pay`). The first deposit itself cannot be
  mispriced: with no share out, the only valuation accepted is 0 (`a_donation_before_the_first_deposit_is_ignored`).
- Requests are priced at settlement, the same for everyone in it. Depositors and leavers carry the price risk until then.
- Fees exist and are 0 at deployment, each with a cap in the code. The exit rate can only decrease after deployment.
- Below 1% of par no deposit is settled or taken: it would buy the recovery for almost nothing. Redemptions still settle.
- Requests are at least 1 USDC and 1 agUSD, and only in one's own name or with the controller's approval.
- Not built: deposit picks, a claim path that works while paused, a timelock on the owner's settings.

The passes below are a log. Those before the twentieth describe the vault as it was then (deposits at once, redeem
queue); their findings on the oracle, the engine and the adapters still apply.

## Review fixes (Dec 2026)

An independent pre-audit review found, and this version fixes: a run of cancelled requests could exhaust the
`process_redeems` budget and pin the queue head (critical); any pending request, however small, closed
synchronous exits and allocation for everyone; chained oracle pushes could walk a price past its bound; amounts
in transit could never be written down; slippage could be set to 100%; deposits after a total write-down were
mispriced. Each has a regression test. Still open by design: no upgrade path, no timelock on owner setters,
no exit fee, and one stale adapter price freezes valuation for the whole vault.

## Pre-audit hardening (Dec 2026, second pass)

Four independent reviews (vault and queue, engine, private-credit adapter and CCTP, oracle and a since-removed Etherfuse adapter) and a stateful
fuzzing harness. Fixed, each with a regression test:

- **Queue at zero NAV** (medium): `process_redeems` burned queued shares for 0 USDC after a total write-down, handing
  the recovery to the remaining holders. It now stops; `max_deposit` / `max_mint` return 0 in that state too.
- **Dust request blocking the partner** (medium): any pending request, however small, blocked every `dispatch`. The adapter
  now holds back only the queue's shortfall (`queue_shortfall_given`, summed without re-entry).
- **Dust bonds** (medium, Etherfuse adapter): fixed, then moot: the adapter was removed (Agama is 100% fund share).
- **Oracle window boundary** (low): a reporter could move a price 2x the bound upward across a window boundary
  (3x peak to trough). A push is now bounded against both the current and the previous window's anchor: any
  price is within `max_deviation_bps` of both, so the swing between two prices is at most 2x the bound, never a
  compounding walk. Legitimate drift must stay under the bound over about 3 windows (fund share: ~0.1% vs 5%).
- **Oracle first price** (low): a reporter could open a feed at any price. The first price is the owner's
  (`force_price`).
- **CCTP fee** (low): the bridge fee is now 0 (`MAX_BRIDGE_FEE_BPS = 0`, Stellar burns are attested at standard
  finality without a fee). A fee booked net would make the price dip at dispatch and jump back at subscription, a
  window a depositor could time. Finality must be 1000 or 2000.
- **Reserve floor** (low): computed on free liquidity, not on USDC already owed to the queue.
- **Dust blocking `remove_adapter`** (low): idle USDC is swept back to the vault before the emptiness check.
- **Queue spam** (low): 1 USDC minimum per request (no exception since the sixth pass); a processing call values the vault once.
- **Storage TTL** (low): curator operations extend the engine's instance TTL.
- **Ownership** (info): `renounce_ownership` is disabled on every contract. Transfer and burn events are emitted for
  queue escrow, cancellation and processing; adapters emit `OperatorSet` / `LimitsSet`.

Third pass (economics):

- **Loss past the oracle bound** (medium): the reporter's push was refused and the vault kept the old price for up to
  `max_age`, so holders could exit at par and new deposits paid for the loss. A push past the bound now **halts the
  feed**: `lastprice` reads `None`, `total_assets` panics, deposits / exits / processing stop, claims still pay. Only
  the owner's `force_price` resumes it. Runbook: pause the vault, book write-offs, `force_price`, unpause. A
  compromised reporter can now freeze the vault (safe failure) instead of moving the price.
- **Write-offs** require the vault to be paused (both adapters), so nobody trades across a step down.
- **SEP-41 trail**: deposit / mint emit `mint`, withdraw / redeem emit `burn`, next to the SEP-56 events.

Open decision: **no exit fee.** A depositor can park cash across a price step and leave right after, taking
`D / (T + D)` of the step from existing holders (measured: 1M parked across a +0.2% fund share step on a 1M vault takes
~1,000 USDC). Mitigations, from strongest: an exit fee paid to the vault at least the size of a step; frequent
small price pushes (hourly fund share accrual is ~0.001%, which makes the trade not worth its fees); asynchronous
deposits priced at the next update.

Acknowledged, not changed: request-then-cancel is free (no fees by design) and lets a large holder reserve liquidity
temporarily; caps are allocation-time (see invariant 7).

## Open points before outside deposits

Mainnet runs since 2026-12-23, and takes deposits since 2026-12-26 up to 1,000 USDC in total
([MAINNET.md](MAINNET.md)). Before that cap is raised:

- the independent audit, and a redeployment with its fixes (the contracts are not upgradeable);
- Certora and Scout runs on the asynchronous vault;
- signers on hardware wallets, held by three people;
- the partner's production contracts, KYC of the mainnet Safe, the bot's policy (`UpdatePolicy`), the opening of the fund
  price, then the keeper and the watchdog on mainnet and a small round trip in the fund.

## Testnet verification

`scripts/testnet_battery.py` runs the whole system on Stellar testnet with separate owner / curator / operator /
reporter accounts and generated users, relaying the live fund share price from the partner's Sepolia Master Vault. It
checks every invariant above after each phase and asserts the expected refusals (access control, caps, reserve
floor, oracle deviation, fill bounds, settlement picks, pause, stale price). Last run: `deployments/testnet-battery.log`.

## Fifth pass (Soroban resource limits) and scope change

Every entry point was measured against mainnet's per-transaction limits (protocol 30: 400M instructions,
40 MiB memory, 400 footprint entries, 200 writes, 16 KiB of events) at the worst case the engine allows
(10 adapters, queues of 10–150).

- **`process_redeems` event size** (medium): each paid request emits two events (376 bytes), so a call with
  `max` ≥ 45 exceeded the 16 KiB event limit and failed. A call now pays at most `MAX_PAID_PER_CALL = 40`;
  callers loop on the return value. Nothing could lock: a smaller `max` always worked.
- **Repeated valuation** (medium, headroom): `redeem` valued the vault four times (engine and every adapter and
  oracle each time), using about 62% of the memory limit at 10 adapters. Each entry point now takes one
  `Snapshot` (liquid, deployed, supply) and derives every conversion and limit from it. The private-credit adapter caches
  the USDC and oracle decimals.
- **Storage TTL** (low): reads never extend an instance's TTL. Deposits and exits now extend the vault's
  instance, and the keeper extends every contract instance daily.

Scope: Agama allocates 100% to fund share. The Etherfuse Stablebond adapter was removed here and restored on
2026-12-18 at a 0% cap (for Stellar-side partners; only the multisig owner raises it), see [GOVERNANCE.md](GOVERNANCE.md).

## Sixth pass (known-vulnerability sweep, STRIDE rewrite)

The code was checked against the Stellar Security Portal's database of published Soroban findings, Scout's
detector list and OpenZeppelin Stellar Contracts' issues and audits (about 45 classes, each marked not
applicable, handled with a code pointer, or a finding), and the STRIDE model was re-derived for the fund share-only
scope (`docs/threat-model/STRIDE.md`). Scout: one real finding, low, fixed (the 0 first reported here came from an aborted run,
see `docs/threat-model/scout-triage.md`). Fixed:

- **Queue minimum bypass** (low): the whole-balance exception let one contract refill a 1-stroop balance and
  queue it about 30 times per transaction, pushing honest requests back. Every request is now ≥ 1 USDC.
- **Silent owner settings** (low): curator, reserve floor, caps and oracle feed configuration now emit events.
- **Zero oracle resolution** (low): refused at construction (both anchors would reset on every push).
- **Engine swap** (low): replacing a wired engine requires the vault paused, like write-offs.
- **Relay hides a stale NAV** (medium, keeper): the oracle timestamp is the relay's, so `max_age` could not see a
  partner NAV that stopped updating. The keeper now reads the partner's NAV log and stops relaying past 14 days.
- **Loose price bound** (medium, configuration): the FSHARE bound is now 50 bps per one-day window (fund share moves
  about 0.1% a week), limiting what a stolen reporter key can extract before the feed halts. Since 2026-12-18: 30 bps
  per two-day window (~0.6% a week for a thief, against ~2%), see [GOVERNANCE.md](GOVERNANCE.md).

- **CCTP return custody gap** (medium, closed after this pass): USDC coming back from Ethereum was minted to the
  operator's Stellar account (through Circle's forwarder) and pulled in by `settle_redemption`, so the operator
  held the vault's money in between. Minting to the adapter with a public relay would not do either: `idle` is the
  adapter's USDC balance, so USDC landing outside an accounting call would be counted twice (with the units still
  booked), a NAV jump anyone could time by relaying the attestation. Now the burn on Ethereum names the adapter as
  both `mintRecipient` and `destinationCaller`, and `receive_redemption(units, message, attestation)` (operator)
  has the adapter call Circle's `MessageTransmitter.receive_message` itself, book its balance change (checked
  against the oracle value of `units`) and remove the units in the same call. Circle's code (`circlefin/stellar-cctp`,
  `message-transmitter-v2/src/storage.rs`) requires the caller's auth and compares its 32 bytes with
  `destinationCaller`; a contract's auth exists only when it is the direct caller, so nobody else can complete the
  mint. Verified on testnet (adapter `CBJ2WNF5CNGXW2YC53U367QZGGEOBXEIPNMCZ7AYGRBA6TYWIDVMRYCD`, two Sepolia burns
  of 2 and 1 USDC with fast finality): the adapter received 1.9998 and 0.9999 USDC (2 and 1 units removed,
  operator balance unchanged); a relayer calling as itself fails with `InvalidDestinationCaller` (#6906), naming
  the adapter fails on auth (`Error(Auth, InvalidAction)`, tx `6803906a…3de2` failed on chain), Circle's forwarder
  refuses the message (`InvalidMintRecipient`, #7301), a fill 11% off is refused (`SlippageTooHigh`). Unit tests:
  `receive_books_the_minted_delta`, `the_fee_is_not_booked`, `a_third_party_cannot_complete_the_mint`,
  `a_mint_elsewhere_books_nothing`, `receive_is_bound_by_units_and_fill`, `receive_needs_a_transmitter`.
  Residual: the burn parameters are set off-chain by whoever signs on Ethereum (the Agama account / Safe); a burn
  with `destinationCaller = 0` lets anyone relay it and the USDC lands untracked until booked, so the burn tooling
  must always set the adapter, and the Ethereum leg itself is still operator custody. A message expires after
  about a day of Stellar ledgers and must then be re-attested. `settle_redemption` keeps operator custody on the
  no-bridge path.

Open: a single reporter (no quorum); if Circle ever requires a fee on Stellar burns, `dispatch` reverts and the
fallback is `set_bridge(None)`; the residuals of the CCTP return above.

## Seventh pass (diff review, economics, published Soroban audits, tooling)

Five parallel reviews: an adversarial review of the day's diff, an economic attack study with PoCs
(Soroswap pool, NAV steps, queue, operator fills), a second Security Portal pass mapping published audits of
Reflector, Blend, YieldBlox, Allbridge, Axelar, DeFindex and Circle's Stellar CCTP source, a full Scout and
supply-chain run (`docs/threat-model/scout-triage.md`), and Certora Sunbeam specs. Fixed:

- **Request/cancel dead slots** (low): a request can be cancelled only 720 ledgers (about an hour) after it
  was made, so dead queue slots are no longer free and liquidity cannot be reserved for free.
- **Free yield at the head of the queue** (medium): a queued request is paid the lower of its value when
  requested and when processed. A loss still reaches it, a gain stays with the holders who carry the risk.
- **`max_*` views reverting** (low): `max_deposit`, `max_mint`, `max_withdraw`, `max_redeem` return 0 when the
  vault cannot be valued (stale or halted price), as SEP-56 requires, instead of reverting.
- **CCTP proceeds while the feed is halted** (low): `receive_redemption` completes the mint and holds the USDC
  *unbooked* (outside `total_value`) when the price cannot be read; `book_received` books it within the fill
  bound once repriced.
- **Proceeds relayed by a third party** (medium): a burn with `destinationCaller = 0` relayed by anyone landed
  as idle USDC while its units stayed booked (counted twice, no way to book it). The owner, with the vault
  paused, sets it aside (`hold_received`) and the operator books it (`book_received`).
- **Tooling**: Scout's clean result was an aborted run; it now analyses every crate. Toolchain and dependency
  versions are pinned, CI builds `--locked`.

- **NAV-step front-running** (high): the weekly fund share step is visible on Ethereum before it is pushed; a
  deposit just before and a redemption just after took up to ~95% of holders' yield, risk-free at a 0% reserve
  (PoC: 500 USDC per 0.1% step on a 1M vault with a 1M deposit). The oracle now releases price rises linearly
  over `unlock_secs` (7 days for FSHARE; falls apply at once) and the adapter values units at
  `unlocked_price`. Same PoC: 0 USDC when exiting right after the push. Fills keep the raw price.
- **Operator fill-band cycling** (high with a stolen operator key): each fill was bounded, cycles were not
  (10 cycles took 18% of a 1M vault). Fill losses now count against a rolling 7-day budget, 10 bps of the
  adapter's value by default (owner-set, at most 100). The CCTP message hash is in `RedemptionReceived`.
- **Oracle feed list** (low, Scout): capped at 16 feeds.

Residual, documented: a fill during an unlock moves the share price by at most the locked part of the step on
that fill; the budget window is fixed, so up to twice the budget can be lost across a boundary; the budget must
be sized to the partner's real spreads before mainnet.

## Eighth pass (fresh interaction review, off-chain review, runbook, formal checks)

A fresh full review of how the features interact (with PoCs), an off-chain review of the keeper, scripts and
app, an operator runbook (`docs/RUNBOOK.md`) whose gaps were fixed, and the Sunbeam / z3 / proptest specs
updated. Fixed:

- **Queue surplus jump** (medium, PoC 476 USDC sandwich on 1M): paying a request its capped quote burned all its
  shares, stepping the share price up for anyone calling the permissionless `process_redeems`. (Superseded in
  the ninth pass: the gap is now released over 7 days.)
- **`force_price` released a running unlock** (medium, PoC 500 to 3,000 USDC): the halt runbook re-forces the
  last price, and a step past the bound was forced in at once. A forced price now follows the push rules:
  the current target keeps its release, a rise is released over `unlock_secs`, a fall applies at once.
- **Unlock restarted by noise** (low): a change within the locked part keeps the running release's end time; a
  stale read below the target no longer wipes it. (Rises: see the ninth pass.)
- **Loss budget across a window boundary** (low): the previous window's loss counts until it ended a full
  window ago, so any 7-day span loses at most the budget.
- **Loss budget after a large redemption** (low, liveness): the budget is measured on the value when the
  window's first loss was charged (or more), not on what a large redemption left. A `receive_redemption`
  outside the slippage band or the budget holds the USDC unbooked instead of reverting (the message would
  expire).
- **Stranded unbooked USDC** (low): `release_unbooked` (owner, vault paused) turns it back into idle USDC.
  `remove_adapter` refuses while the adapter still holds any USDC after its idle balance is swept (ninth pass).
- **Retroactive cancel delay** (info): the delay is fixed per request (`unlock_ledger`).
- **Closing deposits without locking exits**: `set_deposits_closed` (owner, error 3012); migrations retire the
  old vault with it instead of pausing.
- **Nothing dispatched while paused**: `dispatch` refuses with 6017 while the vault is paused.
- **`max_age` capped** at 15 days (`MAX_PRICE_AGE`): a stale partner NAV cannot keep the vault open longer.
- **Events**: `book_received` emits `ReceivedBooked`, distinct from `RedemptionSettled`; `UnbookedReleased`.
- **Oracle**: unlock interpolation is checked (an overflow returns the target instead of trapping).
- **Off-chain**: the keeper reads the partner from at least 3 agreeing RPCs at one pinned block, checks the chain id,
  confirms falls and large moves over two rounds, pushes only on ≥1 bp or a new NAV, takes its settings from
  the deployment file, alerts to a webhook, and runs with an unprivileged key. Deploy scripts are resumable
  and idempotent. The app's bridge sets `destinationCaller` to Circle's forwarder (a zero caller let anyone
  strand a user's USDC), can resume a burn, validates amounts, and checks what the wallet signs.

Residual: a fill during an unlock still moves the share price by at most the locked part of the step on that
fill; Sunbeam's prover needs a Certora key to
run (the specs and the z3 proofs run locally).

## Ninth pass (stateful fuzz, review of the eighth-pass code)

A stateful fuzzer over the real vault, engine, oracle and adapter (about 34,000 sequences, 2.6M steps; every
accounting identity, authorization and pro-rata bound checked after each step) and an adversarial review of the
code added in the eighth pass, each finding with a PoC. Fixed:

- **Fill during an unlock** (medium, fuzz PoC 1,999 USDC on a 1M sandwich, up to 72,898 seen): fills trade at
  the raw price while units are valued at the unlocked one, so a redemption booked the locked part of a NAV
  rise at once (a subscription dropped it, then re-released it). The difference is now deferred and released on
  the oracle's own schedule (`deferred`, oracle `unlock_end`).
- **Queue refund gave the gain back** (low/medium, review PoC): the eighth-pass refund returned `worth − quote`
  in shares, so a parked request kept its gain again. A capped payment burns all the request's shares, and the
  gap is released to the remaining holders over 7 days (`SURPLUS_RELEASE_SECS`, `held_surplus`): no price step
  to sandwich, no free yield at the head. `MAX_PAID_PER_CALL` back to 40 (two events per request).
- **Chained rises released fast** (medium, review PoC ~7× faster): keeping a release's end time for part of a
  rise let a reporter chain rises. Any rise above the target now restarts a full release of everything locked;
  reads within the locked part keep the end time. The keeper filters moves under 1 bp.
- **Loss-budget base outlived the position** (low/medium, review PoC 9.9% of what was left within one window):
  the base was carried across windows. Each window now measures its budget afresh (the previous window's loss
  still counts).

Checked and holding (review): queue rounding and carried totals, per-request cancel delay, closed deposits on
every entry path, `try_fill` writing nothing on error, held receipts value-neutral and re-checked on booking,
`dispatch` refused while paused, `MAX_PRICE_AGE` on construction and `set_limits`. Informational, accepted:
`book_received` and `release_unbooked` rely on the operator's reported units and the owner, as fills already do.

## Tenth pass (review of the ninth-pass code)

An adversarial review of the deferral, surplus and oracle changes, six findings with PoCs (none a direct theft):

- **Negative subscription deferral after a fall** (medium, PoC 3,415 USDC on 1M bled over a week): the deferral
  held the value above units × the new price. The adapter's value is now capped at the raw price.
- **Adapter value going negative** (low/medium): after a full exit during an unlock, deallocating all idle
  USDC left the value at minus the deferral (blocking `remove_adapter`, breaking the loss-budget base).
  `available` keeps a positive deferral on the adapter as cash until it is released.
- **Carried loss blocking the next window** (low/medium, liveness): the carried loss is judged on its own
  window's base; that base is not carried further (the ninth-pass fix against a stale base holds).
- **Held surplus reading a solvent vault as written off** (low): the held surplus is capped (a tenth here; half
  since the eleventh pass) of the gross assets. A real surplus is about 0.1% of a queued request; the cap binds only when that request dwarfs
  the rest of the vault, and a large deposit raises it rather than profiting.
- **Cheap postponing of the surplus release** (low): merges end at the amount-weighted average, so a 1 USDC
  capped request barely moves the end.
- **`remove_adapter` and unbooked USDC**: the engine refuses the removal while the adapter holds any USDC after
  its idle sweep.

Residual, accepted: when the oracle restarts a release (a rise above the target) during a subscription's
negative deferral, the value can dip by at most that deferral before recovering (PoC 0.07% on 10M over two
days); the engine's caps and reserve floor use the gross total (before the held surplus), slightly looser than
the vault's `total_assets`.

## Eleventh pass (stateful fuzzer in the repository)

The stateful fuzzer now lives in `tests/integration/src/fuzz.rs`: the real vault, engine, oracle and adapter,
every entry point, and after every step the books, an exact model of the loss windows and the queue, the
SEP-56 limits, authorization, and a strict check that no single action steps the share price beyond rounding
(owner repricing that requires a pause excepted). A cheap fixed-seed run is part of `cargo test`; long runs
scale with `PROPTEST_CASES` / `FUZZ_STEPS`. A sensitivity check (disabling the deferral, then the surplus hold)
was caught within 150 sequences. Its first long runs (about 240,000 steps) found:

- **F-A** (owner, not pause-gated): `set_unlock_secs(0)` during a release put the locked rise into valuations
  at once (4,000 USDC on 1M). Lowering the setting now never speeds up a running release.
- **F-C** (reporter-triggered): after a fall the raw cap held the value down; the next rise lifted the cap and
  released a subscription's negative deferral at once (5,691 USDC). The oracle dates falls (`last_fall`); a
  fall voids an earlier negative deferral for good.
- **F-D**: a held-surplus cap at a tenth of the gross bound in whale exits (a 1.9M request against 50k),
  releasing the excess at once. The cap is now half the gross.
- **F-E**: a partial retracement (a push below the target but above the released price) did not void the
  deferral; the next rise released it at once (3,983 USDC). The oracle now dates every drop of the target. The
  void is a fall: the deferral's value is lost at once, like any NAV fall.

After the fixes the fuzzer runs with no known-finding exemption: about 240,000 strict steps (agent run) plus
900 sequences of 200 steps locally, clean. Testnet: battery 192/192, app e2e 93/93.

## Twelfth pass (Certora Sunbeam on the cloud, fuzzer follow-up)

The Sunbeam rules ran on the Certora cloud for the first time (results and report links in
`certora/README.md`). The arithmetic rules are proven: share conversions and their rounding, withdraw burning at
least the fair shares, round trips never profiting (shares), impairment monotonicity, the held-surplus cap, the
engine's bound checks, `value_of` rounding and overflow, and the loss-budget bound. A vacuity mode
(`CERTORA_VACUITY=1`) checks that each passing rule reaches its end.

**Prover limitation, stated plainly.** The prover cannot reach storage entries whose `#[contracttype]` key
variant has a name of 9 characters or fewer (probe job in the README), and most keys here are that short. The
end-to-end contract rules (queue, pause, limits, oracle pushes, adapter fills) therefore pass vacuously and prove
nothing; those properties rest on the unit, property and stateful-fuzz tests. Renaming keys only for the prover
was not done.

Findings:

- **F-F** (low, Sunbeam `deposit_never_impairs`): while the held-surplus cap (half the gross) binds, a deposit
  raised the cap, so the held part grew by half the deposit and the depositor read as worth about half of it
  until the release. Fixed: a deposit or mint first pins the stored surplus to what is held now (same end), so
  the deposit's own assets cannot lift it; nothing is released by the pin.
- **F-G** (low, stateful fuzzer): merging a redemption's and a subscription's deferrals over different spans
  could leave a negative remainder after the feed's release ended; the raw cap then bound and the next rise
  lifted it at once (dust-sized in the run, 499 stroops). Fixed: a negative deferral is kept within the room the
  held units have left to unlock (`units x (raw - unlocked)`) and ends with the feed's current release, so both
  run off together and the raw cap never binds on a deferral.


## Thirteenth pass (the partner's answers and audit reports)

Inputs: the partner's written answers to our integration questions (2026-12-11) and their two audit reports
(OpenZeppelin, August 2026, commit `d404cf1`, fixes at `d5b2750`; yAudit, September 2026, commit `d5b2750`).
Neither report has a Critical or High finding. What changes for Agama is in `docs/PARTNER_VERIFICATION.md` §4–5.

- **F-H** (medium, configuration): the app deployment ran with `loss_budget_bps = 0` on the premise that fills
  settle exactly at the NAV. They do not: the partner's MasterVault rounds shares down (ERC-4626, and yAudit 2.6.2
  notes the payment is not recomputed after a non-zero rounding) and AUSD/USDC goes through a Uniswap V3 pool
  (about 2.5 bps each way). Any fill at a NAV other than 1 therefore loses a few stroops, and a zero budget
  refuses it (`LossBudgetExceeded` 6016): subscriptions stay in transit, redemptions are held unbooked. The e2e
  run missed it because the Sepolia NAV is exactly 1. Fixed: the deploy default and the app adapter are back to
  10 bps a week (`a_zero_loss_budget_refuses_even_a_fill_at_nav`).
- The partner-side trust is added to the STRIDE residual risks: a compromised partner operator can move value out of a
  FundingVault within its 10% spread (yAudit 2.7.7), blacklist and KYC are enforced off-chain on shares held by
  the matching engine (OpenZeppelin M-05, yAudit 2.7.5), and emergency mode freezes everything.
- RUNBOOK: Ethereum orders must always be posted funded (the partner may revoke KYC for an order not honoured), and a
  posted order cannot be cancelled during `SETTLING` (OpenZeppelin L-03).

## Fourteenth pass (full re-audit after the guardian, multisig and Fly keeper, 2026-12-18)

Four independent reviews: the Soroban contracts, the Ethereum treasury (with read-only checks and `eth_call`
simulations against the live Sepolia deployment), the off-chain keeper on Fly, and a key inventory checked on-chain.
No critical finding. The live state matched the documents: Stellar owner multisig 2-of-3 with master weight 0 on all
five contracts, guardian set, the bot refused by Roles itself on every off-policy call tried (transfers, foreign
approvals and recipients, other domains, delegatecall, ETH, Safe and Roles admin).

Fixed:

- **F-I** (medium-high, adapter): a fill better than fair used no loss budget, so a stolen operator key could raise
  `total_value` by up to the 1% slippage band per fill, and nothing let the owner remove units. Every deviation from
  fair is now charged to the budget (gains are never netted against losses), and the owner can `write_off_units`
  while the vault is paused (`an_operator_cannot_mint_value_with_generous_fills`, `gains_count_against_the_budget`).
- **F-J** (low-medium, oracle): a fake fall applies at once, while forcing the price back up is released over
  `unlock_secs`. The owner can now `restore_price` on a halted feed, at once
  (`restore_price_undoes_a_fake_fall_at_once_on_a_halted_feed_only`).
- **F-K** (medium, treasury policy): approvals had no amount limit (the spenders are upgradeable contracts of the
  partner and the router), orders had no size limit, and swaps were bounded at 30 bps when the bot asks for 10.
  Approvals are now capped (`approveMax`), posting an order draws on a daily allowance, swaps are bounded at 10 bps,
  and the owners re-apply the whole policy with `UpdatePolicy.s.sol` (applied on Sepolia: 16 Safe transactions).
  `TreasuryDeploy.check` also requires Roles to be the Safe's only module; `SetBurnTarget` and `UpdatePolicy`
  refuse an adapter id other than the deployment's `treasury.adapter32`.
- **F-L** (high, operations): the partner cycle saved its state only at the end of a step, and a Fly stop killed it
  mid-step: a redemption could be sold or burned twice. The state is now written after every on-chain step, the
  Ethereum hash before waiting for the receipt (a restarted run reads that receipt instead of sending again), and
  `run.sh` finishes the step in progress on SIGTERM (`kill_timeout` 300). Checked live: a restart during a
  redemption stopped cleanly after the receipt; a simulated kill between send and receipt resumed with one send.
- **F-M** (medium, operations): reconciliation could judge an old block; a posted ask was not counted in flight;
  alerts could be muted after a failed send, and amounts like 1,503 looked like HTTP 503. Fixed (fresh block only,
  lagging RPCs set aside, posted asks in flight, 0.2% notice alert, alert de-duplication fixed).
- **F-N** (high, keys): the 43 retired contracts (about 1,867 test USDC in old vaults) were still owned by the single
  deployer key. Handed to the owner multisig (`scripts/handover_retired.py`).
- Workflows: actions pinned by commit; the GitHub keeper fallback refuses to send unless the Fly keeper is stopped.
  Fly image pinned by digest, stellar-cli and cast checked against pinned sha256.
- The swap minimum is rounded up, as the Roles condition checks it (with the bound at exactly 10 bps a rounded-down
  minimum would have been refused).

Open, by decision:

- The Etherfuse adapter now has the private-credit protections (see "Etherfuse parity" below); its cap stays 0% until
  the multisig decides otherwise (the keeper's `bond_relay` pushes its price since the sixteenth pass). See [GOVERNANCE.md](GOVERNANCE.md).
- Testnet keys: the three Stellar signers and the three Safe owners each sit on one machine, so testnet multisigs
  show the flow, not the protection. The Safe bot key now lives in its own file, apart from the owners'. Mainnet
  is in the same state during the closed launch ([MAINNET.md](MAINNET.md)); before the cap is raised: hardware wallets held apart,
  the bot key never next to owner keys.
- Hot keys: the guardian is on its own Fly app (London, guardian key only), the GitHub fallback's signers are behind
  the protected `keeper` environment (maintainer approval, `main` only), and both Fly machines ping healthchecks.io
  every round. Mainnet: no curator, operator or partner key on the keeper machine.

### Etherfuse parity

The Etherfuse adapter is brought to the private-credit adapter's level (live since the 2026-12-18 testnet redeploy,
with F-I and F-J):

- every fill's deviation from the oracle value, gains included, is charged to a weekly loss budget (default 10 bps,
  at most 1%, `set_loss_budget`), with the same two-window carry;
- `dispatch` refuses while the vault is paused (`VaultPaused`) and keeps what the redeem queue needs (`QueueWaiting`);
- what the operator holds for the adapter (USDC and valued bonds in transit) is capped by `max_transit`, 0 until the
  owner sets it (`TransitCapExceeded`): the custody that key is trusted with is explicit;
- `recognise_bonds` needs the vault paused, like the write-offs;
- events on `set_operator`, `set_limits`, `set_loss_budget`, `set_max_transit`;
- its own operator (`agv-ef-operator` on testnet) and a 300 bps bound on its bond feed (the peso moves the price);
- a property fuzzer (`adapters/etherfuse/src/spec_props.rs`): random buys, sales, cancellations, clawbacks,
  withdrawals, cap changes and price moves, checking the valuation, the cap and the budget after every step.
- The guardian cannot stop the operator's booking calls; `write_off_units` is the repair.

## Fifteenth pass (NAV protection, 2026-12-19)

Study of fifteen tokenized-fund and vault designs and of the 2024-2026 NAV and oracle incidents, applied in
[NAV_PROTECTION.md](NAV_PROTECTION.md). Findings on the previous design and what changed:

- A stolen reporter key could raise the price within the window bound and let exits take value; a forged fall
  minted cheap shares in the same ledger. Now rises wait for a confirmer that reads the NAV on its own providers,
  and a fall reaches deposits only once confirmed (entry floor, 7-day expiry); deposits pay the entry value, exits
  the exit value.
- Nothing compared the Stellar price with the fund's NAV: the watchdog now does, every 5 minutes, and freezes.
- A price up to 14 days old could price deposits and instant exits: the vault now refuses prices older than 6 h
  for those, 24 h for queue processing.
- The reporter's source timestamp was only checked against the last one and the ledger: now also against a 1 h
  maximum age, with 5 minutes between pushes.
- Instant exits had no budget or fee: now 1% of the vault a day, 0.25% per owner, refilling linearly, and a 5 bp
  fee kept by the vault.

Found while writing it: a budget measured on the current `total_assets` shrank after each large exit and could
leave spent value above the new cap for more than a day; it is now measured on the vault before the day's exits and
decays at least at the spent rate. A `max_redeem` that went through assets and back lost one share to rounding; it
now bounds in shares. Tests: oracle (12 new), vault (5 new), end-to-end with the real oracle and adapter (1 new);
the existing suites run with `OPEN_LIMITS` and confirm rises through `agama_oracle::testutils`.

Open: the Etherfuse bond feed needs its own confirmation path before that adapter gets capital; the Certora vault
rules predate the fee and budgets and must be rerun.


## Sixteenth pass (trusted feeds, mainnet preparation, 2026-12-19)

Scope: the per-feed `confirm` flag (PR #46), the mainnet code paths, and the final testnet drill on that code (PR #47).

- **Certora, rerun on the NAV-protection code.** Engine: all rules pass
  ([c0186dd9](https://app.certora.com/orgs/l9g9lv2372/jobs/c0186dd9-832e-414b-b58c-719bc3a2191f/report)).
  Vault ([39d90abb](https://app.certora.com/orgs/l9g9lv2372/jobs/39d90abb-4ad2-4fd2-861a-aff80c01987c/report)) and
  adapter ([397f7ce8](https://app.certora.com/orgs/l9g9lv2372/jobs/397f7ce8-fbe2-46c9-830a-230751753d04/report)) give
  the same results as the twelfth pass: F-F (`deposit_never_impairs`), the vacuity guards unsat and the inconclusive
  `value_of_monotonic_*`; no new violation from the fee or the budgets. Oracle
  ([bc2f2f30](https://app.certora.com/orgs/l9g9lv2372/jobs/bc2f2f30-2c34-4341-955a-d494f5503c30/report), on the
  `confirm` code; same outcome before it): 6 rules pass, 7 end UNKNOWN and 2 TIMEOUT
  (`unlock_between_base_and_target`, `within_bound_means_relative_move`). No violation, but the oracle's
  contract-level rules no longer conclude since the v2 write path (pending rise, floor). They were vacuous before (see
  certora/README.md); the oracle is covered by its 57 unit tests and the drill below. Open: split the rules per path, or
  summarise `write`, before the external audit.
- **Trusted feed.** `confirm: false` skips only the pending rise and the entry floor. The window bound and the halt,
  the source-age and interval rules, and the vault's freshness gates still apply (tests
  `a_trusted_feed_keeps_the_bound_and_the_source_rules`, `feeds_are_guarded_independently`). Only the owner sets it.
  A compromised reporter on a trusted feed moves the price up to the bound once per interval. Accepted for Etherfuse
  (its own price, the 300 bps bound, cap 0% today); never for FSHARE.
- **Drill on testnet (final system).**
  - Live cycle: 600 USDC subscribed, then reconciled.
  - Mainnet-mode cycle: Agama posted alone, the partner matched separately, and the fill was found in the logs.
  - Freeze: the guardian halted the feed and paused the engine and the vault. A deposit was refused (#1000) and the
    guardian could not resume. The multisig resumed at the NAV read on Ethereum.
  - App e2e: 94/94.
- **Observations (no fix needed for launch).**
  - `instant_left` returns negative values once the budget is overspent (an exit made under open limits counts too).
    `max_withdraw` and `max_redeem` clamp, and the app does not read it. Clamp it in the next vault version.
  - The flows spent while the owner opens the limits still count after they are restored. A wind-down under open
    limits sends the next day's exits to the queue, and the e2e cannot be rerun the same day: it checks the refusal
    and skips the sized exits.
  - Allocation by the curator is not blocked by a halted feed, only by the engine pause; harmless, since it moves
    USDC, which needs no price.

## Seventeenth pass (instant exits removed, 2026-12-20)

Scope: PR #49, the vault without synchronous exits, and the testnet redeploy on it (PR #50).

- **Change.** `withdraw` and `redeem` always refuse with `QueueOnly` (3015), and `max_withdraw`/`max_redeem` read 0,
  in the style of ERC-7540. The rolling budgets, the fee, `instant_left` and the flow storage are gone. `Limits` keeps
  only the freshness gates. The sixteenth-pass observations on `instant_left` and on flows spent under open limits are
  therefore closed.
- **Why.** With a 0% reserve and the keeper sweeping, the instant path almost never had cash. It was also the path
  through which a wrong price is cashed out against the holders who stay; the queue pays
  `min(quote at request, value at processing)`.
- **Consequences, accepted.**
  - Exit latency is the partner's weekly window, so the Soroswap pool is the fast exit, at market price.
  - A position under the queue minimum (1 USDC) leaves through the pool or a transfer.
  - In an impaired vault (below 1% of par), the queue processes nothing, and the liquid USDC waits for the recovery
    or the migration. Before, a synchronous exit could take it, first come first served.
- **Fuzzer.** A 500 × 200 random campaign failed I8 on main. The cause was in the model, not in the adapter:
  - the model budgeted only losses, while the adapter has charged every deviation, gains included, since the
    fourteenth pass;
  - the next run then failed I10 jump-up: the model did not count the entry-floor premium that a deposit during an
    unconfirmed fall pays to the holders already in.

  Both are now modelled, and the failing seed and a fresh random campaign pass.
- **Proptest.** The CI found a case in `everyone_can_exit_once_capital_is_home`: once the large holders are paid,
  the held-surplus cap can lift a position that was just under the minimum above it. The test now queues in rounds.
- **Certora.** The rule `sync_exits_closed` replaces `max_withdraw_within_free`.


## Eighteenth pass (full SEP-41 surface, 2026-12-20)

Scope: PR #51 (`burn`, `burn_from`) and the testnet redeploy on it (PR #52).

- **Standards.** The vault now implements every function of SEP-41's `TokenInterface` (`allowance`, `approve`,
  `balance`, `transfer` to a muxed address, `transfer_from`, `burn`, `burn_from`, `decimals`, `name`, `symbol`) and
  every SEP-56 function. Since the seventeenth pass, the synchronous exits report `max_* = 0` and refuse, as ERC-4626
  requires when withdrawals are disabled. The redemption queue (`request_redeem`, `process_redeems`, `claim`,
  `cancel_redeem`) sits on top, in the style of ERC-7540. No Stellar standard covers asynchronous exits yet.
- **Implementation.** OpenZeppelin's `FungibleBurnable` needs a contract type implementing `BurnableOverrides`, which
  0.8.0 keeps private. The vault calls `TotalSupply::burn`/`burn_from` directly instead: same auth, allowance, balance,
  supply and `burn` event. When the library makes the trait public, this can be replaced by the extension.
- **Economics.** A burn is a gift to the remaining holders: the shares are destroyed and the assets stay, so the
  share price steps up. It cannot be exploited:
  - there is no synchronous exit;
  - a request made after the gift is paid at most its value, and one made before it at most its quote, so the burner
    alone loses;
  - the queue's escrow (the vault's balance) cannot be burned, since the vault grants no allowance.

  Same class as USDC sent to the vault. The seed deposit must still never be redeemed or burned.
- **Checks.**
  - 5 unit tests and proptest `Burn`/`BurnFrom` ops, with the escrow checked unburnable after every burn.
  - A fuzzer `Burn` action, modelled as an allowed rise. The first random campaign failed I10 on a burn made while the
    price was stale: the model did not value it then. Fixed by valuing it at the jump check's reference price. The
    seed and a new random campaign pass.
  - Certora: `burn_lowers_supply_by_amount`, `burn_from_lowers_supply_by_amount`, `burn_reachable`.
  - Certora, vault on the queue-only code
    ([a50685da](https://app.certora.com/orgs/l9g9lv2372/jobs/a50685da-521b-445a-b029-a13c653fd40a/report)): 18 of 28,
    the same set as before (the known F-F and the vacuity guards). `sync_exits_closed` is verified.

## Nineteenth pass (three-way audit, 2026-12-21)

Scope: contracts, keeper and treasury reviewed in parallel; off-chain fixes in PRs #70-#72, contract fixes below.
The oracle and adapter fixes are deployed on testnet and mainnet. The redeem-queue fixes were superseded by the next pass,
which removed the queue: their functions and tests no longer exist.

- **Queue paid on an unverified NAV** (medium): `process_redeems` was permissionless, so the keeper's hold
  (`settle_hold`: no payment in a round whose NAV read or Safe reconciliation failed) was advisory; anyone could pay
  the queue during a held round, at a stale or overvalued price. Fixed: `process_redeems` needs the vault's
  **settler** (`set_settler`, the keeper's caller key; the owner when none is set). Liveness: `process_overdue` is
  open to anyone for requests at least `open_after` old (default 3 days, owner-set within 1 h..15 days), stopping at
  the first younger request so FIFO holds. Requests now record `requested_at`. Tests:
  `only_the_settler_processes_and_anyone_pays_overdue_requests`, `without_a_settler_the_owner_processes`,
  `overdue_processing_stops_while_paused`; testnet battery checks a non-settler is refused.
- **Deposit after processing collected the held surplus** (medium): a request capped at its quote moves
  `worth - quote` into the held surplus, released to the holders over 7 days, but deposits were priced net of it, so a
  deposit timed right after processing (same transaction possible: processing was permissionless) took a pro-rata
  share of the release (1,497.75 USDC from the remaining holder on a 2M vault, proof of concept). Fixed: the entry
  snapshot is gross of the held surplus (`held = 0`), like adapters value entries at the raw price; the surplus cap
  is still pinned before a deposit (`pin_held_surplus`, measured on the gross). A depositor reads a little below
  their deposit until the release ends, then whole. Tests: `deposit_after_processing_does_not_collect_the_held_surplus`
  (integration, fails on the old code), `a_deposit_after_processing_buys_into_the_held_surplus`, and
  `a_deposit_while_the_surplus_cap_binds_is_worth_what_was_paid` now checks the depositor after the release.
- **Same-ledger fall kept a negative deferral** (low; reopened F-C): the adapter voided a subscription's deferral
  when `last_fall > start`; a fall in the fill's own ledger has the same timestamp, so it survived and the next rise
  stepped `total_assets` (5,691.7 USDC on a 3M vault). Fixed: the oracle counts falls (`fall_count`, trait
  `UnlockedPrice`), the deferral stores the count, and is void once it changes. `restore_price` now counts as a fall
  (and dates `last_fall`), so an owner restore cannot carry a deferral into the next rise either. Tests:
  `same_ledger_fall_voids_the_negative_deferral` (integration, fails on the old code),
  `falls_are_counted_and_a_restore_counts_as_one`; Certora `deferred_void_after_fall_or_end` restated on the count.
- **Subscription booked twice** (high on the keeper side): `confirm_subscription` had no replay key, so a keeper
  killed after the transaction landed but before saving could book the same order again while later sweeps kept
  `in_transit` high enough. Fixed in both places: the keeper checks events before resending (#70), and the adapter
  now takes the fund order hash, `confirm_subscription(usdc, units, order)`, refuses an order twice (`OrderBooked`
  6018), exposes `order_booked`, and emits the order as a topic of `SubscriptionConfirmed`. Test:
  `an_order_is_booked_once`.
- **Smaller fixes.** `dispatch` keeps the queue shortfall back from `withdrawable` (idle less a positive deferral),
  not `idle`, when a queue waits; the Etherfuse adapter caps `max_age` at 15 days (`MAX_PRICE_AGE`), as the
  private-credit adapter does.
- **Not changed.** Request, claimable and guard entries are extended only when written: archived persistent entries
  are restored, never read as missing, so no check is bypassed.

## Twentieth pass (asynchronous vault, 2026-12-22)

The redeem queue and the deposits at the oracle price are replaced by requests settled at a proposed valuation
([ASYNC_VAULT.md](ASYNC_VAULT.md)). Deployed since on testnet, and on mainnet on 2026-12-23. This is a rewrite of the vault, reviewed by its author and
its tests only: it needs an independent review.

- **What it closes.** The held surplus, the quote at request time, the cancel delay, the entry and exit valuations read by
  the vault and the permissionless overdue path are gone, and with them the findings that came from their interactions
  (F2, F-D, F-F, the nineteenth pass' deposit after processing). A request earns until it is settled and is paid the
  settled price, so it leaves nothing behind to be timed (`deposit_after_a_redemption_takes_nothing_from_the_holders`).
- **Stolen keys.** `a_stolen_valuation_key_moves_nothing`, `a_stolen_settler_key_moves_nothing`
  (`tests/integration/src/flow.rs`).
- **Settlement checks.** `a_settlement_cannot_erase_a_synchronous_deposit`, `a_whale_does_not_block_small_redemptions`,
  `a_real_loss_beyond_the_guardrails_settles_through_the_owner`,
  `an_account_without_a_trustline_does_not_block_a_settlement`, `partial_picks_are_each_paid_at_their_own_price`,
  `a_stale_proposal_is_not_settled`, `a_written_off_vault_settles_no_deposit`, `a_written_off_vault_still_closes`,
  `only_the_controller_or_its_operator_makes_a_request` (`contracts/vault/src/test.rs`).
- **Property tests.** Random sequences of twenty operations with random fee rates, invariants 1 to 5 and 7 checked after
  each step, and two exits for everyone: through requests and through a closing. The system fuzzer now models a
  settlement exactly (shares minted, USDC reserved, credits).
- **Resource limits.** Measured on Wasm: 45 picks fit in a mainnet transaction whatever the fees; the ceiling is 55 without
  fees and 50 with all of them, set by the events (`cost.rs`).

Known and accepted:

- **Donations against the guardrails.** USDC sent to the vault or an adapter raises the live valuation. On a small vault a
  few USDC exceed what the guardrails allow in a day, and valuations then need the owner until enough time has passed.
  The holders keep the donation. Mitigation: seed the vault, and let it grow before relying on the guardrails alone.
- **A frozen request waits for the settler.** While a proposal is pending its requests cannot be cancelled. If both keys
  stop, the owner names itself settler and settles.
- **Dust.** Redemptions under 1 agUSD are refused, so holding back an exit costs 1 agUSD of locked value per place in the
  list (`dust_redemptions_are_refused`). With 45 picks a settlement, 1,000 such requests ahead of an honest one still take
  about 23 settlements if the settler follows the order strictly. The settler may skip them; the owner can raise the
  minimum. A position under it leaves through the pool or a transfer.
- **A deposit settled at the end of a rise** is priced at the published NAV while the live valuation still shows the
  smoothed price; the gap is inside `max_nav_gap_bps`.
- **Pause stops claims.** A leaked guardian key can delay claims until the owner unpauses.
- **Archival.** A request or claim untouched for 60 days is archived, and restored automatically by the transaction that
  uses it, at a fee.

## Twenty-first pass (mainnet closed launch, 2026-12-23)

Scope: the launch, settlement-signing and monitoring tooling, the treasury without the partner, and every document, read by
reviewers who had not written them. No contract changed: the Wasm on mainnet is a build of `main`.

- **Signatures expired with the next price** (high, before opening): a prepared `settle` declared only the oracle entry of
  the moment, so a price push (every 2 h) made it fail once signed. The next 16 entries are declared too. Checked on
  testnet with the 2-of-3 settler: after four pushes the old transaction is refused and the new one settles.
- **A blind monitor could announce "resolved"** (medium): a round that could not read everything no longer closes an alert
  nor pings the outside check; Stellar and Ethereum are judged apart; a second change has its own alert.
- **Settings nobody watched** (medium): the monitor compares 46 settings, the code of each contract, both multisigs and the
  Safe (owners, modules, guard, nonce) with `deployments/mainnet.json`.
- **Deposits settled at last week's NAV** (medium, before opening): an exit paid between two NAVs settles alone.
- **Exits could not be settled by hand** (medium): `settle_ms.py build --mode Redeem --exits`.
- **Treasury policy without a fund** (low): `UpdatePolicy` refuses to run before the partner's addresses are known.
- **Battery** rewritten for the current oracle guards and run on a fresh deployment: 199 checks, 0 failed. A refused call is
  now tried from a keystore holding only the caller's key, since stellar-cli signs for any address whose key it finds.

Open: the private-credit adapter's cap is 100% on mainnet while the fund is not open ([MAINNET.md](MAINNET.md)).
