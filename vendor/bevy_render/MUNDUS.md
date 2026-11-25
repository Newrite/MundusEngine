# Bevy renderer source

The workspace lockfile controls dependency resolution. [Local patch contracts and provenance](../README.md)

The render diagnostic recorder preserves each recording thread's nested span order when a different thread closes a span. The headless regression `closing_another_thread_preserves_nested_pass_query_order` exercises the production removal function. [Recorder](src/diagnostic/internal.rs) · [Regression](src/diagnostic/internal/open_spans.rs)

From the repository root, use the pinned Rust toolchain to compile and run the isolated standard-library regression.

```powershell
New-Item -ItemType Directory -Force target | Out-Null
rustc --edition 2024 --test vendor/bevy_render/src/diagnostic/internal/open_spans.rs -o target/span-order-test.exe
& ./target/span-order-test.exe
```
