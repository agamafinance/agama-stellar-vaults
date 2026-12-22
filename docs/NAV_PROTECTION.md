# NAV protection

How Agama keeps a wrong or forged fund share price from moving value between holders. The study behind it compared
fifteen tokenized-fund and vault designs (Ondo, Midas, Superstate, OpenEden, Spiko, USYC, BUIDL, BENJI, Centrifuge,
Maple, Lagoon, Veda BoringVault, Mellow, Morpho, Aave Horizon/CAPO) and the incidents of 2024-2026 (Ostium, Venus
wUSDM, Lazy Summer, YieldBlox, Moonwell, Stream). This file applies it to Agama's contracts.

## The threat, on Agama's path

The vault pays and mints at its share price, `total_assets / supply`, and `total_assets` is mostly the private-credit
adapter's `units × fund share price`, the price the keeper relays from Ethereum to the Stellar oracle with the
reporter key. The partner's order book does not protect holders: a holder who exits is paid at Agama's price,
whatever the Safe gets for the units it sells. So:

| Wrong price | Who gains | Who pays | Channel |
|---|---|---|---|
| Too high | holders who exit (the queue) | holders who stay | queue processing |
| Too low | new depositors (cheap shares) | holders who stay | `deposit`/`mint` |
| Too low | holders who stay | holders who exit | queue processing |
| Stale | whoever knows the next NAV | the other side | everything |

What already holds (before this work):

- rises: bounded (30 bps per 2-day window, both windows), released linearly over 7 days, valuation =
  `min(smoothed, raw)`: a forged rise reaches the share price slowly;
- queue: paid at `min(quote at request, value at processing)`;
- instant exits are small by construction (reserve floor 0, the keeper sweeps every 15 min);
- a guardian on another machine halts and pauses without a timelock; fills are charged to a weekly loss budget.

What did not: nothing compared the Stellar price with the fund's NAV; a fall applied at once to deposits too (a forged
fall mints cheap shares in the same ledger); the price could be 14 days old; one hot key moved the price; instant
exits had no cap or fee.

## The five measures

### 1. The watchdog compares the price with the NAV (off-chain, live)

`keeper.py --watch` (`price_check`), every 5 minutes on the guardian machine, reads the fund's NAV on Ethereum at a
pinned block through its own providers (`--rpcs`) and compares it with the oracle's raw price. The keeper relays the
NAV within 1 bp and smooths rises below it, so the Stellar price is never above the NAV except for a forged rise or a
fall not relayed yet.

| Gap | Response |
|---|---|
| above the NAV by > 2 bps for 45 min | freeze (halt feed, pause engine and vault) |
| either way by > 50 bps | freeze at once |
| below the NAV by > 25 bps for 45 min | alert |
| the fund's NAV moves > 50 bps between two reads | alert (check the source) |

It detects; it cannot prevent a same-ledger deposit. Measures 2 and 4 prevent.

One odd RPC does not blind it: where the keeper's relay needs every RPC to agree (one odd node stops the relay,
fail-safe), the watchdog only checks and freezes, so it goes with a clear majority (at least `minRpcs`, more than
half) and names the others in a WARN. Six rounds in a row (30 min) without a reconciliation or NAV verdict raise
`watch.blind` (urgent): a watchdog that cannot decide cannot freeze. Its Safe reconciliation counts the asks in
flight from Ethereum itself (deploy/fly/README.md), so a redemption waiting days for the partner's window does
not look like a gap.

### 2. Two prices: enter high, exit low

The oracle keeps, next to the raw price, an **entry floor**: after a fall, the price before it. `entry_price =
max(raw, floor)`. The floor clears when the confirmer (measure 4) accepts the fall, when the owner forces a price, or
7 days after the fall (`floor_secs`), so a lost confirmer cannot close deposits for good.

Adapters gain an entry valuation next to the exit one:

- private credit: exit = `min(cash + units × unlocked − deferred, cash + units × raw)` (unchanged); entry =
  `cash + units × entry_price` (raw, not smoothed: a depositor right after a NAV step pays the new NAV and does not
  collect the week's release);
- Etherfuse: exit = `cash + bonds × raw` (unchanged); entry = `cash + bonds × entry_price`.

Entry ≥ exit always (`value_for(Entry)` is floored at the exit value). The vault mints at the entry value and pays at the exit value; the spread stays with the holders.
Copied from Maple (exits net of unrealized losses), Mellow (suspicious reports wait for a second role), Midas
(deposits at the next NAV).

### 3. Freshness gates

A valuation for a trade refuses a price older than the vault's gate:

| Operation | Max price age |
|---|---|
| `deposit`, `mint` | `trade_max_age`, 6 h |
| queue processing | `queue_max_age`, 24 h |
| `request_redeem` quote, views, `total_assets` | the adapter's `max_age` (14 days, unchanged) |

The keeper re-pushes an unchanged price every 2 h (`REFRESH=7200` on the Fly apps; each push costs about 0.12 XLM), so 6 h is two missed refreshes. A
stale price stops trades (`max_deposit`/`max_redeem`/`max_withdraw` read 0, the calls revert); `request_redeem` still
queues and processing pays once the price is under 24 h. The adapters keep their own `max_age` as an outer bound: a
gate is `min(vault gate, adapter max_age)`. Copied from Lagoon (`updateTotalAssetsLifespan`), Ondo (25 h), Superstate (1 h on
redemptions).

### 4. A reporter that cannot move the price up alone

`set_price` from the reporter:

- refuses a source timestamp in the future, not after the last one, or older than `max_source_age` (1 h): the
  Ostium lesson; refuses a push less than `min_interval` (5 min) after the last write;
- a **rise** is not applied: it is stored as pending (`PriceProposed`) until the **confirmer** confirms the same price
  (`confirm_price`); the confirmer is the guardian watchdog, which reads the NAV itself on its own providers and
  confirms only a price within 2 bps of it. A stolen reporter key alone can no longer raise the price;
- a **fall** applies at once (exits are priced low, which protects the holders who stay) but only to exits: the entry
  floor holds deposits at the old price until the confirmer accepts the fall with `confirm_price`;
- an unchanged price (the 2-hourly refresh) applies at once, so freshness does not depend on the confirmer while the
  price is flat. A rise the confirmer never confirms leaves the last confirmed price ageing: after 6 h trades stop,
  after 24 h the queue waits. A watchdog down is therefore fail-closed for entries, and visible
  (healthchecks.io dead-man check on the watchdog, the keeper's "proposed" log lines).

The window bound, the halt past it and the 7-day release are unchanged; a confirmed rise goes through them as before.
The owner's `force_price`/`restore_price` clear the pending rise and the floor. Copied from Centrifuge
(`CannotSetFuturePrice`/`CannotSetOlderPrice`), Midas (two co-signers), RedStone (signed source time), Mellow.

### 5. Instant exits: removed (2026-12-20)

First shipped as rolling caps and a fee (Ondo's rate limiter, Lagoon's haircut), then removed from the vault: with a
0% reserve the vault almost never had cash to pay at once, the caps were small and hard to explain, and an instant
exit is exactly the path a wrong price is cashed out through. `withdraw`/`redeem` now refuse (`QueueOnly` 3015),
`max_*` read 0, and the fast exit is the Soroswap pool, at market price, outside the vault. The text below is the
design as it was.


`redeem`/`withdraw` (not the queue) are limited by two rolling 24-hour budgets that refill linearly (Ondo's rate
limiter): a global one, `global_bps`, and one per owner, `user_bps`, both of the vault's value before the day's instant
exits (`total_assets + used`), so a large exit does not shrink the budget of the next one. Spent value decays at the
cap's rate, or faster when more was spent than the cap now is, so a quiet day always restores the full budget. The
view `instant_left(owner)` returns both budgets. A fee of `fee_bps` is kept by
the vault (it raises the share price of those who stay, like Lagoon's burned haircut). `max_redeem`/`max_withdraw`
include both and are net of the fee, so the app falls back to the queue on its own and taking the max never reverts.
`withdraw(assets)` delivers exactly `assets` and burns the shares for `assets` plus the fee; `redeem(shares)`
delivers the shares' exit value minus the fee. Defaults: 1% a day global, 0.25% per owner, 5 bps fee;
hard ceilings: caps ≤ 100%, fee ≤ 1%.

### 6. Exits: one path, paid from cash first, settled on a verified NAV (2026-12-20)

The rule, as a holder reads it: **exit requests are paid in order of arrival, from the USDC in the vault first; when
there is not enough, by redeeming fund shares on Ethereum and bringing the USDC back through CCTP. Each request is
paid `min(quote at request, value at processing)`.**

- **One path.** `request_redeem` escrows the shares in a FIFO queue; the keeper's `process_redeems` moves the assets
  to `reserved_assets`; the owner `claim`s. The fast exit is the Soroswap agUSD/USDC pool, at market price, outside
  the vault.
- **Cash first.** USDC in the vault is fungible: new deposits pay waiting exits before anything is invested. A
  keeper round serves the queue (`unwind`, then `process_redeems`) before the sweep invests, and the sweep runs only
  with an empty queue. Maple's withdrawal queue is paid the same way from the pool's cash; Lagoon's settlement pays
  redemptions with pending deposits at the same NAV. Sending deposits to the fund only to redeem the same amount
  would cost Ethereum gas, CCTP fees and days of idle money, for no safety.
- **Settled on a verified NAV.** Lagoon settles only at the NAV the Safe just accepted. The keeper's equivalent
  (`Keeper.settle_hold`, `scripts/keeper.py`): the queue is paid only in a round whose own steps passed, in this
  order, (1) the reconciliation of the Safe's fund shares against the adapter's units at a pinned block and (2) the
  fund NAV read by the 6-RPC quorum. A fall being confirmed (`price.held`), an RPC disagreement (`nav.read`), a
  stale or halted feed, a fall the oracle refused (its `min_interval`, or any `set_price` error: the higher price
  would still be in force), or any Safe/adapter gap (`recon.*`) holds the queue for that round; held for more than an
  hour it alerts (`queue.held`). The contract keeps its own outer bound (`queue_max_age`, 24 h), so a keeper that
  skips the check still cannot pay on an older price. The hold is enforced on-chain (audit 2026-12-21): only the
  vault's **settler** (the keeper's caller key, `set_settler`; the owner when none is set) can call `process_redeems`,
  so nobody else can pay the queue in a round the keeper holds. Liveness does not depend on the keeper:
  `process_overdue` is open to anyone, but pays only requests at least `open_after` old (default 3 days, owner-set
  between 1 hour and 15 days) and stops at the first younger one, so the order stays strict. Three days: the keeper
  pays within 15 minutes and a hold lasts a round or a few (an hour or so for an RPC outage), so three days is far
  above any honest hold, leaves the multisig a weekend to react (pause) when the keeper holds for a real reason, and
  caps how long a dead or hostile settler can keep a holder waiting. `queue_max_age` still applies to both paths.
- **Cadence.** One keeper round every 15 min serves the queue; investing is decided once an hour (1,000 USDC
  minimum; no cash reserve, `reserve_floor_bps` 0). The same on testnet and mainnet (`deploy/fly/fly.toml`, `fly.mainnet.toml`).
  Paying exits hourly would only delay holders: processing costs a Stellar fee, and the NAV is checked each round.

### 7. Valuations are checked by a second machine (2026-12-22)

With the asynchronous vault ([ASYNC_VAULT.md](ASYNC_VAULT.md)) the queue of measure 6 is gone: deposits and redemptions
are served at a settled valuation. The keeper proposes free USDC + units × the partner's published NAV, only in a round
whose own reconciliation and NAV read passed (`Keeper.settle_hold`, the same conditions as measure 6). The watchdog
recomputes it with its own RPCs and settles within 10 bps, or refuses. A stolen keeper key alone settles nothing, and a
stolen settler key can settle only what the keeper proposed, inside the vault's bounds.

## Contract surface

| Contract | Added |
|---|---|
| oracle | `set_confirmer`, `confirmer`, `confirm_price`, `set_guard` (with `confirm` per feed), `guard`, `pending_price`, `entry_floor`, `entry_price` (trait `EntryPrice`); errors 4015 `StaleSource`, 4016 `TooSoon`, 4017 `NotConfirmer`, 4018 `NothingToConfirm`, 4019 `InvalidGuard`; events `PriceProposed`, `FallAccepted`, `GuardSet`, `ConfirmerSet` |
| adapters, engine | `value_for(side, max_age)` (`Side::Entry`/`Side::Exit`) |
| vault | `set_limits`, `limits` (freshness gates); error 3014 `InvalidLimits`, 3015 `QueueOnly`; event `LimitsSet`. 2026-12-21: `set_settler`, `settler`, `set_open_after`, `open_after`, `process_overdue`; `process_redeems` needs the settler; deposits priced gross of the held queue surplus; error 3016 `InvalidOpenAfter`; events `SettlerSet`, `OpenAfterSet` |
| oracle (2026-12-21) | `fall_count` (trait `UnlockedPrice`): drops of the target and owner restores, so a subscription deferral is voided by a fall in its own ledger |

All of it needs new contracts (Soroban Wasm here is not upgradeable): a redeploy and a migration, docs/RUNBOOK.md.

## Roles after this work

| Key | Can | Cannot |
|---|---|---|
| reporter (keeper) | propose rises, apply falls (exits only) and refreshes | raise any price alone |
| settler (keeper caller key) | pay the queue (`process_redeems`) | pay a request when the keeper holds; anyone pays a request `open_after` old |
| confirmer (guardian machine) | confirm the pending rise, accept a fall for entries; halt, pause | set a price of its own |
| owner (2 of 3) | force/restore a price, set limits, unpause | — |

## Parameters

Suggested values, to recalibrate on the partner fund's NAV history (weekly steps of 15-23 bps today):

| Parameter | Where | Value |
|---|---|---|
| `max_source_age` | oracle feed | 3,600 s |
| `min_interval` | oracle feed | 300 s |
| `floor_secs` | oracle feed | 604,800 s |
| `trade_max_age` / `queue_max_age` | vault | 21,600 s / 86,400 s |
| watchdog thresholds | `keeper.py` | 2 / 25 / 50 bps, 45 min |

## Trusted feeds (Etherfuse)

The confirmer protects the fund share, whose price is relayed from another chain by Agama's own reporter. An
issuer's price on Stellar is another case: Etherfuse publishes its Stablebond prices itself (REST lookup, one price
per FX provider, and RedStone push feeds), and the team trusts it. A feed's guard has `confirm` (true by default):

- `confirm: true` (FSHARE): rises wait for the confirmer, falls hold deposits at the old price;
- `confirm: false` (the CETES feed, set by `deploy-testnet.sh`): rises and falls apply at once to both sides.

Both keep the rest: the window bound (300 bps for the bond, which moves with the peso) and the halt past it, the
source-age and interval rules, the freshness gates of the vault. Turning a feed trusted clears what waited for the
confirmer. The keeper's `bond_relay` pushes the median of Etherfuse's FX providers (at least two within 50 bps of it,
the newest under 30 minutes old), at a 1 bp move or the 2-hourly refresh. Etherfuse stays at 0% of the capital until
the multisig decides otherwise.

## Open

- Certora: the vault rules were rerun on this code (SECURITY.md, sixteenth pass).

## What not to do

- Never price from the agUSD/USDC Soroswap pool or another DEX (YieldBlox).
- Never block falls: a real credit loss must reach exits at once.
- Never put the guardian's freeze behind a timelock (Moonwell).
- Never raise the reserve floor before measure 5 is live.
- Do not let Stellar lenders value agUSD at a market price: publish the bounded price.
