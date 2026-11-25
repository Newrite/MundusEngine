# Placement spatial index tests

[tests.rs](tests.rs) compares [spatial queries](../spatial.rs) with brute-force
projection for main, portal, and prefetch views. Cases cover conservative
subtree bounds, extreme projections, original ordinals, and exact-test
pruning.
