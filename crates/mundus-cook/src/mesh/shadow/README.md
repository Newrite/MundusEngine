# Derived rigid caster compilation

[shadow.rs](../shadow.rs) compiles an exact welded source stream and manages incremental cache publication. It checks current packed source and supported material behavior before reusing a product. When alternates are unavailable, an applicable exact stream can still be reused.

Packed prewarming collects depth layouts from each draw part's effective LOD materials. A named Model slot contributes its own rigid mesh. Opaque bark uses positions, and alpha-masked leaves use positions and UVs. Bases that share a slot mesh and depth layout share the compact stream. The draw samples its currently bound alpha texture and cutoff, so a change to texture RGB leaves the compact geometry valid.

Packed game startup uses the same compiler for the effective forest base roster. Validation tries mounted products, the private cache, and distributed sidecars before compiling a missing layout. One product contains every exact tier for its mesh and any certified alternate.

- [generated.rs](generated.rs) builds an optional opaque alternate and requires surface certification. [Certification](generated/README.md)
- [offline.rs](offline.rs) prewarms the shared cache for packed inputs.
- [tests.rs](tests.rs) covers exact coverage, alpha seams, source overrides, interruption, and retry behavior.

Packed cooking publishes the source pack before prewarming `<source-pack>.shadow-geometry-v3`. Rebuild older caches. To build or retry the cache independently, run the following command with the same ordered overlays as the viewer. Keep the cache path separate from the sources.

```text
mundus-cook shadow-geometry <private-pack> <source-pack> [overlay-pack ...]
```

A packed capture pins the source catalogs. A loose or mixed capture takes an immutable copy of the winning mesh. An edit can leave derived bytes reusable, but installation still checks the current source revision and stock tier fingerprint. [Source capture](../../../../mundus-world/src/shadow_geometry/source.rs) · [World caster schema](../../../../mundus-world/src/shadow_geometry.rs) · [Shadow selection and fallback](../../../../../docs/lighting/shadows.md)
