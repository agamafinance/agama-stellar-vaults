# Agama Stellar Vaults

Private credit yield vaults on Stellar, built on standards so they are simple to audit.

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
        EF["Etherfuse adapter<br/>Stablebonds · cap 0%"]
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
    G -- "recomputes and settles the valuation" --> V
```

| Contract | Path | Standards |
| --- | --- | --- |
| agUSD vault | `contracts/vault` | SEP-56 and the full SEP-41 surface, `burn`/`burn_from` included (OZ `FungibleVault`, `FungibleToken`, `TotalSupply`), ERC-7540-style asynchronous deposits and redemptions; OZ `Ownable`, `Pausable` |
| Allocation Engine | `contracts/allocation-engine` | OZ `Ownable`, `Pausable` |
| Oracle | `contracts/oracle` | SEP-40, OZ `Ownable` |
| Private credit adapter | `adapters/private-credit` | `StrategyAdapter`, reads SEP-40 |
| Etherfuse Stablebond adapter (0% cap) | `adapters/etherfuse` | `StrategyAdapter`, reads SEP-40 |
| Shared interfaces | `crates/agama-interfaces` | SEP-40 types, adapter / engine / vault clients |

- **On Stellar mainnet since 2026-12-23**, closed to outside deposits until the audit and the partner's production launch:
  addresses and transactions in [`docs/MAINNET.md`](docs/MAINNET.md); app: https://app.agama.finance/stellar
- How it works: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md); the vault's interface: [`docs/ASYNC_VAULT.md`](docs/ASYNC_VAULT.md)
- Trust model, invariants and open points for the audit: [`docs/SECURITY.md`](docs/SECURITY.md)
- Owner multisig, guardian, adapter split, price bound and Safe reconciliation: [`docs/GOVERNANCE.md`](docs/GOVERNANCE.md)
- Ethereum treasury (Safe + Zodiac Roles): [`docs/TREASURY.md`](docs/TREASURY.md)

## Build and test

Requires Rust (see `rust-toolchain.toml`) and `stellar-cli` ≥ 25.2 (soroban-sdk 28 builds contracts through it).

```sh
stellar contract build      # all contracts -> target/wasm32v1-none/release/*.wasm
cargo test --workspace      # unit + integration tests
```

Testnet: [`scripts/deploy-testnet.sh`](scripts/deploy-testnet.sh) deploys and wires everything (addresses in
[`deployments/testnet.json`](deployments/testnet.json)); [`scripts/testnet_battery.py`](scripts/testnet_battery.py)
runs the end-to-end battery against it ([last run](deployments/testnet-battery.log)).

- Keeper (price relays, valuations, claims): `python3 scripts/keeper.py` (`--once` for a single round)
- Testnet keeper and watchdog, and mainnet monitoring, on Fly.io: [`deploy/fly`](deploy/fly/README.md)
- Public documentation: https://docs.agama.finance
- The partner source review vs deployed contracts: [`docs/PARTNER_VERIFICATION.md`](docs/PARTNER_VERIFICATION.md)

## License

Apache-2.0
