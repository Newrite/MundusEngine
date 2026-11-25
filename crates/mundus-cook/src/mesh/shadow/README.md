# Derived rigid caster compilation

[shadow.rs](../shadow.rs) compiles an exact welded source stream and manages incremental cache publication. It checks current packed source and supported material behavior before reusing a product. When alternates are unavailable, an applicable exact stream can still be reused.

- [generated.rs](generated.rs) builds an optional opaque alternate and requires surface certification. [Certification](generated/README.md)
- [offline.rs](offline.rs) prewarms the shared cache for packed inputs.
- [tests.rs](tests.rs) covers exact coverage, alpha seams, source overrides, interruption, and retry behavior.

[World caster schema](../../../../mundus-world/src/shadow_geometry.rs)
