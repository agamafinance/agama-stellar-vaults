# Governance and emergency stops (Stellar)

Who can change what on the Stellar contracts, who can stop them, and how a stop is undone. The Ethereum side (the
treasury Safe and the bot's Zodiac Roles policy) is in [TREASURY.md](TREASURY.md).

## Owner: a native multisig account

Every contract (vault, engine, oracle, both adapters) is owned by one classic Stellar account whose master key is
disabled and whose low, medium and high thresholds need 2 of its 3 signers. Soroban checks the owner's
`require_auth` against the transaction's signatures when the owner is the transaction source, so an owner call is a
transaction built for that account, then signed by two signers.

```sh
# once: three signers of weight 1, every threshold 2, master key weight 0
python3 scripts/stellar_ms.py setup --account agv-owner --signers agv-ms1,agv-ms2,agv-ms3 --threshold 2
# an owner call, signed by any two of them
python3 scripts/stellar_ms.py invoke --account agv-owner --sign agv-ms1,agv-ms2 --id $ENGINE -- \
  set_adapter_cap --adapter $ETHERFUSE --cap_bps 2000
```

On mainnet the signers are three hardware wallets held by three people since 2026-12-26 ([MAINNET.md](MAINNET.md)): `invoke
--build-only` then prints the simulated, unsigned XDR, each signer
signs it (`stellar tx sign --sign-with-ledger`, or Stellar Lab) and one of them sends it.

`scripts/change_signers.py` replaces the signers without touching the accounts or the contracts: the old signers add the
new ones, then two of the new ones remove the old. A device that cannot sign shows before the old keys go. Rehearsed on
testnet on 2026-12-26 with new software keys: one signature refused, two accepted, the old keys refused afterwards.

`scripts/redeploy-app.py` deploys with a plain key, wires everything, then hands every contract to the multisig in
two steps: the deployer calls `transfer_ownership`, the multisig calls `accept_ownership`. The deployer keeps no
role. Retired contracts are handed over the same way (`scripts/handover_retired.py`): an old vault keeps its
holders' USDC until they exit, so it must not stay under one hot key.

## Guardian: can stop, cannot resume

A hot key held by monitoring: the guardian watchdog, a machine separate from the keeper (see Reconciliation). Set
by the owner on three contracts:

| Contract | Guardian call | Effect | Undone by (owner only) |
| --- | --- | --- | --- |
| oracle | `halt(guardian, asset)` | the feed returns no price: the vault cannot value the adapter: no valuation is proposed or settled; claims still pay | `force_price` |
| engine | `guardian_pause(guardian)` | `allocate` stops; `deallocate` keeps working, so capital can always come back | `unpause` |
| vault | `guardian_pause(guardian)` | requests, cancellations, claims, proposals, settlements and synchronous operations stop; agUSD transfers work | `unpause` |

All three are idempotent, so a repeated alarm never fails. A leaked guardian key can stop the system, never move or
price anything. `set_guardian(None)` removes it: if the guardian key itself is suspect, remove it first, then
`unpause`, or it pauses again right after. The guardian does not stop the operator's booking calls
(`confirm_subscription`, `receive_redemption`, `book_received`); every fill stays within the slippage band and the
loss budget, and bad units are removed with `write_off_units` (below).

## The vault's settings

Roles, each set by the owner with an event:

| Role | Key | Can | Cannot |
| --- | --- | --- | --- |
| valuation manager (`set_valuation_manager`) | `agv-keeper`, keeper machine | propose a valuation within `max_nav_gap_bps` of the live one and inside the guardrails; this freezes the requests | settle |
| settler (`set_settler`) | testnet: `agv-settler`, watchdog machine; mainnet: its own key on its own server since 2026-12-26, a 2-of-3 account before | settle the proposed number, choose the redemptions paid, expire a fresh valuation, close a closing vault | propose, or settle another number |
| fee receiver (`set_fee_receiver`) | the owner multisig | hold the fee shares | |

On mainnet, while the partner is not in production, two servers settle with one key each (`scripts/auto.py`,
[MAINNET.md](MAINNET.md)). The vault also accepts a 2-of-3 account as settler: the watchdog then verifies and prepares each
settlement and two people sign it (`scripts/settle_ms.py`, docs/RUNBOOK.md section 6), as the first mainnet ones were.
On testnet the watchdog holds the key and settles alone.

The proposing and the checking stay on two machines. The owner can take either role at any time by naming its own address. To settle a
real loss beyond the guardrails the owner calls `owner_propose_valuation`; the settler still settles it. The cross-check
applies to the owner too: `force_price` first when the oracle does not show the loss.

| Setting | Deployed | Bounds |
| --- | --- | --- |
| `set_sync_mode` | `None`: requests only | reversible until `set_async_only`, which is final |
| `set_total_assets_lifespan` | 0 | at most 15 days; no proposal while the valuation is fresh |
| `set_guardrails`, `set_guardrails_active` | +100% / −50% a year, active | basis points a year since the last settlement |
| `set_max_nav_gap_bps` | 50 | 10000 = no cross-check |
| `set_redeem_cherry_pick` | on | |
| `set_max_cap` | none on testnet; **5,000 USDC on mainnet**, 0 until 2026-12-26 | 0 closes deposits, exits stay open |
| `set_min_deposit`, `set_min_redeem` | 1 USDC, 1 agUSD | not negative; a high `min_redeem` keeps small holders out of redemptions |
| `set_fee_rates` | every rate 0 | management 5% a year, performance 30%, entry 2%, exit 2%, haircut 2% |

**The exit rate can only decrease after deployment.** It is set by the constructor (`FEE_EXIT_BPS` in
`scripts/deploy-testnet.sh`). Deployed at 0, as the scripts do by default, the vault can never charge an exit fee. The
other four rates can go up later, within their caps.

`initiate_closing` cannot be undone: no request is accepted afterwards, and the vault waits for `close`.

## Repairs (owner, vault paused)

| What went wrong | Repair |
| --- | --- |
| units booked that the Safe does not hold (stolen operator key, reconciliation gap) | adapter `write_off_units(units)` |
| USDC dispatched that will never be invested | adapter `write_off_transit(amount)` |
| a stolen reporter key pushed the price down | guardian `halt`, then oracle `restore_price(asset, price, ts)`: the price applies at once (a `force_price` rise would be released over 7 days) |
| a move past the bound halted the feed | oracle `force_price` (falls at once, rises released over 7 days) |

## Split between adapters

The engine caps each adapter at a share of total assets (`cap_bps`). Deployed: the private-credit adapter at 100%,
the Etherfuse Stablebond adapter at 0% on testnet and 15% on mainnet, reserve floor 0. Only the owner changes a cap:

```sh
python3 scripts/stellar_ms.py invoke --account agv-owner --sign agv-ms1,agv-ms2 --id $ENGINE -- \
  set_adapter_cap --adapter $ETHERFUSE --cap_bps 2000     # 80/20
```

Lowering a cap blocks new money; what the adapter holds still comes back (`deallocate`). Before raising the
Etherfuse cap the owner opens its bond feed (`force_price`): an empty adapter needs no price, a funded one does.

**The Etherfuse cap is 15% on mainnet since 2026-12-26, 0% on testnet.** The adapter has the private-credit protections (loss budget on every fill,
no dispatch while paused or of what redemption requests need, `recognise_bonds` only while paused), its own operator key on testnet (on
mainnet it shares the private-credit operator) and a 300 bps bound on its bond feed (priced in USD, moved by the peso). Its operator custody is capped too:
`set_max_transit`, 0 by default. Its price is trusted (no confirmer, docs/NAV_PROTECTION.md): the keeper relays
Etherfuse's own price (`bond_relay`) once the feed is open, bounded and refused when stale; a stale bond price stops
the whole vault once the adapter holds bonds. The multisig opened it on mainnet that way: `force_price` on the bond feed,
`set_max_transit`, then `set_adapter_cap` ([MAINNET.md](MAINNET.md), "First allocation"). There the price is pushed once a
day or at a 0.5% move (`scripts/bond_price.py`).

## Price bound

The fund share's NAV steps once a week by roughly APY/52 (8 to 12% a year: 15 to 23 bps). The oracle checks every
push against the price at the start of the current window and of the previous one; a push past `max_deviation_bps`
of either halts the feed. Deployed: two-day windows (`resolution` 172800, fixed at construction) and 30 bps.

| Windows, bound | Honest weekly steps | A stolen reporter key, in a week |
| --- | --- | --- |
| 1 day, 50 bps (before) | pass | ~2.0% |
| 2 days, 30 bps (deployed) | pass up to ~15% a year, even two steps 5 days apart | ~0.6% |
| 7 days, 30 bps | halt every other week (two steps against the previous window = ~46 bps) | 0.3% |

Rises are also released into the share price over 7 days (`unlock_secs`), falls at once.

## Reconciliation: Safe against adapter

Each keeper round reads the Safe's fund shares on Ethereum (same RPC quorum, pinned block as the price relay) and the
adapter's `units`, less a redemption in flight (sold on Ethereum, not yet received on Stellar, from the cycle state).
If the adapter claims more than 2% above what the Safe holds for two rounds in a row, the keeper alerts. The watchdog
makes the same check and freezes when the gap lasts. A surplus on the Safe only warns: the adapter then undervalues and
nobody gains.

The guardian key does not live on the keeper machine. A separate Fly app, `agama-guardian-testnet` (London; the
keeper is in Frankfurt), holds that key and the testnet settler's and runs
[`deploy/fly/watch.sh`](../deploy/fly/watch.sh) every 5 minutes: the same reconciliation, freezing after 24 breaching
rounds (2 h), and a liveness check: the keeper pushes the fund share price again at least every 2 h, so a price
older than 3 h raises "the keeper looks down". Every 5 minutes it also compares the Stellar price with the fund's
NAV read on Ethereum through its own providers (`WATCH_RPCS`): the keeper relays the NAV within 1 bp and only
smooths rises below it, so a Stellar price above the NAV (a forged rise, or a fall not relayed) freezes after
45 minutes, and a gap of 50 bps either way freezes at once; a price 25 bps below for 45 minutes alerts. The same key
is the oracle's **confirmer** (docs/NAV_PROTECTION.md): a rise the reporter proposes applies only when the watchdog
confirms it within 2 bps of the NAV it reads. The reporter key alone cannot raise the price; a stopped watchdog also
settles nothing, so no request is served at an old price. The keeper itself still reconciles every round and alerts on a gap
(above 0.2% a notice, above 2% a breach), without the power to freeze. A compromised keeper machine can no longer
both cause a gap and suppress the freeze.

```sh
# the watchdog round, by hand
python3 scripts/keeper.py --deployment deployments/testnet-app.json --once --watch --caller agv-guardian \
  --guardian agv-guardian --cycle-state /nonexistent --recon-rounds 24 --silent-after 10800
```

Both machines ping healthchecks.io after every round (`HEALTHCHECK_URL`, checks `agama-keeper-testnet` and
`agama-guardian-testnet`, period 15 min, grace 30 min): if either machine dies, an email goes out within 45 minutes.

## After a Stellar redeploy

A new adapter has a new contract id. The bot's Roles policy only burns USDC to the adapter it names, so two Safe
owners re-point it ([`SetBurnTarget.s.sol`](../evm/script/SetBurnTarget.s.sol), the call is
`TreasuryPolicy.burnScopeCall`). Until then, redemptions stop at the burn with "refused by the Roles policy
(parameter not allowed)". `redeploy-app.py` writes the new id to `treasury.adapter32`; set
`SepoliaAddresses.ADAPTER` to it first, the script refuses any other. To change the rest of the policy (caps,
allowances, slippage), the owners re-apply it whole with [`UpdatePolicy.s.sol`](../evm/script/UpdatePolicy.s.sol).

The order that worked on 2026-12-18 (redeploy for the fourteenth-pass fixes and Etherfuse parity):

1. Stop the Fly keeper (`fly machine stop`: it finishes its step) and check `/data/cycle-state.json` has no open leg.
2. Wind down the old adapter before the burn target moves: `partner_cycle.py --redeem-all` (Safe sells every share,
   burns the USDC to the **old** adapter), then a keeper round **with `--curator` only**: with `--operator` the
   sweep sends the returned USDC straight back to the fund. Curator `deallocate` what the adapter holds idle.
3. `redeploy-app.py`: new contracts, feed, seed, pool, multisig ownership, old vault deposits closed (by the
   multisig when it owns the old vault; exits stay open).
4. `SepoliaAddresses.ADAPTER` = `treasury.adapter32`, two owners run `SetBurnTarget.s.sol`; check ExecutionSuccess.
5. Sync the app's copy of the deployment file, redeploy both Fly apps, start the keeper, watch its first round.

## Testnet drill, 2026-12-18

On the redeployed testnet system (owner `GDCN4IDO…M6SM`, guardian `GBMQNIWI…UDPQ`):

1. Deposit leg through the GitHub keeper: 800 USDC to the Safe, 799.198449 units booked; reconciliation Safe =
   adapter = 799.198449.
2. The keeper, pointed at an Ethereum address holding no shares, alerted on round 1 and froze on round 2: feed
   halted, engine and vault paused, a deposit refused with `EnforcedPause` (1000).
3. The guardian's `unpause` needs the owner; one multisig signature is refused by the network (`TxBadAuth`); two
   signatures re-priced the feed at the partner's NAV and unpaused the engine and the vault.
4. The multisig moved Etherfuse to 20% and back to 0%; the curator alone cannot.
5. Exit leg: 300 agUSD queued, the burn to the new adapter refused by Roles until two Safe owners re-pointed it
   (`0x9b05b3b8…3860`), then 300.598517 units sold, burned, received, queue paid, 299.9720689 USDC claimed. The
   reconciliation counted the units in flight and stayed clean.
