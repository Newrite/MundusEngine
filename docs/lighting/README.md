# Lighting and reflections

The viewer combines authored sun and point/spot lights with Bevy PBR. The game and editor read effective records through the same VFS. Renderer preparation and device capabilities determine which effects and sources can contribute to each view.

- [Shadow architecture and native evidence](shadows.md)
- [Deferred lighting and HLOD acceptance](acceptance.md)
- [Quality profiles and effect controls](settings.md)
- [Native fixtures and reducers](validation/README.md)

The dynamic shadow goal is paused after the ordinary Coastal C3 LOD/HLOD integration and the last Original and Expanded native runs. The separate full lighting acceptance remains open. Dense masked C3 geometry and command recording at the Expanded first right turn are the largest measured remaining costs in that shadow workload. Continuous low-sun receiver quality, live C3 response to editor undo/redo and matched quota recovery still need evidence. Earlier GI, AO, fog and reflection pilots cover narrower cases.

The [viewer renderer](../../crates/mundus-viewer/src/render/) owns actual shadow and effect dispatch, and [RTGI](../../crates/mundus-viewer/src/rtgi/) owns ray geometry, field generations and receiver admission. The published lighting controls and shipped presets live alongside the code and authored records. Read the [project reference index](../references/INDEX.md) for the local lighting recovery and HLOD research bundles when working on their design.
