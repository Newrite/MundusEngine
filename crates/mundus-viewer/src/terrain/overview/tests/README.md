# Live terrain overview tests

[editor.rs](editor.rs) covers seam admission and publication when preparation
spans frames, either budget holds, undo supersedes a pending upload, or a
previously dormant page returns. [Shared overview test harness](../tests.rs)
