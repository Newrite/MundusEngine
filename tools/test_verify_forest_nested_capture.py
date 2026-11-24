import json
import tempfile
import unittest
from pathlib import Path

import verify_forest_nested_capture as verifier


class NestedCapture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name)
        self.root = (512, -2, 1)
        self.pins = {name: value * 64 for name, value in
                     (("binary", "a"), ("pack", "b"), ("config", "c"))}
        self.arms = {
            arm: {"view": "main", "capture": f"{arm}.jsonl", "frames": [40, 40]}
            for arm in ("A", "B", "A2")
        }

    def write(self, path, rows):
        path = self.path / path
        path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
        return path

    def row(self, width, view="main"):
        fine = width == 256
        phases = {phase: {"draws": 0, "indices": 0} for phase in verifier.PHASES}
        phases["opaque_deferred"] = {"draws": 4 if fine else 1, "indices": 300 if fine else 90}
        phases["mask_deferred"] = {"draws": 4 if fine else 1, "indices": 300 if fine else 90}
        return {
            "app_frame": 40, "submitted_frame": 40, "gpu_submission": 78,
            "camera": 1 if view == "main" else 2, "render_eye": 11 if view == "main" else 12,
            "view": view, "pins": self.pins, "pose": "d" * 64, "coverage": "e" * 64,
            "complete_submission": True, "footprint": self.root, "demand_rebuilt": True,
            "submitted_tiles": sorted(verifier.footprint_tiles(self.root, width)),
            "phases": phases,
            "covered_cpu": dict.fromkeys(verifier.CPU_PATHS, 0),
            "representative_cpu": dict.fromkeys(verifier.CPU_PATHS, 4 if fine else 1),
            "alpha": {"deferred": {"invocations": 2000, "visible_pixels": 800}},
        }

    def comparison(self, coarse):
        for arm in ("A", "A2"):
            self.write(f"{arm}.jsonl", [self.row(256)])
        self.write("B.jsonl", [coarse])
        return self.write("case.json", [{"pins": self.pins, "footprint": self.root, "arms": self.arms}])

    def test_native_costs_are_reduced_for_the_four_exact_children(self):
        result = verifier.compare(self.comparison(self.row(512)))
        a, b = (result["matched"][0]["arms"][arm] for arm in ("A", "B"))
        self.assertEqual((a["draws"], a["triangles"]), (8, 200))
        self.assertEqual((b["draws"], b["triangles"]), (2, 60))

    def test_missing_or_nonzero_covered_cpu_is_never_a_pass(self):
        coarse = self.row(512)
        del coarse["covered_cpu"]["queue"]
        with self.assertRaisesRegex(ValueError, "incomplete footprint-specific"):
            verifier.compare(self.comparison(coarse))
        coarse["covered_cpu"]["queue"] = 1
        with self.assertRaisesRegex(ValueError, "covered stock revisited"):
            verifier.compare(self.comparison(coarse))

    def test_draws_with_forward_mask_need_their_own_fragment_witness(self):
        coarse = self.row(512)
        coarse["phases"]["mask_forward"] = {"draws": 1, "indices": 30}
        with self.assertRaisesRegex(ValueError, "physical mask statistics for forward"):
            verifier.compare(self.comparison(coarse))

    def test_reflected_cut_requires_actual_linked_sampling(self):
        reflected = self.row(512, "reflected")
        reflected["link"] = {"capture": 2, "receiver": 1, "gpu_submission": 78,
                             "generation": 3, "sampled": True}
        spec = self.write("cross.json", [{"capture": "views.jsonl", "pins": self.pins,
                                         "footprint": self.root, "frames": [40, 40],
                                         "main_width": 256, "reflected_width": 512}])
        self.write("views.jsonl", [self.row(256), reflected])
        self.assertEqual(len(verifier.cross_views(spec)["physical_cross_view_frames"]), 1)
        reflected["link"]["gpu_submission"] = 77
        self.write("views.jsonl", [self.row(256), reflected])
        with self.assertRaisesRegex(ValueError, "sample this exact reflected submission"):
            verifier.cross_views(spec)

    def test_cpu_log_uses_the_exact_typed_message(self):
        path = self.path / "viewer.stderr.log"
        path.write_text(
            "INFO unrelated room update frame=39\n"
            "\x1b[32mINFO\x1b[0m viewer: forest footprint CPU receipt "
            'json={"stage":"demand","app_frame":40,"selected_subjects":7}\n',
            encoding="utf-8",
        )
        self.assertEqual(list(verifier.cpu_receipts(path)),
                         [{"stage": "demand", "app_frame": 40, "selected_subjects": 7}])


    def test_scoped_stock_control_preserves_physical_phase_counters(self):
        path = self.path / "viewer.stderr.log"
        stock = {"stage": "scoped_stock", "app_frame": 40, "camera": 88,
                 "render_eye": 160, "stock_draws": [0, 0, 20, 14, 0, 0],
                 "stock_indices": [0, 0, 24000, 10000, 0, 0]}
        path.write_text("INFO viewer: forest footprint CPU receipt json=" + json.dumps(stock) + "\n",
                        encoding="utf-8")
        self.assertEqual(list(verifier.cpu_receipts(path)), [stock])


if __name__ == "__main__":
    unittest.main()
