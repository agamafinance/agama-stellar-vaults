# Agama Stellar Vaults

Private credit yield vaults on Stellar, built on standards so they are simple to audit.

Users deposit USDC and receive **agUSD**, the vault share. agUSD is a **SEP-56** tokenized vault
(the Stellar equivalent of ERC-4626) and a **SEP-41** token, built on the
[OpenZeppelin Stellar Contracts](https://github.com/OpenZeppelin/stellar-contracts) library. It is the only
token in the protocol: yield shows up as a rising share price. There is no 1:1 dollar token and no staking step.

```mermaid
flowchart LR
    U[User] -- "USDC deposit / agUSD redeem (SEP-56)" --> V["agUSD Vault<br/>SEP-56 + SEP-41<br/>FIFO redemption queue"]
    V -- "total_value()" --> E["Allocation Engine<br/>reserve floor · caps"]
    E -- "release / allocate" --> V
    E --> PC["Private credit adapter<br/>fund share (Ethereum, via CCTP)"]
    PC -- "lastprice (SEP-40)" --> O["Agama Oracle<br/>SEP-40 · FSHARE feed"]
    R[Reporters] -- "set_price" --> O
```

| Contract | Path | Standards |
| --- | --- | --- |
| agUSD vault | `contracts/vault` | SEP-56 and the full SEP-41 surface, `burn`/`burn_from` included (OZ `FungibleVault`, `FungibleToken`, `TotalSupply`), plus an ERC-7540-style redemption queue; OZ `Ownable`, `Pausable` |
| Allocation Engine | `contracts/allocation-engine` | OZ `Ownable`, `Pausable` |
| Oracle | `contracts/oracle` | SEP-40, OZ `Ownable` |
| Private credit adapter | `adapters/private-credit` | `StrategyAdapter`, reads SEP-40 |
| Etherfuse Stablebond adapter (0% cap) | `adapters/etherfuse` | `StrategyAdapter`, reads SEP-40 |
| Shared interfaces | `crates/agama-interfaces` | SEP-40 types, adapter / engine / vault clients |

- How it works: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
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

- Keeper (price relays + redemption queue): `python3 scripts/keeper.py` (`--once` for a single round)
- Testnet keeper in production on Fly.io: [`deploy/fly`](deploy/fly/README.md)
- The partner source review vs deployed contracts: [`docs/PARTNER_VERIFICATION.md`](docs/PARTNER_VERIFICATION.md)

## License

Apache-2.0
