# Operator runbook

For the people who run Agama in production: the owner multisig, the curator (engine), the operator (the partner
adapter) and the reporter / keeper (oracle). Every command and error code below is taken from the contracts on
this branch (`contracts/`, `adapters/private-credit`, `crates/agama-interfaces`) and from `scripts/`. Read
`docs/ARCHITECTURE.md` first; this document only says what to do.

## Conventions

```sh
NET=mainnet                      # stellar-cli network alias
VAULT=C...   ENGINE=C...   ORACLE=C...   PARTNER=C...     # deployments/<net>.json "contracts"
OWNER=G...                       # owner multisig account (same address on all four contracts)
CURATOR=agv-curator  OPERATOR=agv-operator  REPORTER=agv-reporter   # stellar-cli key aliases
VIEWER=G...                      # any funded account, used as the simulation source for views
FSHARE='{"Other":"FSHARE"}'

# Views are simulated, never sent.
view() { local id=$1; shift
  stellar contract invoke --quiet --network "$NET" --source "$VIEWER" --send no --id "$id" -- "$@"; }

# Owner calls: build with --build-only, then pipe into msig, which collects the multisig signatures.
msig() { stellar tx simulate --network "$NET" \
  | stellar tx sign --network "$NET" --sign-with-key "$SIGNER_1" \
  | stellar tx sign --network "$NET" --sign-with-key "$SIGNER_2" \
  | stellar tx send --network "$NET"; }       # add signers up to the account's threshold

# Event topic filter: the first topic of every Agama event is its struct name in snake_case
# (FeedHalted -> feed_halted). RPC keeps about 7 days of events.
sym() { echo "{\"symbol\":\"$1\"}" | stellar xdr encode --type ScVal; }
stellar events --network "$NET" --id "$ORACLE" --start-ledger "$FROM" --topic "$(sym feed_halted),**"
```

Units: USDC and agUSD have 7 decimals (`10000000` = 1), fund share units 6 decimals, oracle prices 7 decimals.
`stellar contract invoke` reports a contract failure as `Error(Contract, #N)`; the table at the end decodes `N`.
Circle's own contracts also use 4-digit codes (e.g. `#6906` `InvalidDestinationCaller`, `#7301`
`InvalidMintRecipient`): a code outside the Agama table comes from Circle.

The keeper (`scripts/keeper.py`) logs `ALERT` lines; every alert it can raise is listed in the scenario it
belongs to. Before mainnet its `PARTNER_MASTER_VAULT`, `PARTNER_ORACLE` and `SEPOLIA_RPC` constants must point to
Ethereum mainnet, and it runs with `agv-keeper` by default (`--caller`): the vault's valuation manager, which can propose a valuation and
never settle one.

## Daily checks

| Check | Command | Healthy |
| --- | --- | --- |
| Keeper alive, no `ALERT` | keeper log | one `INFO vault: total ...` line per round |
| Feed not halted | `view $ORACLE is_halted --asset "$FSHARE"` | `false` |
| Feed fresh | `view $ORACLE lastprice --asset "$FSHARE"` | `timestamp` < 6 h old (`--refresh`) and ≪ `max_age` |
| The partner NAV fresh | keeper (no `The partner's last fund NAV` alert) | NAV < 14 days old |
| Unlock state | `view $ORACLE unlock_state --asset "$FSHARE"` | `target` = last price |
| Vault values | `view $VAULT total_assets` | returns a number (a failure is a halt or a stale price) |
| Share price, impairment | `total_assets` / `total_supply` | ≥ 0.01; near the expected NAV |
| Paused flags | `view $VAULT paused`, `view $ENGINE paused` | `false`, `false` |
| Requests | keeper `epochs: pending ...` line | nothing to redeem from the fund, or a return leg under way |
| Valuation | `view $VAULT proposed_valuation`; keeper `valuation:` and watchdog `settle:` lines | `null`, or proposed less than an hour ago |
| Mode | keeper `mode:` line (synchronous paths open, expiry of the settled valuation) | as the multisig set it |
| Adapter buckets | `view $PARTNER units`, `in_transit`, `unbooked`, `available` | match Ethereum (below) |
| Loss budget | `view $PARTNER loss_window` vs `loss_budget_bps` × `total_value` / 10000 | used well under budget |
| Bridge | `view $PARTNER bridge`, `view $PARTNER transmitter` | as in the deployment file, `max_fee_bps` 0 |
| Roles | `view $ENGINE curator`, `view $PARTNER config` (`operator`), `view $ORACLE is_reporter --reporter G..` | expected addresses |
| Owner | `view <each> get_owner` | `$OWNER` on all four |
| TTL | keeper `ttl: extended ...` lines | all four instances extended in the last 24 h |

Reconciliation (Ethereum side, daily): the Safe's fund share balance = `units` (6 dp); CCTP burns from the adapter
not yet minted on Ethereum + USDC on the Safe not yet subscribed = `in_transit`; each `RedemptionReceived` /
`RedemptionSettled` matches a partner redemption and, for CCTP, a burn whose message hash is the event's
`message_hash`. Any difference is an incident (scenarios 4, 5b, 8).

## 1. Oracle feed halted (a push past the bound)

**Detection.** Oracle event `FeedHalted{asset, last, reported, timestamp}`; `is_halted` = `true`; keeper
`ALERT fund share: ... moved past the bound; feed halted, vault frozen` (or `feed is halted` on `#4009`). The bound is
`max_deviation_bps` (30 deployed) against the current and the previous `resolution` window anchor (2 days).
The guardian can also halt the feed (event `FeedHaltedByGuardian`): the keeper does it when the Safe's fund shares
fall short of the adapter's `units` ([GOVERNANCE.md](GOVERNANCE.md)); check that gap before `force_price`.

**Effect.** `lastprice`, `price`, `prices`, `unlocked_price` return `None`. Whenever the adapter holds `units`,
its `total_value` fails with `NoPrice` (6005), so `live_valuation`, `propose_valuation`, `settle`, `close`, `allocate`,
`dispatch`, `confirm_subscription`, `settle_redemption` and `book_received` all revert with 6005. Still working: requests,
cancellations (unless frozen under a pending proposal), claims, `total_assets` (the last settled number), `deallocate`, `cancel_transit`, `receive_redemption` (holds the USDC unbooked, scenario 5a), agUSD transfers and
the agUSD/USDC Soroswap pool (which keeps trading at the old price).

**Who signs.** Owner (multisig) for everything below; reporter only to resume pushes.

**Immediate actions.**

1. Find out why: compare `reported` with `MasterVault.convertToAssets(1e6)` on Ethereum and the partner's NAV log.
   If the push was not genuine, treat it as a reporter compromise (scenario 8) and revoke first.
2. Pause the vault so nothing trades across the reprice once the feed resumes:
   ```sh
   stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT -- pause --caller $OWNER | msig
   ```
3. Book any write-off that belongs to the same event (scenario 4) while paused.
4. Resume the feed (`lastprice` reads `null` while halted: take the price from Ethereum, never from the oracle). `timestamp` must be later than the last record (`StaleTimestamp` 4003) and not in the
   future (`FutureTimestamp` 4004):
   - **A fall** (real loss): force the new price; falls apply at once.
     ```sh
     stellar contract invoke --network $NET --source $OWNER --build-only --id $ORACLE -- \
       force_price --asset "$FSHARE" --price <NEW_PRICE_7DP> --timestamp $(( $(date +%s) - 30 )) | msig
     ```
   - **A rise**: `force_price` applies a rise at once (it resets the unlock), handing the whole step to
     whoever is in the vault at that instant. To keep the rise unlocked over `unlock_secs`, clear the halt at the
     last price, widen the bound for one push, let the reporter push, restore the bound:
     ```sh
     stellar contract invoke ... --id $ORACLE -- force_price --asset "$FSHARE" --price <LAST_PRICE> --timestamp <T1> | msig
     stellar contract invoke ... --id $ORACLE -- set_max_deviation --asset "$FSHARE" --max_deviation_bps <WIDE> | msig
     stellar contract invoke --network $NET --source $REPORTER --id $ORACLE -- \
       set_price --reporter $(stellar keys address $REPORTER) --asset "$FSHARE" --price <NEW_PRICE> --timestamp <T2>
     stellar contract invoke ... --id $ORACLE -- set_max_deviation --asset "$FSHARE" --max_deviation_bps 50 | msig
     ```
5. Book any proceeds held during the halt (`book_received`, scenario 5a).
6. Check `view $VAULT total_assets` and the share price, then unpause:
   ```sh
   stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT -- unpause --caller $OWNER | msig
   ```

**Users see.** Requests wait: nothing is settled during the halt. While paused, requests, cancellations and claims fail
with `EnforcedPause` (1000). The share price reflects the new NAV at the next settlement.

**Back to normal.** `is_halted` = `false`, the keeper logs `INFO fund share: pushed ...` on its next round, then proposes
a valuation. A loss beyond the guardrails is refused (3030): the owner proposes it (scenario 3).

## 2. fund share price stale

Two causes, one effect: the adapter refuses a price older than `max_age` (14 days, `view $PARTNER config`).

**a. Keeper or reporter down.** Detection: `lastprice.timestamp` older than `--refresh` (6 h) and growing; no
keeper log. Once older than `max_age`, every valuation fails with `StalePrice` (6004), with the same reach as a
halt (scenario 1), and the keeper (if alive) logs `ALERT vault valuation failing`.
Action (reporter): restart the keeper (`python3 scripts/keeper.py --deployment <file> --reporter <alias>
--caller <fee payer>`), or push by hand:
```sh
stellar contract invoke --network $NET --source $REPORTER --id $ORACLE -- \
  set_price --reporter $(stellar keys address $REPORTER) --asset "$FSHARE" --price <PRICE_7DP> --timestamp <NOW-5>
```
After a gap longer than two windows the bound is measured against the last recorded price only; a NAV that
drifted more than 50 bps in the meantime halts the feed (go to scenario 1). If the reporter key is lost, the
owner adds a new one: `set_reporter --reporter <NEW_G> --allowed true` (scenario 8).

**b. The partner NAV older than 14 days.** The on-chain timestamp is the relay's, so `max_age` cannot see it. The keeper
reads the partner's NAV log and, past 14 days, stops relaying with `ALERT fund share: the partner's last fund NAV is N days old;
not relaying (the vault freezes once the feed passes max_age)`. The vault keeps trading at the last relayed price
for up to another 14 days, then freezes with 6004.
Action (owner): do not wait for `max_age`. Pause the vault (scenario 10) as soon as the alert fires and the partner
cannot give a date. Do not raise `max_age` with `set_limits` to keep the vault open: it hides exactly this case.
Never run the mainnet keeper with `--allow-stale-nav`.

**Users see.** (a) Nothing until `max_age`, then 6004 on entries and exits. (b) Normal operation, then a pause.

**Back to normal.** Fresh NAV from the partner, then a reporter push (or `force_price` if halted), then unpause.

## 3. A real loss at the partner (NAV down)

**Detection.** Keeper relays a lower price (`PriceUpdated{forced: false}` with a lower `price`), or halts on a
fall larger than 50 bps (scenario 1). `unlock_state` shows `base = target = price`: a fall applies at once to
`unlocked_price` and to the live valuation, and to the share price at the next settlement.

**Immediate actions.** A fall within the oracle's bound and the vault's guardrails needs no action: the next settlement
shares it between everyone, waiting redemptions included. A fall beyond the oracle's bound: scenario 1 with
`force_price` at the confirmed NAV. A fall beyond the guardrails (`GuardrailsViolated` 3030: more than 50% a year since
the last settlement, 0.14% a day): check the NAV, then the owner proposes it and the watchdog settles it:

```sh
stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT -- owner_propose_valuation --total_assets <USDC_7DP> | msig
```

It must still be within `max_nav_gap_bps` of `view $VAULT live_valuation` (`NavGapExceeded` 3029).

**Impaired state.** If `total_assets × 100 < total_supply` (share price below 1% of par, `IMPAIRED_PRICE_DEN`):

- `sync_deposit` reverts with `NoAssets` (3006), when synchronous deposits are on at all;
- `settle` refuses the deposit side (`Deposit` and `Both`, 3006): new shares at almost nothing would take any recovery.
  Settle with `Redeem` or `None`; the depositors can then cancel;
- redemptions still settle, at that price.

Owner actions: close deposits (`set_max_cap --assets 0`) and keep the vault paused while the recovery is assessed. If value
is recovered, force the recovered price (a forced rise is released over `unlock_secs` like a push; a fall applies at once)
and unpause. If nothing more will be recovered, close the vault (scenario 11, "Closing").

**Users see.** A lower share price; deposits closed.

## 4. Write-off of USDC in transit that will not come back

For USDC dispatched (CCTP burn or, without a bridge, handed to the operator) that will never become units:
a failed bridge, a lost order.

**Detection.** Reconciliation: `in_transit` larger than the CCTP burns still pending plus the Safe's
unsubscribed USDC; a `Bridged` / `Dispatched` event with no matching mint on Ethereum after the attestation
window.

**Actions (owner).** The call reverts with `VaultNotPaused` (6012) unless the vault is paused, and with
`ExceedsInTransit` (6002) above `in_transit`.

```sh
stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT -- pause --caller $OWNER | msig
stellar contract invoke --network $NET --source $OWNER --build-only --id $PARTNER -- write_off_transit --amount <USDC_7DP> | msig
view $VAULT total_assets
stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT -- unpause --caller $OWNER | msig
```

Event `WrittenOff{amount}`. Holders take the loss at once through the share price.

**If the money comes back later.** As USDC: transfer it (or have it minted) to the adapter while the vault is
paused; it counts as idle at once. As units: there is no way to book them (`confirm_subscription` needs
`usdc ≤ in_transit` and fails with 6002); redeem them at the partner and bring the USDC back as above. Write off only
what is certain to be lost.

## 5. CCTP

The return leg: the Agama Safe redeems fund share at the partner and burns the USDC on Ethereum (domain 0) with
`mintRecipient` **and** `destinationCaller` both set to the adapter's 32-byte contract id
(`stellar strkey decode $PARTNER`). The operator fetches the message and attestation from Circle Iris
(`GET /v2/messages/0?transactionHash=<burn tx>`) and calls:

```sh
stellar contract invoke --network $NET --source $OPERATOR --id $PARTNER -- \
  receive_redemption --units <UNITS_6DP> --message <MESSAGE_HEX> --attestation <ATTESTATION_HEX>
```

It needs a transmitter (`NoTransmitter` 6013), `units ≤ units held` (`ExceedsUnits` 6003), a mint to the adapter
(`NothingReceived` 6014). When the price is unreadable, or the fill is outside `max_slippage_bps` or the loss
budget, the mint still completes and the USDC is held unbooked (5a): the message is never stranded. A revert
(the first three errors) leaves the message unconsumed: fix the cause and retry before it expires.

### 5a. Message received while the feed is halted, or off the band or budget (held unbooked)

**Detection.** `RedemptionReceived{units, usdc, booked: false, message_hash}`; `view $PARTNER unbooked` > 0.
The USDC is on the adapter but outside `total_value` and `available`, and its units are still booked: the share
price did not move.

**Actions.** Resume the feed (scenario 1, owner). Then the operator books it, with `units` and `usdc` from the
event (`ExceedsUnbooked` 6015 above `unbooked`; fill and budget checks as above):

```sh
stellar contract invoke --network $NET --source $OPERATOR --id $PARTNER -- book_received --units <UNITS> --usdc <USDC>
```

Event `RedemptionSettled{units, usdc}`. Then the curator deallocates for the queue (scenario 7).

### 5b. Burn relayed by a third party (`destinationCaller = 0`)

**Detection.** The adapter's USDC balance and `available` rise with no `RedemptionReceived`, `Allocated` or
`TransitCancelled` event (a USDC `mint` to the adapter in a transaction the operator did not send), and the
reconciliation shows a burn on Ethereum with a zero `destinationCaller`. Until booked, the same value is counted
twice (idle USDC plus the units it replaced): the share price is too high and anyone exiting takes the difference.

**Actions.**

1. Owner: pause the vault at once (scenario 10).
2. Owner sets the USDC aside (requires the vault paused, 6012; at most `available`, 6015):
   ```sh
   stellar contract invoke --network $NET --source $OWNER --build-only --id $PARTNER -- hold_received --usdc <USDC_7DP> | msig
   ```
   Event `ReceivedHeld{usdc}`.
3. Operator books it against the units it redeemed (needs a readable price):
   ```sh
   stellar contract invoke --network $NET --source $OPERATOR --id $PARTNER -- book_received --units <UNITS> --usdc <USDC>
   ```
4. Owner unpauses. Fix the burn tooling so every burn sets `destinationCaller` to the adapter.

### 5c. Message near or past its expiry (~24 h)

Circle stamps an expiry on each message (about a day of Stellar ledgers). Past it, `receive_message` reverts
inside Circle's MessageTransmitter and the USDC stays unminted (not lost).

**Detection.** A burn older than ~20 h with no `RedemptionReceived` carrying its `message_hash`; or
`receive_redemption` failing with a Circle error.

**Actions (operator).** If the burn is still valid, call `receive_redemption` now; if it reverts on a fill or
budget check, resolve that first (scenario 6), the clock is running. Past expiry, ask Iris to re-attest
(`POST /v2/reattest/<nonce>`), fetch the new message and attestation, and call `receive_redemption` with them.
The new message has a new hash: reconcile by CCTP nonce, not only by `message_hash`.

### 5d. Circle introduces a fee on Stellar burns

`MAX_BRIDGE_FEE_BPS` is 0, so `set_bridge` refuses any `max_fee_bps > 0` (`InvalidConfig` 6008) and each
`dispatch` passes `max_fee = 0`. If Circle requires a fee, `deposit_for_burn` reverts and every `dispatch` fails.

**Fallback (owner).** Clear the route; `dispatch` then transfers USDC to the operator, who bridges it off-chain:

```sh
stellar contract invoke --network $NET --source $OWNER --build-only --id $PARTNER -- set_bridge | msig   # no --bridge = None
```

Event `BridgeSet{bridge: None}`. This puts dispatched USDC in operator custody: only with a trusted operator key,
and never while an operator compromise is suspected. The operator books units with `confirm_subscription` as
usual; the return leg can stay on `receive_redemption` (the transmitter is separate), else `settle_redemption`.
A route with a fee needs a new adapter (scenario 11). Restore the route with
`set_bridge --bridge '{"token_messenger":"C...","domain":0,"mint_recipient":"<64 hex>","max_fee_bps":0,"min_finality":2000}'`.

## 6. Operator fill loss budget exhausted (`LossBudgetExceeded`, 6016)

**What it is.** Every fill (`confirm_subscription`, `settle_redemption`, `receive_redemption` when booked,
`book_received`) is checked against the raw oracle price: `|usdc − fair| ≤ max_slippage_bps` (6006), and its loss
(`usdc − fair` for a subscription, `fair − usdc` for a redemption, gains not netted) is added to a 7-day window.
A fill is refused when `used + loss > total_value × loss_budget_bps / 10000` (default 10, at most 100).

**Detection.** The operator's call fails with `#6016`; `view $PARTNER loss_window` returns `(start, used)`
(a `start` more than 7 days ago means the window has expired and the next fill opens a new one).

**Actions.**

- First check the fills were honest (the partner's spread on the trades). Repeated edge-of-band fills are the attack
  the budget exists for (scenario 8, operator).
- Wait for the window to expire (`start + 604800`), or have the owner raise the budget, at most 100
  (`InvalidConfig` 6008 above), then put it back:
  ```sh
  stellar contract invoke --network $NET --source $OWNER --build-only --id $PARTNER -- set_loss_budget --loss_budget_bps <BPS> | msig
  ```
  Event `LossBudgetSet`.
- A pending `receive_redemption` must be booked before its message expires (5c), or re-attested after.

**Sizing.** Never 0: the partner fills at the NAV still lose ERC-4626 rounding (shares rounded down) and the
AUSD/USDC Uniswap V3 pool (~2.5 bps each way), so a zero budget refuses every fill at a NAV other than 1.
Primary subscriptions and redemptions at the NAV during the weekly settlement carry no the partner fee.
Weekly budget ≥ (weekly fill volume / adapter value) × cost in bps, with a margin of 2×.
Example: 10% of the book redeemed per week at a 20 bps spread needs 2 bps; the default 10 bps covers it. A full
unwind (100% of the book in a week) at 20 bps needs 20 bps or more, so raise the budget for the unwind. The budget
is measured on `total_value` at the time of the fill: book redemptions before deallocating, since deallocation
shrinks the base. The fixed window allows up to twice the budget across a boundary.

**Users see.** Nothing directly; queued exits wait for the USDC that cannot be booked.

### Sweep: deposits to the partner

Once an hour (`--sweep-every`, 3600 s) the keeper decides: the vault's free USDC above the reserve
(`reserve_floor_bps` of total assets, 0 today) and above what the pending redemptions need beyond the pending deposits
is allocated to the partner adapter (curator), then the adapter's idle USDC is dispatched through CCTP (operator).
Each leg needs `--sweep-min` (1,000 USDC, `SWEEP_MIN`), or `--sweep-floor` (10 USDC, `SWEEP_FLOOR`) once something has
waited `--sweep-max-wait` (24 h, `SWEEP_MAX_WAIT`): a small deposit is invested a day later at most, and dust never
costs an Ethereum transaction. The start of the wait is `sweep_since` in the keeper's state. Nothing is swept while a
valuation is proposed and not settled.
With several adapters, `allocation` in the deployment file gives each one's target share of the value; without it,
everything goes to the partner ([ARCHITECTURE.md](ARCHITECTURE.md), "Adding an adapter").
Each leg is simulated first: a reserve floor or a cap makes
it skip, not fail. Costs: Stellar fees are a fraction of a cent per call; CCTP
standard transfers charge no fee (`max_fee_bps` 0); each dispatch needs one
mint transaction on Ethereum, so on mainnet `--sweep-min` is at least 1,000
USDC (only the maximum wait lets less through) and the curator and operator keys are not CI secrets. The testnet keeper runs on
Fly.io (`deploy/fly`); remove its `AGV_CURATOR_TOML` and `AGV_OPERATOR_TOML` secrets to stop the sweep. The GitHub
workflow is a manual fallback, with no schedule.

Then `scripts/cctp_relay.py` completes each burn on Ethereum: it finds the
operator's burns through Horizon and Circle Iris and sends
`receiveMessage(message, attestation)` from a dedicated relayer
(`SEPOLIA_RELAYER_KEY`, no role, a little ETH; the burns name no destination
caller and always mint to `partnerBridge.recipient`, and a message to another
recipient is refused). It also reports whether Agama's account holds partner KYC.

On testnet both Ethereum legs are automated by `scripts/partner_cycle.py`, on the
partner's dedicated Sepolia set (`partner.dedicatedSet`), where Agama's account is
KYC'd and holds the matching engine's OPERATOR and STRATEGIC roles and the oracle's
OPERATOR role. USDC <-> AUSD goes through a Uniswap V3 pool (`partner.swap`: on
Sepolia a USDC / mock AUSD pool, fee 100, that Agama seeded with 20,000 of each)
with a minimum output 10 bps under 1:1.

Swaps are sized to the pool's depth: before each swap the cycle quotes it with Uniswap's QuoterV2
(`partner.swap.quoter`, an `eth_call`) and, if the whole amount would lose more than 10 bps, cuts it to the largest
multiple of 100 that does not (the Safe's policy would refuse the rest, and a refused swap burns gas every round).
A subscription is cut like the daily limit cuts it: the order books only the USDC swapped (`confirm_subscription
--usdc`), the rest stays in transit for the next rounds. A redemption swaps its AUSD in parts (`part`, `ausdLeft`,
`usdcGot` in the state, each part with its own `swapTx`), then one burn and one `receive_redemption` for all its
units: the adapter books units against the USDC received in one message, so the burn waits for the last part. When
not even 100 fits, nothing is sent and 🟠 `partner.depth` says so until the pool recovers.

- **Subscription** (adapter `in_transit` > 0 and the USDC has landed): swap USDC to
  AUSD, funded BID at NAV, fresh NAV if the oracle week has none, `matchOrders(bid,
  none)`, back to PRE_WINDOW, `confirm_subscription` with the shares from
  `OrderFilled`.
- **Redemption** (the keeper's exit plan misses USDC, "Epochs" below): sells the units covering what is
  missing plus 30 bps, funded ASK at NAV,
  `matchOrders(none, ask)`, swap AUSD to USDC, `depositForBurn` to domain 27 with the
  adapter as `mintRecipient` and `destinationCaller` (fast finality, ~1 bp fee,
  attested in about a minute), `receive_redemption`. The keeper's `unwind` step then
  deallocates the adapter's withdrawable USDC, up to what the redemptions need, for the next settlement; `run.sh` runs
  that keeper pass right after a redemption comes back.

Each leg is a state machine in `cycle-state.json`: a run that stops half way
resumes at the step it reached (posted order, swap done, burn sent) and never pays
twice. The two Stellar writes are sent at most once: before `confirm_subscription` or
`receive_redemption` the cycle saves the current ledger (`confirmFrom`, `receiveFrom`), and a run that finds it
set reads the adapter's `subscription_confirmed` / `redemption_received` events (Soroban RPC, 7 days kept) before
sending again. If the RPC cannot answer, nothing is sent and 🔴 `partner.booking` asks for a check by hand: read
the adapter's events from that ledger, and if the write landed set `confirmed` (order) or `received` (redeem) to
`true` in `/data/cycle-state.json`. The adapter also keys bookings by the fund order hash
(`confirm_subscription --order <hash>`, `OrderBooked` 6018 on a second try): the cycle reads `order_booked` first and
records an order already booked without sending. A fill is booked only when the engine's `OrderFilled` events for the order add up
to the whole order (the engine can fill in parts). It needs `PARTNER_OPERATOR_KEY` (Agama's Ethereum account key); without the
secret the CI step is skipped. It refuses to run on mainnet, where the window, the
matching and the NAV belong to the partner. Costs: about 1 bp per swap and 1 bp of
CCTP fast fee on exits, shared by all holders and bounded by the loss budget; NAV
gains are released over the feed's `unlock_secs` (7 days), so a round trip can
leave the share price a little under 1 for about a day on testnet, where the fund
earns nothing unless a NAV is published. The reserve floor is 0 (2026-12-20): everything is invested, exits
are paid from the deposits settled with them and the USDC in the vault, and larger exits wait for a redemption from the
fund (or leave through the Soroswap pool).

### Epochs: valuation, settlement, claims

Specified in [ASYNC_VAULT.md](ASYNC_VAULT.md); the code is `scripts/epochs.py`. Two machines, two keys:

| | Keeper (`agv-keeper`, valuation manager), every 15 min | Watchdog (`agv-settler`, secret `SETTLER_KEY`), every 5 min |
| --- | --- | --- |
| 1 | Reads the pending requests; writes the exit plan (`exit_plan` in `keeper-state.json`): USDC the redemptions need, less the pending deposits, the vault's free USDC and the adapter's | |
| 2 | Brings the adapter's withdrawable USDC back to the vault | |
| 3 | Claims every settled request for its controller | |
| 4 | Proposes free USDC + adapter positions at the partner's published NAV, when that NAV is newer than the last settlement or a request has waited `PROPOSE_EVERY` (24 h) | Recomputes the same number from its own Ethereum RPCs and the chain |
| 5 | | Within `TOLERANCE_BPS` (10): `settle`, frozen deposits and the oldest redemptions up to the USDC available. Else, or with too few agreeing RPCs, an unreconciled Safe or a stale NAV: alerts and leaves it |

- **Not selling twice for the same exit.** The partner cycle uses each exit plan once, and only one computed after the
  last redemption ended (`unwound.at` in `cycle-state.json`), so the USDC already brought back is counted in it.
  `unwound.requests` holds the shares already covered per request; within an hour only new ones are sold for.
- **After a restart.** The proposal is saved in the state before it is sent, then looked for on the chain: pending,
  settled or never landed (sent again after 10 min). Claims and settlements are read from the chain each time. None of
  these transactions is retried on a network error within a round.
- **A NAV published before the settlement.** The watchdog refuses the overtaken proposal; the keeper replaces it once
  its own value is more than `TOLERANCE_BPS` away, at most every `REPROPOSE_EVERY` (15 min). Nobody has to act. More
  than 3 times without a settlement: `valuation.replaced`.
- **Keeper down for long, or its state lost.** Pending requests are listed by the vault, whatever their age. A
  redemption paid whole leaves that list, and the keeper finds its holder in the `redeem_picked` events, which the
  Soroban RPC keeps about 7 days. After a longer stop, or with a lost state, such a holder is not paid automatically:
  the USDC stays reserved and they claim alone (`redeem` with their own key, or "Claim USDC" in the app), or anyone
  claims for them (`redeem --shares <claimable_redeem_request> --receiver <G> --owner <G> --operator <caller>`).
- **Fresh valuation.** With a lifespan above 0, the vault refuses a proposal until the settled valuation expires. The
  watchdog calls `expire_total_assets` when a new valuation is due; without `SETTLER_KEY`, `valuation.held` says so.

### Settlements signed by people (mainnet)

The mainnet settler is a 2-of-3 multisig account (`settlerSigners`, `settlerThreshold` in the deployment file), separate
from the owner multisig. With `settlerThreshold` set, the watchdog holds no settler key: it verifies a proposal as
above, then prepares the `settle` transaction and sends it as a file on Telegram (`settle.sign`).

1. First signer, on their own computer with this repository and stellar-cli:
   `python3 scripts/settle_ms.py sign settle-XXXXXXXX.xdr --deployment deployments/mainnet.json --ledger`.
   It shows the value, the price of one agUSD, the redemptions paid and the hash to compare with the device, and writes
   `settle-XXXXXXXX.signed.xdr`.
2. Second signer: the same on the signed file, with `--send`.

- The tool refuses (`DO NOT SIGN`) anything else than one `settle` of the number proposed on chain now, on our vault.
- A file is valid 24 h and stays the same until then, so signatures are not lost. A new NAV or a sent transaction makes
  a new file. `settle.dont_sign`: do not sign, wait for the next file.
- Rhythm: one settlement a week, when the fund's NAV comes out. Sign within hours: until then its requests are frozen
  and nothing is invested. In between, redemptions whose USDC is all in the vault get a settlement of their own, at most
  one a day (`EXITS_EVERY`).
- One signer lost: the owner multisig names another settler (`set_settler`), or the two others replace the key.

### Ethereum side: the partner orders

- Post every BID and ASK with its funds deposited (`deposit = true`): the partner may revoke KYC for an order that is
  matched and not honoured.
- Weekly cycle: the NAV is updated on Thursday and orders are matched on Thursday or Friday. An order posted
  while the NAV update is running waits for the next cycle. Orders matched with a BLP can settle outside the
  window (~15 min target).
- Exits are filled first in, first out as money comes back to the fund (no guaranteed delay). Selling below the
  NAV to a BLP is faster but is a loss the budget must cover.
- AUSD ↔ USDC goes through the Uniswap V3 pool: swap with a minimum output, never an open price limit.
- The watchdog counts every ask the Safe posted as in flight until the adapter's `redemption_received` for its units
  (it reads both chains, not the keeper's state). `recon.flight` names an ask still unreceived 48 h past its expiry:
  check its status (`postedOrders`), the AUSD or USDC left in the Safe and the CCTP burn (5c). An ask cancelled
  with nothing filled drops out by itself. `watch.blind`: the watchdog has had no verdict for 30 min; its WARN lines
  say why (RPCs out of `WATCH_RPCS`, `partner.matchingEngine` missing, start-up without cached decimals).

## 7. Redemptions waiting, or a valuation not settled

**Redemptions waiting (`redeem.waiting`).** The oldest has waited more than `REDEEM_WAIT_DAYS` and the free USDC does
not cover them. The keeper's `epochs:` line gives the USDC needed, free, on the adapter and still to redeem.

1. The partner cycle's log: an order waiting for the partner's window, the daily limit (`partner.allowance`), the pool
   (`partner.depth`), or a failed step (`partner.redeem`).
2. By hand, the **operator** brings USDC back to the adapter: redeem fund shares at the partner, burn to the adapter,
   `receive_redemption` (section 5); USDC never subscribed (no-bridge path): `cancel_transit --amount <USDC>`.
3. The **curator** moves it to the vault (`InsufficientIdle` 6001 above `available`; works with the engine paused):
   ```sh
   stellar contract invoke --network $NET --source $CURATOR --id $ENGINE -- deallocate --adapter $PARTNER --amount <USDC_7DP>
   ```
4. The next settlement pays the oldest requests first, the last one in part. Holders are paid by the keeper's claims.

An order that expired and was cleared by hand from `cycle-state.json` (`redeem`): remove `unwound` too, or the cycle
waits up to an hour before selling again for the same requests.

**A valuation not settled (`valuation.pending`, `valuation.mismatch`, `settle.failed`).** While it is pending nothing is
invested and its requests cannot be cancelled. The keeper replaces its own proposal when a new NAV overtakes it, never
one made by the owner.

1. Read the watchdog's reason. RPCs that disagree, a Safe gap or a missing key: fix that, it settles at its next round.
2. `valuation.mismatch`: recompute free USDC + adapter idle + in transit + units × the partner's NAV
   (`convertToAssets(1e6)` on Ethereum). If a NAV came out between the proposal and the check, wait: the keeper replaces
   its proposal within 15 to 30 minutes.
3. The proposal is wrong: change the keeper's key (section 8) before anything else.
4. To unblock: if the proposal is right, the owner multisig takes the settler's role (`set_settler`) for one `settle`,
   then gives it back. If it is wrong, `owner_propose_valuation --total_assets <USDC_7DP>` replaces it with the right
   number, which the watchdog then settles if it finds the same.

**A proposal refused by the vault.** `valuation.gap`: more than `max_nav_gap_bps` from its live valuation, which uses the
oracle price and releases rises over 7 days. Check the NAV; the gap closes by itself, or the owner raises the bound
(`set_max_nav_gap_bps`). `valuation.refused`: usually the guardrails; for a real loss the owner uses
`owner_propose_valuation`.

**Claims failing (`claim.failed`).** The money stays reserved for the holder. An account without a USDC trustline is the
usual cause: once it has one, the next round pays it.

## 8. Key compromise

Rotation is per contract: each role is stored on the contract it controls. No setter has a timelock.

| Key | Worst case | Rotate (owner multisig unless stated) |
| --- | --- | --- |
| Reporter | Push the FSHARE price up to 30 bps from both window anchors (two-day windows: ~0.6% a week at most) (falls apply at once, rises unlock over 7 days); halt the feed at will with one out-of-bound push (a freeze, scenario 1); keep re-pushing an old price with a fresh timestamp so `max_age` never trips. | `set_reporter --reporter <OLD_G> --allowed false`, then `set_reporter --reporter <NEW_G> --allowed true` on `$ORACLE` (event `ReporterSet`). If it halted the feed: scenario 1 after the revocation. |
| Keeper (valuation manager) | Propose a wrong valuation: bounded by `max_nav_gap_bps` and the guardrails, and never settled, since the watchdog recomputes it (`valuation.mismatch`). Block settlements meanwhile. Claims only pay the controllers. | `set_valuation_manager` to the new address on `$VAULT`. A wrong proposal left pending: section 7. |
| Settler (watchdog) | Settle a proposal it should refuse, but only one the keeper made, inside the bounds above; choose which redemptions are paid, or settle none; expire a fresh valuation. | `set_settler` to the new address on `$VAULT`, then the `SETTLER_KEY` secret of the watchdog app. |
| Operator | With a bridge set, `dispatch` can only burn to the configured recipient. Book fills off-market within `max_slippage_bps` (100) and the loss budget (≤ 0.1%/week by default, 2× across a window boundary); report wrong unit counts; withhold the Ethereum leg (Safe custody depends on its own signers). Without a bridge, `dispatch` hands all idle USDC to the attacker. | `set_operator --operator <NEW_G>` on `$PARTNER` (event `OperatorSet`). Check `view $PARTNER bridge` is set; never `set_bridge` without `--bridge` while this is open. Reconcile `units` / `in_transit` against Ethereum; write off what is lost (scenario 4). |
| Curator | `allocate` free liquidity into the adapter within caps and the reserve floor (100% / 0 today): no theft; `deallocate` (harmless). | `set_curator --curator <NEW_G>` on `$ENGINE` (event `CuratorSet`); meanwhile `pause --caller $OWNER` on `$ENGINE` stops `allocate`. |
| Ethereum operator (Safe signer or keeper EOA) | Post the partner orders in the Safe's name. A posted order cannot be cancelled during `SETTLING` (only in `PRE_WINDOW`), and revoking a signer does not invalidate orders it already posted (OpenZeppelin L-03). Proceeds go to the order's KYC'd receiver. | Remove the signer at the Safe; cancel its open orders in the next `PRE_WINDOW`; ask the partner not to match them meanwhile. |
| Guardian | Halt the feed, pause the engine and the vault (a freeze, no theft). | `set_guardian --guardian <NEW_G>` on `$VAULT`, `$ENGINE`, `$ORACLE`; then resume (`force_price`, `unpause`). |
| Owner | Everything: `set_engine` (after pausing) or `register_adapter` to a hostile contract, `set_bridge` to another recipient, `set_operator` + `set_bridge` None, `force_price`, `write_off_transit`, `set_limits` (`max_age` capped at 15 days, `MAX_PRICE_AGE`), `transfer_ownership` to itself. No on-chain recovery once the attacker controls the owner. | See below. |

**Owner rotation.** The owner is a Stellar multisig account; a stolen signer below the threshold is removed at
the account level, the contracts are untouched:

```sh
stellar tx new set-options --network $NET --source $OWNER --signer <STOLEN_G> --signer-weight 0 --build-only \
  | stellar tx sign --network $NET --sign-with-key "$SIGNER_1" | stellar tx sign --network $NET --sign-with-key "$SIGNER_2" \
  | stellar tx send --network $NET        # classic operation: no simulate; needs the account's high threshold
```

To move ownership to another account, on each of `$VAULT`, `$ENGINE`, `$ORACLE`, `$PARTNER` (two steps, OpenZeppelin
`Ownable`):

```sh
stellar contract invoke --network $NET --source $OWNER --build-only --id <C> -- \
  transfer_ownership --new_owner <NEW_OWNER_G> --live_until_ledger <CURRENT+17280> | msig
stellar contract invoke --network $NET --source <NEW_OWNER> --build-only --id <C> -- accept_ownership | <new owner signing>
view <C> get_owner
```

A pending transfer is cancelled with `--live_until_ledger 0` and the same `--new_owner` (`NoPendingTransfer` 2200,
`InvalidPendingAccount` 2202); an expired one fails with `TransferExpired` (2203); a past or too-distant
`live_until_ledger` with `InvalidLiveUntilLedger` (2201). Events `ownership_transfer`,
`ownership_transfer_completed`. `renounce_ownership` is disabled everywhere (3007, 4007, 5011, 6011). If the
signer threshold itself is compromised, race the attacker: pause, revoke the reporter, and announce exits.

## 9. Storage archival or TTL expiry

Every write extends what it touches to 60 days (`TTL_EXTEND_TO` = 1,036,800 ledgers) once under 30 days; reads do
not. The keeper extends each contract instance daily. Not covered by the keeper: the Wasm code entries, queued
requests and claims (`DepositRequest`, `RedeemRequest`, `DepositClaim`, `RedeemClaim`, by controller), the list pages
(`DepositPage`, `RedeemPage`), settlements (`Settle`, `EpochSettle`), oracle records, the halt flag, the unlock state.

**Detection.** Simulation reports archived entries that need a restore (a restore preamble); stellar-cli submits
the restore automatically when simulation asks for it, at a fee. Archived entries are never lost. Check a TTL with
`stellar ledger entry fetch contract-data --network $NET --contract <C> --instance` (its live-until ledger).

**Actions (any funded account).** Restore, then extend:

```sh
stellar contract restore --network $NET --source $VIEWER --id <C>                           # instance
stellar contract extend  --network $NET --source $VIEWER --id <C> --ledgers-to-extend 1036800
H=$(stellar contract info hash --network $NET --contract-id <C>)                              # Wasm code
stellar contract restore --network $NET --source $VIEWER --wasm-hash $H
stellar contract extend  --network $NET --source $VIEWER --wasm-hash $H --ledgers-to-extend 1036800
# A persistent entry: build its key, e.g. vault Settle(4) or RedeemRequest(G...), oracle Halted(FSHARE)
K=$(echo '{"vec":[{"symbol":"Settle"},{"u64":4}]}' | stellar xdr encode --type ScVal)
stellar contract restore --network $NET --source $VIEWER --id $VAULT --key-xdr $K
stellar contract extend  --network $NET --source $VIEWER --id $VAULT --key-xdr $K --ledgers-to-extend 1036800
```

Oracle keys: `{"vec":[{"symbol":"Record"},{"vec":[{"symbol":"Other"},{"symbol":"FSHARE"}]},{"u32":<slot>}]}`,
likewise `Count`, `Anchor`, `PrevAnchor`, `Feed`, `Unlock`, `Halted` with the asset only.

**Users see.** Nothing, or a slightly higher fee on the call that restores.

## 10. Pausing and unpausing

Only the vault and the engine can be paused: by the owner, or by the guardian (`guardian_pause --guardian $GUARDIAN`,
idempotent), which can never unpause. The guardian can also `halt` an oracle feed. The adapters have no pause.

```sh
stellar contract invoke --network $NET --source $OWNER --build-only --id $VAULT  -- pause --caller $OWNER | msig
stellar contract invoke --network $NET --source $OWNER --build-only --id $ENGINE -- pause --caller $OWNER | msig
# reverse: unpause --caller $OWNER, vault last
```

Pausing twice fails with `EnforcedPause` (1000), unpausing an unpaused contract with `ExpectedPause` (1001).
Events `paused` / `unpaused`.

| While the vault is paused | Result |
| --- | --- |
| requests, cancellations, claims (`deposit`, `mint`, `redeem`, `withdraw`), `sync_deposit`, `sync_redeem` | `EnforcedPause` (1000); `max_*` return 0 |
| `propose_valuation`, `owner_propose_valuation`, `settle`, `close` | `EnforcedPause` (1000) |
| `expire_total_assets`, `set_operator`, the owner's settings, views | work |
| agUSD `transfer`, the Soroswap pool | work (the pool keeps trading at its own price) |
| `allocate` | fails (`release` 1000) |
| `dispatch` | refused (`VaultPaused` 6017) |
| `deallocate`, the other adapter operator calls (fills, bookings, `cancel_transit`), oracle pushes | work |
| owner: `set_engine`, `write_off_transit`, `hold_received`, `release_unbooked` | allowed only while paused (3009, 6012) |

The engine's pause stops `allocate` only. To also stop the off-chain roles, revoke the reporter and rotate the
operator (scenario 8).

**Back to normal.** `view $VAULT live_valuation` values, `unpause`, the next proposal is settled.

## 11. Migrating to new contracts (no upgrade path)

No contract can be upgraded, and the adapter's engine, oracle and feed, the engine's vault and the oracle's
`resolution` are fixed at construction. Changing any of them means new contracts.

**New adapter on the same vault and engine** (`scripts/migrate-fund-only.py`):

1. Owner deploys the adapter with the same config (`config` of the old one), `set_bridge`, and `set_transmitter`
   (the script omits it; without it `receive_redemption` fails with 6013).
2. Unwind the old adapter: units come back as USDC through CCTP (`receive_redemption` on the **old** adapter;
   the script's `settle_redemption` at the oracle price is testnet only), `cancel_transit` for USDC with the
   operator, curator `deallocate` of `available`. USDC burned but not yet subscribed must first be subscribed and
   redeemed, or written off.
3. Owner `remove_adapter --adapter <OLD>` (`AdapterNotEmpty` 5005 while it holds value or any USDC after the idle sweep, e.g. unbooked receipts: book or
   `release_unbooked` them first; idle dust is swept first).
4. Owner `register_adapter --adapter <NEW> --originator PARTNER --jurisdiction LU --cap_bps 10000`, caps
   (`set_originator_cap`, `set_jurisdiction_cap`), `set_reserve_floor`.
5. Curator `allocate`, operator `dispatch` (multiple of 10 stroops, `NotBridgeable` 6009).
6. Record the old address under `retired` in the deployment file.

**New system** (`scripts/redeploy-app.py`):

1. Deploy and wire vault, engine, oracle and adapter as `scripts/deploy-testnet.sh` does (with the production
   network, multisig owner and dedicated role accounts): `set_reporter`, `add_feed` (30 bps, 604800 s; oracle `resolution` 172800),
   adapter config (`max_age` 1209600, `max_slippage_bps` 100), `set_bridge`, `set_transmitter`, `set_engine`,
   `set_valuation_manager` (the keeper's caller key `agv-keeper`) and `set_settler` (the watchdog's `agv-settler`) on the vault,
   `register_adapter`, `set_reserve_floor`, `set_guardian` on vault, engine and oracle, and
   the oracle's `set_confirmer` (the guardian watchdog's address: without a confirmer no rise ever applies). The
   oracle guard and the vault limits start at their defaults (docs/NAV_PROTECTION.md); `set_guard` / `set_limits`
   only to change them.
2. Owner opens the feed: `force_price` at `convertToAssets(1e6)` × 10 (a reporter cannot open a feed, `NoAnchor`
   4008).
3. Owner seeds the vault with a first deposit that is never redeemed: `request_deposit`, then `propose_valuation
   --total_assets 0` (valuation manager), `settle --total_assets 0 --mode '"Deposit"' --redeem_picks '[]'` (settler), then
   `deposit` to claim. With no share out, 0 is the only valuation the vault accepts.
4. Create the agUSD/USDC pool for the new agUSD if one is used.
5. Wind down the old system: stop allocating, bring every unit home (step 2 above), process the queue, let
   holders redeem and redeposit (there is no on-chain share migration).
6. Close deposits on the old vault (queue vaults: `set_deposits_closed --closed true`, error 3012; asynchronous vault:
   `set_max_cap` to 0): exits, the queue and claims
   stay open. `redeploy-app.py` does this (it falls back to `pause` only on a Wasm without the call). Pause the
   old vault only once holders are out.
7. Point the keeper (`--deployment`) and the front end to the new file; keep the old addresses under `retired`.

**Closing** (wind-down on the same contracts, final): owner `initiate_closing`; no request nor allocation from then on.
Bring every unit home (step 2 above) until `view $VAULT liquid_assets` covers `live_valuation`. The valuation manager
proposes, the settler calls `close --total_assets <proposed>` (`InsufficientLiquidity` 3002 while anything is missing).
Every waiting request is settled by that call. Holders then `redeem` without a request. USDC that arrives later is shared
by the holders still there.

## Error codes

### Vault (`contracts/vault`, 3xxx)

| Code | Name | Meaning |
| --- | --- | --- |
| 3000 | InvalidAmount | an amount ≤ 0 in `release` or a request; a valuation that is negative or absurd |
| 3001 | EngineNotSet | `release` before `set_engine` |
| 3002 | InsufficientLiquidity | not enough liquid USDC: `settle` of redemptions, `sync_redeem`, `close`, `release` |
| 3003 | RedemptionsPending | `release` of USDC the redemption requests need |
| 3004 | RequestNotFound | cancelling without a request |
| 3006 | NoAssets | `sync_deposit`, or `settle` of the deposit side, while the share price is below 1% of par |
| 3007 | RenounceDisabled | `renounce_ownership` |
| 3009 | VaultNotPaused | `set_engine` replacing a wired engine while unpaused |
| 3013 | NotGuardian | `guardian_pause` from an address that is not the guardian |
| 3020 | OnlyOneRequest | the controller's request is frozen, or of the other kind (cherry-pick on or off) |
| 3021 | RequestNotCancelable | the request is claimable, or frozen under a pending proposal |
| 3022 | ExceedsClaimable | claiming more than `max_*` |
| 3023 | NotOperator | a request in someone else's name, or a claim to another receiver, without being the controller or its operator |
| 3024 | MaxCapReached | settled assets + waiting deposits above `max_cap` (0: deposits closed) |
| 3025 | BelowMinDeposit | the whole request, or the synchronous deposit, is under `min_deposit` |
| 3026 | ValuationFresh | proposing before `total_assets_expiration`: `expire_total_assets --caller <settler or owner>` first |
| 3027 | NoProposal | `settle` or `close` with nothing proposed |
| 3028 | WrongValuation | `settle` or `close` with another number than the proposed one |
| 3029 | NavGapExceeded | the valuation is more than `max_nav_gap_bps` from `live_valuation`, or is not 0 with no share out |
| 3030 | GuardrailsViolated | the share price would move too fast; `owner_propose_valuation` for a real move |
| 3031 | PicksNotSorted | picks not in strictly ascending address order |
| 3032 | InvalidPick | a pick of 0, above the frozen request, of a request not in the pool, or without a redeem side |
| 3033 | SyncNotAllowed | the sync mode does not allow this side |
| 3034 | ValuationExpired | synchronous operation past `total_assets_expiration` |
| 3035 | ProposalPending | synchronous operation while a proposal is pending |
| 3036 | BelowMinAssets | `sync_redeem` would pay less than `min_assets` |
| 3037 | AsyncOnly | sync mode or lifespan after `set_async_only` |
| 3038 | InvalidSetting | a setting outside its bounds |
| 3039 | ExitRateIncrease | `set_fee_rates` with a higher exit rate |
| 3040 | VaultNotOpen | requests, `settle`, `sync_*`, `release` once the vault is closing or closed |
| 3041 | VaultNotClosing | `close` without `initiate_closing` |
| 3042 | VaultClosed | proposing on a closed vault |
| 3043 | NotSettler | `expire_total_assets` by neither the settler nor the owner |
| 3045 | BelowMinRedeem | the whole redemption request is under `min_redeem` (1 agUSD) |
| 3044 | PreviewDisabled | `preview_deposit`, `preview_mint`, `preview_redeem`, `preview_withdraw` |

Codes 3005, 3008, 3010 to 3012 and 3014 to 3016 belonged to the redeem queue and are only raised by older vaults.

### Oracle (`contracts/oracle`, 4xxx)

| Code | Name | Meaning |
| --- | --- | --- |
| 4000 | UnknownFeed | feed not added |
| 4001 | NotReporter | `set_price` from an address not allowed |
| 4002 | InvalidPrice | price ≤ 0 |
| 4003 | StaleTimestamp | timestamp not after the last record |
| 4004 | FutureTimestamp | timestamp after the ledger time |
| 4005 | DeviationTooLarge | unused (a push past the bound halts instead) |
| 4006 | FeedExists | `add_feed` twice |
| 4007 | RenounceDisabled | `renounce_ownership` |
| 4008 | NoAnchor | reporter push on a feed with no price (owner opens it with `force_price`) |
| 4009 | FeedIsHalted | reporter push on a halted feed |
| 4010 | InvalidResolution | constructor with `resolution` 0 |
| 4011 | InvalidUnlock | `unlock_secs` above 30 days |
| 4012 | TooManyFeeds | more than 16 feeds |
| 4013 | NotGuardian | `halt` from an address that is not the guardian |
| 4014 | NotHalted | `restore_price` on a feed that is not halted |
| 4015 | StaleSource | reporter source timestamp older than the feed's `max_source_age` (1 h); also `confirm_price` of a rise proposed that long ago |
| 4016 | TooSoon | reporter push less than `min_interval` (5 min) after the last |
| 4017 | NotConfirmer | `confirm_price` from an address that is not the confirmer |
| 4018 | NothingToConfirm | `confirm_price` with a price that is neither the pending rise nor the current price under an entry floor |
| 4019 | InvalidGuard | `set_guard` above its ceilings, or `max_source_age` 0 |

A reporter rise is not an error: it waits in `pending_price` until the confirmer (the guardian watchdog) confirms it
against the fund's NAV; the keeper logs `proposed`, the watchdog `confirm: rise ... confirmed`.

### Allocation engine (`contracts/allocation-engine`, 5xxx)

| Code | Name | Meaning |
| --- | --- | --- |
| 5000 | InvalidAmount | `allocate` / `deallocate` amount ≤ 0 |
| 5001 | UnknownAdapter | adapter not registered |
| 5002 | AdapterExists | `register_adapter` twice |
| 5003 | TooManyAdapters | more than 10 |
| 5004 | AssetMismatch | adapter asset is not the vault asset |
| 5005 | AdapterNotEmpty | `remove_adapter` while it holds value, or USDC after the idle sweep (unbooked) |
| 5006 | InvalidBps | a bps setting above 10,000 |
| 5007 | ReserveFloorBreached | `allocate` would leave free liquidity under the floor |
| 5008 | AdapterCapExceeded | adapter above its cap after the move |
| 5009 | OriginatorCapExceeded | originator above its cap after the move |
| 5010 | JurisdictionCapExceeded | jurisdiction above its cap after the move |
| 5011 | RenounceDisabled | `renounce_ownership` |

### Private credit adapter (`adapters/private-credit`, 6xxx)

| Code | Name | Meaning |
| --- | --- | --- |
| 6000 | InvalidAmount | amount or units ≤ 0 |
| 6001 | InsufficientIdle | `dispatch` / engine `withdraw` above idle USDC |
| 6002 | ExceedsInTransit | `cancel_transit`, `confirm_subscription`, `write_off_transit` above `in_transit` |
| 6003 | ExceedsUnits | redemption of more units than booked |
| 6004 | StalePrice | price older than `max_age` |
| 6005 | NoPrice | feed halted, missing or unknown |
| 6006 | SlippageTooHigh | fill outside `max_slippage_bps` of the raw oracle value |
| 6007 | Overflow | valuation overflow |
| 6008 | InvalidConfig | `max_age` 0, slippage > 500, loss budget > 100, bridge fee > 0, finality not 1000/2000, zero recipient |
| 6009 | NotBridgeable | bridged `dispatch` not a multiple of 10 stroops |
| 6010 | QueueWaiting | `dispatch` would take USDC the queue needs |
| 6011 | RenounceDisabled | `renounce_ownership` |
| 6012 | VaultNotPaused | `write_off_transit` / `hold_received` with the vault unpaused |
| 6013 | NoTransmitter | `receive_redemption` without `set_transmitter` |
| 6014 | NothingReceived | the CCTP message minted nothing to the adapter |
| 6015 | ExceedsUnbooked | `book_received` above `unbooked`, `hold_received` above idle |
| 6016 | LossBudgetExceeded | fill would take the fill loss of this window and the previous one past `loss_budget_bps` of value |
| 6017 | VaultPaused | `dispatch` while the vault is paused |
| 6018 | OrderBooked | `confirm_subscription` for a fund order already booked (a retried booking; check `order_booked --order <hash>`) |

### OpenZeppelin Stellar Contracts 0.8

| Code | Name | Meaning |
| --- | --- | --- |
| 400 | VaultAssetAddressNotSet | vault asset not set |
| 401 | VaultAssetAddressAlreadySet | asset set twice |
| 402 | VaultVirtualDecimalsOffsetAlreadySet | offset set twice |
| 403 | VaultInvalidAssetsAmount | assets ≤ 0 (deposit, withdraw) or < 0 (conversions) |
| 404 | VaultInvalidSharesAmount | shares ≤ 0 (mint, redeem) or < 0 (conversions) |
| 405 | VaultExceededMaxDeposit | above `max_deposit` (not raised by Agama's override, see 3006 / 1000) |
| 406 | VaultExceededMaxMint | above `max_mint` (same) |
| 407 | VaultExceededMaxWithdraw | above free liquidity or the balance, or paused |
| 408 | VaultExceededMaxRedeem | same, for shares |
| 409 | VaultMaxDecimalsOffsetExceeded | offset too large |
| 410 | MathOverflow | conversion overflow |
| 411 | VaultZeroShares | deposit that mints 0 shares |
| 412 | VaultZeroAssets | redeem that pays 0 assets |
| 100–114 | FungibleTokenError | agUSD token: 100 InsufficientBalance, 101 InsufficientAllowance, 102 InvalidLiveUntilLedger, 103 LessThanZero, 104 MathOverflow |
| 1000 | EnforcedPause | call refused while paused; `pause` while paused |
| 1001 | ExpectedPause | `unpause` while not paused |
| 2100 | OwnerNotSet | no owner |
| 2101 | TransferInProgress | ownership transfer already pending |
| 2102 | OwnerAlreadySet | owner set twice |
| 2200 | NoPendingTransfer | `accept_ownership` / cancel with nothing pending |
| 2201 | InvalidLiveUntilLedger | transfer expiry in the past or beyond the max TTL |
| 2202 | InvalidPendingAccount | cancel names another pending account |
| 2203 | TransferExpired | `accept_ownership` after `live_until_ledger` |

A missing owner, curator, operator, reporter or engine signature is `Error(Auth, InvalidAction)`, not a contract
code.
