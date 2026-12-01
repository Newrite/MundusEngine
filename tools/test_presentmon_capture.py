"""Checks for the PresentMon capture verifier on synthetic output."""

import csv
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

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


class CaptureProcessTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.presentmon = Path(directory.name) / "PresentMon.exe"
        self.output = Path(directory.name) / "capture"
        self.viewer_argv = ["mundus-viewer.exe"]
        self.viewer = Mock(pid=4321)
        self.viewer.wait.return_value = 0
        self.viewer.poll.return_value = 0
        self.collector = Mock()
        self.collector.returncode = 0
        self.collector.wait.return_value = 0
        self.collector.poll.return_value = 0
        self.popen = self.start_patch(subprocess, "Popen")
        self.run = self.start_patch(subprocess, "run")
        self.start_patch(subprocess, "CREATE_NO_WINDOW", 0, create=True)
        self.start_patch(presentmon_capture, "wait_for_recording")

    def start_patch(self, target, name, *args, **kwargs):
        patcher = patch.object(target, name, *args, **kwargs)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def cleanup_commands(self):
        collector_argv = self.popen.call_args_list[0].args[0]
        return (
            collector_argv[:3] + ["--terminate_existing_session"],
            ["logman.exe", "stop", collector_argv[2], "-ets"],
        )

    def test_launch_rejects_rows_from_a_different_process(self):
        def popen(argv, *, stdout, **_):
            if argv == self.viewer_argv:
                return self.viewer
            stdout.write(b"Started recording.\n")
            csv_path = Path(argv[argv.index("--output_file") + 1])
            csv_path.write_text(
                "ProcessID,SwapChainAddress,PresentMode,Dropped,msBetweenDisplayChange\n"
                "1234,0x1,Composed: Flip,0,8.33\n",
                encoding="utf-8",
            )
            return self.collector

        self.popen.side_effect = popen
        with self.assertRaisesRegex(ValueError, "outside PID 4321: 1234"):
            presentmon_capture.launch(self.presentmon, self.output, 2, self.viewer_argv)
        self.run.assert_not_called()

    def test_launch_cleans_up_session_after_presentmon_exits_unsuccessfully(self):
        self.popen.side_effect = [self.collector, self.viewer]
        self.collector.poll.return_value = self.collector.returncode = 7
        self.collector.wait.return_value = 7
        self.run.side_effect = [subprocess.CalledProcessError(1, "PresentMon"), None]

        with self.assertRaisesRegex(RuntimeError, "PresentMon exited with 7"):
            presentmon_capture.launch(self.presentmon, self.output, 2, self.viewer_argv)
        self.assertEqual([call.args[0] for call in self.run.call_args_list], list(self.cleanup_commands()))
        self.collector.kill.assert_not_called()

    def test_capture_preserves_timeout_when_cleanup_waits_also_time_out(self):
        self.popen.return_value = self.collector
        self.collector.poll.return_value = None
        original_error = subprocess.TimeoutExpired("capture wait", 12)
        self.collector.wait.side_effect = [
            original_error,
            subprocess.TimeoutExpired("graceful cleanup wait", 5),
            subprocess.TimeoutExpired("kill cleanup wait", 5),
        ]
        actions = []
        self.run.side_effect = lambda command, **_: actions.append(command)
        self.collector.kill.side_effect = lambda: actions.append("kill")

        with self.assertRaises(subprocess.TimeoutExpired) as failure:
            presentmon_capture.capture(self.presentmon, self.output, 4321, 2)
        self.assertIs(failure.exception, original_error)
        stop, fallback = self.cleanup_commands()
        self.assertEqual(actions, [stop, "kill", fallback])

    def test_capture_falls_back_when_graceful_stop_is_interrupted(self):
        self.popen.return_value = self.collector
        self.collector.poll.return_value = None
        self.collector.wait.side_effect = [subprocess.TimeoutExpired("capture wait", 12), 1]
        self.run.side_effect = [KeyboardInterrupt, None]

        with self.assertRaises(KeyboardInterrupt):
            presentmon_capture.capture(self.presentmon, self.output, 4321, 2)
        self.collector.kill.assert_called_once_with()
        self.assertEqual([call.args[0] for call in self.run.call_args_list], list(self.cleanup_commands()))

    def test_launch_kills_timed_out_viewer_and_cleans_up_presentmon(self):
        self.popen.side_effect = [self.collector, self.viewer]
        self.viewer.poll.return_value = self.collector.poll.return_value = None
        original_error = subprocess.TimeoutExpired("viewer wait", 122)
        self.viewer.wait.side_effect = [original_error, subprocess.TimeoutExpired("kill viewer wait", 5)]
        self.collector.wait.return_value = 0

        with self.assertRaises(subprocess.TimeoutExpired) as failure:
            presentmon_capture.launch(self.presentmon, self.output, 2, self.viewer_argv)
        self.assertIs(failure.exception, original_error)
        self.viewer.kill.assert_called_once_with()
        self.assertEqual([call.args[0] for call in self.run.call_args_list], [self.cleanup_commands()[0]])


if __name__ == "__main__":
    unittest.main()
