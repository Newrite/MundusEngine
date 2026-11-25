# Moving local-light validation

[submission.rs](submission.rs) observes physical static and stock shadow draws
through the render schedule. Its readback distinguishes command selection from
submitted coverage. [Fixture setup and route](../local_shadow_motion.rs)
