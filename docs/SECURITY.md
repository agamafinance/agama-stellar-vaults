# Security notes

## Invariants

1. `total_assets = (USDC on vault - reserved_assets) + Σ adapter.total_value()`
2. `reserved_assets` equals the sum of `claimable` over all holders, and is never released to the engine.
3. `pending_shares` equals the agUSD held by the vault and the sum of shares in open requests.
4. No capital leaves the vault beyond free liquidity (liquid USDC minus the current value of `pending_shares`).
5. Synchronous exits never exceed free liquidity, and are zero while paused.
6. A `process_redeems(max)` call reads at most `max` queue entries, cancelled or not, and always saves the head.
6. After every `allocate`: liquid USDC ≥ floor, and each adapter / originator / jurisdiction is within its cap.
7. A missing or stale price makes `total_assets` panic: no entry or exit happens at an unpriced NAV.

## Trust assumptions

- **Owner** (intended: multisig) can change the engine, register adapters, set caps, pause, change the
  adapter operator and force an oracle price. A compromised owner can redirect capital via a malicious adapter.
- **Curator** decides allocations, bounded by caps and the reserve floor.
- **Etherfuse operator** executes Stablebond orders through the Etherfuse API; bonds are held on the adapter, so
  only in-transit amounts depend on the operator.
- **Bridge route** (`set_bridge`, owner): decides the Ethereum account bridged USDC is minted to. With the owner
  compromised it can be pointed elsewhere; production puts it behind the owner multisig, and the recipient must
  be the Agama Safe that holds the tkUSD, not an EOA (testnet uses the Agama Sepolia account).
- **Private credit operator** triggers dispatches (it cannot redirect them when a bridge is set), holds the
  off-chain tkUSD position and reports unit counts. Fills are bounded by
  the oracle price (`max_slippage_bps`); the position itself must be reconciled against Ethereum from events.
- **Reporters** set prices within the deviation bound per `resolution` window; larger moves need the owner.
- **Owner write-offs**: `write_off_transit` (both adapters) and `write_off_sale` (Etherfuse) recognise a loss on
  amounts handed to the operator that will not come back. `max_slippage_bps` is capped at 500.

## Design choices

- Built on OpenZeppelin Stellar Contracts 0.8 (`stellar-tokens` vault and fungible, `stellar-access`
  ownable, `stellar-contract-utils` pausable and fixed-point math).
- Decimals offset 0: agUSD has USDC's 7 decimals. The OpenZeppelin virtual share still applies, and
  **deployment must seed the vault with a first deposit that is never redeemed** (inflation / donation attack;
  see `donation_attack_is_unprofitable_after_seed_deposit`).
- Queued redemptions are priced when processed, not when requested (the holder keeps the yield and the risk
  until then).
- No fees in this version.
- Deposits are refused when shares exist but `total_assets` is zero (a full write-down).

## Review fixes (Dec 2026)

An independent pre-audit review found, and this version fixes: a run of cancelled requests could exhaust the
`process_redeems` budget and pin the queue head (critical); any pending request, however small, closed
synchronous exits and allocation for everyone; chained oracle pushes could walk a price past its bound; amounts
in transit could never be written down; slippage could be set to 100%; deposits after a total write-down were
mispriced. Each has a regression test. Still open by design: no upgrade path, no timelock on owner setters,
no exit fee, and one stale adapter price freezes valuation for the whole vault.

## Open points before mainnet

- Etherfuse: KYB of the operator account, API order flow (quote, order, webhooks), and whether to read Etherfuse's
  SEP-40 aggregator directly instead of relaying it through the Agama oracle.
- Tenka integration (see `docs/TENKA_VERIFICATION.md`): official Sepolia address book and source commit, KYC of the
  Agama account on Sepolia (Tenka's KYC desk role is unassigned there, only Tenka can grant it), USDC↔AUSD swap
  or USDC acceptance (the CCTP route Stellar → Sepolia is live and tested), spread fee vs `max_slippage_bps`, and a production reporter relaying
  `MasterVault.convertToAssets(1e6)` (not `getLatestFundNav`) into the `TKUSD` feed.
- Monitoring: reconciliation job between adapter events and the Ethereum position.

## Testnet verification

`scripts/testnet_battery.py` runs the whole system on Stellar testnet with separate owner / curator / operator /
reporter accounts and generated users, relaying the live tkUSD share price from Tenka's Sepolia Master Vault. It
checks every invariant above after each phase and asserts the expected refusals (access control, caps, reserve
floor, oracle deviation, fill bounds, queue ordering, pause, stale price). Last run: `deployments/testnet-battery.log`.
CETES is priced from Etherfuse's live mainnet SEP-40 aggregator, relayed into the testnet oracle.
