# Coastal Highlands streaming corpus

The expanded Coastal Highlands authoring mount adds 3,072 procedural stone meshes and 4,608 independently addressable textures. Authored mesh LODs use progressively coarser surface meshes of the same seeded shape. Normal-mapped meshes include tangent frames at every LOD. Texture inputs use RGB8 and RGBA8 PNGs with square, rectangular, and odd-sized resolutions and full mip chains. The expansion includes opaque, masked, and blended placements, repeated mesh/material instances, and distinct meshes that share a color texture.

The generator reads the original Coastal authoring mount and writes a new one. It appends the new assets and placements and sizes the expanded mount's authored world-index and editor provenance read grants from the resulting records. Staged mesh JSON and PNG inputs go through the ordinary `mundus-cook` asset converters. Each worker prepares one asset pair at a time, and world records and source digests are written in asset ID order. Generate any positive number of pairs with `--assets`. `--seed` changes the geometry, pixels, and positions. `--jobs` controls the worker count and defaults to at most four.

The World V8 generator cooks 3,072 RGBA8 sRGB color textures, 768 linear RG8 tangent-space normal maps, and 768 linear RGBA8 metallic/roughness maps. The metallic/roughness texture stores roughness in G and metallic in B. One eighth of the meshes use all three texture slots. The corpus also contains meshes with just one of the additional maps and meshes with only base color. Use a viewer built with World V8 material streaming for the native scenarios.

## Build and verify

Start with a current V8 [Coastal Highlands authoring mount](COASTAL_HIGHLANDS.md#сборка), including the regular packed-placement and forest settings. In PowerShell, choose an existing parent directory and a fresh expanded directory outside the input mount.

```powershell
cargo build --locked --offline --release -p mundus-cook --bin mundus-cook --example coastal_streaming_corpus
$inputMount = 'local-data/coastal-continental-replay/authoring'
$expanded = 'local-data/coastal-expanded'
$target = 'target/release'
$corpus = "$target/examples/coastal_streaming_corpus.exe"
$cooker = "$target/mundus-cook.exe"

& $corpus generate $inputMount $expanded --jobs 3
& $cooker --placement-pages --authoring-provenance "$expanded/authoring" "$expanded/pack"
& $corpus verify "$expanded/authoring" "$expanded/pack" > "$expanded/verification.json"
```

`generation.json` records BLAKE3 digests over the ordered per-asset mesh JSON and PNG digests. Use the same Rust toolchain and target for exact byte comparisons. The packed verifier compares authoring and cooked asset descriptors, reads each generated payload from the packed VFS, and checks its bytes against the loose converter output and catalog fingerprint. It fails on duplicate generated mesh or texture payloads, invalid mesh LODs or mip chain sizes, and generated assets unused by packed placement pages. Its report also contains the sorted source and pack manifest digests, the active catalog digest, and counts for resource sizes, detail levels, materials, and positions along the route.

## Streaming scenarios

The generator places assets on dry terrain across the full map. Half the primary placement attempts fall on both sides of the existing flight path, from 65 m to 1 km off its axis. Attempts with inadequate dry ground fall back to the world-wide sample. The report counts the placements in the resulting full-width corridor and across 32 longitudinal segments. These counts describe positions. The flight still chooses visible detail and memory demand through the ordinary viewer.

For moving demand, use the Coastal `sweep` profile with at least two laps and compare equivalent checkpoints on each return. For temporary loss of view, use `snap-turn` on the same pack and preset. Use the expanded pack with `--hlod-editor-base` when opening its loose authoring mount in the editor. Use the original pack and original authoring source for startup comparisons.

```powershell
$viewer = "$target/mundus-viewer.exe"
$config = 'config/viewer-coastal-continental.json'

& $viewer --pack "$expanded/pack" --config $config --terrain-flight-route "$expanded/sweep" --flight-profile sweep --flight-laps 2 --flight-speed 150 --flight-pitch -4 --flight-altitude 250 --flight-sweep-rise 180
& $viewer --pack "$expanded/pack" --config $config --terrain-flight-route "$expanded/snap-turn" --flight-profile snap-turn --flight-pitch -4 --flight-altitude 250
& $viewer --loose "$expanded/authoring" --config $config --editor "$expanded/edits" --hlod-editor-base "$expanded/pack" --hlod-cache "$expanded/hlod-cache"
```

The [native memory pressure route](../adaptive-memory/STATE.md) can apply and recover controlled limits in the ordinary game or editor session. At `5fce4266`, the viewer accepts that route on ordinary launches and the sweep and snap-turn routes on diagnostic launches. Measuring pressure changes during automated traversal requires combining the controls in the viewer.
