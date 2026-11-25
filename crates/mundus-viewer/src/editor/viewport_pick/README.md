# Editor viewport pick tests

[tests.rs](tests.rs) checks input ordering and click cancellation when cursor
ownership, camera, room, viewport, or gesture state changes. The main
[viewport picker](../viewport_pick.rs) owns the click and depth sampling logic.
