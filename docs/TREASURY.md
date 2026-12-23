# Ethereum treasury: Safe + Zodiac Roles

Everything Agama holds on Ethereum for the private-credit adapter (the USDC CCTP mints from Stellar, the AUSD it is
swapped into, the fund's shares) sits in a **Safe owned by a multisig**. The automation never holds a key to it: a
**bot** acts on the Safe through a **Zodiac Roles v2** module that only lets it do the cycle, with every economic
parameter bounded. Code: [`evm/`](../evm).

```
Stellar adapter ──CCTP burn──► Safe (owners 2-of-3) ◄── Roles v2 module ◄── bot (holds nothing)
       ▲                        │ USDC, AUSD, fund shares     │ scopes: TreasuryPolicy.sol
       └──CCTP burn (adapter is mintRecipient and destinationCaller)
```

The same pattern runs, for instance, behind curated Lagoon vaults on mainnet: the vault's assets in a Safe, a 2-of-3
owner Safe above it, and keeper bots that hold a Roles membership, not the assets.

## What the bot may do

[`evm/src/TreasuryPolicy.sol`](../evm/src/TreasuryPolicy.sol) is the single source of truth; the deployment applies it
and the fork tests check it.

| Target | Function | Conditions |
|---|---|---|
| USDC | `approve` | spender = the swap router or CCTP's TokenMessengerV2, **amount ≤ `approveMax`** |
| AUSD | `approve` | spender = the swap router or the fund's matching engine, amount ≤ `approveMax` |
| fund shares | `approve` | spender = the matching engine, amount ≤ `approveMax` |
| SwapRouter02 | `exactInputSingle` | USDC → AUSD or AUSD → USDC only, fee tier fixed, recipient = the Safe, `amountIn` within that direction's daily allowance (`swapIn`, `swapOut`), **`amountOutMinimum` ≥ `amountIn` − 10 bps** (custom condition) |
| matching engine | `postOrder`, `cancelOrder` | instrument = the fund, tranche 0, **price = NAV (10000 bps)**, payer = receiver = the Safe, no ERC-3009 funding; a posted `amount` draws on its side's daily allowance (`bid`, `ask`); cancelling draws on none |
| TokenMessengerV2 | `depositForBurn` | domain = Stellar (27), `mintRecipient` = `destinationCaller` = **the Agama adapter**, token = USDC, `amount` within the daily burn allowance, **`maxFee` ≤ 3 bps of `amount`** (custom condition) |

Everything else is refused by Roles before it reaches the Safe: transfers, approvals to anyone else, any other
function (the engine's `setApprovedSigner`, `withdrawToken`…), delegatecalls, ETH. Only the Roles owner, the Safe
itself, i.e. its owners' threshold, can change the policy, the allowances or the members.

**Custom conditions** (Roles operator 22) cover what Roles cannot express alone, a relation between two parameters.
Both are immutable, ownerless, and never revert (a refusal is `(false, reason)`):

- [`StableSwapMinOutCondition`](../evm/src/conditions/StableSwapMinOutCondition.sol): for a swap between the two
  same-decimals stablecoins fixed at deployment, `amountOutMinimum * 10000 >= amountIn * (10000 - maxLossBps)`;
- [`CctpMaxFeeCondition`](../evm/src/conditions/CctpMaxFeeCondition.sol): `maxFee * 10000 <= amount * maxFeeBps`.

Lesson taken from reviewing live Roles setups: pinning recipients is not enough. A liquidity bot whose range and
minimum amounts are free can be made to sell at any price, so every economic parameter here is bounded: swap output,
order price, CCTP fee, daily volumes, approval amounts (the spenders are upgradeable: a standing unlimited approval
would turn an upgrade gone wrong into a loss of the whole balance).

**One allowance per direction.** Money going into the fund (USDC → AUSD swaps, bids) and money coming out of it
(asks, AUSD → USDC swaps, burns to Stellar) draw on separate daily allowances. Before 2026-12-21 they shared one: a
day of subscriptions used it up, and a 50 USDC exit waited about 11 hours for the refill although the partner would
have filled it. With separate allowances a subscription can never hold an exit back. It is not a reserve: no money is
set aside, only counted apart. The bot can do nothing it could not do before; what doubles is the most it can swap
in a day (each direction has its own cap), so its worst case is about twice the old one (below).

Values (applied on Sepolia on 2026-12-21, planned for mainnet; there the bot's role allows nothing until the owners run
`UpdatePolicy`, once the partner's addresses are known): 10 bps per swap, 3 bps CCTP fee, 500,000 a day in each direction (swaps
in and out, bids, asks) and of burns, approvals up to 500,000. Before: 10,000 on testnet, 50,000 planned for mainnet.
To change them, the owners re-apply the policy: [`UpdatePolicy.s.sol`](../evm/script/UpdatePolicy.s.sol), one
Safe transaction per Roles call (applied 2026-12-18, Safe nonce 17; per-direction allowances applied
2026-12-21, 18 calls, Safe nonce 40 after them). The first keeper round after it paid the 50 USDC exit that had
waited all morning while the subscription side was still at its limit.

## If a key leaks

| Key | Can | Cannot |
|---|---|---|
| bot | swap USDC ↔ AUSD at ≥ 1:1 − 10 bps, post orders at NAV for the Safe, burn USDC to the Agama adapter on Stellar, up to 500,000 a day per allowance (swaps and orders: one per direction) | move anything anywhere else, change the policy, approve anyone else or above the cap |
| one Safe owner | nothing alone (threshold 2) | |
| two Safe owners | everything (that is the multisig) | |

The bot's worst case is a bounded cost (10 bps per swap within the daily allowances, at most 1,000,000 swapped a day,
500,000 each way: about 1,000 USDC a day), never theft. Selling every share or burning USDC nobody books is a nuisance the daily allowances bound and
the Stellar-side reconciliation catches. The owners can
remove the bot (`assignRoles`), lower the allowances or disable the module at any time.

## Deployment

[`evm/script/DeployTreasury.s.sol`](../evm/script/DeployTreasury.s.sol), no owner signature needed:

1. deploys the two conditions;
2. deploys a Roles v2.1 proxy (Zodiac module factory, mastercopy `0xF2964CE6…83D5`), owned for the moment by the
   deployer;
3. creates a Safe v1.4.1 whose `setup` delegatecalls [`SafeModuleSetup`](../evm/src/SafeModuleSetup.sol) to enable the
   Roles module at creation;
4. points Roles at the Safe, applies the policy, hands Roles' ownership to the Safe;
5. checks the result (`TreasuryDeploy.check`): threshold and owners, Roles the Safe's only module, the Safe owns
   Roles, Roles' avatar and target are the Safe, the bot is enabled.

```bash
cd evm
OWNERS=0x…,0x…,0x… THRESHOLD=2 BOT=0x… forge script script/DeployTreasury.s.sol \
  --rpc-url $SEPOLIA_RPC_URL --private-key $DEPLOYER_KEY --broadcast --slow --gas-estimate-multiplier 1000
```

Sepolia prices code storage far above what Foundry simulates (the node estimates ~6.6× more for a contract
creation), hence the gas multiplier; only the gas used is paid. If a transaction stays pending with a fee under the
base fee, resend it with the same nonce.

On mainnet the owners are three keys of the team, software keys during the closed launch and hardware wallets before the
vault opens ([MAINNET.md](MAINNET.md)). The partner must KYC the Safe's address: the matching
engine requires a KYC'd receiver, and its interface supports a Safe (`setApprovedSigner` is meant for it; Agama posts
as the payer, so no signer is needed).

After a Stellar redeploy the new adapter has a new id: two owners re-point the bot's burns with
[`SetBurnTarget.s.sol`](../evm/script/SetBurnTarget.s.sol) (see [GOVERNANCE.md](GOVERNANCE.md)). The keeper reconciles the
Safe's fund shares with the adapter's units every round; a lasting shortfall makes the guardian freeze Stellar.

### Ethereum mainnet

| | |
|---|---|
| Safe | [`0x576aFC46A2eACfE0D58Cb9C90269Df5aC702564D`](https://etherscan.io/address/0x576aFC46A2eACfE0D58Cb9C90269Df5aC702564D) (2-of-3) |
| Roles | `0x3502446FA59AF502127346635f5CD98508cB140a`, role `agama-cycle`, no permission in it yet |
| bot | `0xae42dBDFd6070028b054e671b0aa14be70482679` |
| StableSwapMinOutCondition | `0xEF3D38d80284Cb400dF142f83cc57Acf64663504` |
| CctpMaxFeeCondition | `0x18503E482d8B2E11c43595AA0C25d8F8552688bB` |

### Sepolia (testnet)

| | |
|---|---|
| Safe | `0x1309D147F7dbb22F15E7112e8e1810D352236B56` (2-of-3) |
| Roles | `0x1A90dD27a02Bc45509C0B6b25D7E4B913B199771`, role `agama-cycle` |
| bot | `0x0c7154ACbFC182A02e8B3AaA269fDAD16A9E941b` |
| StableSwapMinOutCondition | `0xaFEFB5F95B09b255f3323feadCf35B420e21a282` (bound set per scope: 10 bps) |
| CctpMaxFeeCondition | `0x3d321E08795483Db7E7aBe16428A38fB3c343Ae7` (3 bps) |

The three testnet owner keys and the bot key live outside the repository. On the partner's dedicated set, Agama's
testnet account (`0x4Ae5…31Be`) still plays the partner's side (fund NAV, matching window, matching, KYC): it is
neither the treasury nor the bot.

**Migration, 2026-12-18.** The Safe was KYC'd on the dedicated set (`0xf4296e1b…3cc7`), the adapter's 510.890617 fund
shares moved from the old account to it (`0x9c051b45…74c9`), and the Stellar adapter's bridge now mints to the Safe
(`set_bridge`, owner). Checked live right after, every Ethereum step through Roles: a 100 USDC deposit relayed to the
Safe, swapped to 99.995474 AUSD, BID matched, 99.895782 units booked (Safe shares = adapter units = 610.786399); a full
exit sold 100.199385 units, swapped to 100.283854 USDC, burned fast to the adapter, `receive_redemption`, the keeper
paid the queue and the holder claimed 99.9951529 USDC. Safe shares = adapter units = 510.587014 afterwards, no USDC or
AUSD left on the Safe.

## Tests

`forge test` in `evm/` (CI job `evm`): unit and fuzz tests of both conditions, and, with `SEPOLIA_RPC_URL`, fork tests
that deploy a fresh treasury against the live partner set, Uniswap pool and CCTP, run a whole cycle as the bot, and
check each refusal is Roles' own (`ConditionViolation` with the expected status, not a downstream failure): foreign
transfers and approvals, delegatecall and ETH, swap recipient / minimum / token / fee tier, the daily allowance and its
refill, order price / payer / receiver / instrument / ERC-3009 funding, the engine's signer and withdrawal functions,
CCTP recipient / caller / domain / fee, and that only the Safe changes the policy.
