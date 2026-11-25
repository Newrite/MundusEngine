import math
from pathlib import Path
import tempfile
import unittest

from PIL import Image

from verify_large_terrain_edit import (
    FAR, OWNER_FIELDS, Ledgers, camera_axes, open_patch, require_visible_edit, target_crop,
    verify_capture_window, verify_retained_interior, verify_transaction,
)


class LargeTerrainEditControls(unittest.TestCase):
    def test_nonblank_change_outside_projected_target_is_rejected(self):
        size = (320, 200)
        height = 1.87109375
        crop = target_crop("far", height, size)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline = Image.new("RGB", size)
            baseline.putdata([(70 + x % 80, 65 + y % 80, 42)
                              for y in range(size[1]) for x in range(size[0])])
            baseline.save(root / "baseline.png")
            before = open_patch(root / "baseline.png", "far", height, size)
            elsewhere = baseline.copy()
            elsewhere.paste((220, 20, 12), (0, 0, crop[0], size[1]))
            elsewhere.save(root / "elsewhere.png")
            wrong = open_patch(root / "elsewhere.png", "far", height, size)
            self.assertNotEqual(elsewhere.tobytes(), baseline.tobytes())
            with self.assertRaisesRegex(ValueError, "projected edit region did not change"):
                require_visible_edit(before, wrong, "far")
            target = baseline.copy()
            target.paste((220, 20, 12), (crop[0], crop[1], crop[2], (crop[1] + crop[3]) // 2))
            target.save(root / "target.png")
            after = open_patch(root / "target.png", "far", height, size)
            self.assertGreater(require_visible_edit(before, after, "far"), 0)

    def test_post_edit_readback_rejects_capture_from_previous_epoch(self):
        eye, right, up, forward = camera_axes("near")
        back = tuple(-value for value in forward)
        scale = 2 * math.sqrt(1 + right[0] + up[1] + back[2])
        rotation = ((up[2] - back[1]) / scale, (back[0] - right[2]) / scale,
                    (right[1] - up[0]) / scale, scale / 4)
        frames = dict.fromkeys(range(1, 6))
        for frame in frames:
            frames[frame] = dict(
                zip(("x", "y", "z", "qx", "qy", "qz", "qw"), eye + rotation, strict=True),
                checkpoint="live-near", epoch="2", published="2", phase="idle",
                west_fine="west", east_fine="east", west_visible="true", east_visible="true",
            )
        verify_capture_window(frames, 3, 5, "live-near")
        frames[4]["published"] = "0"
        with self.assertRaisesRegex(ValueError, "wrong edit phase"):
            verify_capture_window(frames, 3, 5, "live-near")

    def test_stationary_commit_rejects_half_publish_or_mismatched_ack(self):
        common = {
            "space": "terrain-corpus", "epoch": "2", "published": "0",
            "near_reserved": "100000", "near_budget": "262144",
            "overview_reserved": "987744", "overview_budget": "2097152",
            "sample_reads": "0",
        }
        make = lambda event, frame, **fields: dict(common, event=event, frame=str(frame), **fields)
        events = [make("begin", 2)]
        for index, (kind, level, x, z, mask) in enumerate(OWNER_FIELDS):
            row = make("changed", 2, kind=kind, level=level, x=x, z=z, mask=mask,
                       old_handle=f"old-{index}", new_handle="", source_hash="1" * 64)
            row["sample_reads"] = "200"
            events.append(row)
        events.append(make("reserve", 3))
        changed = events[1:-1]
        events.extend(dict(row, event="gpu_ready", frame="4", sample_reads="0", new_handle=f"new-{i}")
                      for i, row in enumerate(changed))
        ready = events[-len(changed):]
        events.extend(dict(row, event="replace", frame="5") for row in ready)
        commit = make("commit", 5)
        commit["published"] = "2"
        events.append(commit)
        frames = {}
        for number in range(1, 7):
            frames[number] = {
                "epoch": "0" if number == 1 else "2",
                "published": "2" if number >= 5 else "0",
                "phase": "building" if 1 < number < 5 else "idle",
                **{field: f"{'new' if number >= 5 else 'old'}-{i}"
                   for i, field in enumerate(OWNER_FIELDS.values())},
            }
        args = ("live", frames, {"applied": 1, "saved": 6})
        budgets = (262144, 2097152)
        verify_transaction(*args, events, *budgets)
        far_ack = next(row for row in ready if row["kind"] == "overview")
        far_ack["new_handle"] = "stale-far"
        with self.assertRaisesRegex(ValueError, "GPU-confirmed generation"):
            verify_transaction(*args, events, *budgets)
        far_ack["new_handle"] = "new-2"
        removed_far = [row for row in events if (row["event"], row.get("kind")) != ("replace", "overview")]
        with self.assertRaisesRegex(ValueError, "half-published"):
            verify_transaction(*args, removed_far, *budgets)
        frames[4]["east_coarse"] = "new-1"
        with self.assertRaisesRegex(ValueError, "disagrees with atomic commit"):
            verify_transaction(*args, events, *budgets)

    def test_independent_draw_ledger_rejects_partial_replacement(self):
        ledger = object.__new__(Ledgers)
        ledger.far = {FAR: "far-old"}
        replacements = {
            ("fine", 0, 31, 32, 0): {"old_handle": "fine-old", "new_handle": "coarse-new"},
            ("overview", *FAR): {"old_handle": "far-old", "new_handle": "far-new"},
        }
        near = [
            dict(event="retire", lod="fine", page_x="31", page_z="32", material_handle="fine-old"),
            dict(event="downgrade", lod="coarse", page_x="31", page_z="32", material_handle="coarse-new"),
        ]
        overview = [dict(event=event, material_handle=mesh, level="1", tile_x="17", tile_z="18",
                         stitch_mask="2") for event, mesh in (
                            ("retire", "far-old"), ("hide", "far-old"), ("show", "far-new"))]
        ledger.verify_replacement_frame(90, near, overview, replacements)
        with self.assertRaisesRegex(ValueError, "far ledger missed an atomic switch"):
            ledger.verify_replacement_frame(90, near, overview[:-1], replacements)
        with self.assertRaisesRegex(ValueError, "stale fine mesh"):
            ledger.verify_replacement_frame(90, near[:-1], overview, replacements)

    def test_far_sample_is_inside_the_retained_grid(self):
        verify_retained_interior()
        self.assertEqual(FAR.level, 1)


if __name__ == "__main__":
    unittest.main()
