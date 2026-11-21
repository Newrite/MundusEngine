# Bevy Wilderness in Mundus

The renderer source and MIT license come from [stevesloan/bevy_wilderness at 324ef095](https://github.com/stevesloan/bevy_wilderness/tree/324ef095dd759e49ad4f0c3431a6892584760d4d). The crate uses the workspace Bevy 0.20.1 build.

Mundus uses `StreamedTerrainPlugin`. A main or portal room publishes bounded, independently resident refinement cuts. The streamed adapter uses the Wilderness flat indexed grid builder and shares one geometry allocation for each distinct connectivity and lattice shape. A page revision supplies a GPU texture with local positions/heights, halo normals, authored material colors and grass coverage. Forward and shadow/prepass stages evaluate the same displaced page. The forward pass uses the upstream terrain lighting with the host's directional shadows. Explicit displaced bounds travel with the page.

The standard clipmap plugin uses one complete height image, camera-following rings and a procedurally composited texture clipmap. Mundus supplies indexed authored materials and stitched page cuts directly. VFS admission, editor publication and space/render-layer ownership live in the viewer.
