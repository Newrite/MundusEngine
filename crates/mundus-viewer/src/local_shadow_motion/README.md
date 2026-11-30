# Moving local-light validation

[submission.rs](submission.rs) observes physical static and stock shadow draws
through the render schedule. [Depth sampling](submission/depth.rs) reads the
same bound point faces and spot slice in the observed graph submit. Receiver
and control pixels verify the lighting separately from the depth samples and
timer resolution. [Fixture setup and route](../local_shadow_motion.rs)
