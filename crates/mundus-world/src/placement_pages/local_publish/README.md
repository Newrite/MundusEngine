# Restartable local placement pages

[persistent.rs](persistent.rs) owns packed-source provenance, per-space private page state, reopening, and repair. The source stack stays immutable. A private manifest identifies the owner and the current source cut. Publication uses the VFS predecessor check and rechecks the source before committing effective pages.

[tests.rs](tests.rs) covers moved rows, source/mod precedence, removal, competing writers, admission, and persistent reuse. Publication setup and budgets are in [local_publish.rs](../local_publish.rs).
