# Terrain flight

The [flight driver](../terrain_flight.rs) drives the ordinary game and editor
camera from the first update. Coverage columns report streaming state alongside
the requested and applied poses. Standing profiles time their holds from the
applied pose. The terrain-pressure control explicitly requires a confirmed
coarse terrain core for translation and captures held checkpoints.
Set `MUNDUS_FLIGHT_TURN_COVERAGE=1` for the optional placement coverage
queries and the missing-page breakdown at turns.

[sun.rs](sun.rs) advances the authored sun azimuth for scripted runs and records
the requested and published direction with the flight row. The
flight driver owns probe timing and camera motion.
