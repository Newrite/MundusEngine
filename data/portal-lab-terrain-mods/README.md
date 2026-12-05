# Portal Lab terrain packages

Copy `Height` and `Paint` into an installed Portal Lab's `Data/Mods`, then append `Data/Mods/Height` and `Data/Mods/Paint` to the selected profile's package list. Both directories contain ready-to-mount manifests and terrain sections. Removing a folder from the profile disables its changes.

Height and Paint depend on `mundus.base` independently. Height saves absolute heights at the garden's edge and shared corner. Paint assigns the stock blue TerrainLayer at those same vertices. The external layer example owns an additional TerrainLayer and Material used by terrain alone.

The [Height](Height/Manifest.json) and [Paint](Paint/Manifest.json) manifests mount the terrain sections produced by Editor. Copy each manifest and its `Assets` directory into a separate installed mod folder, then enable that folder in the profile.

The [verification tool](../../tools/verify_installed_terrain_mods.py) compiles the empty authoring projects, saves the edits through installed Editor, and checks that the saved operations match the distributed assets. It captures the resulting loose and packed profiles using Game and Editor. The output contains each saved package revision, the observed surface samples, and the prepared product measurements.
