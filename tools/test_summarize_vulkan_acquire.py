"""Checks the acquire trace reduction on synthetic phase lines."""

import tempfile
import unittest
from pathlib import Path

import summarize_vulkan_acquire

TRACE = """\
mundus_vk_acquire stage=ok prev_ns=9000 acquire_ns=2000 fence_ns=4000000 total_ns=4011000 index=1 suboptimal=false
mundus_vk_acquire stage=fence_timeout prev_ns=9100 acquire_ns=2000 fence_ns=1000000 total_ns=1011000 index=0 suboptimal=false
mundus_vk_acquire stage=ok_reused_pending prev_ns=8000 acquire_ns=0 fence_ns=3000000 total_ns=3008000 index=0 suboptimal=false
mundus_vk_acquire stage=previous_submission_timeout prev_ns=1000000 acquire_ns=0 fence_ns=0 total_ns=1000000 index=- suboptimal=-
mundus_vk_acquire stage=retry target=vkWaitForFences on the acquired image stalled_ns=632000
"""


class AcquireSummaryTest(unittest.TestCase):
    def test_stage_counts_and_phases(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "viewer.log"
            path.write_text(TRACE, encoding="utf-8")
            report = summarize_vulkan_acquire.summarize(path)
        self.assertEqual(report["acquire_rows"], 4)
        self.assertEqual(report["timeouts"], 2)
        self.assertEqual(report["pending_reuses"], 1)
        self.assertEqual(report["retry_events"], 1)
        self.assertEqual(report["stage_counts"]["ok"], 1)
        self.assertEqual(report["phases_us"]["fence_ns"]["count"], 3)
        self.assertAlmostEqual(report["phases_us"]["fence_ns"]["max"], 4000.0)
        self.assertAlmostEqual(report["phases_us"]["acquire_ns"]["p95"], 2.0)
        self.assertGreater(report["fence_share_of_total_p50"], 0.5)

    def test_no_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "viewer.log"
            path.write_text("no acquire lines\n", encoding="utf-8")
            report = summarize_vulkan_acquire.summarize(path)
        self.assertEqual(report["acquire_rows"], 0)
        self.assertIsNone(report["phases_us"]["fence_ns"]["p50"])


if __name__ == "__main__":
    unittest.main()
