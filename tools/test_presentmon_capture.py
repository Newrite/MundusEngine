"""Checks for the PresentMon capture verifier on synthetic output."""

import csv
import tempfile
import unittest
from pathlib import Path

import presentmon_capture

COLUMNS = [
    "Application", "ProcessID", "SwapChainAddress", "Runtime", "SyncInterval",
    "PresentFlags", "Dropped", "TimeInSeconds", "msInPresentAPI",
    "msBetweenPresents", "AllowsTearing", "PresentMode", "msUntilRenderComplete",
    "msUntilDisplayed", "msBetweenDisplayChange", "msFlipDelay",
    "msUntilRenderStart", "msGPUActive", "QPCTime",
]


class CaptureVerifierTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.path = Path(self.directory.name)
        self.csv_path = self.path / "presentmon.csv"
        self.log_path = self.path / "presentmon.log"

    def tearDown(self):
        self.directory.cleanup()

    def write_capture(self, rows, log="Started recording.\nStopped recording.\n", encoding="utf-16"):
        with self.csv_path.open("w", newline="", encoding="utf-8") as file:
            writer = csv.DictWriter(file, fieldnames=COLUMNS)
            writer.writeheader()
            for process_id, swapchain, dropped, interval in rows:
                writer.writerow({
                    "ProcessID": process_id,
                    "SwapChainAddress": swapchain,
                    "Dropped": dropped,
                    "PresentMode": "Composed: Flip",
                    "msBetweenPresents": interval,
                    "msBetweenDisplayChange": interval,
                })
        self.log_path.write_bytes(log.encode(encoding))

    def test_accepts_one_process_one_swapchain(self):
        self.write_capture([("4321", "0x1", "0", "8.33"), ("4321", "0x1", "1", "16.6")])
        report = presentmon_capture.verify_capture(self.csv_path, self.log_path, 4321)
        self.assertEqual(report["rows"], 2)
        self.assertEqual(report["dropped"], 1)
        self.assertEqual(report["displayed_intervals"], 1)
        self.assertEqual(report["present_modes"], ["Composed: Flip"])

    def test_utf16_log_is_decoded(self):
        # PresentMon writes its console log as UTF-16LE with a BOM; a UTF-8 read
        # would not find the recording marker.
        self.write_capture([("7", "0x1", "0", "8.33")])
        self.assertIn("Started recording.", presentmon_capture.read_log(self.log_path))

    def test_rejects_a_second_process(self):
        self.write_capture([("7", "0x1", "0", "8.33"), ("8", "0x1", "0", "8.33")])
        with self.assertRaises(ValueError):
            presentmon_capture.verify_capture(self.csv_path, self.log_path)

    def test_rejects_lost_events(self):
        self.write_capture(
            [("7", "0x1", "0", "8.33")],
            log="Started recording.\n123 ETW events were lost.\n",
        )
        with self.assertRaises(ValueError):
            presentmon_capture.verify_capture(self.csv_path, self.log_path, 7)

    def test_rejects_missing_display_interval(self):
        self.write_capture([("7", "0x1", "0", "NA")])
        with self.assertRaises(ValueError):
            presentmon_capture.verify_capture(self.csv_path, self.log_path, 7)


if __name__ == "__main__":
    unittest.main()
