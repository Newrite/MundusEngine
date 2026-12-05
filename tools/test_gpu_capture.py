import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import gpu_capture


class GpuCaptureTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cwd = Path(directory.name)
        self.log = self.cwd / "viewer.log"
        fake_os = patch.object(gpu_capture, "os", SimpleNamespace(name="nt", environ=os.environ))
        fake_os.start()
        self.addCleanup(fake_os.stop)

    @patch("gpu_capture.WindowAudit")
    @patch("gpu_capture.subprocess.Popen")
    def test_runs_without_desktop_input_and_records_target(self, popen, audit):
        process = popen.return_value
        process.pid = 14
        process.returncode = 0
        process.poll.return_value = 0
        audit.return_value.__enter__.return_value = audit.return_value
        audit.return_value.receipt.return_value = {"windows": [], "foreground": []}
        receipt = gpu_capture.run_gpu(["Game.exe", "--loose", "--headless", "--editor", "Data/Mods/Editor"], self.log,
                                      cwd=self.cwd)
        args, = popen.call_args.args
        self.assertEqual(args, ["Game.exe", "--headless", "--loose", "--headless", "--editor", "Data/Mods/Editor"])
        self.assertEqual(popen.call_args.kwargs["env"]["WGPU_BACKEND"], "vulkan")
        audit.return_value.sample.assert_called_with(14)
        self.assertEqual(receipt["render_target"], "image")
        self.assertEqual(json.loads(self.log.with_suffix(".json").read_bytes()), receipt)

    @patch("gpu_capture.WindowAudit")
    @patch("gpu_capture.subprocess.Popen")
    def test_failure_retains_exit_code_and_log(self, popen, audit):
        process = Mock(pid=14, returncode=9)
        process.poll.return_value = process.returncode
        popen.return_value = process
        audit.return_value.__enter__.return_value = audit.return_value
        audit.return_value.receipt.return_value = {"windows": [], "foreground": []}
        with self.assertRaises(gpu_capture.CaptureError) as error:
            gpu_capture.run_gpu(["Game.exe"], self.log, cwd=self.cwd)
        self.assertEqual(error.exception.exit_code, 9)
        self.assertIn(str(self.log), str(error.exception))
        self.assertEqual(json.loads(self.log.with_suffix(".json").read_bytes())["exit"], 9)

    @patch("gpu_capture.WindowAudit")
    @patch("gpu_capture.subprocess.Popen")
    def test_custom_audit_and_split_logs_keep_existing_inputs(self, popen, audit):
        config = self.log.with_suffix(".json")
        config.write_text('{"reference": true}', encoding="utf-8")
        audit_path = self.cwd / "viewer.audit.json"
        stderr_log = self.cwd / "viewer.stderr.log"
        process = Mock(pid=14, returncode=0)
        process.poll.return_value = 0

        def launch(*args, stdout, stderr, **kwargs):
            stdout.write(b"output")
            stderr.write(b"diagnostic")
            return process

        popen.side_effect = launch
        audit.return_value.receipt.return_value = {"windows": [], "foreground": []}
        receipt = gpu_capture.run_gpu(
            ["Game.exe"], self.log, cwd=self.cwd, audit_path=audit_path, stderr_log=stderr_log,
            environment={"CUSTOM": "local"}, settings={"RUST_LOG": "trace"},
        )
        self.assertEqual(popen.call_args.kwargs["env"]["CUSTOM"], "local")
        self.assertEqual(popen.call_args.kwargs["env"]["RUST_LOG"], "trace")
        self.assertNotIn("CUSTOM", receipt["render_environment"])
        self.assertEqual(config.read_text(encoding="utf-8"), '{"reference": true}')
        self.assertEqual(json.loads(audit_path.read_bytes()), receipt)
        self.assertEqual(self.log.read_bytes(), b"output")
        self.assertEqual(stderr_log.read_bytes(), b"diagnostic")

    @patch("gpu_capture.run_gpu")
    def test_cli_keeps_requested_log_filters(self, run_gpu):
        with patch.dict(os.environ, {"RUST_LOG": "error"}), patch.object(
            gpu_capture.sys, "argv",
            ["gpu_capture.py", "--inherit-render-environment", "--logging", "viewer=debug",
             "--audit", "custom.json", str(self.log), "--", "Game.exe", "--lookup-world"],
        ):
            gpu_capture.main()
        self.assertEqual(run_gpu.call_args.args[0], ["Game.exe", "--lookup-world"])
        self.assertEqual(run_gpu.call_args.kwargs["settings"]["RUST_LOG"], "error,viewer=debug")
        self.assertEqual(run_gpu.call_args.kwargs["audit_path"], Path("custom.json"))

    @patch("gpu_capture.WindowAudit")
    @patch("gpu_capture.subprocess.Popen")
    def test_timeout_kills_viewer_and_writes_receipt(self, popen, audit):
        process = Mock(pid=14, returncode=1)
        process.poll.return_value = None
        popen.return_value = process
        audit.return_value.receipt.return_value = {"windows": [], "foreground": []}
        with self.assertRaisesRegex(gpu_capture.CaptureError, "timed out"):
            gpu_capture.run_gpu(["Game.exe"], self.log, cwd=self.cwd, timeout=1e-10)
        process.kill.assert_called_once()
        self.assertIn("timed out", json.loads(self.log.with_suffix(".json").read_bytes())["failure"])



class WindowAuditTests(unittest.TestCase):
    def test_attributes_destroyed_window_via_event_thread(self):
        target = gpu_capture.WindowAudit.__new__(gpu_capture.WindowAudit)
        target._pid = 42
        target._threads = set()
        target.windows = set()
        target.vanished_windows = set()
        target.user = Mock()
        target.user.GetWindowThreadProcessId.return_value = 0
        target.user.GetAncestor.return_value = None
        target.kernel = Mock()
        target.kernel.OpenThread.return_value = 1
        target.kernel.GetProcessIdOfThread.return_value = 42
        target._observe(None, target.CREATE, 501, 0, 0, 17, 0)
        self.assertEqual(target.vanished_windows, {501})
        self.assertEqual(target.windows, set())
        target.kernel.CloseHandle.assert_called_once_with(1)
