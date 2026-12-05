"""Verify a stable PlacementKey moved across spaces in installed Game and Editor.

The test copies Portal Lab, then adds a few canonical neighbor keys to its
placement section. Scene, WorldIndex and asset payloads are kept intact.
Independent packages A and B publish complete Put or Remove operations at the
same VFS name. For both loose and packed inputs, the verifier uses the native
lookup, portal motion, streaming diagnostics and an actual Editor Alt-click.
Run after a locked release build with a Vulkan-capable Windows display.
"""

import argparse
import ctypes
import hashlib
import json
import math
import os
import re
import shutil
import struct
import subprocess
import time
from ctypes import wintypes
from pathlib import Path

from capture_editor_picking import Desktop, HEIGHT, WIDTH, wait_for_window
from verify_editor_picking import native_requests
from verify_records_object_spatial import hash_pack
from verify_records_slice import Check, ROOT, SOURCE, WORLD, dump, read, receipts
from verify_resource_registration import read_witness, startup_counters, surface_witness


KEY = "mundus.base:0x4"
MISSING = "mundus.base:0xffff"
OBELISK_DEFINITION = "mundus.base:0x11"
MOD_A = Path("Data/Mods/PlacementA")
MOD_B = Path("Data/Mods/PlacementB")
PACKAGE_A = "acceptance.placement-a"
PACKAGE_B = "acceptance.placement-b"
SECTION = "records/placements.json"
COURTYARD = "courtyard"
OBSERVATORY = "observatory"
SPACE_KEYS = {COURTYARD: "mundus.base:0xa1", OBSERVATORY: "mundus.base:0xa2"}
NEIGHBORS = {
    "mundus.base:0x5": (COURTYARD, "portal-wall-west"),
    "mundus.base:0x6": (COURTYARD, "sculpture-west"),
    "mundus.base:0x7": (OBSERVATORY, "portal-jamb-north"),
    "mundus.base:0x8": (OBSERVATORY, "sculpture"),
    "mundus.base:0x9e": (COURTYARD, "garden-edge-east"),
    "mundus.base:0x9f": (OBSERVATORY, "far-globe-south"),
    "mundus.base:0xb": (OBSERVATORY, "near-column"),
}
CONTROLS = ("mundus.base:0x9e", "mundus.base:0x9f")
QUERIES = (KEY, *NEIGHBORS, MISSING, OBELISK_DEFINITION)
LOCATOR_INDEX = "keyed-placement-locator/index.json"
POSE_A = {"translation": [-1.6, 0.65, 7.7], "rotation": [0, 0, 0, 1]}
POSE_B = {"translation": [-3.95, 1.65, -2.1], "rotation": [0, 0, 0, 1]}
CAMERA_A = [0, 1.7, 11.6]
CAMERA_B = [-5.35, 1.65, -2.1]
HALF = math.sqrt(0.5)
STANDING = [0, 0, 0, 1]
EAST = [0, -HALF, 0, HALF]


def original_rows(source):
    world = read(source / WORLD)
    scenes = {space["id"]: read(source / space["scene"]) for space in world["spaces"]}
    return world, {room: {row["id"]: row for row in scene["placements"]}
                   for room, scene in scenes.items()}


def contribution(key, space, definition, alias, pose, **fields):
    return {
        "op": "put", "key": key, "space": space, "definition": definition,
        "baseAlias": alias, "pose": pose, **fields,
    }


def seed_source(source):
    shutil.copytree(SOURCE, source)
    assert not (source / "settings/packed-placements.json").exists(), source
    world, rows = original_rows(source)
    definitions = {binding["id"]: binding["definition"] for binding in world["record_bases"]}
    path = source / SECTION
    bulk = read(path)
    origin, = [operation for operation in bulk["operations"] if operation["key"] == KEY]
    obsolete = rows[COURTYARD]["obelisk"]
    assert bulk["version"] == 2 and origin["source"] == {"space": SPACE_KEYS[COURTYARD], "id": "obelisk"}, origin
    assert origin["pose"] == obsolete["pose"] and origin["definition"] == definitions[obsolete["base"]], origin
    existing = {operation["key"] for operation in bulk["operations"]}
    assert not existing.intersection(NEIGHBORS), existing
    for key, (space, label) in NEIGHBORS.items():
        row = rows[space][label]
        fields = {name: row[name] for name in ("origin", "marker") if name in row}
        bulk["operations"].append(contribution(
            key, SPACE_KEYS[space], definitions[row["base"]], row["base"], row["pose"],
            source={"space": SPACE_KEYS[space], "id": label}, **fields,
        ))
    dump(path, bulk)
    sources = [WORLD, *(space["scene"] for space in world["spaces"])]
    assert all((SOURCE / name).read_bytes() == (source / name).read_bytes() for name in sources)
    return origin, rows


def install(check, form, source):
    installation = check.out / form / "install"
    check.run(f"{form}-install", [check.cook, "records-install", installation, source])
    game = installation / "Data/Game"
    pack = game / "Assets"
    entries = pack_entries(pack)
    assert "settings/packed-placements.json" not in entries, pack
    if form == "loose":
        for key, entry in entries.items():
            path = game / "LooseAssets" / key
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(read_packed_bytes(pack, entry))
        manifest_path = game / "Manifest.json"
        manifest = read(manifest_path)
        assert manifest["assets"][0] == "Assets", manifest
        manifest["assets"][0] = "LooseAssets"
        dump(manifest_path, manifest)
    return installation


def mount_package(check, installation, form, directory, package, authored, *, document=None, manifest=None):
    target = installation / directory
    if manifest is None:
        dump(target / "Manifest.json", {
            "version": 2, "id": package, "release": 1, "assets": ["Assets"], "records": "Records.mrec",
            "placements": [{"mount": 0, "key": SECTION}],
        })
    else:
        target.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(manifest, target / "Manifest.json")
    path = Path("Projects") / directory.name / "Package.kdl"
    project = installation / path
    project.parent.mkdir(parents=True)
    if document is None:
        project.write_text(f'''package "{package}" version=1 release=1 next="0x1" {{
    requires "mundus.base" 1
    requires "mundus.core" 1
}}
''', encoding="utf-8")
    else:
        shutil.copyfile(document, project)
    if form == "packed":
        check.run(f"{form}-{directory.name}-pack", [
            check.binaries / "mundus-pack.exe", "pack", authored, target / "Assets",
        ])
    else:
        shutil.copytree(authored, target / "Assets")
    check.run(f"{form}-{directory.name}-compile", [
        check.cook, "records-compile", installation, directory, path,
    ])


def prepare_mods(check, installation, form, origin):
    paths = {}
    for directory, package, space, pose in [
        (MOD_A, PACKAGE_A, COURTYARD, POSE_A),
        (MOD_B, PACKAGE_B, OBSERVATORY, POSE_B),
    ]:
        authored = check.out / form / directory.name
        fields = {"origin": f"acceptance/{directory.name.lower()}/records/placements.json"}
        if package == PACKAGE_A:
            fields["marker"] = "inspectable"
        operation = contribution(KEY, SPACE_KEYS[space], origin["definition"], origin["baseAlias"], pose, **fields)
        dump(authored / SECTION, {"version": 2, "operations": [operation]})
        mount_package(check, installation, form, directory, package, authored)
        paths[directory] = authored
    return paths


def select_mods(installation, mods):
    path = installation / "Profiles/Default/Profile.json"
    profile = read(path)
    placements = {MOD_A.as_posix(), MOD_B.as_posix()}
    base = [directory for directory in profile["packages"] if directory not in placements]
    profile["packages"] = [*base, *(mod.as_posix() for mod in mods)]
    dump(path, profile)


def write_b_section(check, installation, form, authored, section, label):
    dump(authored / SECTION, section)
    mounted = installation / MOD_B / "Assets"
    if form == "packed":
        check.run(f"{form}-b-{label}-pack", [
            check.binaries / "mundus-pack.exe", "repack", authored, mounted,
        ])
    else:
        shutil.copyfile(authored / SECTION, mounted / SECTION)


def lookup(check, installation, form, phase, editor=False, *, queries=QUERIES,
           expected_rooms=(COURTYARD, OBSERVATORY), graph=False):
    name = f"{form}-{phase}-lookup-{'editor' if editor else 'game'}"
    print(f"Lookup {name}", flush=True)
    args = [installation / "Game.exe",
            *(arg for key in queries for arg in ("--lookup-placement-key", key))]
    if graph:
        args += ["--lookup-world"]
    if editor:
        args += ["--editor", "Data/Mods/Editor"]
    log = check.run(name, args)
    text = log.read_text(encoding="utf-8")
    observed = receipts(text, "PLACEMENT_KEY_RECEIPT")
    assert [row["key"] for row in observed] == list(queries), (log, observed)
    assert all(not row["room_resident"] and row["room_requests"] == 0 for row in observed), observed
    assert "stage=initial_streaming" not in text, log
    rooms = receipts(text, "PLACEMENT_STARTUP_ROOM")
    if expected_rooms is not None:
        assert {room["space"] for room in rooms} == set(expected_rooms), (log, rooms)
    stats, = receipts(text, "PLACEMENT_KEYED_STARTUP")
    pages = {room["space"]: inspect_pages(room) for room in rooms}
    keyed, buckets = inspect_locator(stats, pages)
    keys = {row["key"]: row["result"] for row in observed}
    for key, result in keys.items():
        scope, local = key.split(":")
        bucket = buckets.get(f"{scope}/{int(local, 16) >> 7:06x}")
        if result["status"] == "found":
            found = keyed[key]["Found"]
            address = found["address"]
            page = pages[found["room"]][page_label(address["page"])]
            placed = page["rows"][address["row"]]
            assert same_placement(placed, result["placement"]), (key, result, placed)
            assert (result["room"], result["provider"]) == (found["room"], found["provider"])
            assert (result["bucket_bytes"], result["page_bytes"]) == (bucket["bytes"], page["bytes"]), result
            assert result["read_bytes"] == result["bucket_bytes"] + result["page_bytes"]
            assert result["read_bytes"] > 0
        elif result["status"] == "removed":
            assert keyed[key] == {"Removed": {"provider": result["provider"]}}, (key, result)
            assert result["page_bytes"] == 0 and result["bucket_bytes"] == bucket["bytes"], result
        else:
            assert key not in keyed and result["page_bytes"] == result["bucket_bytes"] == 0, result
    result = {
        "keys": keys,
        "rooms": {row["space"]: row for row in rooms},
        "locator": stats, "pages": pages, "locator_entries": keyed, "locator_buckets": buckets,
    }
    if graph:
        result["graph"], = receipts(text, "SPATIAL_GRAPH_RECEIPT")
        result["native_surfaces"] = surface_witness(text)
        result["registered_resources"] = startup_counters(text, "registered_resources")
    return result


def probe_phase(check, installation, form, phase, **options):
    game = lookup(check, installation, form, phase, **options)
    editor = lookup(check, installation, form, phase, editor=True, **options)
    for field in ("keys", "pages", "locator_entries", "graph"):
        if field not in game:
            continue
        assert game[field] == editor[field], (phase, field)
    assert editor["locator"]["reused"] and editor["locator"]["published_bytes"] == 0, editor["locator"]
    assert all(not room["published"] and not room["page_changes"] for room in editor["rooms"].values()), editor["rooms"]
    game["editor"] = editor
    return game


def pack_entries(pack):
    """Read the recorded byte extents from a VFS v1 index for this test fixture."""
    data = (pack / "active.idx").read_bytes()
    magic, version, count = struct.unpack_from("<8sIQ", data)
    assert magic == b"MUNDUSPK" and version == 1, pack
    entries = {}
    offset = 20
    for _ in range(count):
        length, = struct.unpack_from("<H", data, offset)
        offset += 2
        key = data[offset:offset + length].decode("utf-8")
        offset += length
        shard, start, size, digest = struct.unpack_from("<32sQQ32s", data, offset)
        assert key not in entries, key
        entries[key] = {"shard": shard.hex(), "start": start, "bytes": size, "digest": digest.hex()}
        blocks = (size + 65535) // 65536 if size > 65536 else 0
        offset += 80 + blocks * 32
    assert offset + 32 == len(data), pack
    return entries


def read_packed_bytes(pack, entry):
    with (pack / f"{entry['shard']}.raw").open("rb") as source:
        source.seek(entry["start"])
        payload = source.read(entry["bytes"])
    assert len(payload) == entry["bytes"], entry
    return payload


def read_packed_json(pack, entry):
    return json.loads(read_packed_bytes(pack, entry))


def page_label(address):
    x, z = address["cell"]
    return f"{x}_{z}_{address['shard']}"


def inspect_pages(room):
    pack = Path(room["effective_pack"])
    entries = pack_entries(pack)
    key = room["effective_index"]
    assert entries[key]["digest"] == room["page_backing"], room
    descriptor = read_packed_json(pack, entries[key])
    prefix = key.rsplit("/", 1)[0]
    pages = {}
    for page in descriptor["pages"]:
        label = page_label(page["id"])
        entry = entries[f"{prefix}/{label}.json"]
        assert entry["digest"] == page["payload"]["digest"] and entry["bytes"] == page["payload"]["byte_len"]
        body = read_packed_json(pack, entry)
        assert body["id"] == page["id"]
        assert len(body["placements"]) == page["placement_count"]
        pages[label] = {"digest": entry["digest"], "bytes": entry["bytes"], "rows": body["placements"]}
    assert sum(len(page["rows"]) for page in pages.values()) == room["placement_count"], room
    return pages


def inspect_locator(stats, pages):
    pack = Path(stats["pack_path"])
    entries = pack_entries(pack)
    index = read_packed_json(pack, entries[stats.get("index_key", LOCATOR_INDEX)])
    assert bytes(index["authority"]).hex() == stats["authority"], stats
    seen, signatures = {}, {}
    for slot, receipt in index["buckets"].items():
        assert re.fullmatch(r"[a-z0-9._-]+/[0-9a-f]{6,7}", slot), slot
        entry = entries[f"keyed-placement-locator/{slot}.json"]
        assert bytes(receipt["body"]["digest"]).hex() == entry["digest"]
        assert receipt["body"]["len"] == entry["bytes"]
        bucket = read_packed_json(pack, entry)
        assert len(bucket) <= 128, slot
        signatures[slot] = {"digest": entry["digest"], "bytes": entry["bytes"],
                            "keys": [key for key, _ in bucket]}
        for key, value in bucket:
            assert key not in seen, key
            owner, local = key.split(":")
            assert slot == f"{owner}/{int(local, 16) >> 7:06x}", (slot, key)
            seen[key] = value
            if "Found" in value:
                address = value["Found"]["address"]
                row = pages[value["Found"]["room"]][page_label(address["page"])]["rows"][address["row"]]
                assert row["id"] == value["Found"]["id"], (key, row, value)
    return seen, signatures


def loose_base_hashes(installation):
    source = installation / "Data/Game/LooseAssets"
    return {path.relative_to(source).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(source.rglob("*")) if path.is_file()}


def pose_bytes(pose):
    return struct.pack("<7f", *pose["translation"], *pose["rotation"])


def same_placement(a, b):
    # Page serialization emits f32 decimals, while receipt JSON widens them to f64.
    return (pose_bytes(a["pose"]) == pose_bytes(b["pose"])
            and {key: value for key, value in a.items() if key != "pose"}
            == {key: value for key, value in b.items() if key != "pose"})


def expect_placement(result, space, provider, pose, marker=None):
    assert result["status"] == "found" and result["room"] == space and result["provider"] == provider, result
    assert pose_bytes(result["placement"]["pose"]) == pose_bytes(pose), result
    assert result["placement"].get("marker") == marker, result
    assert result["bounds"], result


def verify_neighbors(phases, rows):
    known = phases["base"]["keys"]
    for state in phases.values():
        assert state["keys"][MISSING]["status"] == "missing", state
        assert state["keys"][OBELISK_DEFINITION]["status"] == "wrong_type", state
        for key, (space, label) in NEIGHBORS.items():
            row = rows[space][label]
            accepted = state["keys"][key]
            expect_placement(accepted, space, "mundus.base", row["pose"], marker=row.get("marker"))
            assert accepted["placement"].get("origin") == row.get("origin"), accepted
            assert accepted["bounds"] == known[key]["bounds"], accepted


def verify_obelisk_bounds(phases, source):
    index = read(source / WORLD)
    mesh, = [asset for asset in index["meshes"] if asset["id"] == "obelisk"]
    for state in phases.values():
        result = state["keys"][KEY]
        if result["status"] != "found":
            continue
        pose = result["placement"]["pose"]
        assert pose["rotation"] == STANDING and result["placement"]["base"] == "obelisk", result
        for field in ("min", "max"):
            wanted = [point + translation for point, translation in
                      zip(mesh["bounds"][field], pose["translation"], strict=True)]
            assert all(math.isclose(point, expected, abs_tol=1e-6) for point, expected in
                       zip(result["bounds"][field], wanted, strict=True)), (result, wanted)


def cooked_backing(check, installation, form, phase, source):
    game = installation / "Game.exe"
    object_log = check.run(f"{form}-{phase}-cooked-mesh", [game, "--lookup-object", OBELISK_DEFINITION])
    definition, = receipts(object_log.read_text(encoding="utf-8"), "OBJECT_RECEIPT")
    assert definition["status"] == "found", definition
    index = read(source / WORLD)
    mesh, = [asset for asset in index["meshes"] if asset["id"] == "obelisk"]
    texture, = [asset for asset in index["textures"] if asset["id"] == "mosaic"]
    assert definition["geometry"]["mesh"] == mesh["key"], definition
    part, = definition["draw_parts"]
    assert part["geometry"]["mesh"] == mesh["id"] and part["base_color_texture"] == texture["id"], part

    pack = installation / "Data/Game/Assets"
    entries = pack_entries(pack)
    if form == "loose":
        mirrors = [(path, pack_entries(path)) for path in (installation / "Cache/LooseAssetMounts").iterdir()
                   if (path / "active.idx").is_file()]
        (effective, mount), = [(path, index) for path, index in mirrors if WORLD in index]
    else:
        effective, mount = pack, entries
    products = {}
    for role, descriptor in (("mesh", mesh), ("texture", texture)):
        key = descriptor["key"]
        record = mount[key]
        payload = read_packed_bytes(effective, record)
        assert record["digest"] == entries[key]["digest"] and record["bytes"] == entries[key]["bytes"]
        if form == "loose":
            assert (installation / "Data/Game/LooseAssets" / key).read_bytes() == payload
        products[role] = {"id": descriptor["id"], "key": key, "bytes": record["bytes"],
                          "digest": record["digest"], "sha256": hashlib.sha256(payload).hexdigest()}
    return {"object": definition, "effective_pack": str(effective), "payloads": products}


def leg(ms, translation, rotation):
    return {"duration_ms": ms, "translation": translation, "rotation": rotation}


def capture_args(installation, name, editor=False, interior=False, placement=None, approach=None):
    directory = Path("Screenshots") / name
    fixture = directory / "fixture.json"
    photo = directory / "world.png"
    scenario = {"version": 1, "settle_ms": 8000 if editor and interior else 1100}
    scenario["initial"] = {"translation": [0, 1.65, 0.45] if interior else CAMERA_A, "rotation": STANDING}
    if interior:
        scenario["motion"] = [leg(500, [0, 1.65, -0.2], STANDING), leg(850, CAMERA_B, EAST)]
    if approach is not None:
        scenario.update(approach)
    if placement:
        scenario["material_placements"] = [{"placement": placement}, *scenario.get("material_placements", ())]
    dump(installation / fixture, scenario)
    args = [installation / "Game.exe", "--resolution", f"{WIDTH}x{HEIGHT}", "--capture-spawn", photo,
            "--capture-spawn-fixture", fixture, "--capture-spawn-fixed-environment"]
    if editor:
        args += ["--editor", "Data/Mods/Editor"]
    return args, installation / directory, installation / photo


def visual_receipts(log, directory, photo, placement, space):
    text = log.read_text(encoding="utf-8")
    assert "Vulkan" in text and photo.is_file(), log
    frame, = re.findall(r"spawn capture receipt mesh_frame=(\d+)", text)
    draw, = [row for row in receipts(text, "RECORDS_MATERIAL_RECEIPT") if row["mesh_frame"] == int(frame)]
    assert draw["space"] == space and draw["generic_schema_lookups"] == 0, draw
    row, = [binding for binding in draw["bindings"] if binding["target"] == {"placement": placement}]
    assert row["target"] == {"placement": placement} and row["base"] == "obelisk", row
    assert row["base_color_texture"] == "mosaic" and row["texture_gpu_id"] and row["mesh_handle"], row
    mesh = read_witness(directory / "meshes.csv", "mesh")["obelisk"]
    texture = read_witness(directory / "textures.csv", "texture")["mosaic"]
    assert mesh["payload_bytes_read"] and mesh["gpu_ready"], mesh
    assert texture["payload_bytes_read"] and texture["gpu_ready"], texture
    resources = startup_counters(text, "registered_resources")
    assert resources["model_geometry_built"] == resources["image_mips_built"] == 0, resources
    native = surface_witness(text)
    assert native["status"] in ("Private", "Shipped"), native
    return {"screenshot": str(photo), "draw": draw, "mesh": mesh, "texture": texture, "resources": resources,
            "native_surfaces": native}


def capture_target(check, installation, form, phase, placement, interior=False,
                   *, space=None, approach=None):
    name = f"{form}-{phase}-game"
    print(f"Capture {name}", flush=True)
    args, directory, photo = capture_args(installation, name, interior=interior, placement=placement,
                                          approach=approach)
    log = run_autonomous_capture(check, name, args)
    return visual_receipts(log, directory, photo, placement, space or (OBSERVATORY if interior else COURTYARD))


def run_autonomous_capture(check, name, args):
    log = check.out / (name + ".log")
    environment = dict(WGPU_BACKEND="vulkan", NO_COLOR="1", RUST_LOG="info,wgpu_core=warn,wgpu_hal=error")
    command = list(map(str, args))
    with log.open("wb") as stream:
        result = subprocess.run(command, cwd=check.out, env={**os.environ, **environment},
                                stdout=stream, stderr=subprocess.STDOUT, timeout=180, check=False)
    dump(check.out / (name + ".json"), {"argv": command, "render_environment": environment, "exit": result.returncode})
    assert result.returncode == 0, log
    return log


def click_in_editor(desktop, process, window, pixel):
    cursor_position = desktop.user.GetCursorPos
    cursor_position.argtypes = [ctypes.POINTER(wintypes.POINT)]
    cursor_position.restype = wintypes.BOOL
    window_at_cursor = desktop.user.WindowFromPoint
    window_at_cursor.argtypes = [wintypes.POINT]
    window_at_cursor.restype = wintypes.HWND
    pointer = wintypes.POINT()
    pointed_window = None
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if process.poll() is not None or desktop.primary(process.pid) != window:
            raise RuntimeError("Editor client window exited or changed before Alt-click")
        try:
            desktop.focus(window)
        except RuntimeError as error:
            if str(error) != "could not focus the measured viewer":
                raise
        if desktop.user.GetForegroundWindow() == window:
            x, y = desktop.origin(window)
            # A newly focused window may not have a recorded cursor position
            # when the physical pointer was already at the requested pixel.
            if not desktop.user.SetCursorPos(x + pixel[0] + 20, y + pixel[1] + 20):
                raise RuntimeError("could not move the cursor into Editor's viewport")
            time.sleep(0.10)
            if desktop.user.GetForegroundWindow() != window:
                continue
            if not desktop.user.SetCursorPos(x + pixel[0], y + pixel[1]):
                raise RuntimeError("could not move the cursor into Editor's viewport")
            time.sleep(0.10)
            if not cursor_position(ctypes.byref(pointer)):
                raise RuntimeError("could not read the physical Windows cursor position")
            pointed_window = window_at_cursor(pointer)
            if desktop.user.GetForegroundWindow() != window or pointed_window != window:
                continue
            desktop.user.keybd_event(0xA4, 0, 0, 0)  # VK_LMENU
            try:
                time.sleep(0.14)
                if desktop.user.GetForegroundWindow() != window:
                    continue
                desktop.user.mouse_event(0x0002, 0, 0, 0, 0)  # left button down
                try:
                    time.sleep(0.12)
                    release = {"release_utc_ns": time.time_ns(), "release_qpc_ns": time.perf_counter_ns(),
                               "screen_pixel": [pointer.x, pointer.y]}
                finally:
                    desktop.user.mouse_event(0x0004, 0, 0, 0, 0)  # left button up
                time.sleep(0.13)
                return release
            finally:
                desktop.user.keybd_event(0xA4, 0, 2, 0)  # VK_LMENU, KEYEVENTF_KEYUP
        time.sleep(0.08)
    raise RuntimeError(f"could not secure Editor foreground for Alt-click at "
                       f"{pointer.x},{pointer.y}: expected HWND {window}, observed {pointed_window}")


def wait_for_editor_pick(desktop, process, window, pixel, log):
    attempts = []
    for dx, dy in ((0, 0), (-20, -8), (20, 9)):
        at = [pixel[0] + dx, pixel[1] + dy]
        attempts.append({"requested_pixel": at, **click_in_editor(desktop, process, window, at)})
        deadline = time.monotonic() + 0.7
        while process.poll() is None and time.monotonic() < deadline:
            if "viewport depth submitted" in log.read_text(encoding="utf-8"):
                return attempts[-1], attempts
            time.sleep(0.04)
    raise RuntimeError(f"Editor never submitted a viewport pick after {len(attempts)} physical Alt-clicks: {log}")


def capture_editor_pick(check, installation, form, placement, *, space=OBSERVATORY,
                        provider=PACKAGE_B, approach=None):
    name = f"{form}-b-editor-pick"
    print(f"Pick {name}", flush=True)
    args, directory, photo = capture_args(installation, name, True, True, placement=placement, approach=approach)
    destination = check.out / (name + ".log")
    environment = dict(
        os.environ, WGPU_BACKEND="vulkan", NO_COLOR="1",
        RUST_LOG="info,wgpu_core=warn,wgpu_hal=error,mundus_viewer::editor::viewport_pick=debug,"
                 "mundus_viewer::render::viewport_depth=debug",
    )
    pixel = [WIDTH // 2, HEIGHT // 2]
    desktop = Desktop()
    with destination.open("wb") as stream:
        process = subprocess.Popen([str(arg) for arg in args], cwd=check.out, env=environment,
                                   stdout=stream, stderr=subprocess.STDOUT)
        try:
            window = wait_for_window(desktop, process, 90)
            desktop.place_on_primary(window)
            deadline = time.monotonic() + 55
            while process.poll() is None and time.monotonic() < deadline:
                text = destination.read_text(encoding="utf-8")
                if f"cross {COURTYARD} -> {space}" in text and "leg=1 target=" in text:
                    break
                time.sleep(0.04)
            else:
                raise RuntimeError(f"Editor never crossed to {space}: {destination}")
            time.sleep(1.7)
            try:
                click, attempts = wait_for_editor_pick(desktop, process, window, pixel, destination)
            except RuntimeError:
                # Preserve the frame and log for diagnosing rejected input.
                process.wait(timeout=55)
                raise
            assert process.wait(timeout=55) == 0, destination
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
    result = editor_pick_receipt(destination, directory, photo, placement, pixel, space=space, provider=provider)
    result["pick"].update(click, input_attempts=attempts)
    return result


def editor_pick_receipt(destination, directory, photo, placement, requested_pixel,
                        *, space=OBSERVATORY, provider=PACKAGE_B):
    text = destination.read_text(encoding="utf-8")
    submitted, resolved = native_requests(text)
    request, (_, at, _) = list(submitted)[0]
    hit = resolved[request]
    assert hit["outcome"] == "accepted" and hit["placement"] == placement, hit
    assert hit["raw_tag"] == hit["placement_tag"] and hit["main_depth"] == hit["prepass_depth"], hit
    resolution, = [line for line in text.splitlines() if f"resolved request_id={request} " in line]
    identity, winner = re.search(
        r'\bplacement_key=Some\("([^"]+)"\) placement_provider=Some\("([^"]+)"\)', resolution
    ).groups()
    assert (identity, winner) == (KEY, provider), resolution
    result = visual_receipts(destination, directory, photo, placement, space)
    result["pick"] = {"pixel": at, "requested_pixel": requested_pixel, "key": identity, "provider": winner,
                      "accepted": hit, "log": resolution}
    return result


def capture_lifecycle(check, installation, form, editor, **expected):
    name = f"{form}-lifecycle-{'editor' if editor else 'game'}"
    print(f"Lifecycle {name}", flush=True)
    args = [installation / "Game.exe", "--resolution", f"{WIDTH}x{HEIGHT}", "--placement-lifecycle", KEY]
    if editor:
        args += ["--editor", "Data/Mods/Editor"]
    log = run_autonomous_capture(check, name, args)
    return placement_lifecycle_receipt(log, **expected)


def placement_lifecycle_receipt(log, *, space=OBSERVATORY, provider=PACKAGE_B, pose=POSE_B, marker=None):
    text = log.read_text(encoding="utf-8")
    assert "Vulkan" in text, log
    sequence = [f"cross {COURTYARD} -> {space}", f"cross {space} -> {COURTYARD}", f"release {space}"]
    assert sorted(text.index(event) for event in sequence) == [text.index(event) for event in sequence], log
    observed = receipts(text, "PLACEMENT_LIFECYCLE")
    assert [row["phase"] for row in observed] == ["before_admission", "resident", "after_eviction"], observed
    before, during, after = observed
    assert all(row["key"] == KEY and row["room"] == space for row in observed), observed
    assert before["room_requests"] == 0 and not before["room_resident"], before
    assert during["room_resident"] and during["crossings"] == 1 and during["room_root"], during
    assert not after["room_resident"] and after["same_result"], after
    assert after["crossings"] == 2 and after["live_room"] == COURTYARD, after
    assert after["evicted_root"] == during["room_root"] and after["result"] == before["result"], observed
    expect_placement(before["result"], space, provider, pose, marker=marker)
    return observed


def page_signatures(state, room):
    return {key: (value["digest"], len(value["rows"])) for key, value in state["pages"][room].items()}


def actual_page_changes(before, after, room):
    a, b = [page_signatures(phase, room) for phase in (before, after)]
    return {key: (a.get(key), b.get(key)) for key in a.keys() | b.keys() if a.get(key) != b.get(key)}


def verify_move(phases):
    a, b = phases["a"], phases["b"]
    before, after = [item["locator_entries"][KEY]["Found"] for item in (a, b)]
    assert (before["room"], after["room"]) == (COURTYARD, OBSERVATORY)
    expected_page = {entry["room"]: page_label(entry["address"]["page"]) for entry in (before, after)}
    local_changes = actual_page_changes(phases["base"], a, COURTYARD)
    assert list(local_changes) == [expected_page[COURTYARD]], local_changes
    old_local, new_local = local_changes[expected_page[COURTYARD]]
    assert old_local[1] == new_local[1] and not actual_page_changes(phases["base"], a, OBSERVATORY)
    for room, row_delta in ((COURTYARD, -1), (OBSERVATORY, 1)):
        changes = actual_page_changes(a, b, room)
        assert list(changes) == [expected_page[room]], (room, changes)
        first, second = changes[expected_page[room]]
        assert second[1] - first[1] == row_delta, (room, changes)
        matching = b["rooms"][room]["page_changes"]
        assert not b["rooms"][room]["canonical_scene_bytes"], b["rooms"][room]
        assert b["rooms"][room]["published_payload_bytes"] >= b["pages"][room][expected_page[room]]["bytes"]
        assert [page_label(row["id"]) for row in matching] == [expected_page[room]], matching
        assert matching[0]["before"]["digest"] == first[0] and matching[0]["after"]["digest"] == second[0], matching
    shifted = {}
    for key in NEIGHBORS:
        old, new = (v["locator_entries"][key]["Found"] for v in (a, b))
        if old["address"] != new["address"]:
            assert old["address"]["page"] == new["address"]["page"], (key, old, new)
            assert old["address"]["placement_digest"] == new["address"]["placement_digest"], (key, old, new)
            shifted[key] = [old["address"]["row"], new["address"]["row"]]
    assert {NEIGHBORS[key][0] for key in shifted} == {COURTYARD, OBSERVATORY}, shifted
    assert b["locator"]["shifted_rows"] == len(shifted), (b["locator"], shifted)
    assert b["locator"]["changed_entries"] == len(shifted) + 1, b["locator"]
    assert b["locator"]["added_entries"] == b["locator"]["removed_entries"] == 0, b["locator"]
    assert b["locator"]["changed_buckets"] == 1 and b["locator"]["pages_read"] == 2, b["locator"]
    for key in CONTROLS:
        assert a["locator_entries"][key] == b["locator_entries"][key]
        room = NEIGHBORS[key][0]
        page = page_label(a["locator_entries"][key]["Found"]["address"]["page"])
        assert a["pages"][room][page] == b["pages"][room][page], (key, page)
        slot, = [name for name, bucket in a["locator_buckets"].items() if key in bucket["keys"]]
        assert a["locator_buckets"][slot] == b["locator_buckets"][slot], (key, slot)

    for phase in ("reorder", "disabled"):
        assert phases[phase]["locator_entries"] == a["locator_entries"], phase
        assert all(page_signatures(phases[phase], room) == page_signatures(a, room) for room in a["rooms"]), phase
    assert not actual_page_changes(a, phases["removed"], OBSERVATORY)
    removed_changes = actual_page_changes(a, phases["removed"], COURTYARD)
    assert list(removed_changes) == [expected_page[COURTYARD]], removed_changes
    old_removed, new_removed = removed_changes[expected_page[COURTYARD]]
    assert new_removed[1] == old_removed[1] - 1
    target_ids = {"obelisk", *(phase["keys"][KEY]["placement"]["id"] for phase in phases.values()
                              if phase["keys"][KEY]["status"] == "found")}
    for phase, snapshot in phases.items():
        rows = [(space, row) for space, pages in snapshot["pages"].items()
                for page in pages.values() for row in page["rows"] if row["id"] in target_ids]
        target = snapshot["keys"][KEY]
        if target["status"] == "found":
            (room, row), = rows
            assert room == target["room"] and same_placement(row, target["placement"]), (phase, rows, target)
        else:
            assert not rows, (phase, rows)
    return shifted


def verify(check, installation, form, source, origin, rows, packages):
    original_pack = hash_pack(installation / "Data/Game/Assets")
    loose_origin = loose_base_hashes(installation)
    assert bool(loose_origin) == (form == "loose")
    phases = {}
    phases["base"] = probe_phase(check, installation, form, "base")
    expect_placement(phases["base"]["keys"][KEY], COURTYARD, "mundus.base", origin["pose"])
    select_mods(installation, [MOD_A])
    phases["a"] = probe_phase(check, installation, form, "a")
    expect_placement(phases["a"]["keys"][KEY], COURTYARD, PACKAGE_A, POSE_A, marker="inspectable")
    backing_a = cooked_backing(check, installation, form, "a", source)

    select_mods(installation, [MOD_A, MOD_B])
    phases["b"] = probe_phase(check, installation, form, "b")
    b = phases["b"]["keys"][KEY]
    expect_placement(b, OBSERVATORY, PACKAGE_B, POSE_B)
    backing_b = cooked_backing(check, installation, form, "b", source)
    assert backing_a == backing_b, (backing_a, backing_b)

    select_mods(installation, [MOD_B, MOD_A])
    phases["reorder"] = probe_phase(check, installation, form, "b-a")
    expect_placement(phases["reorder"]["keys"][KEY], COURTYARD, PACKAGE_A, POSE_A, marker="inspectable")
    original_b = read(packages[MOD_B] / SECTION)
    write_b_section(check, installation, form, packages[MOD_B],
                    {"version": 2, "operations": [{"op": "remove", "key": KEY}]}, "remove")
    select_mods(installation, [MOD_A, MOD_B])
    phases["removed"] = probe_phase(check, installation, form, "b-remove")
    tombstone = phases["removed"]["keys"][KEY]
    assert tombstone["status"] == "removed" and tombstone["provider"] == PACKAGE_B, tombstone
    select_mods(installation, [MOD_A])
    phases["disabled"] = probe_phase(check, installation, form, "b-disabled")
    expect_placement(phases["disabled"]["keys"][KEY], COURTYARD, PACKAGE_A, POSE_A, marker="inspectable")
    verify_neighbors(phases, rows)
    verify_obelisk_bounds(phases, source)
    shifted = verify_move(phases)
    assert original_pack == hash_pack(installation / "Data/Game/Assets")
    assert loose_origin == loose_base_hashes(installation)
    proof = {"phases": phases, "shifted_locator_rows": shifted, "original_pack_sha256": original_pack,
             "loose_base_sha256": loose_origin, "cooked_backing": backing_b}
    dump(check.out / f"startup-{form}.json", proof)
    native_a = capture_target(check, installation, form, "a", phases["a"]["keys"][KEY]["placement"]["id"])
    write_b_section(check, installation, form, packages[MOD_B], original_b, "restore")
    select_mods(installation, [MOD_A, MOD_B])
    native_b = capture_target(check, installation, form, "b", b["placement"]["id"], interior=True)
    lifecycle = [capture_lifecycle(check, installation, form, editor) for editor in (False, True)]
    editor_pick = capture_editor_pick(check, installation, form, b["placement"]["id"])
    select_mods(installation, [MOD_A])
    return {**proof, "native_a": native_a, "native_b": native_b, "editor_pick": editor_pick, "lifecycle": lifecycle}


def summary_for(proof):
    phases = proof["phases"]
    moved = phases["b"]
    room_fields = (
        "page_changes", "placement_count", "canonical_scene_bytes", "canonical_page_bytes",
        "effective_page_bytes", "publisher_source_read_bytes", "publisher_retained_read_bytes",
        "metadata_bytes", "published_bytes", "published_payload_bytes", "published_catalog_bytes",
    )
    phases_read = ("a", "b", "editor_pick")
    renders = (proof["native_a"], proof["native_b"], proof["editor_pick"])
    game, editor = proof["lifecycle"]
    return {
        "lookup_phases": {phase: state["keys"][KEY] for phase, state in phases.items()},
        "lookup_receipts": {"game": len(phases) * len(QUERIES), "editor": len(phases) * len(QUERIES)},
        "moved_pages": {room: {field: receipt[field] for field in room_fields}
                        for room, receipt in moved["rooms"].items()},
        "locator": {key: value for key, value in moved["locator"].items() if isinstance(value, int)},
        "shifted_locator_rows": proof["shifted_locator_rows"],
        "cooked_backings": proof["cooked_backing"]["payloads"],
        "gpu_ready_assets": {phase: {kind: witness[kind] for kind in ("mesh", "texture")}
                             for phase, witness in zip(phases_read, renders, strict=True)},
        "lifecycle": {
            host: {
                "before_admission": int(rows[0]["room_requests"] == 0),
                "after_eviction": int(rows[2]["same_result"]),
                "crossings": rows[2]["crossings"],
                "lookup_bytes_before": rows[0]["result"]["read_bytes"],
                "lookup_bytes_after": rows[2]["result"]["read_bytes"],
            } for host, rows in (("game", game), ("editor", editor))
        },
        "editor_pick": proof["editor_pick"]["pick"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binaries", type=Path, default=ROOT / "target/release")
    parser.add_argument("--format", choices=("loose", "packed", "both"), default="both")
    parser.add_argument("--prepare-only", action="store_true")
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    check = Check(out, args.binaries.resolve())
    source = out / "source"
    origin, rows = seed_source(source)
    forms = ("loose", "packed") if args.format == "both" else (args.format,)
    proof = {}
    for form in forms:
        installation = install(check, form, source)
        packages = prepare_mods(check, installation, form, origin)
        if not args.prepare_only:
            proof[form] = verify(check, installation, form, source, origin, rows, packages)
            dump(out / f"proof-{form}.json", proof[form])
    if len(proof) == 2:
        assert proof["loose"]["shifted_locator_rows"] == proof["packed"]["shifted_locator_rows"]
        for phase in proof["loose"]["phases"]:
            loose, packed = (proof[form]["phases"][phase] for form in ("loose", "packed"))
            for field in ("keys", "pages", "locator_entries"):
                assert loose[field] == packed[field], (phase, field)
    binary_hashes = {}
    for binary in (check.viewer, check.cook, check.binaries / "mundus-pack.exe"):
        with binary.open("rb") as stream:
            binary_hashes[binary.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    proof["inputs"] = {
        "source_index_sha256": hashlib.sha256((source / WORLD).read_bytes()).hexdigest(),
        "base_placement": origin,
        "registered_neighbors": NEIGHBORS,
        "binaries_sha256": binary_hashes,
    }
    dump(out / "proof.json", proof)
    if not args.prepare_only:
        dump(out / "summary.json", {form: summary_for(proof[form]) for form in forms})


if __name__ == "__main__":
    main()
