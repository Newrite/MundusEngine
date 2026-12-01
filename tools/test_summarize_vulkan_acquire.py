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

    def test_timeout_and_error_at_native_acquire(self):
        trace = """\
mundus_vk_acquire stage=previous_submission_timeout prev_ns=1000000 acquire_ns=0 fence_ns=0 total_ns=1000000 index=- suboptimal=- vk_result=TIMEOUT
mundus_vk_acquire stage=acquire_timeout prev_ns=9000 acquire_ns=1000000 fence_ns=0 total_ns=1009000 index=- suboptimal=- vk_result=TIMEOUT
mundus_vk_acquire stage=fence_timeout prev_ns=9000 acquire_ns=2000 fence_ns=1000000 total_ns=1011000 index=0 suboptimal=false vk_result=TIMEOUT
mundus_vk_acquire stage=acquire_error prev_ns=9000 acquire_ns=3000 fence_ns=0 total_ns=12000 index=- suboptimal=- vk_result=ERROR_DEVICE_LOST
"""
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "viewer.log"
            path.write_text(trace, encoding="utf-8")
            report = summarize_vulkan_acquire.summarize(path)
        self.assertEqual(report["timeouts"], 3)
        self.assertEqual(report["stage_counts"], {
            "previous_submission_timeout": 1,
            "acquire_timeout": 1,
            "fence_timeout": 1,
            "acquire_error": 1,
        })
        self.assertEqual(report.get("vk_result_counts"), {"TIMEOUT": 3, "ERROR_DEVICE_LOST": 1})
        self.assertEqual(report["phases_us"]["acquire_ns"]["count"], 3)
        self.assertEqual(report["phases_us"]["acquire_ns"]["max"], 1000.0)

    def test_reads_timings_from_legacy_powershell_capture(self):
        trace = """\
acquire-stand.exe : mundus_vk_acquire stage=ok prev_ns=5000 acquire_ns=1000 fence_ns=2000 total_ns=8000 index=0 subopt
imal=false
mundus_vk_acquire stage=fence_timeout prev_ns=5000 acquire_ns=1000 fence_ns=1000000 total_ns=1006000 index=1 suboptimal=
false
"""
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "hal.log"
            path.write_text(trace, encoding="utf-16")
            report = summarize_vulkan_acquire.summarize(path)
        self.assertEqual(report["acquire_rows"], 2)
        self.assertEqual(report["timeouts"], 1)
        self.assertEqual(report["phases_us"]["fence_ns"]["count"], 2)


if __name__ == "__main__":
    unittest.main()
