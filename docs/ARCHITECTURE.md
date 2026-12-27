# Architecture

## One token: agUSD

agUSD is the share of a SEP-56 vault whose asset is USDC. The share price is `total_assets / total_supply` (with
OpenZeppelin's virtual offset). Yield and losses from the credit book reach `total_assets` when a valuation is settled,
and then move the price of every share at once.

```
total_assets   = the last settled valuation, plus or minus what entered or left at that price since
liquid_assets  = USDC on the vault - pending deposits - USDC reserved for settled redemptions
live_valuation = liquid_assets + engine.total_value()        (on-chain now; bounds the proposals)
```

The SEP-56 entry points are the OpenZeppelin `FungibleVault` trait, through the library's `VaultOverrides` hook
(`contracts/vault/src/lib.rs`): `deposit`, `mint`, `redeem` and `withdraw` claim settled requests, `max_*` return what can
be claimed, `preview_*` refuse because the price is not known at request time, `convert_*` use the settled price.

The token surface is the full SEP-41 interface: `balance`, `transfer` (to a muxed address), `transfer_from`, `approve`,
`allowance`, `burn`, `burn_from`, `name`, `symbol` and `decimals`. OpenZeppelin's `FungibleBurnable` needs a contract
type that implements its `BurnableOverrides`, and 0.8.0 keeps that trait private. The vault therefore exposes
`burn`/`burn_from` itself, through `TotalSupply::burn`/`burn_from`: the same authorization, allowance, supply update
and `burn` event as the library extension. A burn is a gift to the remaining holders, like USDC sent to the vault.
The shares in custody, the vault's own balance, cannot be burned, since the vault never grants an allowance.

## Requests and settlements

Private credit is valued by the partner once a week and sold back on its schedule, so deposits and redemptions are
requests (ERC-7540 style). The interface and its rules are in [ASYNC_VAULT.md](ASYNC_VAULT.md); this is the path:

1. **Request.** `request_deposit` moves USDC to the vault, counted apart: it is not the holders' and cannot be invested.
   `request_redeem` moves shares into the vault's custody, where they still share gains and losses. A controller has
   one open request per side.
2. **Propose.** The valuation manager calls `propose_valuation(total_assets)`. The vault checks it against its live
   valuation (`max_nav_gap_bps`) and the guardrails (change of the share price over time), and freezes the requests made
   so far. Later ones join the next epoch.
3. **Settle.** The settler, another key on another machine, calls `settle` with the same number. It becomes
   `total_assets` and fees are taken. Then the deposit side mints its shares at that price, and the redeem side burns its
   shares and reserves their USDC. Deposits go first, so their USDC pays redemptions.
4. **Claim.** `deposit` / `mint` give the shares, `redeem` / `withdraw` the USDC, at the price of the settlement. Anyone
   may claim for a controller, to the controller only: the keeper delivers.

Redemptions wait in a standby pool and are paid by picks: `settle` names controllers and shares, whole or in part, up to
the USDC available. A large exit is paid as the USDC comes back and does not hold back the small ones. No token leaves
the vault inside `settle`, so an account that cannot receive USDC blocks nobody.

Synchronous operations (`sync_deposit`, `sync_redeem`) exist and are off at deployment. They run at the settled price,
only while it is fresh and no proposal is pending. A holder who wants out at once sells agUSD on the market (the
agUSD/USDC Soroswap pool), which never draws on the vault.

| Module (`contracts/vault/src`) | Holds |
| --- | --- |
| `requests.rs` | requests, cancellations, claims |
| `settlement.rs` | proposals, guardrails, settlements, picks, closing |
| `sync.rs` | synchronous operations, exit from a closed vault |
| `accounting.rs`, `fees.rs` | prices, liquidity, fees |
| `index.rs` | the on-chain list of open requests, oldest first |

`release` to the engine is bounded by the liquid USDC the redemption requests do not need. The engine passes its own
`total_value` into `release`, since the vault cannot call back into the engine that is calling it.

**Closing.** `initiate_closing` (owner) stops requests and releases. Once the capital is home, `close` (settler) settles
every request and leaves the remaining USDC to the holders, who redeem without a request. It cannot be undone.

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

### Adding an adapter

agUSD is one vault: it grows by adapters (10 at most), not by new vaults. What stays the same: agUSD, the vault, the
engine, the holders' balances. What a loss on one adapter does: it lowers the price for every holder, so the caps
below are the limit of what one placement can cost.

1. **Contract.** Reuse `adapters/private-credit` for a fund share with an off-chain cycle, or write one that implements
   `StrategyAdapter`. A new contract needs its own tests and audit.
2. **Price.** A feed on the oracle with its own guards (deviation, release of rises, maximum age).
3. **Registration** by the owner multisig: `register_adapter(adapter, originator, jurisdiction, cap)`, then
   `set_originator_cap` and `set_jurisdiction_cap`. Start at 0%, raise the cap once a small round trip has worked.
4. **Its cycle.** The keeper puts the USDC on the adapter; investing it from there and selling back is specific to each
   placement: an operator key, a script, and the watchdog's own check of the position and its price.
5. **Share.** `allocation` in `deployments/*.json`, contract name to bps of the value:

   ```json
   "allocation": { "privateCreditAdapter": 8000, "etherfuseAdapter": 2000 }
   ```

   The shares may add up to less than 100%: the rest stays liquid. Redeploy the keeper and the watchdog.

The keeper then sends new deposits to the adapters furthest under their share and never sells to rebalance.
Redemptions take the vault's free USDC, then the idle USDC of every adapter; what is still missing is sold at the
partner only, so another adapter's position is sold by its operator. `adapter.unknown` alerts on an adapter registered
on chain but not in the deployment file, `adapter.cap` on a share above its cap.

The valuation takes the partner's position at its published NAV, and every other adapter at its on-chain `total_value`.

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
it to Ethereum. Exits are requests (paid as the partner redemptions come back through CCTP, at the partner's weekly
matching window on mainnet) or, at market price, the Soroswap pool.

```
idle USDC ──dispatch──▶ in_transit ──confirm_subscription──▶ units
    ▲                        │                                  │
    └──────cancel_transit────┘  receive_redemption (CCTP) /  ◀────┘  (USDC in + units out, one call)
                                     settle_redemption (no bridge)
```

`total_value = idle + in_transit + units × unlocked_price(FSHARE)`, read from the Agama oracle (see below) and
refused if older than `max_age` (14 days: the partner treats a NAV as stale after one missed week). The unlocked price
releases each weekly NAV rise over the feed's `unlock_secs` (7 days on testnet) and applies falls at once, so a wrong or
forged rise enters the live valuation slowly. This value only bounds the proposals. What is settled is the partner's
published NAV: a deposit settled at the smoothed price would buy the part still locked from the holders
(`tests/integration`: `a_deposit_timed_around_the_nav_step_gains_nothing`).

Every fill the operator reports is checked against the **raw** oracle price (`lastprice`, the one real trades
happen at) within `max_slippage_bps` (100 deployed). On top of the band, how far fills land from that price is
summed in a 7-day window, for subscriptions and redemptions (`settle_redemption`, `receive_redemption` when booked,
`book_received`): a gain is charged like a loss, so a good fill never buys room for a bad one. A fill is refused
(`LossBudgetExceeded`) when the previous window, this one and the fill together would pass `loss_budget_bps` of the adapter's
`total_value` (owner-set with `LossBudgetSet`, default 10 = 0.1% a week, at most 100). The previous window counts,
so a boundary gives no second budget. Without the budget, ten redeem/subscribe cycles at the edge of a 1%
band cut a 1M vault by 18%. `RedemptionReceived` carries the SHA-256 of the CCTP message, so each booking can be
matched to its burn on Ethereum.

Fills during an unlock move the live valuation by the part of the step still locked on the units they move: a
redemption at the raw price books USDC above the units' unlocked value (a small rise), a subscription books
units below the USDC paid (a small dip). Both are bounded by `s × fill × locked fraction`, about 0.1% of the fill
at most.

## Oracle

SEP-40 read interface (`lastprice`, `price`, `prices`, `decimals`, `resolution`, `base`, `assets`), so
adapters can read this contract or Reflector through the same client. Reporters push prices; the feed's
`max_deviation_bps` bounds the move against the anchors of the current and the previous `resolution` window
(not the previous push), so chained small pushes cannot walk the price. A push past the bound halts the feed:
every read returns `None`, no valuation can be proposed or settled (claims still pay), and only the owner's `force_price` resumes it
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
- `force_price` follows the same rules; only `restore_price` (owner, on a halted feed) applies a rise at once.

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
| Valuation manager (keeper) | vault | propose a valuation, within the cross-check and the guardrails |
| Settler (testnet: the watchdog; mainnet: one key on its own server) | vault | settle the proposed valuation, choose the redemptions paid, expire a fresh valuation |
| Anyone | vault | request, and claim for a controller to that controller |

## Keeper

`scripts/keeper.py` runs the off-chain duties, each round (every 15 minutes):

- relays the fund share price (`MasterVault.convertToAssets(1e6)` on Ethereum) to the `FSHARE` feed;
- brings USDC back for the pending redemptions, claims settled requests for their controllers, and proposes a valuation
  at the partner's published NAV when one is due (`scripts/epochs.py`, [ASYNC_VAULT.md](ASYNC_VAULT.md));
- invests the vault's free USDC that no redemption needs;
- checks that the vault values (no stale price) and alerts otherwise;
- once a day, extends the TTL of every contract instance.

The watchdog (`keeper.py --watch`, another machine, region, key set and list of Ethereum RPCs) reconciles the Safe,
checks the price against the NAV, and recomputes each proposed valuation itself. On testnet it is the vault's settler and
settles only what matches; on mainnet it prepares the settlement, which two of three signers sign (`scripts/settle_ms.py`). It reads nothing from the keeper but the chain.

A price move beyond a feed's deviation bound is never pushed by the keeper: it alerts, and the owner decides
(`force_price`).
