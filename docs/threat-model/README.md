# Pre-audit artefacts

- `Agama-STRIDE-Threat-Model.pdf` / `STRIDE.md`: STRIDE threat model with data flow diagram.
- `scout-report.md`: CoinFabrik Scout 0.3.17 (Soroban SDK 28) on all six contract crates, December 2026:
  0 critical, 0 medium, 0 minor, 0 enhancement. The `tests/integration` crate is test-only and out of scope.
  Scout 0.3.17 needs a one-line local fix to build (`dylint_internal` 4.1.2 clones rust-clippy `master`, now
  `main`; CoinFabrik/scout-audit#350), which is why it runs locally rather than in CI for now.
