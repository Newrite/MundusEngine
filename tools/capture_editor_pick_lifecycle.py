"""Verify Vulkan Editor picks against known geometry across edits and room changes."""

import argparse
from contextlib import contextmanager
from functools import partial
import json
import math
from pathlib import Path
import re
import struct
import time

from capture_editor_picking import NEAR, ROOT, capture, prepare_portal, project_ray, write_json
from native_record_authoring import DEFAULT_COOKER, add_visual_records
from verify_editor_picking import optional


def prepare(source, cooker, *, far):
    prepare_portal(source, cooker)
    world = source / "world/portal-lab"
    index_path = world / "index.json"
    index = json.loads(index_path.read_bytes())
    if far:
        index["spawn"]["pose"]["translation"][2] = 12

    mesh_key = "world/portal-lab/meshes/pick-mask.mesh"
    # LOD0 and LOD1 have the same silhouette and UVs, with independently
    # measurable front depths. The wide alpha halves stay away from filtering.
    half = 0.65
    with (source / mesh_key).open("xb") as mesh:
        for front in (0, -0.25):
            for z, normal in ((front, 1), (front - 0.02, -1)):
                for x, y, u, v in (
                    (-half, -half, 0, 0), (half, -half, 1, 0),
                    (half, half, 1, 1), (-half, half, 0, 1),
                ):
                    mesh.write(struct.pack("<8f", x, y, z, 0, 0, normal, u, v))
            mesh.write(struct.pack("<12I", 0, 1, 2, 0, 2, 3, 6, 5, 4, 7, 6, 4))
    index["meshes"].append({
        "id": "pick-mask", "key": mesh_key,
        "bounds": {"min": [-half, -half, -0.27], "max": [half, half, 0]},
        "lods": [{"vertices": 8, "indices": 12, "error": error} for error in (0, 0.0025)],
    })
    texture_key = "world/portal-lab/textures/pick-mask.rgba8"
    with (source / texture_key).open("xb") as texture:
        for n in (64, 32, 16, 8, 4, 2):
            alpha_row = bytes([255, 255, 255, 0]) * (n // 2) + bytes([255] * (2 * n))
            texture.write(alpha_row * n)
        texture.write(bytes([255, 255, 255, 128]))
    index["textures"].append({
        "id": "pick-mask", "key": texture_key, "format": "base_color_srgb",
        "width": 64, "height": 64,
    })
    add_visual_records(
        cooker, source, index, "mundus.base", textures=("pick-mask",),
        materials={
            "pick-mask": {
                "color": [0.85, 0.75, 0.1],
                "alpha": {"mode": "mask", "cutoff": 0.5},
                "baseColorTexture": "pick-mask",
            },
            "pick-mask-background": {"color": [0.1, 0.72, 0.23]},
        },
        objects={
            "pick-mask": {"geometry": {"kind": "mesh", "mesh": mesh_key}, "material": "pick-mask"},
            "pick-mask-background": {
                "geometry": {"kind": "box", "sizeMeters": [1.70, 1.15, 0.4]},
                "material": "pick-mask-background",
            },
        },
    )
    write_json(index_path, index)
    witnesses = {
        "courtyard": [
            ("pick-mask-near", "pick-mask", [1.42, 2.46, 5]),
            ("pick-mask-second-row", "pick-mask", [1.42, 4.12, 4]),
            ("pick-mask-background", "pick-mask-background", [1.88, 2.70, 3.8]),
        ],
        "observatory": [
            ("pick-observatory", "pick-box", [-4, 1.7, 0]),
        ],
    }
    for space, objects in witnesses.items():
        path = world / f"spaces/{space}.json"
        scene = json.loads(path.read_bytes())
        for identity, base, position in objects:
            scene["placements"].append({
                "id": identity, "base": base,
                "pose": {"translation": position, "rotation": [0, 0, 0, 1]},
                "origin": f"world/portal-lab/spaces/{space}.json#{identity}",
            })
        write_json(path, scene)
    eye = 12 if far else 8
    surface = 4.75 if far else 5
    return [
        {"case": "mask_covered_coarse" if far else "mask_covered_fine",
         "pixel": project_ray(1.75 / (eye - surface), 0.76 / (eye - surface)),
         "placement": "pick-mask-near", "depth": NEAR / (eye - surface)},
        {"case": "mask_hole", "pixel": project_ray(1.08 / (eye - surface), 0.76 / (eye - surface)),
         "placement": "pick-mask-background", "depth": NEAR / (eye - 4)},
    ]


def check_alive(process):
    if (status := process.poll()) is not None:
        raise RuntimeError(f"viewer exited before the fixture finished, code {status}")


def wait_for(process, witness, message, seconds=15):
    limit = time.monotonic() + seconds
    while time.monotonic() < limit:
        check_alive(process)
        if result := witness():
            return result
        time.sleep(0.03)
    raise RuntimeError(message)


class Fixture:
    def __init__(self, desktop, hwnd, process, out, receipt):
        self.desktop, self.hwnd, self.process = desktop, hwnd, process
        self.out, self.receipt = out, receipt
        self.log = out / "viewer.log"

    def offset(self):
        return self.log.stat().st_size

    def tail(self, offset):
        with self.log.open("rb") as stream:
            stream.seek(offset)
            return stream.read().decode("utf-8", errors="replace")

    def log_after(self, text, offset):
        return wait_for(self.process, lambda: text in self.tail(offset), f"missing {text}")

    def authored_tag(self, space, placement):
        path = self.out / f"authoring/world/portal-lab/spaces/{space}.json"
        rows = json.loads(path.read_bytes())["placements"]
        return next(str(i + 1) for i, row in enumerate(rows) if row["id"] == placement)

    def pick(self, case, pixel, placement, depth=None, *, space="courtyard"):
        offset = self.offset()
        point = self.desktop.click(self.hwnd, pixel)
        click = {"repeat": 0, "case": case, "pixel": pixel, "placement": placement,
                 "space": space, "depth": depth, **point}
        self.receipt["clicks"].append(click)

        def result():
            lines = self.tail(offset).splitlines()
            submission = next((line for line in lines if "viewport depth submitted" in line
                               and f"pixel_x={pixel[0]} pixel_y={pixel[1]}" in line), "")
            request_id = re.search(r"\brequest_id=(\d+)\b", submission)
            if request_id is None:
                return None
            identity = f"request_id={request_id.group(1)} "
            resolved = next((line for line in lines if "viewport depth resolved" in line
                             and "sampled_depth=" in line and identity in line), None)
            raw = next((line for line in lines if "viewport placement sampled" in line
                        and identity in line), None)
            return (resolved, raw) if resolved and raw else None

        line, raw = wait_for(self.process, result, f"no submitted GPU result for {case}")
        self.desktop.screenshot(self.hwnd, self.out / f"{case}.png")
        hit = optional(line, "placement")
        hit = json.loads(hit) if hit else None
        sampled = optional(line, "sampled_depth")
        frame = optional(line, "render_frame")
        click.update(result=line, sample=raw)
        outcome = "accepted" if placement else "no_placement"
        if (hit != placement or f"space={space} " not in line
                or f'outcome="{outcome}"' not in line or sampled is None
                or not frame or f"render_frame={frame} " not in raw
                or optional(raw, "main_depth") != sampled):
            raise RuntimeError(f"{case} expected {space}/{placement}, got {line}")
        click["raw_tag"] = optional(raw, "raw_tag")
        tag = optional(line, "placement_tag")
        source_depth = optional(raw, "prepass_depth")
        if placement:
            authored_tag = self.authored_tag(space, placement)
            if tag != authored_tag or tag != click["raw_tag"] or source_depth != sampled:
                raise RuntimeError(f"{case} authored row {authored_tag} disagrees with {line} and {raw}")
        elif tag is not None or source_depth is None or source_depth == sampled:
            raise RuntimeError(f"portal aperture did not reject the source ID: {raw}")
        z = float(sampled)
        click["actual_depth"] = z
        if depth is not None and not math.isclose(z, depth, rel_tol=0.001, abs_tol=0.000002):
            raise RuntimeError(f"{case} depth {z} differs from analytical {depth}")
        return z

    def cursor(self, point):
        if self.desktop.user.GetForegroundWindow() != self.hwnd:
            raise RuntimeError("viewer lost foreground during the fixture")
        x, y = self.desktop.origin(self.hwnd)
        if not self.desktop.user.SetCursorPos(x + point[0], y + point[1]):
            raise RuntimeError(f"could not position the cursor at {point}")
        time.sleep(0.04)

    @contextmanager
    def key(self, virtual_key):
        self.desktop.user.keybd_event(virtual_key, 0, 0, 0)
        try:
            yield
        finally:
            self.desktop.user.keybd_event(virtual_key, 0, 2, 0)
            time.sleep(0.10)

    def button(self, point):
        self.cursor(point)
        self.desktop.user.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.08)
        self.desktop.user.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.12)

    def drag(self, point, target):
        self.cursor(point)
        self.desktop.user.mouse_event(0x0002, 0, 0, 0, 0)
        try:
            time.sleep(0.08)
            for p in (0.25, 0.50, 0.75, 1):
                self.cursor(tuple(round(a + (b - a) * p) for a, b in zip(point, target)))
        finally:
            self.desktop.user.mouse_event(0x0004, 0, 0, 0, 0)
            time.sleep(0.12)

    def save(self, point):
        saved = self.out / "edits/world/portal-lab/edits.json"
        before = saved.stat().st_mtime_ns if saved.exists() else None
        self.button(point)
        wait_for(self.process, lambda: saved.exists() and saved.stat().st_mtime_ns != before,
                 "native Save edits button did not write the authoring layer")
        return json.loads(saved.read_bytes())

    def cancel_submitted_pick(self, pixel, expected_tag):
        self.cursor(pixel)
        offset = self.offset()
        user = self.desktop.user
        user.keybd_event(0xA4, 0, 0, 0)  # Left Alt
        try:
            user.mouse_event(0x0002, 0, 0, 0, 0)
            time.sleep(0.025)
            release = time.perf_counter_ns()
            user.mouse_event(0x0004, 0, 0, 0, 0)
            # Start the toggle only after the actual input path has logged a
            # request. This polling interval must beat the next native frame.
            limit = time.monotonic() + 0.25
            request = None
            while time.monotonic() < limit and request is None:
                request = re.search(
                    rf"viewport depth submitted request_id=(\d+) [^\r\n]*pixel_x={pixel[0]} pixel_y={pixel[1]}\b",
                    self.tail(offset),
                )
                if request is None:
                    time.sleep(0.001)
        finally:
            user.keybd_event(0xA4, 0, 2, 0)

        attempt = {"pixel": pixel, "release_qpc_ns": release}
        if request is None:
            return attempt
        attempt["cancel_input_qpc_ns"] = time.perf_counter_ns()
        with self.key(0x4F):
            time.sleep(0.06)
        with self.key(0x4F):  # Restore the opening after the readback has drained.
            time.sleep(0.06)
        found = [line for line in self.tail(offset).splitlines()
                 if f"request_id={request.group(1)} " in line]
        attempt["request_id"] = int(request.group(1))
        attempt["receipts"] = found
        late = next((line for line in found if "viewport placement sampled" in line), "")
        cancelled = next((line for line in found if "viewport depth cancelled" in line
                          and 'outcome="stale"' in line), "")
        accepted = any("viewport depth resolved" in line and 'outcome="accepted"' in line
                       for line in found)
        attempt["passed"] = bool(cancelled and late and not accepted
                                 and found.index(cancelled) < found.index(late)
                                 and optional(late, "raw_tag") == expected_tag
                                 and (main_depth := optional(late, "main_depth"))
                                 and main_depth == optional(late, "prepass_depth"))
        return attempt


def triangle_pixel(position, eye):
    x, y, z = position
    distance = eye - z
    return project_ray((x + 0.2) / distance, (y - 1.7) / distance), NEAR / distance


def drive(desktop, hwnd, process, out, receipt, cases, *, args, far):
    fixture = Fixture(desktop, hwnd, process, out, receipt)
    if not any('placement page attached' in line and '"pick-mask"' in line and 'model_rows=4 ' in line
               for line in fixture.tail(0).splitlines()):
        raise RuntimeError("expected the current courtyard page to publish both two-row batches")
    for case in cases:
        fixture.pick(case["case"], case["pixel"], case["placement"], case["depth"])
    if far:
        return

    fixture.pick("direct_control", project_ray(-2.10 / 4.8, 0.2 / 4.8), "pick-direct", NEAR / 4.8)
    original = [1.60, 1.7, 5]
    original_pixel, depth = triangle_pixel(original, 8)
    fixture.pick("before_move", original_pixel, "pick-near", depth)
    fixture.desktop.screenshot(hwnd, out / "ui-calibration.png")
    if args.calibrate:
        return

    # Edit the placement selected by the real viewport click. Read the saved
    # authored translation as a geometric control independent of the picker.
    fixture.drag(args.x_control, (args.x_control[0] - 18, args.x_control[1]))
    fixture.button(args.apply)
    layer = fixture.save(args.save)
    write_json(out / "moved-layer.json", layer)
    changes = [p for p in layer["placements"] if p["id"] == "pick-near" and p["space"] == "courtyard"]
    if len(changes) != 1:
        raise RuntimeError(f"expected exactly one moved source record, got {changes}")
    moved = changes[0]["pose"]["translation"]
    if not 0.1 < moved[0] < original[0] + 0.2 - 0.65 or moved[1:] != original[1:]:
        raise RuntimeError(f"expected an X-only move clearing the old probe ray, got {moved}")
    moved_pixel, moved_depth = triangle_pixel(moved, 8)
    fixture.pick("after_move", moved_pixel, "pick-near", moved_depth)
    fixture.pick("past_the_old_pose", original_pixel, "pick-far", NEAR / 4)

    fixture.button(args.undo)
    layer = fixture.save(args.save)
    write_json(out / "undone-layer.json", layer)
    if layer["placements"]:
        raise RuntimeError(f"Undo did not restore the authored pose: {layer['placements']}")
    fixture.pick("after_undo", original_pixel, "pick-near", depth)

    fixture.button(args.redo)
    layer = fixture.save(args.save)
    write_json(out / "redone-layer.json", layer)
    if layer["placements"] != changes:
        raise RuntimeError(f"Redo did not restore the authored override: {layer['placements']}")
    fixture.pick("after_redo", moved_pixel, "pick-near", moved_depth)

    fixture.button(project_ray(0, 0))
    offset = fixture.offset()
    with fixture.key(0x57):  # W
        fixture.log_after("cross courtyard -> observatory", offset)
    fixture.log_after("GPU ready observatory view=main", offset)
    fixture.pick("inside_destination", project_ray(0, 0), "pick-observatory", space="observatory")

    offset = fixture.offset()
    with fixture.key(0x4F):  # O, interrupt the linked room demand
        time.sleep(0.11)
    fixture.log_after("release courtyard", offset)
    def generations(log):
        return set(re.findall(r"placement page dispatched [^\r\n]*space=courtyard [^\r\n]*generation=(\S+)", log))

    with fixture.key(0x4F):
        time.sleep(0.11)
    fixture.log_after("GPU ready courtyard view=portal", offset)
    before = generations(fixture.log.read_bytes()[:offset].decode("utf-8", errors="replace"))
    reopened = generations(fixture.tail(offset))
    if not (before and reopened and before.isdisjoint(reopened)):
        raise RuntimeError(f"could not prove room replacement, old roots {before}, new roots {reopened}")
    receipt["room_generations"] = {"before": sorted(before), "reopened": sorted(reopened)}
    with fixture.key(0x53):  # S, return through the aperture without turning
        fixture.log_after("cross observatory -> courtyard", offset)
        time.sleep(2.6)
    fixture.log_after("GPU ready courtyard view=main", offset)
    aperture = fixture.pick("return_aperture", project_ray(0, 0), None)
    if aperture <= 0:
        raise RuntimeError("portal did not write a depth for the returning camera")
    returned_eye = NEAR / aperture
    return_pixel, returned_depth = triangle_pixel(moved, returned_eye)
    fixture.pick("after_room_reload", return_pixel, "pick-near", returned_depth)

    with fixture.key(0x53):
        time.sleep(max(0.1, (12 - returned_eye) / 3))
    aperture = fixture.pick("coarse_aperture", project_ray(0, 0), None)
    if aperture <= 0:
        raise RuntimeError("portal did not write a depth for the coarse camera")
    coarse_distance = NEAR / aperture - 4.75
    coarse_pixel = project_ray(1.75 / coarse_distance, 0.76 / coarse_distance)
    fixture.pick("after_lod_switch", coarse_pixel, "pick-mask-near", NEAR / coarse_distance)

    # The raced click would change selection to the box visible in the mask
    # hole. Toggle the portal while its real GPU readback is outstanding.
    raced_pixel = project_ray(1.08 / coarse_distance, 0.76 / coarse_distance)
    raced_tag = fixture.authored_tag("courtyard", "pick-mask-background")
    attempts = []
    receipt["late_readback_attempts"] = attempts
    for i in range(3):
        if i:
            fixture.pick(f"before_late_retry_{i}", coarse_pixel, "pick-mask-near", NEAR / coarse_distance)
        attempt = fixture.cancel_submitted_pick(raced_pixel, raced_tag)
        attempts.append(attempt)
        if attempt.get("passed"):
            fixture.desktop.screenshot(hwnd, out / "late_readback.png")
            return
    raise RuntimeError("could not exercise the late-result window in three attempts")


def point(value):
    items = tuple(map(int, value.split(",")))
    if len(items) != 2:
        raise argparse.ArgumentTypeError("expected physical client coordinates X,Y")
    return items


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER,
                        help="mundus-cook for the fixture's Records ledger")
    parser.add_argument("--revision", required=True)
    parser.add_argument("--config", type=Path, default=ROOT / "config/viewer.json")
    parser.add_argument("--settle", type=float, default=8)
    parser.add_argument("--interactive", action="store_true", required=True, help="drive the foreground Editor with physical input")
    parser.add_argument("--calibrate", action="store_true", help="stop after capturing the initial panel")
    parser.add_argument("--x-control", type=point, default=(47, 188))
    parser.add_argument("--apply", type=point, default=(65, 210))
    parser.add_argument("--undo", type=point, default=(41, 501))
    parser.add_argument("--redo", type=point, default=(88, 501))
    parser.add_argument("--save", type=point, default=(144, 501))
    args = parser.parse_args()
    args.mode, args.repeat, args.deadline = "portal", 1, 180
    args.source = args.pack = args.cache = args.presentmon = None
    parent = args.output
    for far in ((False,) if args.calibrate else (False, True)):
        args.output = parent / ("far" if far else "near")
        capture(args, prepare=partial(prepare, far=far), drive=partial(drive, args=args, far=far))
        receipt = json.loads((args.output / "run.json").read_bytes())
        if receipt["viewer_exit"] != 0:
            raise RuntimeError(f"viewer exit was {receipt['viewer_exit']}")


if __name__ == "__main__":
    main()
