# Asynchronous vault (Lagoon v1 model)

Decision of 2026-12-22: the agUSD vault follows the Lagoon v1 vault (hopperlabsxyz/lagoon-v0, `src/v1.0.0`,
ERC-7540 with optional synchronous paths). Deposits and redemptions are requests, frozen into an epoch when a
valuation is proposed and settled at that valuation; synchronous deposit and redeem exist but are allowed only while
the settled valuation is fresh and the mode allows them. The partner's own timing (weekly NAV, weekly matching, exits
without a guaranteed delay) is unknown in production, so the vault must not assume any of it: the mode is a setting,
not code.

This document is the interface contract between the vault, the keeper, the watchdog and the app. Names below are
final; change them here first.

## What is kept from Lagoon, what is not

| Lagoon v1 | Agama |
| --- | --- |
| `requestDeposit` / `requestRedeem` into a pending silo, one open request per controller per epoch, an older claimable request claimed first | same |
| `updateNewTotalAssets` by the valuation manager freezes pending requests into the epoch; later requests join the next epoch | `propose_valuation` by the valuation manager, same freeze |
| `settle(newTotalAssets, mode)` by the Safe (curator): must equal the proposal; `settleDeposit` mints the epoch's shares at that NAV, `settleRedeem` burns the epoch's shares and reserves their assets, reverting `InsufficientSafeAssets` if the liquidity is not there | `settle(total_assets, mode)` by the settler, same rules; liquidity is the vault's free USDC |
| claim with `deposit` / `mint` (shares) and `redeem` / `withdraw` (assets) at the epoch's settle price | same, SEP-56 signatures |
| `cancelRequestDeposit` / `cancelRequestRedeem` while the request's epoch is not frozen | same |
| `totalAssets()` returns the stored, settled valuation | same; the live on-chain valuation is a separate view |
| `syncDeposit` / `syncRedeem` at the stored valuation, only while `block.timestamp < totalAssetsExpiration` and the `SyncMode` allows | same |
| `SyncMode { Both, SyncDeposit, SyncRedeem, None }`, `totalAssetsLifespan`, irreversible `setAsyncOnly` | same |
| Guardrails: price-per-share change between settlements bounded by an upper and a lower annualised rate, owner-set, can be deactivated | same |
| Management, performance (high-water mark), entry and exit fees, haircut on sync redeem; fees minted as shares to the fee receiver at settlement; the exit rate can only decrease; caps: management 10%/yr, performance 50%, entry 2%, exit 2%, haircut 20% | same mechanism and same exit rule, every rate 0 at deployment, lower caps (management 5%/yr, performance 30%, entry 2%, exit 2%, haircut 2%) |
| `maxCap`, `minDeposit` | same |
| `setOperator` (ERC-7540 operators) | same |
| `initiateClosing` / `close`: final settlement, then holders redeem pro rata from the remaining assets | same (migration and wind-down path) |
| Redeem cherry-pick: redemptions wait in a standby pool; `settle` takes picks (controller, shares) that may be partial, paid at the settlement price, the rest keeps waiting | kept, on at launch (see "Partial redemptions") |
| Security council: may propose a valuation outside the guardrails | the owner multisig, `owner_propose_valuation` |
| Deposit cherry-pick, valuations proposed with a reference, sub-accounts, super operator, whitelist, native ETH, liquidity buffer, Lagoon protocol fee | not kept |

## Agama additions

1. **Cross-check of the proposal.** `propose_valuation(total_assets)` reverts unless it is within `max_nav_gap_bps`
   (owner-set, default 50, max 10000 = off) of the live on-chain valuation: free vault USDC + the engine's deployed
   value at the oracle price. A compromised valuation key cannot settle an invented number even with the settler.
2. **Claim on behalf.** Anyone may claim a claimable deposit or redemption **to the controller itself** (`receiver ==
   controller`), so the keeper can deliver shares and USDC without the user coming back. Any other receiver needs the
   controller or its operator.
3. **Roles on separate infrastructure.** Valuation manager = the keeper's key (Fly `fra`); settler = a new key run by
   the watchdog (Fly `lhr`, its own RPC quorum), which re-computes the valuation from the partner's on-chain NAV before
   settling. Lagoon's curator Safe signs settlements by hand; the owner multisig can take either role at any time.

## Rules from the review against the reference (2026-12-22)

These bind over anything looser elsewhere in this document.

1. **No proposal while the valuation is fresh.** `propose_valuation` and `owner_propose_valuation` revert while
   `is_total_assets_valid()`. Otherwise a sync deposit or redeem between the proposal and `settle` would be erased from
   `total_assets` when the proposed number is written. `expire_total_assets()` (settler or owner) ends the window
   early. Sync operations also revert while a proposal is pending.
2. **Guardrails are checked at the proposal**, on the price per share, over the time since the last settlement (no
   elapsed time: no change allowed). The owner's `owner_propose_valuation` skips them, never the cross-check: a real
   credit loss beyond the lower rate must stay settleable.
3. **The partner's published NAV is settled, not the smoothed oracle price.** The keeper proposes, and the watchdog
   re-computes, free USDC + units x the partner's current on-chain NAV. The contract's live valuation (oracle, rises
   released over 7 days) only bounds the proposal, through `max_nav_gap_bps`. Settling the smoothed price would sell
   shares below their value after each NAV rise.
4. **Partial redemptions.** Redemptions wait in the standby pool. A proposal freezes the pool as it stands; later
   requests cannot be picked until the next one. `settle(total_assets, mode, redeem_picks)` takes picks in strictly
   ascending controller order, each at most the controller's frozen standby shares. A full pick becomes claimable; a
   partial pick reserves its assets as claimable for the controller and leaves the remainder waiting (no transfer
   inside `settle`: one account without a USDC trustline must not block the batch). The settler picks oldest first,
   up to the free USDC. Without this a single large exit would hold back every smaller one, since the partner gives
   no exit delay. `set_redeem_cherry_pick(enabled)` is the owner's.
5. **Deposits fund redemptions.** With `Both`, the deposit side settles first, so its USDC counts for the redeem side.
6. **Cancelling.** A deposit can be cancelled unless it is claimable, or frozen under a proposal that is still
   pending: once a proposal is settled without the deposit side, its depositors can leave. A standby redemption can be
   cancelled until a proposal freezes it, and again once that proposal is settled without picking it.
7. **Previews.** `preview_deposit`, `preview_mint`, `preview_redeem`, `preview_withdraw` revert: the price is not
   known at request time. `max_deposit`, `max_mint`, `max_redeem`, `max_withdraw` return the claimable amounts, 0 when
   paused.
8. **Closing.** `initiate_closing` re-freezes under the pending proposal and refuses new redemption requests. `close`
   settles both sides and the whole standby pool in bulk (no picks), and reverts unless the free USDC covers all of
   `total_assets`. Then `redeem` pays any holder at the final price without a request.
9. **Pause** stops requests, cancellations, claims, proposals, settlements and sync operations.

## Contract interface (vault)

Amounts in the asset's units (USDC, 7 dp) and shares (7 dp). `controller` owns the request; `owner` gives the
asset or shares.

Requests and claims:
- `request_deposit(assets, controller, owner) -> u64` (request id = epoch id); `owner.require_auth()`; USDC to the vault, counted as pending, not liquid
- `request_redeem(shares, controller, owner) -> u64`; shares into the vault's custody
- `cancel_request_deposit(controller)`, `cancel_request_redeem(controller)`: only while the request's epoch is not frozen
- `pending_deposit_request(controller) -> i128`, `claimable_deposit_request(controller) -> i128` (assets)
- `pending_redeem_request(controller) -> i128`, `claimable_redeem_request(controller) -> i128` (shares)
- SEP-56 `deposit(assets, receiver, from, operator)` and `mint(shares, receiver, from, operator)` claim deposit
  requests of controller `from`; `redeem(shares, receiver, owner, operator)` and `withdraw(assets, receiver, owner,
  operator)` claim redemptions of controller `owner`
- `set_operator(controller, operator, approved)`, `is_operator(controller, operator) -> bool`

Valuation and settlement:
- `propose_valuation(total_assets)`: valuation manager; freezes the pending requests; checks the cross-check
- `owner_propose_valuation(total_assets)`: owner; same without the guardrails
- `expire_total_assets()`: settler or owner
- `settle(total_assets, mode, redeem_picks)`: settler; `mode` in `Deposit | Redeem | Both | None` (None: valuation only); must equal
  the proposal; takes management and performance fees; settles the chosen sides; sets
  `total_assets_expiration = now + lifespan` unless async-only
- views: `total_assets()` (settled), `live_valuation()`, `proposed_valuation() -> Option<i128>`,
  `epoch_ids() -> (deposit_epoch, redeem_epoch)`, `settle_data(settle_id)`, `is_total_assets_valid()`,
  `is_sync_deposit_allowed()`, `is_sync_redeem_allowed()`, `total_assets_expiration()`

Synchronous paths:
- `sync_deposit(assets, receiver, from) -> i128` at the stored valuation, increases `total_assets`
- `sync_redeem(shares, receiver, owner, min_assets) -> i128` from free USDC only (no unwind on Stellar), haircut applied
- `preview_sync_deposit(assets)`, `preview_sync_redeem(shares)` return 0 when not allowed

Owner (multisig): `set_valuation_manager`, `set_settler`, `set_sync_mode`, `set_total_assets_lifespan`,
`set_async_only` (irreversible), `set_guardrails(upper_rate, lower_rate)`, `set_guardrails_active`,
`set_fee_rates`, `set_fee_receiver`, `set_max_cap`, `set_min_deposit`, `set_max_nav_gap_bps`, `initiate_closing`,
`set_engine`, `set_guardian`, pause/unpause. Guardian: pause only.

Liquidity seen by the engine: `liquid_assets()` = vault USDC − pending deposit USDC − USDC reserved for settled,
unclaimed redemptions. Pending deposits become liquid only when settled.

Removed with the queue: `process_redeems`, `process_overdue`, `open_after`, `cancel_delay`, `queue_bounds`,
`redeem_request`, `claim`, `claimable`, `held_surplus`, `Limits` (`trade_max_age`, `queue_max_age`; replaced by the
lifespan for sync operations and the oracle's own `max_age` for the live valuation).

Launch settings: `SyncMode::None` (async only, reversible), lifespan 0 while the mode is `None` (a fresh valuation would
only block the next proposal), redeem cherry-pick on, guardrails active (+100%/yr, −50%/yr), every fee 0,
`max_nav_gap_bps` 50. The guardrails are annualised over the time since the last settlement, so they tighten when
settlements are close: a weekly NAV step of +0.19% (10%/yr) settled one day after the previous settlement reads as
+70%/yr, and 10 bps of swap cost over one day as −37%/yr. +30%/−10% would have blocked normal operation.

## Keeper and watchdog cycle

1. Requests accumulate during the epoch.
2. **Redemptions need liquidity**: the keeper estimates `pending_redeem_shares × price per share`, less the pending
   deposits and the free USDC, and unwinds the rest from the adapters (partner ASK, swap, CCTP back,
   `receive_redemption`, engine deallocation). It does not hold back proposals meanwhile: deposits settle, and
   redemptions are paid in part as the USDC comes back.
3. After the partner publishes its NAV (or when the deposit side alone is due), the keeper computes the live valuation
   and calls `propose_valuation`.
4. The watchdog re-computes the valuation with its own RPCs from the partner's on-chain NAV; within tolerance it calls
   `settle(total_assets, mode, redeem_picks)`, picking the oldest redemptions up to the USDC available (free + the
   settling deposits); otherwise it alerts and does not settle.
5. The keeper claims settled requests on behalf of their controllers, then allocates the newly liquid USDC. An amount
   under the sweep minimum still leaves after a maximum wait (24 h by default), so a small deposit never stays idle.

Readings the scripts rely on (`scripts/epochs.py`), where the interface above leaves a choice:

- **Finding the controllers.** `deposit_request_bounds()` / `redeem_request_bounds() -> (u64, u64)` (first, next) and
  `deposit_request_at(seq)` / `redeem_request_at(seq) -> Option<{controller, epoch, requested_at}>`, `None` for a gap.
  Amounts come from the four `*_request(controller)` views. Increasing a request moves it to the back; a partial
  payment keeps its number, so the sequence is the order redemptions are paid in. A settled deposit stays listed until
  claimed; a redemption paid whole leaves the list, so the keeper takes its controller from the `redeem_picked` events
  and keeps it in its state until claimed.
- **Frozen or not.** `epoch_ids()` returns the epochs now open: a request is frozen when its epoch is lower, and only
  while a proposal is pending. The watchdog reads the requests again just before it builds the picks.
- **`redeem_picks`** is a `Vec<(Address, i128)>` (controller, shares), strictly ascending in the host's address order:
  accounts before contracts, then raw key bytes, not the text of the address. At most `MAX_PICKS` (30) per settlement;
  the others wait for the next one.
- **Mode.** `Both` when a redemption is paid (with or without frozen deposits), else `Deposit` when deposits are frozen,
  else `None`.
- **A proposal overtaken by a NAV.** A new proposal replaces the pending one and freezes again. The keeper replaces its
  own when the value it computes is further from it than the watchdog's tolerance, at most every `REPROPOSE_EVERY`
  (15 min). It never replaces one made by the owner.
- **When a valuation is due:** the partner's NAV timestamp is later than that of the last settled valuation, or a
  request has waited `PROPOSE_EVERY` (24 h) since it was made and since the last settlement. Redemptions alone, with no
  USDC to pay any, do not make one due.
- **Who expires a fresh valuation.** Only the settler or the owner can, so the watchdog does it (`expire_total_assets(caller)`) when it finds, from its
  own reads, that a valuation is due. The keeper then proposes at its next round.
- **Claims:** `operator` is the keeper's own address, `receiver` the controller.
- **Adapters other than the partner's** count at their on-chain `total_value()`.

## App

- Deposit: "Request deposit" (pending, cancellable before freeze), then "Claim agUSD" (the keeper usually claims for
  the user); "Deposit now" when `is_sync_deposit_allowed`.
- Withdraw: "Request withdrawal", then "Claim USDC"; "Withdraw now" when `is_sync_redeem_allowed`.
- Show the epoch state: pending, frozen (valuation proposed), claimable; the settled price per share and its date.
- Soroswap stays the instant path.
