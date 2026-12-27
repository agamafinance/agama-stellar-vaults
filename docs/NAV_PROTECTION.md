# NAV protection

How Agama keeps a wrong or forged fund share price from moving value between holders. The study behind it compared
fifteen tokenized-fund and vault designs (Ondo, Midas, Superstate, OpenEden, Spiko, USYC, BUIDL, BENJI, Centrifuge,
Maple, Lagoon, Veda BoringVault, Mellow, Morpho, Aave Horizon/CAPO) and the incidents of 2024-2026 (Ostium, Venus
wUSDM, Lazy Summer, YieldBlox, Moonwell, Stream). This file applies it to Agama's contracts.

## The threat, on Agama's path

The vault pays and mints at its settled share price. What it settles is mostly the private-credit adapter's `units ×
fund share price`. The partner's order book does not protect holders: a holder who exits is paid at Agama's price,
whatever the Safe gets for the units it sells. So:

| Wrong valuation | Who gains | Who pays | Channel |
|---|---|---|---|
| Too high | holders who exit | holders who stay | redeem settlement |
| Too low | new depositors (cheap shares) | holders who stay | deposit settlement |
| Too low | holders who stay | holders who exit | redeem settlement |
| Stale | whoever knows the next NAV | the other side | synchronous operations |

Since 2026-12-22 the vault is asynchronous ([ASYNC_VAULT.md](ASYNC_VAULT.md)). Measures 1 and 4 are unchanged. Measures 2,
3, 5 and 6 were built for a vault that priced each deposit from the oracle and paid a queue; what replaced them is said
under each.

What held before the five measures (2026-12-19):

- rises: bounded (30 bps per 2-day window, both windows), released linearly over 7 days, valuation =
  `min(smoothed, raw)`: a forged rise reaches the share price slowly;
- queue: paid at `min(quote at request, value at processing)`;
- instant exits are small by construction (reserve floor 0, the keeper sweeps every 15 min);
- a guardian on another machine halts and pauses without a timelock; fills are charged to a weekly loss budget.

What did not, then: nothing compared the Stellar price with the fund's NAV; a fall applied at once to deposits too (a forged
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

It detects. Prevention is measure 4 and the settlement itself: nothing is minted or paid until the watchdog has
recomputed the valuation.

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

Entry ≥ exit always (`value_for(Entry)` is floored at the exit value).

**Now:** the vault no longer reads the entry value. Everyone in a settlement gets one price, the partner's published NAV
recomputed by two machines. The live valuation that bounds it is the exit value (`total_value`). A forged fall can
neither be settled (the settler reads the NAV itself, and the guardrails stop a fast fall) nor used for a deposit. The
oracle and the adapters keep the entry price; nothing on-chain depends on it.

Copied from Maple (exits net of unrealized losses), Mellow (suspicious reports wait for a second role), Midas
(deposits at the next NAV).

### 3. Freshness

| Operation | Price |
|---|---|
| proposal, settlement | the live valuation must be readable: price at most the adapter's `max_age` old (14 days), feed not halted |
| settlement | the settler's own read of the partner's NAV |
| synchronous operations | the settled valuation, only until `total_assets_expiration` (lifespan 0 at launch: never) |
| requests, cancellations, claims | none needed |

The vault's own gates (`trade_max_age` 6 h, `queue_max_age` 24 h) are gone with the operations they protected: no
operation is priced from the oracle any more.

The keeper re-pushes an unchanged price every 2 h (`REFRESH=7200` on the Fly apps; the cost is storage rent, docs/MAINNET.md, "Rent").

### 4. A reporter that cannot move the price up alone

`set_price` from the reporter:

- refuses a source timestamp in the future, not after the last one, or older than `max_source_age` (1 h): the
  Ostium lesson; refuses a push less than `min_interval` (5 min) after the last write;
- a **rise** is not applied: it is stored as pending (`PriceProposed`) until the **confirmer** confirms the same price
  (`confirm_price`); the confirmer is the guardian watchdog, which reads the NAV itself on its own providers and
  confirms only a price within 2 bps of it. A stolen reporter key alone can no longer raise the price;
- a **fall** applies at once to the live valuation; the entry floor keeps the old price aside until the confirmer accepts the fall
  with `confirm_price`;
- an unchanged price (the 2-hourly refresh) applies at once, so freshness does not depend on the confirmer while the
  price is flat. The confirmer and the settler are the same machine: when it is down, no rise applies and nothing is
  settled. That is fail-closed for both sides, and visible
  (healthchecks.io dead-man check on the watchdog, the keeper's "proposed" log lines).

The window bound, the halt past it and the 7-day release are unchanged; a confirmed rise goes through them as before.
The owner's `force_price`/`restore_price` clear the pending rise and the floor. Copied from Centrifuge
(`CannotSetFuturePrice`/`CannotSetOlderPrice`), Midas (two co-signers), RedStone (signed source time), Mellow.

### 5. Instant exits: off by default

Rolling caps and a fee came first, then the vault had no instant exit at all (2026-12-20): with a 0% reserve it almost
never had cash to pay at once, and an instant exit is exactly the path a wrong price is cashed out through. The
asynchronous vault has `sync_redeem` and `sync_deposit`, off at deployment (`SyncMode::None`). Before turning them on:

- they run at the settled price while it is fresh, so whoever knows the next NAV can trade against it for the length of
  the lifespan;
- the haircut (at most 2%) is the price of leaving at once, kept by the other holders;
- they take liquid USDC ahead of the redemption requests;
- `set_async_only` gives them up for good.

The fast exit is the Soroswap pool, at market price, outside the vault.

### 6. Settled on a verified NAV

As a holder reads it: **deposits and exits are requests. They are served together, at one price, when the partner's NAV
has been read by two machines that agree. Exits are paid from the USDC in the vault and the deposits settled with them;
when there is not enough, by redeeming fund shares, the oldest first, in parts if needed.**

What stands between a wrong number and a settlement:

| Check | Where | Stops |
|---|---|---|
| proposal within `max_nav_gap_bps` (50) of the live valuation, at the proposal and again at the settlement | vault | an invented number, or an old proposal kept for later, even with both keys |
| guardrails, +100% / −50% a year since the last settlement | vault, at the proposal | a fast walk of the price; a real loss goes through the owner |
| the number is recomputed from the partner's NAV with other RPCs | settler machine | a wrong NAV read or a stolen keeper key |
| no proposal while the valuation is fresh, no synchronous operation while one is pending | vault | a deposit erased by the settlement that follows it |

The published NAV is settled, not the oracle's smoothed price: settling the smoothed price after a rise would sell the
part still locked to the depositors of that epoch. The gap between the two is one weekly step (15 to 23 bps), inside the
50.

The guardrails read as an annual rate over the time since the last settlement. Two settlements close together leave
little room: 1% of loss a day after the last one is −365% a year and needs `owner_propose_valuation`.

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
| vault (2026-12-22) | `propose_valuation`, `owner_propose_valuation`, `settle`, `expire_total_assets`, `live_valuation`, `set_max_nav_gap_bps`, `set_guardrails`, `set_guardrails_active`, `set_valuation_manager`, `set_settler`; errors 3026 to 3030; the whole interface is in [ASYNC_VAULT.md](ASYNC_VAULT.md) |
| oracle (2026-12-21) | `fall_count` (trait `UnlockedPrice`): drops of the target and owner restores, so a subscription deferral is voided by a fall in its own ledger |

All of it needs new contracts (Soroban Wasm here is not upgradeable): a redeploy and a migration, docs/RUNBOOK.md.

## Roles after this work

| Key | Can | Cannot |
|---|---|---|
| reporter (keeper) | propose rises, apply falls (exits only) and refreshes | raise any price alone |
| valuation manager (keeper) | propose a valuation inside the bounds | settle |
| settler (testnet: guardian machine; mainnet: one key on its own server, which computes the value again) | settle the proposed number, choose the redemptions paid | propose, settle another number |
| confirmer (guardian machine) | confirm the pending rise, accept a fall for entries; halt, pause | set a price of its own |
| owner (2 of 3) | force/restore a price, propose outside the guardrails, change the bounds and the roles, unpause | propose outside the cross-check without changing it |

## Parameters

Suggested values, to recalibrate on the partner fund's NAV history (weekly steps of 15-23 bps today):

| Parameter | Where | Value |
|---|---|---|
| `max_source_age` | oracle feed | 3,600 s |
| `min_interval` | oracle feed | 300 s |
| `floor_secs` | oracle feed | 604,800 s |
| `max_nav_gap_bps` | vault | 50 |
| guardrails | vault | +10,000 / −5,000 bps a year |
| `total_assets_lifespan` | vault | 0 while the mode is `None` |
| watchdog thresholds | `keeper.py` | 2 / 25 / 50 bps, 45 min |

## Trusted feeds (Etherfuse)

The confirmer protects the fund share, whose price is relayed from another chain by Agama's own reporter. An
issuer's price on Stellar is another case: Etherfuse publishes its Stablebond prices itself (REST lookup, one price
per FX provider, and RedStone push feeds), and the team trusts it. A feed's guard has `confirm` (true by default):

- `confirm: true` (FSHARE): rises wait for the confirmer, falls hold deposits at the old price;
- `confirm: false` (the CETES feed, set by `deploy-testnet.sh`): rises and falls apply at once to both sides.

Both keep the rest: the window bound (300 bps for the bond, which moves with the peso) and the halt past it, the
source-age and interval rules, the adapter's `max_age`. Turning a feed trusted clears what waited for the
confirmer. The keeper's `bond_relay` pushes the median of Etherfuse's FX providers (at least two within 50 bps of it,
the newest under 30 minutes old), at a 1 bp move or the 2-hourly refresh. Etherfuse is at 0% of
the capital on testnet, and capped at 15% on mainnet since 2026-12-26, where the price is pushed once a day or at a 0.5% move.

## Open

- Certora: the rules of the asynchronous vault have not run on the cloud yet (certora/README.md).

## What not to do

- Never price from the agUSD/USDC Soroswap pool or another DEX (YieldBlox).
- Never block falls: a real credit loss must reach exits at once.
- Never put the guardian's freeze behind a timelock (Moonwell).
- Do not let Stellar lenders value agUSD at a market price: publish the bounded price.
