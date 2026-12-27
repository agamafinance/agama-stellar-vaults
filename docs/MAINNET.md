# Mainnet launch

**The system is on Stellar mainnet since 2026-12-23, open to deposits since 2026-12-26 up to 5,000 USDC for the
whole vault.** This file says what is deployed, what is
still missing to open it, and in which order. The testnet system runs the same code end to end (docs/GOVERNANCE.md,
docs/NAV_PROTECTION.md), with the partner's side of the fund played by the team.

## Ready, checked on-chain (2026-12-19)

| What | Where | Value |
|---|---|---|
| USDC (Stellar) | Circle's SAC | `CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75` (issuer `GA5ZSEJY…KZVN`) |
| CCTP TokenMessengerMinter (Stellar, domain 27) | Circle | `CAE2G5Z77UP7GYPYGFOWFGW7C7J6I4YP2AFGSADRKQY62SYUFLPNFTXL` |
| CCTP MessageTransmitter (Stellar) | Circle | `CACMENFFJPJMSDAJQLX4R7K3SFZIW2LJSE3R2UMLGSWHFHS353FVXAZV` |
| CETES (Stellar) | Etherfuse, issuer home domain etherfuse.com | `CAL6ER2TI6CTRAY6BFXWNWA7WTYXUXTQCHUBCIBU5O6KM3HJFG6Z6VXV` |
| USDC (Ethereum) | Circle | `0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48` |
| CCTP TokenMessengerV2 (Ethereum) | Circle | `0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d` (transmitter `0x81D40F21…4B64`) |
| AUSD (Ethereum) | Agora, the fund's payment token | `0x00000000eFE302BEAA2b3e6e1b18d08D69a9012a` |
| AUSD/USDC pool | the partner's, Uniswap V3 fee 100 (0.01%) | `0xbAFeAd7c60Ea473758ED6c6021505E8BBd7e8E5d` |
| SwapRouter02 | Uniswap | `0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45` |
| Safe v1.4.1 (L1 singleton), proxy factory, fallback handler, Zodiac module factory, Roles v2 mastercopy | Safe, Gnosis Guild | `evm/script/MainnetAddresses.sol` |

The code paths for mainnet:

- `scripts/deploy-testnet.sh` with `NET=mainnet I_MEAN_MAINNET=yes`: refuses without explicit roles, a guardian, the
  partner section, the Safe as CCTP recipient and Circle's USDC; marks the Etherfuse feed trusted.
- `evm/script/{DeployTreasury,UpdatePolicy,SetBurnTarget}.s.sol` on chain 1: the Safe is deployed with its
  three owners; policy and burn-target changes are written to `evm/safe-tx/*.json` for the owners to import
  in the Safe Transaction Builder (no owner key ever touches a script). Planned policy: 500,000 a day in each direction
  (swaps, orders) and of burns, 10 bps loss per swap, CCTP fee up to 3 bps.
- `scripts/partner_cycle.py` without `PARTNER_OPERATOR_KEY`: posts Agama's orders at NAV and waits for the partner's
  window, finds the fill in the engine's logs, books it on Stellar. Orders live 8 days.
- `scripts/cctp_relay.py`: Circle Iris and the Ethereum MessageTransmitterV2 for mainnet are built in.
- `scripts/keeper.py`: refuses a non-chain-1 partner on mainnet; never `--allow-stale-nav` (run.sh adds it on
  testnet only); relays the Etherfuse CETES price (median of Etherfuse's FX providers, trusted feed).
- `deploy/fly/{fly,watch}.mainnet.toml`: apps `agama-keeper-mainnet` (fra) and `agama-guardian-mainnet` (lhr),
  `DEP=deployments/mainnet.json`.
- `PARTNER_RPCS` (keeper, relay, cycle) and `WATCH_RPCS` (watchdog) as Fly secrets: paid providers carry keys in
  their URLs and never go in the repository.

- Settlements signed by people, when the settler is a 2-of-3 account (until 2026-12-26; one key on a server since, see
  "Settled automatically"): the watchdog verifies and prepares
  (`scripts/settle_ms.py`, docs/RUNBOOK.md section 6). One settlement a week, at the fund's NAV, plus one when
  redemptions' USDC has come back.
- `scripts/mainnet_preflight.py prepare`, then `deployed`: GO or NO-GO for opening, once the partner's addresses are known
  (NO-GO until then). `scripts/monitor.py` checks the closed system. Both only read.

## Closed launch, before the partner is in production

**Deployed on 2026-12-23** (`deployments/mainnet.json`), with deposits closed until 2026-12-26. The main transactions are in
`deployments/mainnet-launch.log` (times in UTC+1); uploads, contract creation, wiring and account set-up are on the
deployer's account, [`GDZRRIDJ…HFFC`](https://stellar.expert/explorer/public/account/GDZRRIDJ5TBFVAL7A4M3ZGYKU4LUZ75I55WLRLM3AVOZY3PDIJCYHFFC).

| What | Address |
| --- | --- |
| Vault (agUSD) | [`CD2AZ7QNAV77GANJMOO2PGNZORFOZZ7BUKBAXOXDGBO6TJTOI2K5ZLE4`](https://stellar.expert/explorer/public/contract/CD2AZ7QNAV77GANJMOO2PGNZORFOZZ7BUKBAXOXDGBO6TJTOI2K5ZLE4) |
| Allocation engine | [`CBDJUOSMMHXS3XK4SXNGVHF6V3FKITLAHWWDRVXKQM4ALFBYYK4HP2EG`](https://stellar.expert/explorer/public/contract/CBDJUOSMMHXS3XK4SXNGVHF6V3FKITLAHWWDRVXKQM4ALFBYYK4HP2EG) |
| Oracle | [`CBZEYENET5OUY2UV4EYGFNDTKUG2BPAWC25EYKDGYOSAIZE4O7GNC2M7`](https://stellar.expert/explorer/public/contract/CBZEYENET5OUY2UV4EYGFNDTKUG2BPAWC25EYKDGYOSAIZE4O7GNC2M7) |
| Private credit adapter | [`CAJDX4B5NR33A73RR5EJCWUX2CFLREJ7ECFZ7RQLOYSHGQK6UFBUYUI3`](https://stellar.expert/explorer/public/contract/CAJDX4B5NR33A73RR5EJCWUX2CFLREJ7ECFZ7RQLOYSHGQK6UFBUYUI3) |
| Etherfuse adapter (15% cap) | [`CBYPWEOTDLFLZNNOMYCRH2DWSGGLX3H2Z52C7O2PWFUWH7MWL4UIXKRN`](https://stellar.expert/explorer/public/contract/CBYPWEOTDLFLZNNOMYCRH2DWSGGLX3H2Z52C7O2PWFUWH7MWL4UIXKRN) |
| Soroswap pool | [`CDHHJIN2QU6IH2HJ5UFJ7L2663DXNUZ63Z3EQZIE3ULTIS6PGEVIJRKA`](https://stellar.expert/explorer/public/contract/CDHHJIN2QU6IH2HJ5UFJ7L2663DXNUZ63Z3EQZIE3ULTIS6PGEVIJRKA) |
| Owner, 2 of 3 | [`GCXRDJDDPVYOW5ESTJJRWS42STBNRKDXJYUVWNLJIGECBWHL7PKNCSVC`](https://stellar.expert/explorer/public/account/GCXRDJDDPVYOW5ESTJJRWS42STBNRKDXJYUVWNLJIGECBWHL7PKNCSVC) |
| Settler, one key on its own server | [`GDQG5ZTTOHRBUT7U53A63AJL5QOGEVVNKR2NDAZSQ46AL7MVCNBAWE3C`](https://stellar.expert/explorer/public/account/GDQG5ZTTOHRBUT7U53A63AJL5QOGEVVNKR2NDAZSQ46AL7MVCNBAWE3C) |
| Settler until 2026-12-26, 2 of 3, no role left | [`GBCNH5PUGJEGJ4DZU6PA55AONPS3YHYPQ5W6O5GBEXGWXON74GHNUVGE`](https://stellar.expert/explorer/public/account/GBCNH5PUGJEGJ4DZU6PA55AONPS3YHYPQ5W6O5GBEXGWXON74GHNUVGE) |
| Treasury Safe, Ethereum, 2 of 3 | [`0x576aFC46A2eACfE0D58Cb9C90269Df5aC702564D`](https://etherscan.io/address/0x576aFC46A2eACfE0D58Cb9C90269Df5aC702564D) |

The system is deployed and used on mainnet with the team's own money and a small cap, while the partner's
production contracts and the audit are awaited. Contracts are not upgradeable: audit fixes mean a redeployment.

- `scripts/launch_closed.py --network mainnet --prefix agm --safe <Safe> --i-mean-mainnet`: accounts and multisigs, all
  contracts, a deposit of 170 USDC settled by two signers, a 50/50 agUSD/USDC Soroswap pool and a swap in it, a
  withdrawal of 10 agUSD, `set_max_cap` 0, ownership to the 2-of-3. Rehearsed on testnet on 2026-12-23 with the same
  script. It is resumable: each step reads the chain first.
- The Safe comes first: `DeployTreasury` with a `deployments/mainnet.json` whose partner section has no `masterVault`
  gives the bot a role that allows nothing. The owners add the policy with `UpdatePolicy` once the addresses are known.
- **Deposits: closed at launch**, open since (see below). The cap was set to the team's deposit before the vault could take any, then to 0; only the owner
  multisig can raise it. The Soroswap pool is public: anyone can buy its few agUSD, then ask the vault for USDC
  (`closed.request`), which was then settled by hand.
- **No fund price is opened**, so no fund share can be booked. Apart from the Etherfuse position
  below, the money stays in the vault. The curator
  key could still move the USDC to the private-credit adapter (its cap is 100%), and the operator key burn it to our own
  Safe: not a theft, but exits would wait for its return. Neither key is on a server, and the monitoring reports it
  (`closed.short`).
- **A request that waits over an hour** (`closed.deposit`, `closed.request`): the two servers below are looked at first.
  `scripts/settle_now.py` settles by hand if they are down.
- **The signers are three hardware wallets held by three people since 2026-12-26**, on the owner account ([transaction](https://stellar.expert/explorer/public/tx/baad842107dfd2e44f6d89f5e8f34c72d48bd8311c74ae36a99f9de6a9ef8519)) and the
  Safe ([transaction](https://etherscan.io/tx/0x15c25c5454dec42eaaa6f75b3247b40ca633f3b46b580b2f717fca9d6e175ae8)). The software keys used for the launch are refused since.
  `scripts/change_signers.py replace`, `evm/script/ReplaceOwners.s.sol`.
- Monitoring: `deploy/fly/monitor.mainnet.toml` (`scripts/monitor.py`), which holds no key.

To open later: the partner's addresses, `treasury.adapter32` then `UpdatePolicy`, `force_price`, audit fixes, keeper and watchdog
machines, a small round trip in the fund, then `set_max_cap`.

## First allocation, 2026-12-26

20 USDC of the team's own deposit went through the Etherfuse adapter into CETES, and a quarter was sold back to show the
way out (`scripts/first_allocation.py`, rehearsed on testnet the same day; every transaction is in
`deployments/mainnet-allocation.log`, times in UTC+1). About 15 USDC stay invested.

| Step | Transaction |
| --- | --- |
| Owner, 2 of 3: opens the CETES price | [`aecebd31…`](https://stellar.expert/explorer/public/tx/aecebd3193baa3811c559c579e4b1f2e3dcf416bb63ce75829e93c8133752c7f) |
| Owner, 2 of 3: cap 0% to 15% | [`a66b93f9…`](https://stellar.expert/explorer/public/tx/a66b93f9da68d5e061f6d6e84a708b10329e2f1ce851208d20352db3b6ff37fb) |
| Curator: allocates 20 USDC to the adapter | [`08d138c0…`](https://stellar.expert/explorer/public/tx/08d138c0ffbe56420ad1b9283dd504a70eb45d3c9db95ab7ea244006d07d6fd1) |
| Operator: takes the USDC | [`39201a89…`](https://stellar.expert/explorer/public/tx/39201a898c16e9bce1e877d3485d8e53974603b973c08316e58d4abed5efdd88) |
| Operator: buys 330.71 CETES on the Stellar exchange | [`61d04fce…`](https://stellar.expert/explorer/public/tx/61d04fce9758e3965cad92b8da17690c53ad41b2d400438e48a7f304ec5821d0) |
| Operator: delivers them to the adapter | [`b43c1b86…`](https://stellar.expert/explorer/public/tx/b43c1b868592eb254e882d91651b4944bda072e5cbfe9e583068463c6dd2c500) |
| Operator: takes 82.68 CETES to sell | [`d9c4d10b…`](https://stellar.expert/explorer/public/tx/d9c4d10b2d0c33cc1fe1c3c450e8a30b9db4a174aea3ba2a8864f78cd0854733) |
| Operator: sells them for 4.9975 USDC | [`ea904e03…`](https://stellar.expert/explorer/public/tx/ea904e03adea4f3800e539d1874576b3385fea12ab2ea574905d926e04c5bea1) |
| Operator: delivers the USDC | [`3c4c48b8…`](https://stellar.expert/explorer/public/tx/3c4c48b867f86ac8ecf29392b802de0a0a183e8f5ee6b03753b35309031ee1dc) |
| Curator: returns it to the vault | [`389f5ca4…`](https://stellar.expert/explorer/public/tx/389f5ca44fa3730ad08d765eb308c5b5b3a08eb56ca5c8543e87cf3ce0a93ac6) |

- The adapter checked both fills against the oracle: bought 0.11% above its price, sold 0.06% above it.
- Limits set by the owner: 15% of the vault at most, 25 USDC at most in the operator's hands, 0.5% of loss budget over 7
  days (0.1% before, less than the exchange's distance to Etherfuse's price).
- The bonds were bought on the open market, not through Etherfuse's API, which needs an account with them. CETES follow the
  Mexican peso, so the vault's value now moves a little both ways. The settled share price moves at the next settlement.
- `agama-price-mainnet` (`scripts/bond_price.py`) publishes the price once a day: the adapter refuses one older than 3 days.

## Open with a small cap, 2026-12-26

The owner multisig set the deposit cap to 1,000 USDC, then to **5,000 USDC for the whole vault**
([transaction](https://stellar.expert/explorer/public/tx/d40b1c0c0e3f875a848cb770cd9ab984cb66d5946371fb73b0e8c56e52ada163)), the team's 160 included (`maxCap` in
`deployments/mainnet.json`). Anyone can deposit under it: the vault has no list of depositors and no limit per person.

- Known and accepted at this size: no external audit, settlement keys on servers. The cap stays small until the audit.
- Settled automatically, usually within half an hour (next section). There is no guaranteed delay. A request can be
  cancelled until a value is proposed.
- Tried the same day from an ordinary account: [deposit request of 5 USDC](https://stellar.expert/explorer/public/tx/af8dfec6774f0dc382a3b78ef825184e07974c01f8c5a7b0d1a2ea518d2a7057), [its settlement, signed 2 of 3](https://stellar.expert/explorer/public/tx/0fa833e35787a7abe2537cfde0452eb45fd747a644b85c34397b134d217f03be), [withdrawal request of 2 agUSD](https://stellar.expert/explorer/public/tx/f95831cd410f7f3b1be23b9892b9a4353f06f7e6c0c2c6d2ae376bb65c006743), [its settlement, signed 2 of 3](https://stellar.expert/explorer/public/tx/ffeef763b0ff3c5877321cead4b2b0250359123e0ef52e3791a9c872efeeac15), [uSDC paid out](https://stellar.expert/explorer/public/tx/a3d896bb1a1950d07c79998521e48ccf0970a6670443df5f3bbe5e782cb9eec0).
  The cap itself: [transaction](https://stellar.expert/explorer/public/tx/465410d31f8307cef4733c70267cbea9dfead5b808587ff66f188927302f94ba).
- To close again: `set_max_cap` 0 by the owner multisig. Exits stay open.

## Settled automatically, 2026-12-26

People settled the first requests with two signatures of three. With deposits open that made everyone wait for the team, so
the owner multisig gave the settler's role to a key of its own ([transaction](https://stellar.expert/explorer/public/tx/68b180c4c7da63f2dbd82a3a484b725bb66e609efe4be599ff95b5f0cd9bf379)).
Two servers run `scripts/auto.py` every two minutes, one key each:

| Server | Key | Does |
| --- | --- | --- |
| `agama-keeper-mainnet` | valuation manager | proposes the vault's value when a request has waited five minutes, delivers what was settled, extends the contracts' storage |
| `agama-settler-mainnet` | settler | computes the value again, settles it if both agree within 0.1%, else leaves it |

- Both compare the CETES price on chain with Etherfuse's own, and stop past 1% of difference. Both stop if the vault holds
  shares of the partner's fund, which `keeper.py` will then price.
- One stolen key settles nothing alone. With both, the contract still refuses a value over 0.5% from its own, and a share
  price that rises faster than its yearly limit. Neither key can change a setting, move USDC out of the vault or upgrade.
- Tried on mainnet the same day, nobody touching anything: a deposit and a withdrawal settled and delivered, the withdrawal
  in under eight minutes. The first run showed the public RPCs refusing bursts of calls (429): the servers now go from one
  provider to another.
- The owner stays 2 of 3: caps, limits, roles, pause, prices opened, ownership.
- They do not sell bonds: if exits ever need more than the vault's free USDC, the curator and the operator act by hand.

## Needed from the partner

1. The production address book: Master Vault, matching engine, oracle, registry, KYC (into
   `deployments/mainnet.json`, `partner`).
2. KYC of the treasury Safe's address (orders are posted by the Safe) and AUSD accepted as payment.
3. Their matching window and NAV calendar (the cycle waits for it; orders live 8 days).
4. Their fee on subscriptions and redemptions, to size the adapter's `max_slippage_bps` and loss budget.

## Needed from the team

1. Three hardware wallets. The same devices can sign for the Stellar owner multisig, the
   settler multisig (another Stellar account, so a settlement never touches the owner's) and the Safe, 2 of 3 each.
   The bot, relayer, guardian, reporter, keeper, curator and operator keys are new hot keys, never testnet ones.
   Two signers must be reachable within hours of the weekly NAV.
2. Paid Ethereum RPC accounts: at least three providers for the keeper (`PARTNER_RPCS`, `minRpcs` 3) and two or
   three *other* companies for the watchdog (`WATCH_RPCS`), so one provider cannot feed both a wrong NAV.
3. A Stellar RPC for mainnet in stellar-cli (the command is in the README; the public ones answer but limit bursts:
   mainnet.sorobanrpc.com, rpc.lightsail.network). A paid one for the keeper.
4. XLM for the Stellar accounts (deployer, multisig, reporter, keeper, guardian, settler, curator, operator) and ETH for the
   relayer and the bot; the seed deposit (100 USDC, never redeemed).
5. Decisions:
   - curator and operator keys on the mainnet keeper (automatic sweep and booking, bounded by the reserve floor,
     caps, slippage and loss budget) or a person doing those steps;
   - the agUSD/USDC Soroswap pool at launch, and its depth. Exits are queue-only, so the pool is the only fast
     exit. A queued exit waits for the partner's weekly window (NAV on Thursday, matching on Thursday or Friday),
     so up to about a week. A position under 1 USDC can only leave through the pool or a transfer;
   - the Telegram chat and two new healthchecks.io checks for the mainnet apps.

## Order of operations, for a complete deployment with the partner

The closed launch did steps 1, 3 and 5 with `scripts/launch_closed.py`. The audit's fixes will mean doing it again.
What the first launch missed, and every place to update: [REDEPLOY.md](REDEPLOY.md).

1. **Treasury.** `OWNERS=<3 hardware wallets> THRESHOLD=2 BOT=<bot> forge script script/DeployTreasury.s.sol
   --rpc-url $MAINNET_RPC --broadcast --private-key <a deployer that only pays gas>`. Copy safe, roles, conditions
   into `deployments/mainnet.json`. Burns stay closed (adapter 0).
2. **Partner.** The partner KYCs the Safe.
3. **Stellar.** Create and fund the role accounts and the two multisig accounts, owner and settler
   (`scripts/stellar_ms.py setup --network mainnet`). Copy `deployments/mainnet.example.json` to
   `deployments/mainnet.json`, fill it in, and get GO from `scripts/mainnet_preflight.py prepare`. Then
   `NET=mainnet I_MEAN_MAINNET=yes SOURCE=<deployer> USDC=CCW67… CURATOR=… OPERATOR=… REPORTER=… GUARDIAN=…
   VALUATION_MANAGER=<keeper> SETTLER=<settler multisig> FEE_RECEIVER=<owner multisig> FEE_EXIT_BPS=<final: it can only
   decrease later>
   BOND=CAL6ER2… BOND_OPERATOR=… CCTP_MESSENGER=CAE2G5… CCTP_DOMAIN=0 CCTP_RECIPIENT=<Safe>
   CCTP_TRANSMITTER=CACMENF… PARTNER_JSON="$(jq .partner deployments/mainnet.json)" OUT=deployments/mainnet.json
   ./scripts/deploy-testnet.sh`. The guardian becomes the oracle's confirmer.
   The script writes the deployer as `owner`: put the owner multisig back once step 5 is done.
4. **Open the feed and seed.** Owner `force_price` on FSHARE at `convertToAssets(1e6) × 10` read from three
   providers. The owner multisig's account deposits 100 USDC (kept there as long as the vault has other holders):
   `request_deposit`, the keeper's key proposes 0, `scripts/settle_ms.py build seed.xdr --deployment
   deployments/mainnet.json`, two people sign it (`sign`, the second with `--send`), then `deposit`.
5. **Hand over.** Every contract to the multisig (`transfer_ownership`, the multisig accepts); check `get_owner`,
   then GO from `scripts/mainnet_preflight.py deployed`.
6. **Burn target.** `treasury.adapter32` = the new adapter; `forge script script/SetBurnTarget.s.sol --rpc-url
   $MAINNET_RPC` writes `evm/safe-tx/set-burn-target.json`; two owners sign it in the Safe interface.
7. **Machines.** `fly apps create agama-keeper-mainnet` and `agama-guardian-mainnet`, volumes
   `keeper_state_mainnet` (keeper, fra) and `guardian_state_mainnet` (watchdog, lhr: its freeze counter must survive a
   restart), secrets (`AGV_*_TOML`, `RELAYER_KEY`, `TREASURY_BOT_KEY`, `PARTNER_RPCS`, `WATCH_RPCS`,
   `ALERT_TELEGRAM_*`, `HEALTHCHECK_URL`), deploy both, watch the first rounds: reconcile ok, NAV check ok, price
   pushed, watchdog alive.
8. **First money.** A small deposit by the team, swept (curator `allocate`, operator `dispatch`: 1,000 USDC minimum
   per CCTP transfer), bought at the partner's next window, booked; then a queued exit the other way. Reconcile
   Safe = adapter after each leg.
9. **Open.** App pointed at `deployments/mainnet.json`, Etherfuse at 0% (the multisig raises it later).

## Go / no-go for opening deposits

Checked for the closed launch: CI green on the deployed code, the Wasm on chain identical to a build of it, the whole
sequence rehearsed twice on testnet, 2-of-3 signatures used on chain, alerts received on Telegram. Nothing below is ticked
yet.

- [ ] `cargo test`, clippy, fmt, `forge test` green on the tagged commit; Certora rules rerun on it.
- [ ] Testnet drill on the same commit: e2e 100%, a NAV rise confirmed by the watchdog, a freeze and an owner resume.
- [ ] `scripts/mainnet_preflight.py prepare` says GO, and `deployed` after the deployment.
- [ ] Every address in `deployments/mainnet.json` checked on-chain by a second person.
- [ ] The multisigs: a 2-of-3 signature tried on a harmless call before money goes in.
- [ ] Alerts reach the Telegram chat; healthchecks fire when a machine is stopped.
- [ ] External audit findings closed (Audit Bank).

## Investing cadence and reserve

- **No reserve: 0%** (`reserve_floor_bps` 0 on the engine; team decision 2026-12-20, after a day at 1%). Everything
  is invested: a cash reserve earns nothing and exits do not need one. They are paid from what sits in the vault
  (deposits settled with them, or waiting for the sweep), else by a redemption from the
  fund; the Soroswap pool is the fast exit at market price. The multisig can set one later
  (`set_reserve_floor --bps N`) without a redeploy.
- **Investing once an hour**: each hour the keeper invests what waits above the reserve if it is 1,000 USDC or
  more (`SWEEP_EVERY`, `SWEEP_MIN` on the Fly app); less, down to 10 USDC (`SWEEP_FLOOR`), leaves after 24 h at most
  (`SWEEP_MAX_WAIT`). Batching saves the Ethereum
  transactions each investment costs (mint, approve, swap, order); the partner fills orders on its own schedule
  anyway, so investing faster earns nothing.
- **Planned daily cap: 500,000 USDC in each direction** (team decision 2026-12-21; testnet the same). The Safe's Roles
  policy bounds what is swapped, ordered and burned per day: subscriptions (USDC → AUSD swaps, bids) and exits (asks,
  AUSD → USDC swaps, burns) have separate allowances, so a day of subscriptions never holds an exit back
  (docs/TREASURY.md). Deposits on Stellar have no limit: the cap only sets how fast they reach the fund, and flows
  above it are spread over the following days.
- **Why a cap at all**: the bot key is a hot key on the keeper machine. With it, a thief can only do what the policy
  allows, but each swap may lose up to 10 bps, and a thief who moves the USDC/AUSD pool against the Safe pockets that
  loss. Without a volume cap, swap after swap would drain the Safe; with it, the worst case is 10 bps × 500,000 × 2
  directions ≈ 1,000 USDC a day, until the owners remove the bot (one transaction). Orders are pinned at NAV and
  burns go only to the Agama adapter, so they leak nothing.
- **Other limits checked**: Circle's CCTP takes up to 10,000,000 USDC per transfer (Ethereum `burnLimitsPerMessage`,
  Stellar testnet `get_max_burn_amount_per_message`, read 2026-12-21); approvals are capped at the same 500,000.
- **Changing it**: `swapPerDay`, `orderPerDay`, `burnPerDay`, `approveMax` in `evm/script/MainnetAddresses.sol`, then
  `evm/script/UpdatePolicy.s.sol` (Safe Transaction Builder, owners sign). The keeper reads the same values from
  `deployments/mainnet.json` (`treasury.policy`) and orders at most 99% of what is left over a rolling 24 h.

## Rent

Nearly all of what a transaction costs is rent on the storage it creates or extends. The rate follows the size of the
network's whole Soroban state against a target voted by the validators: 1,000 stroops per KB (the floor) up to two
thirds of the target, 10,000 at the target, then 5,000 times steeper.

Measured on 2026-12-22:

| | State / target | Rate (stroops per KB) |
|---|---|---|
| Mainnet | 1.65 / 3.0 GB, 55% | 1,000 |
| Testnet | 7.15 / 7.0 GB, 102% | about 2,950,000 |

So on testnet that day a price push cost 51 to 78 XLM and a settlement up to 283 XLM, for amounts that would be about
0.02 to 0.1 XLM at the mainnet rate. Testnet costs say nothing about mainnet costs.

Past its target, mainnet would do the same to every protocol, depositors included. The keeper reads the rate every
round:

- `network.rent` alerts from 90% of the target (off testnet);
- `xlm.low` covers every signing account, not only the reporter;
- the daily lifetime extensions are put off while the rate is above 20 times the floor, down to 30 days left.
