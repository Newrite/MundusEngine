"""Negative controls for the independent overview evidence verifier."""

import unittest

from verify_terrain_overview import OverviewTrace, SPACE, Tile, surface_sizes, verify_cut, verify_draws


ROOT = Tile(6, 0, 0, 0)
QUADRANTS = {Tile(5, 1, 0, 0), Tile(5, 0, 1, 0), Tile(5, 1, 1, 0)}
MIXED_CUT = QUADRANTS | {
    Tile(4, 0, 0, 0), Tile(4, 1, 0, 2), Tile(4, 0, 1, 8), Tile(4, 1, 1, 10),
}


class TerrainOverviewProofTests(unittest.TestCase):
    def test_mixed_cut_and_stitching(self):
        verify_cut(MIXED_CUT)

    def test_gap(self):
        with self.assertRaisesRegex(ValueError, "coverage gap"):
            verify_cut(QUADRANTS)

    def test_overlap(self):
        with self.assertRaisesRegex(ValueError, "coverage overlap"):
            verify_cut(QUADRANTS | {ROOT})

    def test_duplicate_near_and_overview_draw(self):
        with self.assertRaisesRegex(ValueError, "coverage overlap"):
            verify_draws({ROOT}, {ROOT}, {(14, 11)}, {(14, 11)})

    def test_wrong_stitch(self):
        with self.assertRaisesRegex(ValueError, "stitch mask"):
            verify_cut(MIXED_CUT - {Tile(4, 1, 1, 10)} | {Tile(4, 1, 1, 2)})

    def test_unbalanced_neighbors(self):
        children = {Tile(3, x, z, 0) for x in (2, 3) for z in (0, 1)}
        with self.assertRaisesRegex(ValueError, "2:1 violation"):
            verify_cut(MIXED_CUT - {Tile(4, 1, 0, 2)} | children)

    def test_retired_mesh_remains_reserved_until_release(self):
        logical_bytes, gpu_bytes = surface_sizes(ROOT)
        reserved_bytes = gpu_bytes + 1024
        gpu_budget = 16384
        trace = OverviewTrace(gpu_budget, 5000)
        base = {
            "space": SPACE, "view": "main", "generation": "1", "level": "6",
            "tile_x": "0", "tile_z": "0", "stitch_mask": "0", "logical_bytes": str(logical_bytes),
            "gpu_budget": str(gpu_budget), "read_budget": "5000",
        }

        def event(name, gpu, reserved, confirmed, read=0, reading=0, handle=""):
            return dict(
                base, event=name, tile_gpu_bytes=str(gpu), gpu_reserved_bytes=str(reserved),
                gpu_confirmed_bytes=str(confirmed), payload_bytes_read=str(read),
                read_reserved_bytes=str(reading), material_handle=handle,
            )

        trace.apply(event("request", reserved_bytes, reserved_bytes, 0, reading=logical_bytes))
        trace.apply(event("read", reserved_bytes, reserved_bytes, 0, read=logical_bytes))
        trace.apply(event("uploaded", gpu_bytes, gpu_bytes, 0, handle="42"))
        trace.apply(event("gpu_ready", gpu_bytes, gpu_bytes, gpu_bytes, handle="42"))
        trace.apply(event("retire", gpu_bytes, gpu_bytes, gpu_bytes, handle="42"))
        with self.assertRaisesRegex(ValueError, "GPU reservation"):
            trace.apply(event("hold", 0, 0, gpu_bytes) | {"level": ""})
        trace.apply(event("gpu_release", gpu_bytes, 0, 0, handle="42"))


if __name__ == "__main__":
    unittest.main()
