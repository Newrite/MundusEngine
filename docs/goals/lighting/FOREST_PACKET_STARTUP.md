# Forest CPU packets in game startup

The optional packed `settings/forest-node-packets.json` version 1 record selects a world, space and profile, explicit rigid base IDs, one authored mesh LOD and signed 256 m `startup_parents`. Each parent packet shares rows with its four 128 m children. The limits cover source placement reads, decoded row and working memory, product and staging bytes, publication writes, metadata and jobs per window. An empty parent list disables startup work for that profile.

The game uses the same sealed placement source for the worker and ordinary room streaming. The worker verifies a warm packet or cooks a missing packet in the private store. It publishes changed parents together. The game reports `forest CPU node packets ready` after the room has mounted the exact accepted source. Ordinary rendering continues through the existing path.

## Coastal smoke

Run the viewer built from this source. Use a fresh private cache path for the cold run, keep that path for the warm and mod runs, and close each viewer after its readiness line.

```powershell
$project = 'F:/MundusEngine'
$viewer = 'F:/path/to/mundus-viewer.exe'
$inputs = "$project/artifacts/lighting/recovery/resume-v2/main-lod-census/forest-cec9d88/forest-startup-inputs"
$placementPolicy = "$project/.worktrees/lighting-hlod-modern-verify/artifacts/lighting/recovery/packed-placement-water-off-f2da910/fixture/policy-pack"
$cache = "$project/artifacts/forest-packet-startup-smoke-private"
$game = @(
    '--pack', "$project/target/cooked-placement-pages/coastal-pack",
    '--pack', "$project/artifacts/rtgi-120/far-sun-runtime/spawn-pack",
    '--pack', "$project/artifacts/rtgi-120/sun-horizon-wide/union-pack",
    '--pack', $placementPolicy,
    '--config', "$inputs/viewer-config.json"
)

# Cold, then repeat the same command for warm.
& $viewer @game --pack "$inputs/policy-pack" --hlod-cache $cache

# Modded startup in the same cache.
& $viewer @game --pack "$inputs/policy-pack" --pack "$inputs/mod-pack" --hlod-cache $cache

# Policy-absent control.
& $viewer @game --hlod-cache $cache
```

The cold run expects three products with rows `[1302, 1702, 310]` in parent order `[32,19]`, `[33,19]`, `[37,20]`. The warm run expects three warm nodes, zero source placement bytes and zero catalog bytes. The mod moves the real valley oak crown and trunk into `[32,19]`. That run expects one warm node, two dirty nodes, five written entries and rows `[1304, 1700, 310]`. Repeating the modded run expects zero source placement or catalog bytes. The control expects ordinary room startup without a forest readiness line.
