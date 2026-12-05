"""Capture Editor pixel picks on Vulkan, with opt-in physical Alt-clicks."""

import argparse
import ctypes
from ctypes import wintypes
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
import time

from gpu_capture import PICK_LOGGING, VULKAN_CAPTURE_ENV, run_gpu, run_cli
from native_record_authoring import DEFAULT_COOKER, add_visual_records


ROOT = Path(__file__).resolve().parents[1]
WIDTH, HEIGHT = 3440, 1440
NEAR = 0.08
VEGETATION_CATALOG = Path("vegetation-lods/catalog.json")


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def project_ray(x, y):
    focal = HEIGHT / (2 * math.tan(math.pi / 8))
    return [int(WIDTH / 2 + x * focal), int(HEIGHT / 2 - y * focal)]


def prepare_portal(source, cooker):
    shutil.copytree(ROOT / "data/portal-lab", source)
    world = source / "world/portal-lab"
    index = json.loads((world / "index.json").read_bytes())
    courtyard = world / "spaces/courtyard.json"
    scene = json.loads(courtyard.read_bytes())
    key = "world/portal-lab/meshes/pick-triangle.mesh"

    # Opposite triangles with a nondegenerate conservative bounding box.
    # The +Z-facing surface occupies local y <= x.
    vertices = [(-0.65, -0.65), (0.65, -0.65), (0.65, 0.65)]
    with (source / key).open("xb") as mesh:
        for z, normal in [(0, 1), (-0.02, -1)]:
            for x, y in vertices:
                mesh.write(struct.pack("<8f", x, y, z, 0, 0, normal, 0, 0))
        mesh.write(struct.pack("<6I", 0, 1, 2, 5, 4, 3))
    index["meshes"].append({
        "id": "pick-triangle", "key": key,
        "bounds": {"min": [-0.65, -0.65, -0.02], "max": [0.65, 0.65, 0]},
        "lods": [{"vertices": 6, "indices": 6, "error": 0}],
    })
    add_visual_records(
        cooker, source, index, "mundus.base",
        materials={
            "pick-triangle": {"color": [0.9, 0.2, 0.04]},
            "pick-box": {"color": [0.05, 0.45, 0.9]},
        },
        objects={
            "pick-triangle": {"geometry": {"kind": "mesh", "mesh": key}, "material": "pick-triangle"},
            "pick-box": {"geometry": {"kind": "box", "sizeMeters": [0.4] * 3}, "material": "pick-box"},
        },
    )
    witnesses = [
        ("pick-near", "pick-triangle", [1.60, 1.7, 5]),
        ("pick-far", "pick-triangle", [2.24, 2.05, 4]),
        ("pick-direct", "pick-box", [-2.10, 1.9, 3]),
        ("pick-through-portal", "pick-box", [0, 1.7, -0.55]),
    ]
    for identity, base, position in witnesses:
        scene["placements"].append({
            "id": identity, "base": base,
            "pose": {"translation": position, "rotation": [0, 0, 0, 1]},
            "origin": f"world/portal-lab/spaces/courtyard.json#{identity}",
        })
    write_json(world / "index.json", index)
    write_json(courtyard, scene)
    return [
        {"case": "overlap_front", "pixel": project_ray(0.60, 0), "placement": "pick-near", "depth": NEAR / 3},
        {"case": "behind_bounds_only", "pixel": project_ray(0.55, 0.04), "placement": "pick-far", "depth": NEAR / 4},
        {"case": "direct_box", "pixel": project_ray(-0.42, 0.04), "placement": "pick-direct", "depth": NEAR / 4.8},
        {"case": "opaque_portal_aperture", "pixel": project_ray(0, 0), "placement": None, "depth": NEAR / 8},
    ]


class Desktop:
    """Use physical client pixels and only send input to the focused viewer."""

    def __init__(self):
        self.user = ctypes.WinDLL("user32", use_last_error=True)
        self.callback = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        signatures = {
            "GetForegroundWindow": (wintypes.HWND, []),
            "GetWindowThreadProcessId": (wintypes.DWORD, [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]),
            "EnumWindows": (wintypes.BOOL, [self.callback, wintypes.LPARAM]),
            "IsWindowVisible": (wintypes.BOOL, [wintypes.HWND]),
            "GetClientRect": (wintypes.BOOL, [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]),
            "GetWindowRect": (wintypes.BOOL, [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]),
            "ClientToScreen": (wintypes.BOOL, [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]),
            "SetWindowPos": (wintypes.BOOL, [wintypes.HWND, wintypes.HWND] + [ctypes.c_int] * 4 + [wintypes.UINT]),
            "SetForegroundWindow": (wintypes.BOOL, [wintypes.HWND]),
            "BringWindowToTop": (wintypes.BOOL, [wintypes.HWND]),
            "PeekMessageW": (wintypes.BOOL, [ctypes.POINTER(wintypes.MSG), wintypes.HWND] + [wintypes.UINT] * 3),
            "AttachThreadInput": (wintypes.BOOL, [wintypes.DWORD, wintypes.DWORD, wintypes.BOOL]),
            "SetCursorPos": (wintypes.BOOL, [ctypes.c_int, ctypes.c_int]),
            "PostMessageW": (wintypes.BOOL, [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]),
            "keybd_event": (None, [wintypes.BYTE, wintypes.BYTE, wintypes.DWORD, ctypes.c_size_t]),
            "mouse_event": (None, [wintypes.DWORD] * 4 + [ctypes.c_size_t]),
        }
        for name, (result, args) in signatures.items():
            function = getattr(self.user, name)
            function.restype = result
            function.argtypes = args
        self.user.SetProcessDPIAware()

    def primary(self, pid):
        result = []

        @self.callback
        def visit(hwnd, _):
            owner = wintypes.DWORD()
            rect = wintypes.RECT()
            self.user.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
            if (owner.value == pid and self.user.IsWindowVisible(hwnd)
                    and self.user.GetClientRect(hwnd, ctypes.byref(rect))
                    and (rect.right, rect.bottom) == (WIDTH, HEIGHT)):
                result.append(hwnd)
            return True

        self.user.EnumWindows(visit, 0)
        return next(iter(result), None)

    def focus(self, hwnd):
        if self.user.GetForegroundWindow() == hwnd or self.user.SetForegroundWindow(hwnd):
            return
        previous = self.user.GetForegroundWindow()
        thread = self.user.GetWindowThreadProcessId(previous, None)
        caller = ctypes.windll.kernel32.GetCurrentThreadId()
        message = wintypes.MSG()
        self.user.PeekMessageW(ctypes.byref(message), None, 0, 0, 0)
        attached = thread and thread != caller and self.user.AttachThreadInput(caller, thread, True)
        try:
            self.user.BringWindowToTop(hwnd)
            self.user.SetForegroundWindow(hwnd)
        finally:
            if attached:
                self.user.AttachThreadInput(caller, thread, False)
        if self.user.GetForegroundWindow() != hwnd:
            raise RuntimeError("could not focus the measured viewer")

    def origin(self, hwnd):
        position = wintypes.POINT()
        if not self.user.ClientToScreen(hwnd, ctypes.byref(position)):
            raise ctypes.WinError(ctypes.get_last_error())
        return position.x, position.y

    def place_on_primary(self, hwnd):
        # The second monitor can be narrower than the requested client area.
        # Preserve its dimensions and move the physical viewport onto monitor 0.
        x, y = self.origin(hwnd)
        rect = wintypes.RECT()
        if not (self.user.GetWindowRect(hwnd, ctypes.byref(rect))
                and self.user.SetWindowPos(hwnd, None, rect.left - x, rect.top - y, 0, 0, 0x0005)):
            raise ctypes.WinError(ctypes.get_last_error())

    def click(self, hwnd, pixel):
        if self.user.GetForegroundWindow() != hwnd:
            raise RuntimeError("viewer lost foreground before the click")
        x, y = self.origin(hwnd)
        if not self.user.SetCursorPos(x + pixel[0], y + pixel[1]):
            raise ctypes.WinError(ctypes.get_last_error())
        time.sleep(0.04)
        # VK_LMENU, WM_LBUTTONDOWN, WM_LBUTTONUP, KEYEVENTF_KEYUP.
        self.user.keybd_event(0xA4, 0, 0, 0)
        released = False
        try:
            self.user.mouse_event(0x0002, 0, 0, 0, 0)
            time.sleep(0.025)
            point = {"release_utc_ns": time.time_ns(), "release_qpc_ns": time.perf_counter_ns()}
            self.user.mouse_event(0x0004, 0, 0, 0, 0)
            released = True
            time.sleep(0.05)
            return point
        finally:
            if not released:
                self.user.mouse_event(0x0004, 0, 0, 0, 0)
            self.user.keybd_event(0xA4, 0, 2, 0)

    def screenshot(self, hwnd, path):
        from PIL import ImageGrab

        x, y = self.origin(hwnd)
        ImageGrab.grab((x, y, x + WIDTH, y + HEIGHT), all_screens=True).save(path)


def wait_for_window(desktop, process, timeout):
    deadline = time.monotonic() + timeout
    while process.poll() is None and time.monotonic() < deadline:
        if hwnd := desktop.primary(process.pid):
            return hwnd
        time.sleep(0.05)
    raise RuntimeError(f"viewer did not create its 3440x1440 window, exit={process.poll()}")


def effective_mesh_products():
    cache = Path(os.environ["LOCALAPPDATA"]) / "MundusEngine-HLOD"
    return {folder for folder in cache.glob("vegetation-*")
            if (folder / VEGETATION_CATALOG).is_file()}


def preserve_effective_meshes(out, previous):
    created = effective_mesh_products() - previous
    if not created:
        return None
    if len(created) != 1:
        raise RuntimeError("could not isolate the captured Editor's effective vegetation mount")
    overlay = created.pop()
    catalog = (overlay / VEGETATION_CATALOG).read_bytes()
    output = out / "effective-meshes"
    (output / VEGETATION_CATALOG.parent).mkdir(parents=True)
    (output / VEGETATION_CATALOG).write_bytes(catalog)
    keys = {group["product"]["mesh"]["key"] for group in json.loads(catalog)["groups"]
            if group["product"] is not None}
    for key in sorted(map(Path, keys)):
        if key.is_absolute() or ".." in key.parts:
            raise ValueError(f"effective mesh is outside the Editor mount: {key}")
        destination = output / key
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(overlay / key, destination)
    return str(output.relative_to(out))


def capture(args, prepare=prepare_portal, drive=None):
    import psutil

    interactive = getattr(args, "interactive", False)
    if not interactive and (drive is not None or args.presentmon or getattr(args, "flight_camera", None)):
        raise ValueError("the input driver, PresentMon, and the standing flight input fixture require --interactive")

    jobs = {"cargo.exe", "rustc.exe", "rust-lld.exe", "lld-link.exe", "link.exe", "clippy-driver.exe"}
    active = [p.info for p in psutil.process_iter(("pid", "name"))
              if (p.info["name"] or "").lower() in jobs]
    if active:
        raise RuntimeError(f"native check requires the compiler to finish: {active}")
    out = args.output.resolve()
    out.mkdir(parents=True)
    config = json.loads(args.config.read_bytes())
    source = args.source
    if args.mode == "portal":
        source = out / "authoring"
        cases = prepare(source, args.cooker)
        config.update(static_mesh_batch=True, static_mesh_batch_deferred=True)
    else:
        if source is None:
            raise ValueError("Coastal needs --source")
        cases = [{"case": f"grid_{x}_{y}", "pixel": [x, y]}
                 for y in range(430, 1071, 80) for x in range(1130, 2771, 205)]
        if args.cases:
            cases = json.loads(args.cases.read_bytes())
            if not cases or len({case["case"] for case in cases}) != len(cases) or any(
                not (0 <= x < WIDTH and 0 <= y < HEIGHT) for x, y in (case["pixel"] for case in cases)
            ):
                raise ValueError("Coastal cases need unique names and physical pixels inside the viewport")
    config_file = out / "config.json"
    write_json(config_file, config)
    write_json(out / "cases.json", cases)
    argv = [str(args.exe.resolve(strict=True)), "--loose", str(source.resolve(strict=True)),
            "--editor", str(out / "edits"), "--config", str(config_file),
            "--resolution", f"{WIDTH}x{HEIGHT}"]
    if args.pack:
        argv.extend(["--hlod-editor-base", str(args.pack.resolve(strict=True))])
    if args.cache:
        argv.extend(["--hlod-cache", str(args.cache.resolve())])
    settings = {
        **VULKAN_CAPTURE_ENV,
        "RUST_LOG": VULKAN_CAPTURE_ENV["RUST_LOG"] + "," + PICK_LOGGING,
    }
    if args.mode == "portal" or getattr(args, "placement_receipts", False):
        settings["MUNDUS_PLACEMENT_PAGE_RECEIPTS"] = "1"
        settings["RUST_LOG"] += ",mundus_viewer::placement_page_receipts=debug"
    if getattr(args, "flight_camera", None):
        camera = args.flight_camera.resolve(strict=True)
        settings.update(MUNDUS_C3_RECEIVER_FIXTURE=str(camera), MUNDUS_FOREST_MAIN_RECEIPTS="1",
                        MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS="90")
        argv.extend(["--terrain-flight-route", str(out / "route"), "--flight-profile", "valley-still",
                     "--flight-altitude", "250", "--flight-pitch", "-4"])
    environment = {k: v for k, v in os.environ.items() if not k.startswith(("MUNDUS_", "WGPU_"))}
    environment.update(settings)
    receipt = {"argv": argv, "revision": args.revision, "settings": settings,
               "binary_sha256": sha256(Path(argv[0])), "config_sha256": sha256(config_file),
               "mode": args.mode, "settle_seconds": args.settle, "repeats": args.repeat}
    if args.mode == "portal":
        receipt["cooker_sha256"] = sha256(args.cooker)
    if args.pack:
        receipt["pack_index_sha256"] = sha256(args.pack / "active.idx")
    snapshot_meshes = getattr(args, "snapshot_effective_meshes", False)
    previous_products = effective_mesh_products() if snapshot_meshes else set()
    if not interactive:
        fixture = out / "capture.json"
        write_json(fixture, {"version": 1, "settle_ms": max(1, round(args.settle * 1000))})
        argv.insert(1, "--headless")
        argv.extend(("--capture-spawn", str(out / "frame.png"),
                     "--capture-spawn-fixture", str(fixture)))
        requests = []
        for repeat in range(args.repeat):
            for case in cases:
                x, y = case["pixel"]
                argv.extend(("--pick-pixel", f"{x},{y}"))
                requests.append({"repeat": repeat, **case, "command_id": len(requests) + 1,
                                 "screenshot": "frame.png"})
        receipt.update(render_target="image", input="programmatic_pixel", pixel_requests=requests)
        try:
            run_gpu(argv, out / "viewer.log", cwd=ROOT, timeout=args.deadline,
                          settings=settings, clean_environment=True)
            if snapshot_meshes:
                receipt["effective_meshes"] = preserve_effective_meshes(out, previous_products)
        finally:
            capture_receipt = out / "viewer.json"
            if capture_receipt.is_file():
                run = json.loads(capture_receipt.read_bytes())
                receipt.update(pid=run["pid"], viewer_exit=run["exit"], desktop=run.get("desktop"))
            write_json(out / "run.json", receipt)
        return

    receipt.update(render_target="window", input="physical_alt_click", clicks=[])
    desktop = Desktop()
    hwnd = None
    with (out / "viewer.log").open("xb") as log:
        process = subprocess.Popen(argv, cwd=ROOT, env=environment, stdout=log, stderr=subprocess.STDOUT)
        try:
            receipt["pid"] = process.pid
            hwnd = wait_for_window(desktop, process, args.deadline)
            desktop.focus(hwnd)
            desktop.place_on_primary(hwnd)
            time.sleep(args.settle)
            receipt["window_client_origin"] = desktop.origin(hwnd)
            if args.presentmon:
                from presentmon_capture import capture as capture_presentmon

                receipt["presentmon_idle"] = capture_presentmon(
                    args.presentmon.resolve(strict=True), out / "idle", process.pid, args.idle_seconds,
                )
                if desktop.user.GetForegroundWindow() != hwnd:
                    raise RuntimeError("viewer lost foreground during the idle capture")
            desktop.screenshot(hwnd, out / "before.png")
            if drive is not None:
                drive(desktop, hwnd, process, out, receipt, cases)
            else:
                for repeat in range(args.repeat):
                    for case in cases:
                        if process.poll() is not None:
                            raise RuntimeError(f"viewer exited early with code {process.returncode}")
                        point = desktop.click(hwnd, case["pixel"])
                        receipt["clicks"].append({"repeat": repeat, **case, **point})
                        time.sleep(args.pause)
                        if args.mode == "portal" and repeat == 0:
                            desktop.screenshot(hwnd, out / f"{case['case']}.png")
            if snapshot_meshes:
                # Preserve the live overlay after input so file copies do not affect timing.
                receipt["effective_meshes"] = preserve_effective_meshes(out, previous_products)
        finally:
            if hwnd:
                desktop.user.PostMessageW(hwnd, 0x0010, 0, 0)  # WM_CLOSE
            try:
                receipt["viewer_exit"] = process.wait(12)
            except subprocess.TimeoutExpired:
                process.terminate()
                receipt["viewer_exit"] = process.wait(12)
            write_json(out / "run.json", receipt)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("portal", "coastal"))
    parser.add_argument("output", type=Path)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER,
                        help="mundus-cook for the Portal fixture's Records ledger")
    parser.add_argument("--revision", required=True)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--source", type=Path)
    parser.add_argument("--pack", type=Path)
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--cases", type=Path, help="optional Coastal JSON click vector")
    parser.add_argument("--flight-camera", type=Path, help="hold a Coastal receiver fixture instead of spawn")
    parser.add_argument("--placement-receipts", action="store_true", help="diagnose Coastal resident draw membership")
    parser.add_argument("--snapshot-effective-meshes", action="store_true", help="preserve generated mesh control inputs")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--settle", type=float, default=12)
    parser.add_argument("--pause", type=float, default=0.25)
    parser.add_argument("--deadline", type=float, default=180)
    parser.add_argument("--interactive", action="store_true", help="use a foreground Editor window and physical input")
    parser.add_argument("--presentmon", type=Path, help="collect a passive native capture before input")
    parser.add_argument("--idle-seconds", type=int, default=10)
    args = parser.parse_args()
    if args.repeat < 0 or args.settle < 0 or args.pause < 0 or args.deadline <= 0 or args.idle_seconds < 1:
        parser.error("deadline and idle-seconds must be positive, repeat, settle and pause must be nonnegative")
    if args.repeat == 0 and args.presentmon is None:
        parser.error("zero repetitions requires an idle PresentMon capture")
    if (args.presentmon or args.flight_camera) and not args.interactive:
        parser.error("--presentmon and --flight-camera require --interactive")
    if args.flight_camera and args.mode != "coastal":
        parser.error("flight-camera requires Coastal mode")
    if args.snapshot_effective_meshes and args.mode != "coastal":
        parser.error("snapshot-effective-meshes requires Coastal mode")
    capture(args)


if __name__ == "__main__":
    run_cli(main)
