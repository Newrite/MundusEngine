# Forest source tests

[tests.rs](tests.rs) verifies [forest source projection](../forest_source.rs)
over whole batches, singletons, and partial sections. It checks that source
receipts change with the effective placement page, mesh binding, and accepted
residual coverage.
