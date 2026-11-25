# Flight sun motion

[sun.rs](sun.rs) advances the authored sun azimuth for scripted runs and records
the requested and published direction with the flight row. The
[flight driver](../terrain_flight.rs) owns probe timing and camera motion.
