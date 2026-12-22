# Architecture

## One token: agUSD

agUSD is the share of a SEP-56 vault whose asset is USDC. Depositing USDC mints agUSD at the current share
price; the share price is `total_assets / total_supply` (with OpenZeppelin's virtual offset). Yield and losses
from the credit book move `total_assets`, so they move the price of every share at once.

```
total_assets  = liquid_assets + engine.total_value()
liquid_assets = USDC on the vault - reserved_assets
```

The SEP-56 entry points (`deposit`, `mint`, `withdraw`, `redeem`, `max_*`, `preview_*`, `convert_*`) are the
OpenZeppelin `FungibleVault` trait. Agama plugs its accounting into the library's `VaultOverrides` hook
(`contracts/vault/src/accounting.rs`). The conversion formula is OpenZeppelin's, restated against Agama's
`total_assets` because the library version reads the vault's own USDC balance.

The token surface is the full SEP-41 interface: `balance`, `transfer` (to a muxed address), `transfer_from`, `approve`,
`allowance`, `burn`, `burn_from`, `name`, `symbol` and `decimals`. OpenZeppelin's `FungibleBurnable` needs a contract
type that implements its `BurnableOverrides`, and 0.8.0 keeps that trait private. The vault therefore exposes
`burn`/`burn_from` itself, through `TotalSupply::burn`/`burn_from`: the same authorization, allowance, supply update
and `burn` event as the library extension. A burn is a gift to the remaining holders, like USDC sent to the vault.
The queue's escrow, the vault's own balance, cannot be burned, since the vault never grants an allowance.

## Exits

Private credit cannot be sold back within a block, so the vault has one exit, the queue (since 2026-12-20; the
synchronous `withdraw` / `redeem` refuse with `QueueOnly` 3015 and `max_withdraw` / `max_redeem` read 0). A
holder who wants out at once sells agUSD on the market (the agUSD/USDC Soroswap pool), which never draws on the
vault: a wrong price can never be cashed out on the spot at the expense of the holders who stay.

- **Queued** (`request_redeem` → `process_redeems` → `claim`), ERC-7540 style:
   - `request_redeem` moves shares into the vault's custody. They stay in the supply, but stop earning: the
     request records its value when made, and is paid the lower of that and its value when processed.
   - `process_redeems(max)` (the settler: the keeper's caller key, or the owner when none is set) walks the
     queue in order, at most `max` entries per call. `process_overdue(max)` is open to anyone but pays only
     requests at least `open_after` old (default 3 days), so exits never depend on the keeper alone
     (cancelled ones count), and returns how many it consumed. A request capped at its quote is paid its quote and
     its shares are all burned; the gap is held and released to the remaining holders over 7 days (processing
     never steps the share price); its shares are burned and its USDC is set aside in `reserved_assets`. Processing stops at the first request
     the liquidity cannot cover.
   - `claim` pays the holder. It works while the vault is paused.
   - `cancel_redeem` returns the shares of an unprocessed request.

`release` to the engine is bounded by the same free liquidity. The engine passes its own `total_value` into
`release`, since the vault cannot call back into the engine that is calling it.

## Allocation Engine

Holds the registry of adapters (max 10) and moves capital:

- `allocate(adapter, amount)` (curator): the vault `release`s USDC to the adapter, then the adapter is notified.
  Checked on post-move values: reserve floor (liquid USDC ≥ `reserve_floor_bps` of total assets), adapter
  cap, originator cap, jurisdiction cap (all in bps of total assets).
- `deallocate(adapter, amount)` (curator): the adapter sends USDC back to the vault. Allowed while paused.
- `total_value()`: sum of the adapters' `total_value()`, read by the vault.

Call graph, with no path back into a contract that is already executing (Soroban forbids re-entry):
`vault → engine → adapters → oracle` for valuation, and `engine → vault.release`, `engine → adapter` for moves.

## Adapters

Every adapter implements `StrategyAdapter`: `asset`, `total_value`, `available`, `deposit`, `withdraw`
(the last two for the engine only).

### Private credit (the partner)

The partner's fund share is an ERC-4626 fund share on Ethereum, subscribed and redeemed through the partner's KYC'd Matching
Engine, with a weekly fund NAV from the partner's oracle.

With a bridge set (`set_bridge`, owner), `dispatch` approves Circle's TokenMessengerMinter for exactly the amount
and calls `deposit_for_burn`: the USDC is burned on Stellar and minted on Ethereum to the configured account
(`mint_recipient`, the Agama account that subscribes fund share at the partner). It never passes through a Stellar account,
so the operator can start a dispatch but cannot choose where it goes. CCTP carries 6-decimal USDC, so a bridged
dispatch must be a multiple of 10 stroops (`NotBridgeable`); the fee ceiling is 0 (`MAX_BRIDGE_FEE_BPS`): CCTP V2
standard transfers to Ethereum are free; a route with a fee needs a new adapter. Without a bridge, `dispatch` sends the USDC to the operator as before.

The way back is a CCTP transfer from Ethereum straight to the adapter. The Agama account burns the redemption
proceeds with `mintRecipient` and `destinationCaller` both set to the adapter's 32-byte contract id (Circle's
Stellar contracts read every `mintRecipient` as a contract, so no forwarder is needed). Only the adapter can then
complete the mint: Circle's MessageTransmitter (`set_transmitter`, owner) requires the caller's auth and compares
its 32 bytes with `destinationCaller`, and a contract's auth exists only when it makes the call itself. The
operator calls `receive_redemption(units, message, attestation)`; the adapter calls
`receive_message(self, message, attestation)`, measures its own USDC balance across the call (net of any CCTP fee,
already scaled from 6 to 7 decimals by Circle), checks it against the oracle value of `units` and removes the
units, all in one transaction. The USDC is never on an operator account, and never on the adapter while the units
it replaces are still booked, so nobody can relay the attestation early to inflate the NAV. Circle stamps an
expiry on each message (about a day of Stellar ledgers on testnet): past it, the operator asks Iris to re-attest.
`settle_redemption` (the operator pays in and books in one call) stays for the no-bridge path, and
`cancel_transit` for USDC never subscribed.

**Current allocation: 100% to the partner.** The testnet app deployment runs two adapters: the partner's with a 100% cap, and
Etherfuse's registered with a 0% cap (its price feed is relayed, it holds nothing), with a 0%
reserve floor (`scripts/migrate-fund-only.py`). The curator allocates all the vault's cash and the adapter burns
it to Ethereum. Exits go through the redeem queue (paid when the partner redemptions come back through CCTP, at
the partner's weekly matching window on mainnet) or, at market price, the Soroswap pool.

```
idle USDC ──dispatch──▶ in_transit ──confirm_subscription──▶ units
    ▲                        │                                  │
    └──────cancel_transit────┘  receive_redemption (CCTP) /  ◀────┘  (USDC in + units out, one call)
                                     settle_redemption (no bridge)
```

`total_value = idle + in_transit + units × unlocked_price(FSHARE)`, read from the Agama oracle (see below) and
refused if older than `max_age` (14 days: the partner treats a NAV as stale after one missed week). The unlocked price
releases each weekly NAV rise over the feed's `unlock_secs` (7 days on testnet) and applies falls at once, so the
share price never jumps on a step that is public on Ethereum before it is relayed: a deposit timed just before the
push and an exit just after earn only the part of the step released in between, like any other holder. Without
it, the timed deposit took `s·T·D/(T+D)` of the step (`D` the deposit, `T` the vault, `s` the step), risk-free at
a 0% reserve because the deposit itself is the liquidity it exits with
(`tests/integration`: `unlocking_leaves_a_timed_deposit_only_what_it_held_through`).

Every fill the operator reports is checked against the **raw** oracle price (`lastprice`, the one real trades
happen at) within `max_slippage_bps` (100 deployed). On top of the band, what fills lose against that price is
summed in a 7-day window: a subscription loses `max(0, usdc - fair(units))`, a redemption (`settle_redemption`,
`receive_redemption` when booked, `book_received`) `max(0, fair(units) - usdc)`. A fill is refused
(`LossBudgetExceeded`) when the window's loss plus its own would pass `loss_budget_bps` of the adapter's
`total_value` (owner-set with `LossBudgetSet`, default 10 = 0.1% a week, at most 100). Gains are not netted
against losses. The window opens at the first fill after the previous one expired, so across a boundary up to
twice the budget can be lost within 7 days. Without the budget, ten redeem/subscribe cycles at the edge of a 1%
band cut a 1M vault by 18%. `RedemptionReceived` carries the SHA-256 of the CCTP message, so each booking can be
matched to its burn on Ethereum.

Fills during an unlock move the share price by the part of the step still locked on the units they move: a
redemption at the raw price books USDC above the units' unlocked value (a small rise), a subscription books
units below the USDC paid (a small dip). Both are bounded by `s × fill × locked fraction`, about 0.1% of the fill
at most.

## Oracle

SEP-40 read interface (`lastprice`, `price`, `prices`, `decimals`, `resolution`, `base`, `assets`), so
adapters can read this contract or Reflector through the same client. Reporters push prices; the feed's
`max_deviation_bps` bounds the move against the anchors of the current and the previous `resolution` window
(not the previous push), so chained small pushes cannot walk the price. A push past the bound halts the feed:
every read returns `None`, the vault freezes (claims still pay), and only the owner's `force_price` resumes it
and resets the anchors. Timestamps strictly increase and cannot be in
the future. Freshness is checked by each consumer.

Profit unlocking. Each feed's config has `unlock_secs` (set in `add_feed`, changed with `set_unlock_secs`, both
owner only, evented as `FeedConfigSet`, at most 30 days; 0 = no smoothing). The oracle keeps one more storage
entry per feed, its unlock state `(base, target, start, secs)`, updated on every recorded price `p` at ledger
time `t`:

- `cur = unlocked(t)` under the previous state;
- `p == target` (a refresh of the same price): unchanged, so a keeper re-pushing it does not restart the unlock;
- `p >= cur`: `base = cur, target = p, start = t`, the rise is released linearly from where it was, with no jump
  even mid-unlock;
- `p < cur`: `base = target = p`, a fall applies at once;
- `force_price`: `base = target = p` (owner repricing applies at once).

`unlocked(t) = base + (target - base) × min(1, (t - start) / secs)`, rounded down. `unlocked_price(asset)`
(interface `UnlockedPrice` in `agama-interfaces`) returns `min(lastprice, unlocked(now))` with `lastprice`'s
timestamp, so consumers' `max_age` still applies, and `None` exactly when `lastprice` is (halted, unknown feed, no
price). `set_unlock_secs` continues a running unlock from the price released so far, over the new time from now.
The SEP-40 reads (`lastprice`, `price`, `prices`) stay raw, and the deviation bound and halt work on raw pushes as
before. A valuation reads one storage entry more than `lastprice` (the unlock state); a push writes one more.

## Roles

| Role | Contract | Can |
| --- | --- | --- |
| Owner (2-of-3 multisig account) | all | configure, register adapters, caps, pause and unpause, force a price |
| Guardian | vault, engine, oracle | pause the vault and the engine, halt a feed; never resume |
| Curator | engine | allocate / deallocate |
| Operator | private credit adapter | dispatch, confirm subscriptions, receive / settle redemptions |
| Reporter | oracle | push prices within the deviation bound |
| Anyone | vault | process the redemption queue |

## Keeper

`scripts/keeper.py` runs the off-chain duties, each round (every 15 minutes):

- relays the fund share price (`MasterVault.convertToAssets(1e6)` on Ethereum) to the `FSHARE` feed;
- brings USDC back for the pending redemptions, claims settled requests for their controllers, and proposes a valuation
  at the partner's published NAV when one is due (`scripts/epochs.py`, [ASYNC_VAULT.md](ASYNC_VAULT.md));
- invests the vault's free USDC that no redemption needs;
- checks that the vault values (no stale price) and alerts otherwise;
- once a day, extends the TTL of every contract instance.

The watchdog (`keeper.py --watch`, another machine, region, key set and list of Ethereum RPCs) reconciles the Safe,
checks the price against the NAV, and is the vault's settler: it recomputes each proposed valuation itself and settles
only what matches. It reads nothing from the keeper but the chain.

A price move beyond a feed's deviation bound is never pushed by the keeper: it alerts, and the owner decides
(`force_price`).
