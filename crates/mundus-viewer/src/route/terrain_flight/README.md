# Terrain flight

The [flight driver](../terrain_flight.rs) drives the ordinary game and editor
camera from the first update. Coverage columns report streaming state alongside
the requested and applied poses. Standing profiles time their holds from the
applied pose. The terrain-pressure control explicitly requires a confirmed
coarse terrain core for translation and captures held checkpoints.
Set `MUNDUS_FLIGHT_TURN_COVERAGE=1` for the optional placement coverage
queries and the missing-page breakdown at turns.

For startup measurements use `--flight-profile startup-turn` on the packed
Game path. The launch pose is the west-facing snap-turn pose. The first
gameplay update after the primary-window loaded-frame receipt applies the
east-facing pose at the same position. The route holds it for three seconds
before exiting. The profile uses the standard terrain flight controls with
fixed grass and water animation and flight grass statistics. Its startup log
records readiness generation, render dimensions and the primary-window
handoff. `first_turn_applied` joins the pose change to the
app frame and flight row. For display timing run with the ordinary viewer
configuration and leave optional diagnostics, fixtures and pressure scripts
disabled.

[focus.rs](focus.rs) records the initial native window state and subsequent
changes in `window_focus.csv`. Each sample includes the primary window and
application focus, the effective Winit update mode and its reactive settings,
and the Windows foreground PID. `elapsed_ms` uses the flight clock and
`flight_row` gives the most recent recorded row, or zero before the first row.

[sun.rs](sun.rs) advances the authored sun azimuth for scripted runs and records
the requested and published direction with the flight row. The
flight driver owns probe timing and camera motion.
