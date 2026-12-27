# Agama Stellar Vaults

Private credit yield vaults on Stellar, built on standards so they are simple to audit.

> **Status.** Deployed on Stellar mainnet on 2026-12-23, open to deposits since
> 2026-12-26 up to 5,000 USDC for the whole vault. Not audited yet. It holds
> the team's own USDC, of which about 15 are in Etherfuse CETES ([first allocation](docs/MAINNET.md#first-allocation-2026-12-26)). [Addresses](docs/MAINNET.md) · [App](https://app.agama.finance/stellar) ·
> [Documentation](https://docs.agama.finance)

Users deposit USDC and receive **agUSD**, the vault share. agUSD is a **SEP-56** tokenized vault
(the Stellar equivalent of ERC-4626) and a **SEP-41** token, built on the
[OpenZeppelin Stellar Contracts](https://github.com/OpenZeppelin/stellar-contracts) library. It is the only
token in the protocol: yield shows up as a rising share price. There is no 1:1 dollar token and no staking step.

```mermaid
flowchart LR
    U[User]
    subgraph Stellar
        V["agUSD Vault<br/>SEP-56 + SEP-41<br/>requests settled at a valuation"]
        E["Allocation Engine<br/>reserve floor · caps"]
        PC["Private credit adapter<br/>cap 100%"]
        EF["Etherfuse adapter<br/>Stablebonds · cap 15%"]
        O["Agama Oracle · SEP-40<br/>fund share + bond feeds"]
        P["Soroswap pool<br/>agUSD / USDC"]
    end
    subgraph Ethereum
        S["Agama Safe<br/>Zodiac Roles"]
        F["Partner fund<br/>tokenized private credit"]
    end
    subgraph Off-chain
        K["Keeper<br/>(reporter, curator, operator)"]
        G["Guardian watchdog"]
    end
    U -- "request · claim" --> V
    U -. "sell agUSD at market" .-> P
    V -- "total_value()" --> E
    E -- "release / allocate" --> V
    E --> PC
    E --> EF
    PC -- "USDC via CCTP" --> S
    S -- "USDC back via CCTP" --> PC
    S -- "subscribe / redeem" --> F
    PC -- "lastprice" --> O
    EF -- "lastprice" --> O
    K -- "fund NAV (Ethereum RPC quorum) · bond price (Etherfuse sources)" --> O
    K -- "propose_valuation · claims · allocate · dispatch · partner orders" --> V
    G -- "checks NAV and Safe = adapter · can freeze" --> O
    G -- "recomputes each valuation; settles it" --> V
```

| Contract | Path | Standards |
| --- | --- | --- |
| agUSD vault | `contracts/vault` | SEP-56 and the full SEP-41 surface, `burn`/`burn_from` included (OZ `FungibleVault`, `FungibleToken`, `TotalSupply`), ERC-7540-style asynchronous deposits and redemptions; OZ `Ownable`, `Pausable` |
| Allocation Engine | `contracts/allocation-engine` | OZ `Ownable`, `Pausable` |
| Oracle | `contracts/oracle` | SEP-40, OZ `Ownable` |
| Private credit adapter | `adapters/private-credit` | `StrategyAdapter`, reads SEP-40 |
| Etherfuse Stablebond adapter (15% cap on mainnet, about 15 USDC invested) | `adapters/etherfuse` | `StrategyAdapter`, reads SEP-40 |
| Shared interfaces | `crates/agama-interfaces` | SEP-40 types, adapter / engine / vault clients |

- Mainnet, what is deployed and what is left to open it: [`docs/MAINNET.md`](docs/MAINNET.md)
- What not to forget when the contracts are redeployed after the audit: [`docs/REDEPLOY.md`](docs/REDEPLOY.md)
- How it works: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md); the vault's interface: [`docs/ASYNC_VAULT.md`](docs/ASYNC_VAULT.md)
- Trust model, invariants and open points for the audit: [`docs/SECURITY.md`](docs/SECURITY.md)
- Owner multisig, guardian, adapter split, price bound and Safe reconciliation: [`docs/GOVERNANCE.md`](docs/GOVERNANCE.md)
- Ethereum treasury (Safe + Zodiac Roles): [`docs/TREASURY.md`](docs/TREASURY.md)

## Build and test

Requires Rust (see `rust-toolchain.toml`) and `stellar-cli` ≥ 25.2 (soroban-sdk 28 builds contracts through it).

```sh
stellar contract build      # all contracts -> target/wasm32v1-none/release/*.wasm
cargo test --workspace      # unit + integration tests
python3 -m unittest discover -s scripts/tests                                  # keeper, watchdog, settlement tooling
cd evm && SEPOLIA_RPC_URL=https://ethereum-sepolia-rpc.publicnode.com forge test   # treasury; fork tests are skipped without it
```

## Check mainnet yourself

Read only, no key needed:

```sh
stellar network add mainnet --rpc-url https://mainnet.sorobanrpc.com \
  --network-passphrase "Public Global Stellar Network ; September 2015"      # once
python3 scripts/monitor.py --deployment deployments/mainnet.json             # owners, roles, code, cap, balances, multisigs, Safe
shasum -a 256 target/wasm32v1-none/release/agama_*.wasm                      # after the build: equal to "wasm" in deployments/mainnet.json
```

Testnet: [`scripts/deploy-testnet.sh`](scripts/deploy-testnet.sh) deploys and wires everything (addresses in
[`deployments/testnet.json`](deployments/testnet.json)); [`scripts/testnet_battery.py`](scripts/testnet_battery.py)
runs the end-to-end battery against it ([last run](deployments/testnet-battery.log), 2026-12-23, on the current contracts).

- Keeper (price relays, valuations, claims): `python3 scripts/keeper.py` (`--once` for a single round)
- Testnet keeper and watchdog, and mainnet monitoring, on Fly.io: [`deploy/fly`](deploy/fly/README.md)
- The partner source review vs deployed contracts: [`docs/PARTNER_VERIFICATION.md`](docs/PARTNER_VERIFICATION.md)

## License

Apache-2.0
