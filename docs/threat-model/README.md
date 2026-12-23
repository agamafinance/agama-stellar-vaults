# Pre-audit artefacts

- `Agama-STRIDE-Threat-Model.pdf` / `STRIDE.md`: STRIDE threat model of the deployed contracts with data flow
  diagram (`dataflow.dot`, rendered to `dataflow.png` / `dataflow.svg` with Graphviz). `./build-pdf.sh` rebuilds
  the PDF from the markdown (pandoc, then headless Chrome).
- `scout-report.md`: CoinFabrik Scout 0.3.17 (Soroban SDK 28), run of 2026-12-10: before the asynchronous vault and without
  the Etherfuse adapter. Its raw hits are triaged in `scout-triage.md`: one real finding, low, fixed; the others are false
  positives or informational. It has to be run again on the deployed code.
  Scout 0.3.17 needs a one-line local fix to build (`dylint_internal` 4.1.2 clones rust-clippy `master`, now
  `main`; CoinFabrik/scout-audit#350), which is why it runs locally rather than in CI for now.
