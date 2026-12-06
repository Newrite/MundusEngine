# Frame diagnostics

Build `mundus-viewer` with `--features render-debug` to enable these views. The
installed Editor's **View** menu shows a full viewport channel or the same-frame
tiles. Hover over the viewport or a tile to inspect the raw value, target
coordinates, and stable authored placement key when one resolves. **Live
scene** releases the diagnostic display. **Save frame capture** samples the
next available frame and saves it under `Screenshots/render-debug`.

Development Game can take a capture with F9 after a launch with
`--render-debug-runtime Screenshots/Diagnostics`. Set the available channels at
launch. With `--headless`, a runtime capture is requested once at readiness.
A one-shot capture waits for the main view to be ready and exits:

```text
Game.exe --headless --render-debug Screenshots/Diagnostics --render-debug-modes final,depth,id,ao --render-debug-depth 0,50 --render-debug-pixel 525,405
```

Add `--editor-browse` to use the installed Editor's actual viewport and a preset
profile. The optional pixel argument is repeatable and uses coordinates relative
to the physical viewport with its origin at the top left. The default control
is the center pixel. The default channels are the four in the example. The
default depth visualization spans 0 to 50 metres. Installed output paths are
relative to the install unless given as absolute paths inside it.

Each capture writes one directory containing a PNG per mode, the combined
`tiles.png` for batches, and `frame.json`. The JSON records camera
identity, pose and projection, the physical target, viewport and main-pass
extents, source render frames, availability, scale, and raw control samples.
Camera matrices use column-major order. Tile offsets and controls refer to the
same sampled camera frame.

| Channel | Source and coverage |
| --- | --- |
| Final | The main eye's postprocessed color before the UI. Output is sRGB RGBA8 using the normal nearest sample coordinates. |
| Linear depth | The main pass's opaque depth reconstructed as forward-axis distance in metres. The visualization maps the selected near bound to white and the far bound to black. A depth clear has no surface. |
| Instance ID | The existing unsigned 32-bit placement prepass. A raw tag is associated with a placement only where the main and source depths agree and the tag is nonzero. Transparent surfaces and untagged draws do not provide their own placement IDs. The resident publication revision must still match when resolving a key. |
| Ambient occlusion | The resolved pre-lighting ambient visibility read by the shading path. Zero visualizes as black and one as white. A resolve receipt identifies the frame that actually ran the producer. |

The CPU visualizations distinguish uncovered pixels from ready values. A
nonready channel reports a reason, shows a status pattern, and carries no
control value. Lighting settings govern whether AO runs. Diagnostics do not
enable AO or override its quality.

All entry points use a single bounded asynchronous readback of the active
main eye. The renderer samples its current attachments after postprocessing
and leaves the view target untouched. Display refresh is throttled and
allows one capture in flight. Device storage limits can make full-resolution
capture unavailable. An explicit Game session requesting instance IDs
prepares the existing packed model row tags at normal placement publication,
then enables the ID attachment only for its captures. Installed Editor
already uses that attachment for picking. A Game launch without a diagnostic
request does not install the diagnostic capture systems, allocate their GPU
buffers, enable the ID attachment, or prepare the diagnostic row tags.
