# Render pass observations

[pass_rows.rs](../pass_rows.rs) correlates optional render instrumentation with the extracted flight row and confirmed queue submission.

- [lighting.rs](lighting.rs) reduces raw tick intervals and unions overlapping lighting observations within a submission.
- [memory.rs](memory.rs) captures optional allocator census data after submission without a GPU wait.
- [views.rs](views.rs) attributes raw passes to view roles such as the main eye, mirrors, or scene cubemap faces.
