# Viewer integration tests

- [config_cli.rs](config_cli.rs) runs the binary to verify early config and
  feature errors before worlds are opened.
- [editor_cli.rs](editor_cli.rs) checks baseline and route validation and
  verifies that saved edits survive invalid launch attempts.
- [wilderness_shader.rs](wilderness_shader.rs) checks assembly and validation
  without a GPU device for terrain, grass, and stock renderer shaders. The
  stock motion prepass check covers storage and uniform morph history.

Run the package tests with `cargo test --locked -p mundus-viewer`. Native
graphics fixtures have their own invocation and hardware requirements.
[Examples](../examples/README.md)
