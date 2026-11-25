# Source-reading notes

These examples document particular implementations. Use their versions and source contracts when comparing them with Mundus.

## Streaming and terrain

- In [Flax texture streaming](../../examples/flaxengine/Source/Engine/Graphics/Textures/StreamingTexture.cpp), `UpdateAllocation` can resize an image, transfer overlapping mip levels, and publish it from `OnSync`. A standalone nonzero residency downgrade in `CreateStreamingTask` remains a separate incomplete branch. [`Content.cpp`](../../examples/flaxengine/Source/Engine/Content/Content.cpp) handles asset unloading separately from GPU downscaling.
- [Flax `TerrainChunk`](../../examples/flaxengine/Source/Engine/Terrain/TerrainChunk.cpp) passes neighboring LOD to the terrain draw. Compare boundary handling with the [geometry clipmap paper](../../materials/geometry-and-terrain/terrain/gpugcm.pdf) and selection with [bevytiles](../../examples/bevytiles/README.md).
- [Big Space](../../examples/big_space/src/grid/) addresses coordinate precision with integer cells and local transforms. The [open-world streaming proposal](https://github.com/aevyrie/big_space/issues/35) is separate from the coordinate model. [Chris Biscardi’s Bevy terrain example](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/300957d56b172d26709036f109ea99bc15bbb547/src/main.rs#L303-L424) is a worked example of background terrain generation.

## Import validation

- In [Mutagen `OverrideMixIns.cs`](../../examples/Mutagen/Mutagen.Bethesda.Core/Extensions/OverrideMixIns.cs), the iterator claims the winning `FormKey` before filtering deleted records. A deleted winner suppresses older overrides.
- Inspect [nifly’s bone weight extraction](../../examples/nifly/src/NifFile.cpp), [NifSkope’s skin partitions](../../examples/nifskope/src/gl/bsshape.cpp), and [BodySlide’s TRI definitions](../../examples/BodySlide-and-Outfit-Studio/src/files/TriFile.h) for weights, bone partitions and position or UV morphs. [ByroRedux’s archive notes](../../examples/ByroRedux/docs/engine/archives.md) distinguish BSA files from the BA2 general and streamed texture formats.
