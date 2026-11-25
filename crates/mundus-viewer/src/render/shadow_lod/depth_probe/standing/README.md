# Standing shadow captures

[standing.rs](../standing.rs) takes observations during the native stationary hold. The route owns pilot motion.

- [masks.rs](masks.rs) captures prepared alpha-mask draw evidence. [D32 replay](masks/README.md).
- [planar.rs](planar.rs) pairs the ordinary planar HDR export with a composited water receiver sample from the same command buffer.
