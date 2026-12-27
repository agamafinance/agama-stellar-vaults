# Redeployment checklist

The contracts are not upgradeable. The audit's fixes will mean new contracts, new addresses, and a new agUSD token. This
file lists what must not be forgotten that day: first what the first launch missed, then every place that holds an address.
The order of the deployment itself is in [MAINNET.md](MAINNET.md#order-of-operations-for-a-complete-deployment-with-the-partner)
and [RUNBOOK.md](RUNBOOK.md).

## 1. Before the build: what cannot be changed afterwards

- [ ] **Merge [PR #101](https://github.com/agamafinance/agama-stellar-vaults/pull/101)**, before the audit's code freeze
      if possible, so that it is audited. It stores the name, symbol and decimals under `METADATA` too. Without it,
      StellarExpert shows `CD2A…ZLE4` instead of `agUSD` (see [why](#why-the-name-was-missing)).
- [ ] **Check the name, symbol and decimals**: `Agama USD`, `agUSD`, 7. No function changes them later.
- [ ] **Build with [StellarExpert's workflow](https://github.com/stellar-expert/soroban-build-workflow)**, one job per
      contract, on a git tag. It publishes the Wasm with an attestation that links it to this repository, and writes two
      entries in the contract: `source_repo`, and `home_domain` (set it to `app.agama.finance`). The current contracts have
      neither. Deploy the Wasm of that release, not a local build.
- [ ] **Rebuild and test with the CLI version the workflow uses**: a different one gives a different Wasm.
- [ ] **Exit fee**: it can only go down after the deployment.

Before mainnet, deploy the same Wasm on testnet and read the token back:

```bash
stellar contract invoke --id $VAULT --network testnet --source-account $ANY --send no -- symbol   # "agUSD"
stellar contract info meta --id $VAULT --network testnet                                           # source_repo, home_domain
```

The display itself cannot be checked on testnet: on 2026-12-26 StellarExpert named none of the 75 testnet contract tokens
we looked at.

## 2. Right after the deployment: name and logo

Each service has its own source. The new address has to reach all of them.

| Where | What it reads | To do |
| --- | --- | --- |
| StellarExpert, name | `METADATA` in the contract | Nothing more, if PR #101 is in |
| StellarExpert, logo | the `stellar.toml` of the domain mapped to the contract | Update `stellar.toml`, then a PR on [toml-domain-mapping](https://github.com/stellar-expert/toml-domain-mapping) with the new address |
| Freighter | four [default lists](https://github.com/stellar/freighter/blob/master/@shared/constants/soroban/asset-list.ts): SDF, Soroswap, StellarExpert top 50, LOBSTR | The Soroswap PR below |
| Soroswap | its own [token list](https://github.com/soroswap/token-list) | A PR that adds `assets/<vault address>.json`, `yarn verify` first, then a message on their Discord |
| LOBSTR | its [curated list](https://lobstr.co/api/v1/sep/assets/curated.json), which had no contract token on 2026-12-27. How it shows the others is not known | Look at agUSD in the app, then ask their support |
| Other apps | `symbol()`, `name()`, `decimals()` | Nothing |

- [ ] **`stellar.toml`** (agama-app-looping, `public/.well-known/stellar.toml`): the new `contract`. It is on
      `app.agama.finance` because `agama.finance` answers 429 to robots.
- [ ] The file and the logo answer 200 to a robot, with `Access-Control-Allow-Origin: *`:

```bash
curl -sI -A node-fetch https://app.agama.finance/.well-known/stellar.toml
curl -sI -A node-fetch https://app.agama.finance/logos/agusd.png
```

- [ ] **StellarExpert**: PR on `toml-domain-mapping`. The [first one](https://github.com/stellar-expert/toml-domain-mapping/pull/1)
      is for the current address.
- [ ] **Soroswap**: PR on `token-list`, without `issuer` (agUSD is a contract token).
- [ ] **SDF and LOBSTR lists**: ask to be added. Neither had a contract token on 2026-12-27, so they may refuse.
- [ ] **Look at it**, with an account that holds agUSD: StellarExpert (balance and token page), LOBSTR, Freighter, Soroswap.

## 3. Every place that holds an address

- [ ] `deployments/mainnet.json`, with the old contracts under `retired`.
- [ ] The Fly machines, which carry that file in their image: `agama-keeper-mainnet`, `agama-settler-mainnet`,
      `agama-price-mainnet`, `agama-monitor-mainnet`, and the watchdog `agama-guardian-mainnet` if it runs by then.
      `fly.mainnet.toml` (the full keeper) and `auto-keeper.mainnet.toml` have the same app name: one replaces the other.
- [ ] The app: `lib/stellar/deployments.mainnet.json` and `public/.well-known/stellar.toml`.
- [ ] The docs site: `content/stellar/deployments.md`.
- [ ] This repository: [MAINNET.md](MAINNET.md), [STRIDE](threat-model) and its PDF.
- [ ] The Safe's policy: `treasury.adapter32`, then the burn target
      ([GOVERNANCE.md](GOVERNANCE.md#after-a-stellar-redeploy)).
- [ ] A new agUSD/USDC pool on Soroswap: the current one holds the old agUSD.

## 4. Settings that do not follow

A new contract starts from its launch values. Set again, then compare with `deployments/mainnet.json`:

- [ ] `max_cap`: **no cap by default**. Set it before anyone can deposit.
- [ ] Roles: valuation manager, settler, guardian, curator, operator, reporter, oracle confirmer.
- [ ] The engine, its adapters and their caps (Etherfuse 15%), the CETES price feed and its limits.
- [ ] Ownership of every contract to the 2-of-3 multisig, accepted. **From there each change needs two of the three
      hardware wallets**: do everything a single key can do before, and try one harmless signature beforehand.
- [ ] `scripts/monitor.py` finds 0 problems.

## 5. The old vault

Shares cannot be moved from one contract to another: holders redeem, then deposit again.

- [ ] Tell the holders first, with the new address, on the app.
- [ ] `set_max_cap` 0 on the old vault. Withdrawals stay open.
- [ ] Sell its Etherfuse bonds: the servers do not, the curator and the operator do it by hand.
- [ ] Take our USDC out of the old pool.
- [ ] **Keep its keeper, settler, price and monitor running until the last holder is out.** Without them, withdrawals stop.
      The servers read one deployment file each, so the two vaults need separate machines.
- [ ] Keep extending the storage of the old contracts until then ([MAINNET.md](MAINNET.md#rent)).

## 6. Before the cap goes up

- [ ] The settler at another hosting provider than the keeper: today one account holds both.
- [ ] A paid Stellar RPC: the public ones refuse bursts of calls (429).
- [ ] The open points of [SECURITY.md](SECURITY.md#open-points-before-outside-deposits).

## Why the name was missing

SEP-41 says a token must answer `symbol()`. It does not say where the symbol is stored. The Stellar token SDK uses the key
`METADATA` (`decimal`, `name`, `symbol`); the OpenZeppelin library we use has its own, `Meta` (`decimals`, `name`,
`symbol`). StellarExpert appears to read the first only. On 210 mainnet contract tokens, 2026-12-27:

| Metadata stored under | Tokens | Named by StellarExpert |
| --- | --- | --- |
| `METADATA` | 184 | 182 |
| Anything else | 26 | 0 |

The two exceptions write `decimals` instead of `decimal`, probably the reason. None of the 210 had both keys, as agUSD will:
the first look at mainnet is what confirms it. Reported to them in
[ui-framework#21](https://github.com/stellar-expert/ui-framework/issues/21): if they read `Meta` too, the current agUSD gets
its name without any redeployment.
