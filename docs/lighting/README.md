# Lighting and reflections

The viewer combines authored lighting with Bevy PBR. The game and editor resolve effective world and quality records through the same VFS. Per-view readiness, device capabilities and quality settings determine which effects contribute.

- [Dynamic shadow ownership and fallback](shadows.md)
- [Lighting settings and capabilities](settings.md)
- [Lighting, shadow and spatial HLOD acceptance](acceptance.md)
- [Native fixtures and reducers](validation/README.md)

The [viewer renderer](../../crates/mundus-viewer/src/render/README.md) owns shadow and effect dispatch. [RTGI](../../crates/mundus-viewer/src/rtgi/README.md) owns ray geometry, field generations and receiver admission. [Project state](../STATE.md) describes the scope of production integration. The [reference index](../references/INDEX.md) lists research and source checkouts.
