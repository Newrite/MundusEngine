import json
import tempfile
import unittest
from pathlib import Path

import verify_forest_scoped_alpha as verifier


class ScopedAlpha(unittest.TestCase):
    def sample(self, entities=(10, 20)):
        return {
            "app_frame": 4, "fragment_status": "mapped", "coverage_status": "mapped",
            "fragment_shader_invocations": 100, "unique_visible_marked_mask_pixels": 25,
            "cohort": {"whole_mask_phase": True, "mask_prepared_items": len(entities),
                       "mask_main_entities": list(entities)},
        }

    def stock(self, forward=0):
        return {"packet": 81, "stock_draws": [0, 0, 1, 2, 0, forward],
                "alpha_scope": {"main_entities": [8, 10, 20], "mask_deferred_draws": 2,
                                "mask_forward_draws": forward}}

    def test_distinct_physical_rosters_certify_stock_and_proxy(self):
        self.assertEqual(verifier.certify(self.sample(), self.stock(), True)["visible_mask_pixels"], 25)
        proxy = {"packet": 81, "alpha_scope": {
            "main_entities": [10, 20], "mask_deferred_draws": 2, "mask_forward_draws": 0,
        }}
        self.assertEqual(verifier.certify(self.sample(), proxy, False)["invocations_per_visible_pixel"], 4)

    def test_equal_count_does_not_hide_an_unrelated_mask(self):
        with self.assertRaisesRegex(ValueError, "outside the selected footprint"):
            verifier.certify(self.sample((10, 40)), self.stock(), True)

    def test_unknown_owner_or_foreground_forward_path_fails(self):
        with self.assertRaisesRegex(ValueError, "forward masks need their own scoped probe"):
            verifier.certify(self.sample(), self.stock(forward=1), True)
        sample = self.sample()
        sample["cohort"]["mask_main_entities"] = None
        with self.assertRaisesRegex(ValueError, "no complete direct roster"):
            verifier.certify(sample, self.stock(), True)

    def test_partial_tiles_cannot_claim_a_whole_footprint(self):
        self.assertFalse(verifier.covers_footprint([{"width_meters": 128, "xz": [2, 2]}], (256, 1, 1)))

    def test_a_b_a2_joins_each_physical_eye_and_frame(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            pins = dict.fromkeys(("binary", "pack", "config"), "a" * 64)
            footprint = {"width_meters": 128, "xz": [2, 2]}
            arms = {}
            on_frame = {}
            for name, eye in (("A", 40), ("B", 50), ("A2", 60)):
                mask = self.sample()
                mask.update(main_camera=1, render_eye=eye, world_from_view=[0] * 16,
                            clip_from_view=[1] * 16, viewport=[0, 0, 100, 100], viewport_pixels=10000)
                probe = {"clock": "app_frame", "pass": "primary early AlphaMask3dDeferred",
                         "samples": [mask]}
                receipt = self.stock()
                receipt.update(app_frame=4, camera=1, render_eye=eye, view="main",
                               footprint=footprint, proxy_tiles=[footprint],
                               stage="scoped_stock" if name != "B" else "render_admission")
                if name == "B":
                    receipt["alpha_scope"]["main_entities"] = [10, 20]
                on_frame[name] = receipt
                arms[name] = {"pins": pins, "log": f"{name}.log", "probe": f"{name}.json"}
                (folder / f"{name}.json").write_text(json.dumps(probe), encoding="utf-8")
                (folder / f"{name}.log").write_text(
                    "INFO forest footprint CPU receipt json=" + json.dumps(receipt) + "\n",
                    encoding="utf-8",
                )
            case = folder / "case.json"
            case.write_text(json.dumps({"footprint": [128, 2, 2], "pins": pins, "arms": arms}))
            self.assertEqual(verifier.compare(case)["arms"]["B"]["median"]["visible_mask_pixels"], 25)
            on_frame["B"]["app_frame"] = 5
            (folder / "B.log").write_text(
                "INFO forest footprint CPU receipt json=" + json.dumps(on_frame["B"]) + "\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "missing for a sampled eye/frame"):
                verifier.compare(case)


if __name__ == "__main__":
    unittest.main()
