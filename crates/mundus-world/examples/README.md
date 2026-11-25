# World probes and original corpora

Run a named example from the workspace root with `cargo run --locked -p mundus-world --example NAME -- ARGUMENTS`. Use release builds for timed work and fresh output directories for generators.

| Example | Purpose |
| --- | --- |
| [terrain_corpus](terrain_corpus.rs) | Generates a regular terrain grid of the requested dimensions for cooker and flight runs. |
| [streaming_stress_corpus](streaming_stress_corpus.rs) | Generates adjustable synthetic exterior terrain, placements, portals, and streamed resources. |
| [authoring_residency_corpus](authoring_residency_corpus.rs) | Generates independently editable spaces to test scene activation and eviction. |
| [coastal_highlands](coastal_highlands.rs) | Builds the authored Coastal scene with its source asset library and cooker, or a classification overlay. |
| [placement_page_probe](placement_page_probe.rs) | Compares near and full placement reads, or checks scene equivalence, for packed and loose mounts. |
| [check_ray_albedo](check_ray_albedo.rs) | Samples original packed mesh and texture bytes for captured ray-triangle albedo checks. |
