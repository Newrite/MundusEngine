# mundus-viewer

The native Bevy application for walking a world, editing an authoring baseline,
and capturing repeatable runtime diagnostics. All three entry points use the
same application and world streaming systems. See the [workspace launch
commands](../../README.md) and run `cargo run --locked -p mundus-viewer -- --help`
for mode-specific flags.

- [Application and subsystem map](src/README.md)
- [Standalone graphics fixtures](examples/README.md)
- [Binary and shader integration tests](tests/README.md)

`Cargo.toml` pins Bevy and the local graphics extensions. Optional build features
provide Tracy instrumentation (`tracy`), the allocator comparison
(`allocator-mimalloc`), and NVIDIA DLAA (`dlaa`). `rtgi-reference` also
builds Solari support for the native reference example. It implies `dlaa`.
