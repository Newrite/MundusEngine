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

Each capture writes one directory containing a PNG per mode, the captioned
`tiles.png` for batches, and `frame.json`. Each PNG carries its receipt in
the UTF-8 `MundusFrame` text chunk. The receipts record camera identity,
pose and projection, physical target, viewport, main-pass and image sizes,
source render frames, availability, scale, and raw control samples.
Camera matrices use column-major order. Tile offsets identify the start
of each unmodified image below its caption.

| Channel | Source and coverage |
| --- | --- |
| Final | The main eye's postprocessed color before the UI. Output is sRGB RGBA8 using the normal nearest sample coordinates. |
| Linear depth | The main pass's opaque depth reconstructed as forward-axis distance in metres. The visualization maps the selected near bound to white and the far bound to black. A depth clear has no surface. |
| Instance ID | The existing unsigned 32-bit placement prepass. The current camera's forward and deferred prepass queues qualify the source. A raw tag is associated with a placement where the main and source depths agree and the tag is nonzero. Equal depth inside a rendered portal aperture leaves ownership unresolved and preserves the raw tag. Transparent surfaces and untagged draws do not provide their own placement IDs. The resident publication revision must still match when resolving a key. |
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


## Verification

Run [verify_render_diagnostics.py](../../../../../tools/verify_render_diagnostics.py)
with the feature-enabled Game binary and a packed Portal Lab install. The
fixture's observatory spawn is `[-5.35, 1.65, -2.1]` facing east. Its effective
placement profile contains the obelisk `mundus.base:0x4` and near column
`mundus.base:0xb`. Use the fixture recipe in
[verify_editor_workbench.py](../../../../../tools/verify_editor_workbench.py)
to build that profile. The verifier copies the install, captures the actual
Game and Editor targets, opens the Editor menu through its headless egui
route, and compares ambient visibility to the original producer readback.
Its optional portal fixture uses a coplanar box, a courtyard spawn at z=4,
and an admitted observatory portal. An optional foreground fixture moves the
same box 0.2 m toward the camera.

```text
python -B tools/verify_render_diagnostics.py OUTPUT --feature FEATURE/Game.exe --plain PLAIN/Game.exe --fixture OBSERVATORY_INSTALL --portal-tie-fixture PORTAL_INSTALL --portal-foreground-fixture FOREGROUND_INSTALL
```

With a feature-off binary, the verifier compares completed ordinary Game
screenshots at matching quality. It sets `MUNDUS_CAPTURE_RENDER_GRAPH=1`
for both `--capture-spawn` runs to collect the recorder spans, opaque
queues, and ID attachment presence from the submission. This flag enables
only the screenshot observation, including its timestamp readback.
Both runs settle at the same authored spawn. The verifier retains screenshots
and receipts for up to four pairs if the timestamp recorder saturates or
the submitted camera count, shadow spans, or opaque queues differ. An
eligible pair must have identical span paths and pixels.
