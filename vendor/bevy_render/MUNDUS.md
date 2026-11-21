# Bevy renderer source

This directory vendors the published `bevy_render` 0.20.1 crate. Its archive SHA-256 is `0c74591faf8ff1b84beb59e93f05b233a03c62d1cbc446874bd2231b72dde184`. The archive identifies upstream commit `a0577b5c6a7b208719dd761c5c6a7a539e472a97` and path `crates/bevy_render`. The workspace lockfile controls dependency resolution.

The local change preserves each recording thread's nested span order when a different thread closes a span. It affects the render diagnostic recorder in `src/diagnostic/internal.rs`. Its headless regression, `closing_another_thread_preserves_nested_pass_query_order`, exercises the production removal function in `src/diagnostic/internal/open_spans.rs`.

From this directory, `rustc +1.99.1 --edition 2024 --test src/diagnostic/internal/open_spans.rs -o span-order-test.exe` builds the isolated regression using the standard library. Run `./span-order-test.exe` to check the query and time-span pairing.
