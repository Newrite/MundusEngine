import csv
from pathlib import Path
import tempfile
import unittest

from verify_lighting_gpu_rows import analyze


class LightingIntervals(unittest.TestCase):
    def test_recompute_partial_overlaps_and_reject_wrong_submit(self):
        common = dict(flight_row=5, render_serial=9, period_ns=1, queue_id=1,
                      submission_id=14, submission_status="confirmed")
        frame = dict(common, record="frame", rtgi_status="ok", rtgi_expected_spans=1,
                     rtgi_command_union_ticks=30, rtgi_environment_status="ok",
                     rtgi_environment_union_ticks=40, rtgi_range_upload_bytes=8,
                     environment_filter_action="encoded", rtgi_atlas_clear_bytes=0, rtgi_atlas_clear_method="",
                     rtgi_atlas_clear_job="", rtgi_atlas_clear_texture="", rtgi_atlas_clear_view="",
                     rtgi_atlas_resident_bytes=48, rtgi_atlas_prepared_bytes=48,
                     rtgi_atlas_prepared_job=2, rtgi_atlas_texture=1, rtgi_atlas_view=2)
        trace = dict(common, record="span", pending_owner="rtgi_trace", job_id=2, begin_tick=20,
                     end_tick=50, status="ok")
        env = dict(trace, pending_owner="environment_map_filter", job_id="", begin_tick=10, end_tick=30)
        unknown = dict(frame, flight_row=6, render_serial=10, rtgi_status="rtgi_disabled",
                       rtgi_environment_status="rtgi_disabled", rtgi_command_union_ticks="",
                       rtgi_environment_union_ticks="")
        fields = list(dict.fromkeys(k for row in (frame, trace) for k in row))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "gpu.csv"
            def write():
                with path.open("w", newline="", encoding="utf-8") as file:
                    writer = csv.DictWriter(file, fieldnames=fields)
                    writer.writeheader()
                    writer.writerows([frame, trace, env, unknown])
            write()
            result = analyze(path)
            self.assertEqual(result["status_counts"]["rtgi"], {"ok": 1, "rtgi_disabled": 1})
            self.assertAlmostEqual(result["covered_cost"]["rtgi_with_environment"]["p95_ms"], 40e-6)
            self.assertEqual(result["covered_range_upload_bytes"], 8)
            self.assertEqual(result["observed_peak_atlas_bytes_in_covered_rows"], 48)
            trace["pending_owner"] = "rtgi_atlas_init"
            frame.update(rtgi_atlas_clear_bytes=48, rtgi_atlas_clear_method="storage_zero", rtgi_atlas_clear_job=2,
                         rtgi_atlas_clear_texture=1, rtgi_atlas_clear_view=2)
            write()
            self.assertEqual(analyze(path)["covered_atlas_clear_bytes"], 48)
            frame["rtgi_atlas_clear_job"] = 3
            write()
            with self.assertRaisesRegex(ValueError, "atlas clear target mismatch"):
                analyze(path)
            frame["rtgi_atlas_clear_job"] = 2
            trace["submission_id"] = 13
            write()
            with self.assertRaisesRegex(ValueError, "different submit"):
                analyze(path)


if __name__ == "__main__":
    unittest.main()
