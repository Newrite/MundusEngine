# Coastal streaming corpus

- [main.rs](main.rs) parses the workload, generates or verifies a corpus, and orchestrates staging.
- [settings.rs](settings.rs) supplies the scene settings for the corpus.
- [assets.rs](assets.rs) prepares deterministic authored mesh and texture products and checks reusable inputs.
- [evidence.rs](evidence.rs) validates packed output and writes workload metadata used by the harness.

The generated fixture supplies data and scale for the production cooker and viewer. Its dimensions are inputs to the workload.
