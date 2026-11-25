# Ray batch sizing

[batches.rs](batches.rs) estimates and limits trace groups per dispatch using comparable measured workloads. [gpu.rs](../gpu.rs) owns the actual scene build, dispatch, and timing readback.
