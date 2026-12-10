# Agama Stellar Vaults — STRIDE Threat Model

Scope: the Soroban contracts in `agamafinance/agama-stellar-vaults` (vault, allocation engine, oracle,
private-credit adapter, Etherfuse adapter, shared interfaces), about 1,900 lines of functional Rust.
Version: branch `feat/tenka-cctp`, December 2026. Network: Stellar testnet (live), mainnet not yet deployed.

## 1. What are we working on?

Agama issues **agUSD**, a SEP-56 tokenized vault share on Stellar backed by USDC. Deposited USDC is routed,
through an allocation engine with hard caps, into real-world credit: today 100% to **Tenka tkUSD** (tokenized
private credit on Ethereum), reached through **Circle CCTP V2**. A second adapter for **Etherfuse Stablebonds**
(CETES) exists with the same interface. Value comes back through the same route and the share price
(`total_assets / total_supply`) rises with the credit yield.

Components:

| Component | Role | Key controls |
| --- | --- | --- |
| Vault (`contracts/vault`) | SEP-56 deposit / mint / withdraw / redeem of agUSD against USDC; FIFO redemption queue (`request_redeem`, `cancel_redeem`, `process_redeems`, `claim`) for exits larger than free liquidity | OpenZeppelin Stellar 0.8 vault math with virtual offset; seed deposit; `reserved_assets` for processed claims; pausable (claims still work while paused) |
| Allocation engine (`contracts/allocation-engine`) | Moves liquid USDC between the vault and up to 10 adapters | Curator-only `allocate`/`deallocate`; per-adapter, per-originator and per-jurisdiction caps (bps); reserve floor; never touches `reserved_assets` or USDC owed to pending shares |
| Oracle (`contracts/oracle`) | SEP-40 prices (tkUSD, CETES) for adapter valuation | Allow-listed reporters; max deviation per resolution window; 32-entry history; owner-only `force_price` |
| Private-credit adapter (`adapters/private-credit`) | Holds idle USDC, `dispatch`es it to Tenka through CCTP `deposit_for_burn`, tracks `in_transit` and tkUSD units | Operator-only dispatch; bridge destination fixed by owner (`set_bridge`), fee ≤ 1%; dispatch refused while vault exits wait (`QueueWaiting`); price staleness `max_age`; fill bounds `max_slippage_bps` ≤ 5% |
| Etherfuse adapter (`adapters/etherfuse`) | Same pattern for Stablebonds held on-chain | Operator-only order flow; staleness and slippage bounds; owner write-offs |

Roles: **Owner** (multisig in production) — configuration, pause, adapter registry, bridge route, write-offs,
forced price. **Curator** — allocations within caps. **Operator** — executes off-chain legs (CCTP receive on
Ethereum, Tenka subscription/redemption, CCTP return). **Reporter** — pushes prices within the deviation bound.
**Users / anyone** — deposit, exit, queue, and anyone can run `process_redeems`.

### Data flow

![Data flow](dataflow.png)

Life of a dollar: (1) user deposits USDC, receives agUSD at the current price; (2) curator allocates liquid USDC
to the Tenka adapter, within caps; (3) operator calls `dispatch`: the adapter approves the CCTP TokenMessenger
and burns, minting USDC on Ethereum to the fixed Agama address (domain 0); (4) on Ethereum the operator
subscribes to tkUSD at Tenka; (5) the oracle values the position, the share price follows; (6) exits are paid
instantly from free liquidity, otherwise queued; (7) for a queued exit the operator redeems tkUSD, returns
USDC through CCTP, books it on the adapter (`cancel_transit` / `settle_redemption`), the curator deallocates,
anyone processes the queue and the user claims.

Trust boundaries: user ↔ vault (untrusted input); privileged keys ↔ contracts; adapter ↔ Circle CCTP (external
contract and off-chain attestation); Stellar ↔ Ethereum (off-chain operator leg, the main residual trust).

## 2. What can go wrong?

| Threat | Issues |
| --- | --- |
| **S**poofing | **Spoof.1** — A caller impersonates the curator, operator, owner or engine to move funds (e.g. calls `allocate`, adapter `withdraw`, `dispatch`). **Spoof.2** — A rogue reporter, or a compromised reporter key, pushes a false tkUSD/CETES price. **Spoof.3** — A third party cancels or claims another user's redemption request. **Spoof.4** — A malicious contract registered as an "adapter" reports a fake `total_value`. |
| **T**ampering | **Tamper.1** — Share-price manipulation: first-depositor inflation / donation attack on the vault. **Tamper.2** — Oracle price walked in small steps past its bound, or set stale, to mint cheap or redeem rich. **Tamper.3** — Bridge destination changed so CCTP mints to an attacker address on Ethereum. **Tamper.4** — Rounding in share/asset conversion, CCTP fee or amount rounding (multiples of 10 stroops) leaking value. **Tamper.5** — Operator books a fill (`confirm_subscription`, `settle_redemption`) at a price far from the oracle. |
| **R**epudiation | **Repudiate.1** — The operator denies having dispatched, or claims funds were lost in transit; no on-chain proof links a Stellar burn to the Ethereum mint. **Repudiate.2** — An owner configuration change (caps, bridge, forced price, write-off) is disputed after the fact. **Repudiate.3** — A user disputes the price a queued redemption was paid at. |
| **I**nformation Disclosure | **Info.1** — All positions, balances and redemption requests are public on-chain (expected for a public vault, but links user addresses to holdings). **Info.2** — Off-chain secrets (owner / operator / reporter keys, Tenka KYC data) leaked from operator infrastructure. **Info.3** — Large queued exits are visible before processing, enabling front-running of the share price around NAV updates. |
| **D**enial of Service | **DoS.1** — Queue griefing: many tiny or cancelled requests exhaust the `process_redeems` budget and pin the head. **DoS.2** — With 0% reserve, an operator (or a stuck CCTP attestation) keeps returned USDC away from the queue, freezing exits. **DoS.3** — A stale or missing adapter price makes `total_assets` panic and freezes deposits and exits for everyone. **DoS.4** — Storage TTL expiry archives contract state. **DoS.5** — Circle CCTP paused, Tenka redemption window, or Ethereum outage delays the return leg. |
| **E**levation of Privilege | **Elevation.1** — A compromised owner registers a malicious adapter, raises caps, changes the bridge recipient or forces a price and drains capital. **Elevation.2** — The curator exceeds caps or allocates USDC owed to claims / pending exits. **Elevation.3** — The operator redirects dispatched USDC to itself. **Elevation.4** — Re-entrancy or cross-contract call ordering lets an adapter act with the engine's authority. |

## 3. What are we going to do about it?

Status: ✅ implemented and tested · 🟡 partially / operational · ⏳ planned before mainnet · ☑️ accepted risk.

| Threat | Remediations |
| --- | --- |
| **S**poofing | **Spoof.1.R.1** ✅ Every privileged entry point uses Soroban `require_auth` on the stored role address (`#[only_owner]`, `curator.require_auth()`, `operator.require_auth()`, `engine.require_auth()` on adapter `deposit`/`withdraw`); the testnet battery asserts each refusal. **Spoof.1.R.2** ⏳ Owner and operator keys move to multisig accounts in production. **Spoof.2.R.1** ✅ Reporters are allow-listed (`set_reporter`); each push is bounded by `max_deviation_bps` per resolution window, chained pushes cannot walk past the bound (regression test). **Spoof.2.R.2** ⏳ Production feed relays `MasterVault.convertToAssets(1e6)` from Tenka and Etherfuse's own SEP-40 aggregator; two independent reporters. **Spoof.3.R.1** ✅ `request_redeem` and `claim` require the owner's auth; `cancel_redeem` only by the request owner (e2e test "cancel by another is refused"). **Spoof.4.R.1** ✅ Only the owner can register adapters (max 10), each with explicit caps; adapters are written by Agama and listed in the deployment file. |
| **T**ampering | **Tamper.1.R.1** ✅ OpenZeppelin virtual share offset plus a never-redeemed seed deposit at deployment; property test `donation_attack_is_unprofitable_after_seed_deposit`. **Tamper.1.R.2** ✅ Deposits are refused when shares exist but `total_assets` is zero (post write-down). **Tamper.2.R.1** ✅ Deviation bound per window, staleness `max_age` on adapters: a stale price panics instead of pricing (see DoS.3). **Tamper.3.R.1** ✅ The bridge recipient is set only by the owner (`set_bridge`, event `BridgeSet`), non-zero, fee ≤ 100 bps; the operator cannot choose it. **Tamper.3.R.2** ⏳ Recipient is the Agama Safe on Ethereum, `set_bridge` behind multisig + timelock. **Tamper.4.R.1** ✅ OZ fixed-point math with explicit rounding in the vault's favour; dispatch requires multiples of 10 stroops; CCTP `max_fee` rounded down to whole units; proptests on conversions. **Tamper.5.R.1** ✅ Fills bounded by oracle price ± `max_slippage_bps`, itself capped at 5%. |
| **R**epudiation | **Repudiate.1.R.1** ✅ Every state change emits an event (`Bridged{amount, domain, mint_recipient, max_fee}`, `Allocated`, `Deallocated`, queue events, write-offs). The Stellar burn tx hash is the CCTP message key on Circle Iris, so each dispatch is traceable to its Ethereum mint. **Repudiate.1.R.2** ⏳ Reconciliation job: adapter events vs. Ethereum Safe balance and tkUSD position, with alerting. **Repudiate.2.R.1** ✅ All owner setters emit events; owner is a multisig (signers recorded). **Repudiate.3.R.1** ✅ Queued redemptions are priced at processing time (documented), and the processed amount is stored as `claimable` and emitted. |
| **I**nformation Disclosure | **Info.1.R.1** ☑️ Accepted: public vault on a public ledger; no personal data is stored on-chain. **Info.2.R.1** 🟡 Keys stored outside the repo (local keystore, mode 600), never committed; ⏳ production keys in hardware / multisig, operator infrastructure separated from web front-end. **Info.3.R.1** ✅ Queue is priced at processing, not request time, and NAV updates are bounded by the deviation limit, so a visible queue gives little edge; ☑️ residual accepted. |
| **D**enial of Service | **DoS.1.R.1** ✅ `process_redeems(max)` reads at most `max` entries, cancelled or not, and always saves the head (fix of a critical pre-audit finding, regression test); processing is permissionless. **DoS.2.R.1** ✅ `dispatch` is refused while the vault has `pending_shares > 0` (`QueueWaiting`, 6010), verified live on testnet: returned USDC must serve the queue first. **DoS.2.R.2** ✅ Exits remain possible on the secondary market (Soroswap USDC/agUSD pool). **DoS.2.R.3** ⏳ Decision pending: keep a 2–5% liquidity buffer via the reserve floor. **DoS.3.R.1** ☑️ Deliberate: no entry or exit at an unpriced NAV. ⏳ Monitoring and reporter redundancy; owner `force_price` as break-glass. **DoS.4.R.1** ✅ Instance and persistent storage TTLs extended on access (30-day threshold, 60-day extension). **DoS.5.R.1** 🟡 Written-down path: owner `write_off_transit` if funds never return; ⏳ documented SLA with Tenka (redemption window) and runbook for CCTP outage. |
| **E**levation of Privilege | **Elevation.1.R.1** ⏳ Owner = multisig with independent signers; timelock (24–72 h) on `set_bridge`, `register_adapter`, cap increases and `set_engine`. **Elevation.1.R.2** ✅ `force_price` and write-offs are owner-only and evented. **Elevation.2.R.1** ✅ After every `allocate`: liquid ≥ reserve floor and every adapter / originator / jurisdiction within cap; engine can never move `reserved_assets` or USDC owed to pending shares (invariant tests + battery). **Elevation.3.R.1** ✅ With a bridge set, `dispatch` can only burn to the configured recipient; the operator cannot pass a destination. **Elevation.4.R.1** ✅ Soroban forbids re-entrancy into a contract already on the call stack; state is written before external calls; adapters only act under the engine's auth. |

## 4. Did we do a good job?

- **Was the data flow diagram referenced?** Yes. It is the same diagram used in `docs/ARCHITECTURE.md` and in
  the internal report, and every row above maps to an arrow crossing a trust boundary.
- **New issues uncovered?** Yes: the 0%-reserve liveness risk (DoS.2) led to the `QueueWaiting` guard, added
  and tested on testnet in December 2026; the missing timelock on `set_bridge` (Tamper.3 / Elevation.1) is now on
  the pre-mainnet list.
- **Do the treatments address the issues?** On-chain issues are addressed and covered by 75 unit/property tests,
  a 16-user testnet battery (97/97 checks) and an end-to-end suite with real CCTP transfers (91/91, repeated).
  The residual trust is off-chain: the operator's Ethereum leg and the owner keys, mitigated by multisig,
  timelock and reconciliation (planned).
- **Issues found after the model?** An independent pre-audit review (Dec 2026) confirmed no critical or high
  issue in the CCTP code; its medium findings are fixed. Open items: no upgrade path, no exit fee, no recovery
  function after a write-off if funds return, the `Bridged` event lacks the CCTP nonce.
- **Process notes.** Running STRIDE per trust boundary, not per contract, was the most useful: the riskiest
  flows are the ones that leave Soroban (CCTP, operator).
