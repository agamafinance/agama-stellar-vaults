# Pre-audit artefacts

- `Agama-STRIDE-Threat-Model.pdf` / `STRIDE.md`: STRIDE threat model (100% Tenka tkUSD scope) with data flow
  diagram (`dataflow.dot`, rendered to `dataflow.png` / `dataflow.svg` with Graphviz). `./build-pdf.sh` rebuilds
  the PDF from the markdown (pandoc, then headless Chrome).
- `scout-report.md`: CoinFabrik Scout 0.3.17 (Soroban SDK 28) on the five contract crates, December 2026:
  0 critical, 0 medium, 0 minor, 0 enhancement. The `tests/integration` crate is test-only and out of scope.
  Scout 0.3.17 needs a one-line local fix to build (`dylint_internal` 4.1.2 clones rust-clippy `master`, now
  `main`; CoinFabrik/scout-audit#350), which is why it runs locally rather than in CI for now.
