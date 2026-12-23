# The partner verification (2026-11-23)

What we checked: does the partner source gist shared on 2026-11-13 (snapshot `0788b794`) match (a) the
interfaces Agama already integrated against in `agama-vault/ethereum`, and (b) what is deployed on-chain?
All checks were read-only: JSON-RPC calls with `cast`, bytecode dispatcher scans, and the existing Foundry fork suite.

## 1. Gist vs the interfaces Agama vendored

| Contract | Vendored signatures | Missing from gist | Changed | Only in gist (not vendored) |
| --- | --- | --- | --- | --- |
| MatchingEngine | 28 | 0 | 0 | `MAX_STATIC_FEE`, `MAX_SPREAD_FEE`, `feesCollected`, `TIMELOCKED_ROLE`, `EMERGENCY_ROLE` |
| MasterVault (fund share) | 50 | 0 | 0 | MMF request queue (`requestDeposit/Redeem`, `process*`, `depositRequests`…), role constants |
| Oracle | 18 | 0 | 0 | role constants |
| Partner KYC | 14 | 0 | 0 | role constants |

- The `Order`, `SignedOrder`, `MatchingOrder` and `ERC3009Data` structs and the `EngineState`, `OrderType` and
  `OrderStatus` enums are identical. `ORDER_TYPEHASH` is the same string.
- Every vendored event and error exists in the gist, or is a standard OpenZeppelin ERC20, ERC4626, ERC2612 or
  ERC721 event or error.
- **Verdict:** the gist is a superset of what we integrated against. No signature we call changed.

## 2. What is deployed where

| Deployment | Address book | State |
| --- | --- | --- |
| Polygon staging | `PolygonStaging.sol` (MV `0x499d…FdBa`, ME `0x7C7A…533f`, Oracle `0x2Ec2…0824`) | live; same proxies and implementations on Ethereum mainnet (staging) |
| **Ethereum Sepolia staging** (new, deployed 2026-11-17, after the gist) | Registry `0x13a79b893910CA43C3C1Dc9F3A7C788faeD0CBAA` | live, details below |
| Same `PolygonStaging` addresses on Sepolia | — | **not** the partner's staging: uninitialized contracts (owner 0) or no code. Do not use them. |

Sepolia, resolved through `Registry.getContractAddress(n)`:

| Role | Address |
| --- | --- |
| Master Vault `fund-share staging token` (6 dp) | `0x1EF979B3b1fFA92b86Ea10125a70462C4380eDab` |
| Asset: "Staging Agora USD" `AUSD` (6 dp) | `0xa0C87008bf34DcB0b0d03e12C6Fe29DDEaa5A728` |
| Matching Engine | `0xB767440b282667aFc54F2dB00D18003Da8ab2012` |
| Oracle | `0xba503703F84d9f55402e3F83Cd814288032d17B0` |
| KYC | `0x8Dc74A57d63Ab702F532518Cd4033Dbcee52D639` |
| Master Vault registry | `0x79e64B750C5838115D1d54393A82A849b3560236` |
| Treasury | `0x9e621E4c1c34d95a2354F7077cF9417c52c2Dc3e` |

Sepolia state when we read it: totalAssets = totalSupply = 1e6 (a 1 AUSD seed); `convertToAssets(1e6)` = 1e6;
cap = 5e12; ratio = 8000; engine in `PRE_WINDOW`; fees are 10 bps static and 10% spread;
`WEEK_DURATION` = 300 s; one NAV log, with NAV 0 and `getNonStaleLatestFundNav` reverting `ErrStaleData`.

### Deployed bytecode vs the gist

We checked whether each gist function selector appears in each implementation's dispatcher. UUPS helpers were
excluded: these are transparent proxies.

| Implementation | Gist selectors present | Extra selectors | Polygon vs Sepolia bytecode |
| --- | --- | --- | --- |
| MatchingEngine | 44/44 | none | identical (metadata excluded) |
| Partner KYC | 30/30 | none | identical |
| MasterVault | 88/88 | none | **different** |
| Oracle | 25/25 | Polygon: `0x15a0f1a3` (unnamed); Sepolia: none | **different** |

- The extra Oracle selector on Polygon is almost certainly the testing-only week-duration setter that the gist
  README says was removed. Sepolia doesn't have it, so the **Sepolia Oracle matches the gist snapshot**.
  Polygon staging is the older version.
- Sepolia still runs with `WEEK_DURATION` = 300 s, while the gist's `initialize` hard-codes 7 days. So the
  staging build differs from the gist on this constant, and production should use 7 days.
- The MasterVault differs between Polygon and Sepolia, but no function was added or removed. The change is
  internal, consistent with the "finalization guards" the README mentions.
- The MatchingEngine is byte-identical on both chains. We can't tell from selectors alone whether the newer
  strategic-role restriction (`setEngineState` being `onlyStrategic`) is present.

### Fork tests

`forge test --match-path test/Partner.t.sol` in `agama-vault/ethereum` passed **35/35** against the pinned Polygon
staging fork (cached state). It covers BID and ASK entry and exit, cancellation, the staleness rule, valuation and
the denied cases. The suite has not been ported to the Sepolia addresses yet.

## 3. Impact on the Stellar private-credit adapter

| Topic | What the partner does | What our adapter assumes | Action |
| --- | --- | --- | --- |
| Asset | Master Vault asset is **AUSD** (6 dp), not USDC | USDC on Stellar (7 dp) | the operator must swap USDC↔AUSD on Ethereum; the swap cost falls inside `max_slippage_bps` and the peg is a risk to document |
| Share decimals | fund share has 6 dp | `unit_decimals: 6` | matches |
| What the `FSHARE` feed must carry | The partner's oracle publishes the **fund admin NAV** (assets held by the fund admin), not a per-share price | the price of one fund share in base units | the reporter must relay `MasterVault.convertToAssets(1e6)` (= (idle + fund NAV) / supply), not `getLatestFundNav` |
| Staleness | `getNonStaleLatestFundNav` reverts once current week − NAV week > 1, so data is good for up to about 2 periods | `max_age` = 14 days | matches production (7-day periods); on staging a period is 300 s |
| Entry and exit | no direct ERC-4626 entry or exit: a BID order (pay AUSD) or ASK order (sell fund share) is posted in `PRE_WINDOW`, then the partner operator settles with `matchOrders` in `SETTLING`; prices are bps of NAV (10000 = NAV) | `dispatch` → `confirm_subscription` / `settle_redemption` | the adapter's three steps fit; settlement is asynchronous and periodic |
| Fees | 10 bps static fee on the seller side; 10% spread fee (cap at `MAX_SPREAD_FEE`) | `max_slippage_bps` = 100 | answered (§4): both apply to secondary (BLP) trades only; primary entry and exit at the NAV in the weekly settlement pay no fee |
| KYC | orders need a KYC'd payer and receiver (the partner's KYC contract) | the operator account | The partner must KYC the Agama operator / Safe on Sepolia |

## 4. The partner's answers (2026-12-11)

| # | Topic | The partner's answer | Consequence for Agama |
| --- | --- | --- | --- |
| 1, 2 | USDC ↔ AUSD | Through the AUSD/USDC Uniswap V3 pool, about 2.5 bps per swap each way. Agora is building 1:1 conversion with intents, aimed at users. Bids are in the instrument's asset (AUSD), not USDC. | Every fill loses the swap and ERC-4626 rounding: the loss budget must not be 0 (F-H in `SECURITY.md`); back to 10 bps. |
| 3, 8 | Operator access | The partner would redeploy a dedicated set (their maintained one has timelocks) and give Agama operator access on the matching engine, funding vault and oracle. | Accept on testnet to run the full cycle ourselves. On mainnet Agama must not publish the NAV its own vault is priced on. |
| 4 | KYC | Asks which Safe to whitelist. | Give the KYC'd Ethereum address; no Agama Safe was deployed on Sepolia yet (done on 2026-12-18, [TREASURY.md](TREASURY.md)). |
| 5 | Settlement | NAV updated on Thursday; bids (on- and off-chain) gathered, a match list computed (oldest first) and executed Thursday or Friday, monitored by hand. Orders posted during the NAV update wait for the next cycle. A match against a BLP can settle outside the window (~15 min target). | Fits the asynchronous adapter; the keeper's hourly cadence is ample. Entry and exit take up to a week, more if posted during the update. |
| 6, 7 | Exit liquidity | Depends on bids, monthly inflows, MMF liquidity and redeemable deal tranches. FIFO; a bid keeps its place while valid; with more exits than inflows, requests wait and fill as money comes back. Asks below the NAV let BLPs buy sooner. | No guaranteed exit delay; with a 0% reserve the vault's queue waits on the partner. Say so in the app. |
| 9 | NAV period | 7 days in production (5 min on staging); stale after twice the period, 14 days. | Matches the keeper's `NAV_MAX_AGE` (14 days). |
| 10 | Price | `convertToAssets` == `previewRedeem`, which the matching engine uses. | Confirms the reporter relays the right value. |
| 11 | Fees | BLP secondary trades pay fees; matches in the weekly settlement and subscriptions or redemptions at the NAV pay none. | Fill cost = pool + rounding only. |
| 12 | Mainnet date | None yet. | — |
| 13 | — | "given here": content not received. | Ask again. |
| 14 | Freezes | Blacklisting on a government request or a hack; emergency mode pauses almost everything, positions unchanged, resumes after. An order posted and not honoured may cost the KYC. | Post orders funded; a frozen partner means an ageing price and a frozen vault past `max_age`. |

## 5. The partner's audits

OpenZeppelin (2026-08-03 to 08-27, commit `d404cf1`, fixes merged at `d5b2750`): 17 issues, 0 critical,
0 high, 10 medium (9 resolved), 5 low (1 resolved). yAudit (2026-09-01 to 09-11, commit `d5b2750`): 0 critical,
0 high, 6 medium, 8 low, 5 informational. Findings that matter for Agama:

| Finding | Status | For Agama |
| --- | --- | --- |
| yAudit 2.6.2: a partial fill rounding to 0 shares consumed the bid (donation attack) | fixed (rejects zero amounts); payment not recomputed after non-zero rounding | a few raw units lost per fill: part of why the loss budget is not 0 |
| yAudit 2.7.7: a compromised operator drains a FundingVault through ±10% spread round trips | open, mitigated by multisig on `SETTLING` and monitoring | fund share NAV risk; STRIDE residual risk 8 |
| OpenZeppelin M-05, yAudit 2.7.5: blacklist and KYC not enforced on shares the engine custodies; shares transferable to non-KYC | acknowledged, off-chain | a blacklisted Safe is frozen; STRIDE residual risk 8 |
| OpenZeppelin L-03: posted orders survive signer revocation and cannot be cancelled in `SETTLING` | acknowledged | RUNBOOK key-compromise row for the Ethereum operator |
| yAudit 2.7.8, OpenZeppelin M-01: MMF swaps may lose up to 2 bps; rounding underflows | M-01 fixed; 2.7.8 won't fix (bookbuild only) | small NAV dips possible; falls apply at once in our oracle |
| OpenZeppelin M-04, L-02: funding movements re-priced on read | fixed | none left |
| yAudit 2.6.3: deal-vault principal sold before the NAV reset | operational (matching suspended) | none directly (MasterVault NAV comes from the fund admin) |
| OpenZeppelin L-04, yAudit 2.7.3: public `swap` on the Agora helper | residual swept after each swap; access unchanged | never send tokens to the helper |

## 6. Dedicated testnet set and mainnet pool (2026-12-17)

The partner redeployed a dedicated set on Sepolia for Agama (§4, answers 3 and 8). Read on-chain before use:

| Role | Address | State read |
| --- | --- | --- |
| Master Vault (fund share staging, 6 dp) | `0x4a46Fb6B731cACc4bBBc383fD5c052254B1b8E60` | asset = mock AUSD; seeded 250,001 AUSD, `convertToAssets(1e6)` = 1e6 |
| Matching Engine | `0xe669F9FC5BAa8ba9B29fabf904109C6B9EF18fbd` | Agama account holds OPERATOR and STRATEGIC, is whitelisted; AUSD accepted; fees 10 bps static, 10% spread |
| Oracle | `0x7FE3116e0e76C16133FF0851B921F29859618BF8` | Agama account holds OPERATOR; `WEEK_DURATION` = 300 s |
| KYC | `0x5749E04275DD9328B8D8B176185eC59Cbd2D8084` | Agama account holds 1 credential; `Registry.isKYC` = 1 |
| Registry | `0x258535Ab8126CAf05044b60C76745b2229fC0667` | not paused, no emergency |
| Funding Vault | `0xA2C52DB31d08736dD5a8eD25964a20082d5BB003` | |
| Mock AUSD (6 dp, mint open) | `0xB3679dfE5e7F096A9822d2a460E8Fc3D14e4080E` | the partner's own mock, Agama may mint any amount |
| Deal vaults (active, open, bookbuild) | `0x1a6131b7…8060`, `0x176aC6ac…A731`, `0x8899c42F…4052` | not used by the adapter |
| Owner | `0xf6d3C9Ed2115A5197F96f6189F6D63B51022Fe16` | the partner |

The deployments now point `partner` at this set (`dedicatedSet: true`), and `scripts/partner_cycle.py` runs the
subscription leg on it (RUNBOOK, sweep). First live cycle, 2026-12-17: 830.289557 AUSD BID, `matchOrders`
`0x635771df…05c6`, 830.289557 shares, `confirm_subscription` booked them; `in_transit` back to 0, share price
1.0000000. A second cycle after the app e2e (93/93) booked 50.0051 more: 880.294657 units = vault `total_assets`.

Return leg, same day: ASK of 100 shares at NAV, `matchOrders(none, ask)` `0x2e4b33e7…1d36`, 100 AUSD back; then
100 USDC burned on Sepolia with `depositForBurn` to domain 27, the adapter as `mintRecipient` and `destinationCaller`
(`0x9b79f0fa…95c8`, standard finality, ~25 min to attestation), and `receive_redemption --units 100000000` on
Stellar (`671ffaf4…4c1d`): 1,000,000,000 stroops minted to the adapter, `booked: true`, units 880.294657 →
780.294657, `total_assets` unchanged at 880.294657. The ASK and the burn were run by hand; only the subscription
leg is scheduled.

**Sepolia USDC / mock AUSD pool**, created by Agama to run the swap the mainnet path needs:
`0x701070BFc2e2373608F8f3052beD002D3F285674` (Uniswap V3, fee 100, price 1:1 at creation, 20,000 USDC + 20,000 AUSD
in ticks −50..50). First automated round trip, 2026-12-17: a 300 USDC deposit went out, 400 USDC swapped for
399.940030 AUSD (`0x221ef460…b72f`) and booked as 399.940030 units; a full exit of 667.391231 agUSD made the cycle sell
669.359393 units (`0x13a6f556…be63`), swap them to 669.303369 USDC (`0x7823cc6a…d89c`), burn them fast to the
adapter (`0xdfc44868…9b84`, attested in ~40 s), `receive_redemption`; the keeper deallocated 667.29 USDC, paid the
queue, and the holder claimed 667.2877972 USDC. Cost of the round trip: ~0.18 USDC (two swaps and the CCTP fast fee),
1.5 bps of the vault, inside the loss budget.

Second round trip, same day, run entirely by the `keeper` GitHub workflow (`workflow_dispatch`, `dry_run=false`), nothing
by hand on Ethereum. After the app e2e (93/93), a 200 USDC deposit: one run (50101091111) swept and dispatched it, relayed
the burn on Sepolia (`0xf91ebdab…3daf`), swapped 251.005083 USDC (with the e2e's 50.005 in transit) for 250.966702 AUSD
(`0x545e3f7f…5ae2`), matched the BID (`0xfeb9d375…0907`) and booked 250.716497 units. Then a full exit of 606.8156692
agUSD: one run (50102056532) sold 607.899171 units for 608.505828 AUSD (`0x0aa85d44…cf9e`), swapped them to 608.450018
USDC (`0xc2b5bf4d…eda3`), burned them fast to the adapter (`0xcf09619e…fc01`, attested in ~40 s), `receive_redemption`,
and its second keeper pass deallocated 606.62 USDC and paid the queue; the holder claimed 606.6223027 USDC (preview
606.6851344). After it, the Master Vault shares of Agama's account (250,509.125567) = the 250,000 seed + the adapter's
509.125567 units. The weekly loss budget is 10 bps of the position: with ~509 USDC left in the fund, 72% of this
week's 0.51 USDC was used, so another round trip above ~1,000 USDC this week would revert `LossBudgetExceeded` until
the window resets (testnet only; the owner can raise `loss_budget_bps` up to 1%).

**Mainnet AUSD/USDC pool** given by the partner: `0xbAFeAd7c60Ea473758ED6c6021505E8BBd7e8E5d`. On-chain it is a
Uniswap V3 pool (factory `0x1F98431c…F984`) of AUSD `0x00000000eFE302BEAA2b3e6e1b18d08D69a9012a` / USDC, `fee()` =
**100, i.e. 0.01%** (the partner wrote 0.1%), tick −3 (AUSD ≈ 0.9997 USDC). The loss budget assumed ~2.5 bps per
swap each way; at 1 bp of fee plus price impact it holds.

## Open points

- Ask the partner for their official Sepolia address book (the one above was reconstructed from the Registry) and which
  source commit Sepolia runs.
- Port the fork suite to the Sepolia deployment (the Agama Safe is KYC'd there since 2026-12-18).
- Confirm that the production `WEEK_DURATION` is 7 days and that the strategic-role restriction is live.
