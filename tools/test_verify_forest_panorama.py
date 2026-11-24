import json
from pathlib import Path
import struct
import tempfile
import unittest
import zlib

from blake3 import blake3

from verify_forest_panorama import COUNTS, PHASES, reduce


def phases(color_phase=None):
    rows = [dict.fromkeys(COUNTS, 0) for _ in PHASES]
    if color_phase is not None:
        rows[color_phase].update(commands=1, instances=2, triangles=18)
    return rows


def solid_png(value):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", 12, 8, 8, 0, 0, 0, 0)
    pixels = (bytes([0]) + bytes([value]) * 12) * 8
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b""))


class PanoramaTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.image = Path(root.name) / "coastal.png"
        image = solid_png(19)
        self.image.write_bytes(image)
        self.sidecar = self.image.with_suffix(".forest-census.json")
        self.row = {
            "image_blake3": blake3(image).hexdigest(),
            "screenshot": 1, "camera": 2, "app_frame": 9, "render_frame": 7,
            "queue": 5, "graph_submission": 81, "screenshot_copy_submission": 82,
            "view": {"render_eye": 3, "viewport": [0, 0, 12, 8]},
            "phases": PHASES,
            "original_lods": {"0": phases(5), "1": phases(2), "2": phases(3)},
            "hlod_tiles": [{"width_meters": width, "xz": [1, 2], "phases": phases(2)}
                           for width in (128, 256, 512, 1024)],
            "forest_unknown_variant": phases(),
            "unclassified_leased_meshes": phases(),
            "other_authored_meshes": phases(2),
            "unclassified_indexed_meshes": phases(2),
        }

    def result(self):
        self.sidecar.write_text(json.dumps(self.row), encoding="utf-8")
        return reduce(self.image)

    def test_counts_color_paths_separately_and_keeps_ordinary_lod2(self):
        result = self.result()
        self.assertTrue(result["qualification"]["all_six"])
        self.assertEqual(result["original_lods"][0]["phases"]["forward_mask"]["triangles"], 18)
        self.assertEqual(result["original_lods"][2]["color"]["commands"], 1)
        self.assertEqual(result["hlod"][128]["color"]["triangles"], 18)

    def test_absent_level_means_no_color_draw(self):
        self.row["hlod_tiles"][0]["phases"] = phases(0)
        result = self.result()
        self.assertEqual(result["qualification"]["absent_color_levels"], ["HLOD128"])
        self.assertEqual(result["hlod"][128]["early_prepass"]["commands"], 1)
        self.assertEqual(result["hlod"][128]["color_tiles"], [])

    def test_duplicate_tile_or_wrong_copy_is_ineligible(self):
        self.row["hlod_tiles"].append(self.row["hlod_tiles"][0])
        with self.assertRaisesRegex(ValueError, "duplicate physical HLOD tile"):
            self.result()
        self.row["hlod_tiles"].pop()
        self.row["screenshot_copy_submission"] = 83
        with self.assertRaisesRegex(ValueError, "image copy"):
            self.result()

    def test_rejects_a_valid_png_replacement_with_the_same_dimensions(self):
        result = self.result()
        self.assertEqual(result["image"]["blake3"], self.row["image_blake3"])
        self.image.write_bytes(solid_png(77))
        with self.assertRaisesRegex(ValueError, "PNG bytes differ"):
            self.result()


if __name__ == "__main__":
    unittest.main()
