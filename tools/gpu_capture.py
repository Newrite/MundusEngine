"""Run an image-target GPU capture with a passive Windows desktop audit."""

import argparse
from contextlib import ExitStack
import ctypes
from ctypes import wintypes
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import time


VULKAN_CAPTURE_ENV = {
    "WGPU_BACKEND": "vulkan",
    "RUST_LOG": "info,wgpu_core=warn,wgpu_hal=error",
    "NO_COLOR": "1",
}
PICK_LOGGING = "mundus_viewer::editor::viewport_pick=debug,mundus_viewer::render::viewport_depth=debug"


class CaptureError(RuntimeError):
    def __init__(self, message, exit_code=1, log=None):
        super().__init__(message)
        self.exit_code = exit_code
        self.log = log


class WindowAudit:
    """Observe top-level HWND creation and foreground events without injecting input.

    Install hooks before launch, pump the thread's event queue through process
    exit, and also enumerate HWNDs and sample foreground while it is running.
    The event thread can identify a matching process after a short-lived HWND
    is destroyed. An event whose window and thread are both already gone,
    without a previously observed thread ID, cannot be attributed.
    """

    FOREGROUND = 0x0003
    CREATE = 0x8000
    SHOW = 0x8002

    def __init__(self):
        self.user = ctypes.WinDLL("user32", use_last_error=True)
        self.kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        self.kernel.OpenThread.restype = wintypes.HANDLE
        self.kernel.OpenThread.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        self.kernel.GetProcessIdOfThread.restype = wintypes.DWORD
        self.kernel.GetProcessIdOfThread.argtypes = [wintypes.HANDLE]
        self.kernel.CloseHandle.restype = wintypes.BOOL
        self.kernel.CloseHandle.argtypes = [wintypes.HANDLE]
        self._event_type = ctypes.WINFUNCTYPE(
            None, wintypes.HANDLE, wintypes.DWORD, wintypes.HWND,
            wintypes.LONG, wintypes.LONG, wintypes.DWORD, wintypes.DWORD,
        )
        self._window_type = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        self._event = self._event_type(self._observe)
        self._window = self._window_type(self._enumerate)
        signatures = {
            "SetWinEventHook": (wintypes.HANDLE, [
                wintypes.DWORD, wintypes.DWORD, wintypes.HMODULE, self._event_type,
                wintypes.DWORD, wintypes.DWORD, wintypes.DWORD,
            ]),
            "UnhookWinEvent": (wintypes.BOOL, [wintypes.HANDLE]),
            "PeekMessageW": (wintypes.BOOL, [
                ctypes.POINTER(wintypes.MSG), wintypes.HWND,
                wintypes.UINT, wintypes.UINT, wintypes.UINT,
            ]),
            "EnumWindows": (wintypes.BOOL, [self._window_type, wintypes.LPARAM]),
            "GetForegroundWindow": (wintypes.HWND, []),
            "GetAncestor": (wintypes.HWND, [wintypes.HWND, wintypes.UINT]),
            "GetWindowThreadProcessId": (wintypes.DWORD, [
                wintypes.HWND, ctypes.POINTER(wintypes.DWORD),
            ]),
        }
        for name, (result, args) in signatures.items():
            function = getattr(self.user, name)
            function.restype, function.argtypes = result, args
        self._hooks = []
        self._pid = None
        self._threads = set()
        self.windows = set()
        self.vanished_windows = set()
        self.foreground = set()
        self.samples = 0

    def __enter__(self):
        # Create the thread message queue before registering out-of-context hooks.
        self.user.PeekMessageW(ctypes.byref(wintypes.MSG()), None, 0, 0, 0)
        for event in (self.FOREGROUND, self.CREATE, self.SHOW):
            hook = self.user.SetWinEventHook(event, event, None, self._event, 0, 0, 0)
            if not hook:
                error = ctypes.WinError(ctypes.get_last_error())
                self.__exit__(None, None, None)
                raise error
            self._hooks.append(hook)
        return self

    def __exit__(self, *_):
        for hook in self._hooks:
            self.user.UnhookWinEvent(hook)
        self._hooks.clear()

    def _owned(self, hwnd, event_thread=0):
        if not hwnd or self._pid is None:
            return False
        owner = wintypes.DWORD()
        window_thread = self.user.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == self._pid:
            if window_thread:
                self._threads.add(window_thread)
            return True
        if not event_thread or event_thread == window_thread:
            return False
        handle = self.kernel.OpenThread(0x0800, False, event_thread)  # THREAD_QUERY_LIMITED_INFORMATION
        if handle:
            try:
                owner_pid = self.kernel.GetProcessIdOfThread(handle)
            finally:
                self.kernel.CloseHandle(handle)
            if owner_pid == self._pid:
                self._threads.add(event_thread)
                return True
            if owner_pid:
                self._threads.discard(event_thread)
                return False
        return event_thread in self._threads

    def _observe(self, _hook, event, hwnd, object_id, child_id, thread_id, _event_time):
        if object_id != 0 or child_id != 0 or not self._owned(hwnd, thread_id):
            return
        if event == self.FOREGROUND:
            self.foreground.add(hwnd)
        else:
            ancestor = self.user.GetAncestor(hwnd, 2)  # GA_ROOT
            if ancestor == hwnd:
                self.windows.add(hwnd)
            elif ancestor is None:
                # The event belongs to this process, but the window closed
                # before its top-level status could be determined.
                self.vanished_windows.add(hwnd)

    def _enumerate(self, hwnd, _):
        if self._owned(hwnd):
            self.windows.add(hwnd)
        return True

    def sample(self, pid):
        self._pid = pid
        message = wintypes.MSG()
        # PeekMessage dispatches the sent WinEvent callbacks on this thread.
        while self.user.PeekMessageW(ctypes.byref(message), None, 0, 0, 1):
            pass
        if not self.user.EnumWindows(self._window, 0):
            raise ctypes.WinError(ctypes.get_last_error())
        hwnd = self.user.GetForegroundWindow()
        if self._owned(hwnd):
            self.foreground.add(hwnd)
        self.samples += 1

    def receipt(self):
        return {
            "windows": sorted(self.windows),
            "vanished_windows": sorted(self.vanished_windows),
            "foreground": sorted(self.foreground),
            "samples": self.samples,
            "hooks": ["foreground", "object_create", "object_show"],
        }


def run_gpu(args, log, *, cwd, timeout=180, settings=None, clean_environment=False,
            success=True, audit_path=None, stderr_log=None, environment=None):
    """Run the real viewer on Vulkan and write its exit and desktop evidence."""
    args = list(map(str, args))
    audit_path = audit_path if audit_path is not None else log.with_suffix(".json")
    log.parent.mkdir(parents=True, exist_ok=True)
    audit_path.parent.mkdir(parents=True, exist_ok=True)
    if not args or not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("a viewer command and finite positive timeout are required")
    if args[1:2] != ["--headless"]:
        args.insert(1, "--headless")
    settings = {**VULKAN_CAPTURE_ENV, **(settings or {})}
    env = dict(os.environ if environment is None else environment)
    if clean_environment:
        env = {key: value for key, value in env.items() if not key.startswith(("MUNDUS_", "WGPU_"))}
    env.update(settings)
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    started = time.monotonic()
    input_source = "programmatic_pixel" if "--pick-pixel" in args else "none"
    receipt = {"argv": args, "cwd": str(cwd), "render_target": "image", "input": input_source,
               "render_environment": settings, "pid": None, "exit": None, "failure": None}
    process = None
    audit = None
    failure = None
    try:
        # Windows is the GPU verification host. Linux still gets --headless and a
        # bounded subprocess but lacks Win32 desktop evidence.
        if os.name == "nt":
            audit = WindowAudit()
            audit.__enter__()
        with ExitStack() as streams:
            stream = streams.enter_context(log.open("wb"))
            stderr = subprocess.STDOUT
            if stderr_log is not None:
                stderr_log.parent.mkdir(parents=True, exist_ok=True)
                stderr = streams.enter_context(stderr_log.open("wb"))
            process = subprocess.Popen(args, cwd=cwd, env=env, stdout=stream, stderr=stderr,
                                       creationflags=creationflags)
            receipt["pid"] = process.pid
            while True:
                if audit is not None:
                    audit.sample(process.pid)
                if process.poll() is not None:
                    break
                remaining = started + timeout - time.monotonic()
                if remaining <= 0:
                    raise CaptureError(f"Vulkan capture timed out after {timeout:g}s")
                try:
                    process.wait(timeout=min(remaining, 0.05))
                except subprocess.TimeoutExpired:
                    continue
        if (process.returncode == 0) != success:
            raise CaptureError(f"Vulkan capture exited with {process.returncode}", process.returncode or 1)
    except (CaptureError, OSError) as error:
        failure = error
    finally:
        if process is not None:
            if process.poll() is None:
                process.kill()
                process.wait()
            receipt["exit"] = process.returncode
        if audit is not None:
            try:
                if process is not None:
                    audit.sample(process.pid)
            except OSError as error:
                failure = failure or error
            finally:
                audit.__exit__(None, None, None)
            desktop = audit.receipt()
            receipt["desktop"] = desktop
            if desktop["windows"] or desktop["foreground"] or desktop.get("vanished_windows"):
                failure = failure or CaptureError(f"headless process used the desktop: {desktop}")
        receipt["seconds"] = time.monotonic() - started
        if failure is not None:
            receipt["failure"] = str(failure)
        audit_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    if failure is not None:
        diagnostic_log = stderr_log if stderr_log is not None else log
        raise CaptureError(f"{failure}; see {diagnostic_log}",
                           getattr(failure, "exit_code", 1), diagnostic_log) from failure
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument("--logging", help="additional Rust log filters")
    parser.add_argument("--inherit-render-environment", action="store_true",
                        help="keep explicitly set Vulkan, logging and color environment overrides")
    parser.add_argument("--audit", type=Path, help="override the path of the JSON process audit")
    parser.add_argument("--stderr-log", type=Path, help="write stderr to a separate file")
    parser.add_argument("log", type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    options = parser.parse_args()
    if not math.isfinite(options.timeout) or options.timeout <= 0 or not options.command:
        parser.error("a positive timeout and viewer command are required")
    settings = {}
    if options.inherit_render_environment:
        settings = {key: os.environ[key] for key in VULKAN_CAPTURE_ENV if key in os.environ}
    if options.logging:
        filters = settings.get("RUST_LOG", VULKAN_CAPTURE_ENV["RUST_LOG"])
        settings["RUST_LOG"] = filters + "," + options.logging if filters else options.logging
    run_gpu(options.command, options.log.resolve(), cwd=Path.cwd(), timeout=options.timeout,
            settings=settings, audit_path=options.audit, stderr_log=options.stderr_log)


def run_cli(entrypoint):
    try:
        entrypoint()
    except CaptureError as error:
        print(error, file=sys.stderr)
        if error.log is not None and error.log.is_file():
            with error.log.open("rb") as stream:
                stream.seek(max(0, error.log.stat().st_size - 4096))
                tail = stream.read().decode("utf-8", errors="replace").strip()
            if tail:
                print(tail, file=sys.stderr)
        raise SystemExit(error.exit_code) from None


if __name__ == "__main__":
    run_cli(main)
