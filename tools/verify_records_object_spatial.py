"""Focused packed acceptance for the native ObjectDefinition spatial cut."""

import hashlib
import re
import shutil
from pathlib import Path

from verify_records_slice import MATERIAL, ROOT, SOURCE, WORLD, assert_color, dump, read, receipts
from bench.check_placement_lookup import receipts as lookup_receipts
from native_record_authoring import add_visual_records, field, number_list, operation


WORLD_ID = "portal-lab"
COURTYARD = "courtyard"
OBSERVATORY = "observatory"
CONTROL = "records-control"
SCENE = "world/portal-lab/spaces"
SCULPTURE = "mundus.base:0x10"
OBELISK = "mundus.base:0x11"
SCULPTURE_MESH = "world/portal-lab/meshes/sculpture.mesh"
OBELISK_MESH = "world/portal-lab/meshes/obelisk.mesh"
PAINT = "acceptance.paint:0x1"
AUTHORITY_FIELDS = ("geometry_key", "page_backing", "locator_backing")
SPACE = "mundus.native.space"
ENVIRONMENT = "mundus.native.space-environment"
SCULPTURE_PLACEMENTS = (
    (COURTYARD, "sculpture-west"), (COURTYARD, "sculpture-east"),
    (OBSERVATORY, "sculpture"), (COURTYARD, "sculpture-alias"),
)
CONTROLS = ((COURTYARD, "floor"), (OBSERVATORY, "floor"), (COURTYARD, "obelisk"))


def object_put(key, geometry, material=MATERIAL):
    return f'''    put "{key}" "mundus.native.base-object" version=4 {{
        struct "visual" {{
            struct "geometry" {{
                {geometry}
            }}
            field "material" "{material}"
        }}
    }}
'''


def mesh(key):
    return f'field "kind" "mesh"\n                field "mesh" "{key}"'


def sphere(radius):
    return f'field "kind" "sphere"\n                field "radiusMeters" {radius}'


def material_put(key):
    return f'''    put "{key}" "mundus.native.material" version=1 {{
        list "color" {{
            item 0.2
            item 0.7
            item 0.9
        }}
        struct "alpha" {{
            field "mode" "opaque"
        }}
        field "baseColorTexture" "mundus.base:0x20"
    }}
'''


def author_fixture(source, cooker):
    shutil.copytree(SOURCE, source)
    world = read(source / WORLD)
    assert world["version"] == 10 and "base_objects" not in world, world
    bindings = {binding["id"]: binding for binding in world["record_bases"]}
    assert bindings["sculpture"]["definition"] == SCULPTURE
    assert bindings["obelisk"]["definition"] == OBELISK

    add_visual_records(cooker, source, world, "mundus.base", materials={}, objects={
        "records-control-base": {"geometry": {"kind": "sphere", "radiusMeters": 0.25},
                                 "material_key": MATERIAL},
    })
    control = next(binding for binding in world["record_bases"] if binding["id"] == "records-control-base")
    control["origin"] = "acceptance/control"
    world["record_bases"].append(
        {"id": "sculpture-alias", "definition": SCULPTURE, "origin": "acceptance/alias"},
    )
    control_scene = f"{SCENE}/{CONTROL}.json"
    world["spaces"].append(dict(id=CONTROL, scene=control_scene,
                                bounds=dict(min=[-2, -2, -2], max=[2, 2, 2])))
    dump(source / WORLD, world)

    courtyard = read(source / f"{SCENE}/{COURTYARD}.json")
    courtyard["placements"].append({
        "id": "sculpture-alias", "base": "sculpture-alias", "origin": f"{SCENE}/{COURTYARD}.json#alias",
        "pose": {"translation": [7, 0.9, 7], "rotation": [0, 0, 0, 1]},
    })
    dump(source / f"{SCENE}/{COURTYARD}.json", courtyard)
    observatory = read(source / f"{SCENE}/{OBSERVATORY}.json")
    dump(source / control_scene, dict(observatory, space=CONTROL, placements=[{
        "id": "witness", "base": "records-control-base", "origin": control_scene + "#witness",
        "pose": {"translation": [0, 0, 0], "rotation": [0, 0, 0, 1]},
    }]))
    add_control_space(source, control_scene, world["spaces"][-1]["bounds"], observatory["sun"])

    ceiling = 4 << 20
    dump(source / "settings/packed-placements.json", {"version": 1, "budget": {
        "world_bytes": ceiling, "source_bytes": ceiling, "metadata_bytes": ceiling,
        "staged_bytes": ceiling, "published_bytes": ceiling, "max_placements": 1024,
        "max_override_ids": 16, "max_rooms": 3,
    }})
    assert not (source / "placement-overrides").exists()
    return control["definition"]


def add_control_space(source, scene, bounds, sun):
    space_name = f"space:{CONTROL}"
    environment_name = f"environment:{CONTROL}"
    package = source / "records/package.kdl"
    prior = package.read_text(encoding="utf-8")
    header = prior.splitlines()[0]
    match = re.search(r'next="0x([0-9a-f]+)"', header)
    assert match, header
    local = int(match[1], 16)
    space = f"mundus.base:{local:#x}"
    environment = f"mundus.base:{local + 1:#x}"
    space_body = [
        field("world", "mundus.base:0xa0", 2),
        field("id", CONTROL, 2),
        '        struct "bounds" {',
        *number_list("min", bounds["min"], 3),
        *number_list("max", bounds["max"], 3),
        "        }",
        field("scene", scene, 2),
        field("environment", environment, 2),
    ]
    sun_body = [
        '        struct "sun" {',
        *number_list("direction", sun["direction"], 3),
        *number_list("color", sun["color"], 3),
        field("illuminance", float(sun["illuminance"]), 3),
        f'            field "shadows" #{"true" if sun["shadows"] else "false"}',
        field("shadowDistance", float(sun["shadow_distance"]), 3),
        "        }",
    ]
    rows = operation(SPACE, 1, space_name, space, space_body)
    rows += operation(ENVIRONMENT, 1, environment_name, environment, sun_body)
    updated = prior.replace(match[0], f'next="{local + 2:#x}"', 1).rstrip()
    assert updated.endswith("}")
    package.write_text(updated[:-1] + "\n".join(rows) + "\n}\n", encoding="utf-8")


def hash_pack(path):
    values = {}
    for file in sorted(path.rglob("*")):
        if file.is_file():
            with file.open("rb") as stream:
                values[file.relative_to(path).as_posix()] = hashlib.file_digest(stream, "sha256").hexdigest()
    assert "active.idx" in values, path
    return values


def add_mod(check, root, name, operations, *, new_id=False, compile_ok=True, assets=None):
    identifier = "acceptance." + name.lower()
    package = Path("Data/Mods") / name
    source = Path("Projects") / name / "Package.kdl"
    dump(root / package / "Manifest.json", {
        "version": 2, "id": identifier, "release": 1, "records": "Records.mrec",
        **({"assets": ["Assets"]} if assets else {}),
    })
    path = root / source
    path.parent.mkdir(parents=True)
    path.write_text(f'''package "{identifier}" version=1 release=1 next="0x{2 if new_id else 1}" {{
    requires "mundus.core" 1
    requires "mundus.base" 1
{operations}}}
''', encoding="utf-8")
    log = check.run(f"object-compile-{name}", [check.cook, "records-compile", root, package, source],
                    success=compile_ok)
    if assets:
        packer = check.binaries / "mundus-pack.exe"
        check.run(f"object-pack-{name}", [packer, "pack", assets, root / package / "Assets"])
    return log


def seed_per_id_mod(check, root, source, out):
    overlay = out / "per-id-source"
    courtyard = read(source / f"{SCENE}/{COURTYARD}.json")
    control = next(row for row in courtyard["placements"] if row["id"] == "portal-wall-west")
    for space, name, operation in [
        (COURTYARD, control["id"], {"op": "put", "placement": control}),
        (OBSERVATORY, "far-globe-south", {"op": "remove"}),
    ]:
        dump(overlay / f"placement-overrides/{WORLD_ID}/{space}/{name}.json", {
            "version": 1, "world": WORLD_ID, "space": space, "id": name, "change": operation,
        })
    add_mod(check, root, "PerId", "", assets=overlay)


def seed_origin_mod(check, root, source, out):
    cooked = out / "origin-cooked-header"
    check.run("object-cook-origin-header", [check.cook, "--loose", source, cooked])
    world = read(cooked / WORLD)
    assert world["representation"] == "cooked" and world["version"] == 10, world
    alias = next(row for row in world["record_bases"] if row["id"] == "sculpture-alias")
    assert alias["origin"] == "acceptance/alias", alias
    alias["origin"] = "acceptance/alias-origin-only"
    overlay = out / "origin-only-source"
    dump(overlay / WORLD, world)
    destination = root / "Data/Mods/Origin"
    dump(destination / "Manifest.json", {
        "version": 2, "id": "acceptance.origin", "release": 1,
        "requires": {"mundus.base": 1}, "assets": ["Assets"],
    })
    check.run("object-pack-Origin", [check.binaries / "mundus-pack.exe", "pack",
                                      overlay, destination / "Assets"])


def run_objects(check, root, name, expected, *, profile, cwd):
    args = [root / "Game.exe", "--profile", profile]
    for key in expected:
        args += ["--lookup-object", key]
    log = check.run("object-" + name, args, cwd=cwd)
    text = log.read_text(encoding="utf-8")
    assert "stage_started stage=initial_streaming" not in text, text
    results = {row["key"]: row for row in receipts(text, "OBJECT_RECEIPT")}
    assert results.keys() == expected.keys(), results
    for key, (provider, mesh_key, material) in expected.items():
        row = results[key]
        assert row["status"] == "found" and row["provider"] == provider and row["material"] == material, row
        assert row["geometry"] == {"kind": "mesh", "mesh": mesh_key}, row
    return results


def run_placements(check, root, name, profile, cache, queries, *, statuses=None):
    args = [root / "Game.exe", "--profile", profile, "--hlod-cache", cache]
    for space, key in queries:
        args += ["--lookup-placement", f"{space}/{key}"]
    statuses = statuses or ["found"] * len(queries)
    log = check.run("object-" + name, args, success="index_unavailable" not in statuses)
    text = log.read_text(encoding="utf-8")
    rows = lookup_receipts(log.read_bytes())
    assert [(row["space"], row["id"]) for row in rows] == list(queries), rows
    for row, expected in zip(rows, statuses, strict=True):
        assert row["world"] == WORLD_ID and row["room_requests"] == 0 and not row["room_resident"], row
        assert row["result"]["status"] == expected, row
    products = receipts(text, "PLACEMENT_STARTUP_ROOM")
    rooms = {row["space"]: row for row in products}
    assert len(rooms) == len(products), products
    return {(row["space"], row["id"]): row["result"] for row in rows}, rooms


def assert_placement(row, original, mesh_bounds=None):
    assert row["placement"]["base"] == original["base"], row
    assert row["placement"]["id"] == original["id"], row
    for field in ("marker", "origin"):
        assert (field in row["placement"]) == (field in original), row
        if field in original:
            assert row["placement"][field] == original[field], row
    for field in ("translation", "rotation"):
        assert_color(row["placement"]["pose"][field], original["pose"][field])
    if mesh_bounds:
        assert original["pose"]["rotation"] == [0, 0, 0, 1] and "scale" not in original["pose"]
        for side in ("min", "max"):
            expected = [offset + bound for offset, bound in zip(
                original["pose"]["translation"], mesh_bounds[side], strict=True)]
            assert_color(row["bounds"][side], expected)


def assert_same_products(before, after):
    assert not after["regenerated"], after
    assert not after["published"] and after["canonical_scene_bytes"] == 0, after
    for field in AUTHORITY_FIELDS:
        assert before[field] and before[field] == after[field], (field, before, after)


def verify_strict_world_headers(check, out):
    alpha = ROOT / "data/alpha-lab"
    header = read(alpha / WORLD)
    assert header["version"] == 10 and header["record_bases"] and "base_objects" not in header, header
    world = dict(header, record_bases=[], textures=[], meshes=[])
    source = out / "empty-authoring"
    dump(source / WORLD, world)
    for space in world["spaces"]:
        scene = read(alpha / space["scene"])
        dump(source / space["scene"], dict(scene, placements=[]))
    stage = out / "empty-loose"
    check.run("object-empty-loose", [check.cook, "--loose", source, stage])
    cooked = read(stage / WORLD)
    assert cooked["version"] == 10 and cooked["record_bases"] == [], cooked
    assert not (stage / "records").exists(), stage

    for version in (8, 9):
        old = out / f"old-world-{version}"
        dump(old / WORLD, dict(world, version=version))
        log = check.run(f"object-reject-world-v{version}", [check.cook, old, out / f"unsupported-{version}"],
                        success=False)
        text = log.read_text(encoding="utf-8").lower()
        assert f"version {version}" in text and "expected 10" in text, text
    missing_bindings = out / "missing-bindings"
    dump(missing_bindings / WORLD, {key: value for key, value in world.items() if key != "record_bases"})
    log = check.run("object-reject-missing-bindings", [check.cook, missing_bindings,
                    out / "unsupported-missing-bindings"], success=False)
    assert "missing field `record_bases`" in log.read_text(encoding="utf-8"), log

    inline = out / "inline-v10"
    dump(inline / WORLD, dict(world, base_objects=[]))
    log = check.run("object-reject-inline", [check.cook, inline, out / "unsupported-inline"], success=False)
    assert "unknown field `base_objects`" in log.read_text(encoding="utf-8"), log


def verify_pose_recook(check, out, root, source, rows, sculpture, mesh_bounds, cwd):
    installation = out / "pose-recook"
    shutil.copytree(root, installation, ignore=shutil.ignore_patterns("Cache", "Logs"))
    assets = installation / "Data/Game/Assets"
    original_pack = hash_pack(assets)
    game = installation / "Data/Game"
    records = game / read(game / "Manifest.json")["records"]
    original_records = hashlib.sha256(records.read_bytes()).hexdigest()

    west = (COURTYARD, "sculpture-west")
    east = (COURTYARD, "sculpture-east")
    original = rows[west]["placement"]
    translation = original["pose"]["translation"].copy()
    translation[1] += 0.2
    pose = dict(original["pose"], translation=translation)
    layer = Path("Projects/Pose")
    # This fixture is written directly in the sparse UserLayer format. The
    # separate WorldEditor round trip exercises producing it through an edit.
    dump(installation / layer / "world/portal-lab/edits.json", {
        "version": 9, "world": WORLD_ID, "portals": [], "terrain_heights": [], "terrain_paint": [], "suns": [],
        "placements": [{"space": west[0], "id": west[1], "pose": pose}],
    })
    check.run("object-recook-pose", [check.cook, "records-cook", installation, source, layer])
    assert hash_pack(assets)["active.idx"] != original_pack["active.idx"], assets
    assert hashlib.sha256(records.read_bytes()).hexdigest() == original_records, records

    # The already accepted PerId profile grants private lookup via operations on
    # unrelated rows. Neither operation addresses the two sculptures.
    cooked, rooms = run_placements(check, installation, "lookup-recooked-pose", "PerId",
                                   Path("Cache/PlacementPose"), (west, east))
    assert_placement(cooked[west], dict(original, pose=pose), mesh_bounds)
    assert_placement(cooked[east], rows[east]["placement"], mesh_bounds)
    assert cooked[west]["authority"] != rows[west]["authority"]
    definitions = run_objects(check, installation, "recooked-object-binding", {
        SCULPTURE: ("mundus.base", SCULPTURE_MESH, MATERIAL),
    }, profile="PerId", cwd=cwd)
    assert definitions[SCULPTURE] == sculpture, definitions
    return {"before": rows[west], "after": cooked[west], "unchanged_placement": cooked[east],
            "rooms": rooms, "sculpture": definitions[SCULPTURE], "game_mrec_sha256": original_records}


def verify(check):
    out = check.out / "spatial"
    out.mkdir()
    verify_strict_world_headers(check, out)
    _, unindexed = run_placements(check, check.out / "packed-only", "ordinary-packed", "Base",
                                  Path("Cache/PlacementUnused"), [(OBSERVATORY, "sculpture")],
                                  statuses=["index_unavailable"])
    assert OBSERVATORY not in unindexed, unindexed
    log = check.run("object-loose-lookup", [check.viewer, "--loose", SOURCE, "--lookup-placement",
                    f"{COURTYARD}/sculpture-west"], success=False)
    assert "requires packed Game input" in log.read_text(encoding="utf-8")
    source, installation = out / "source", out / "install"
    control_key = author_fixture(source, check.cook)
    check.run("object-install", [check.cook, "records-install", installation, source])
    base = read(installation / "Profiles/Default/Profile.json")
    assert base["packages"] == ["Data/Core", "Data/Game"], base
    pack = installation / "Data/Game/Assets"
    original_pack = hash_pack(pack)

    add_mod(check, installation, "Control", object_put(control_key, sphere(0.5)))
    add_mod(check, installation, "Geometry", object_put(SCULPTURE, mesh(OBELISK_MESH)))
    add_mod(check, installation, "RGB", material_put(MATERIAL))
    add_mod(check, installation, "Paint",
            material_put(PAINT) + object_put(SCULPTURE, mesh(SCULPTURE_MESH), PAINT), new_id=True)
    add_mod(check, installation, "BadGeometry", object_put(
        SCULPTURE, f'field "kind" "box"\n                field "mesh" "{SCULPTURE_MESH}"'))
    add_mod(check, installation, "RemovedTarget",
            f'    remove "{OBELISK}" "mundus.native.base-object" version=4\n')
    old_schema = add_mod(check, installation, "OldDefinition",
                         f'''    put "{SCULPTURE}" "mundus.native.base-object" version=1 {{
        field "world" "{WORLD_ID}"
        field "legacyId" "sculpture"
        field "material" "{MATERIAL}"
    }}
''', compile_ok=False)
    text = old_schema.read_text(encoding="utf-8").lower()
    assert "version" in text and "mundus.native.base-object" in text, text
    old_texture = add_mod(check, installation, "OldTexture",
                          f'''    put "mundus.base:0x20" "mundus.native.texture" version=1 {{
        field "world" "{WORLD_ID}"
        field "legacyId" "mosaic"
    }}
''', compile_ok=False)
    text = old_texture.read_text(encoding="utf-8").lower()
    assert "version" in text and "mundus.native.texture" in text, text
    seed_per_id_mod(check, installation, source, out)
    seed_origin_mod(check, installation, source, out)

    profiles = {
        "Control": ["Control"],
        "Geometry": ["Control", "Geometry"],
        "RGB": ["Control", "Geometry", "RGB"],
        "Origin": ["Control", "Geometry", "Origin"],
        "GeometryPaint": ["Geometry", "Paint"],
        "PaintGeometry": ["Paint", "Geometry"],
        "BadGeometry": ["BadGeometry"],
        "RemovedTarget": ["RemovedTarget"],
        "PerId": ["PerId"],
    }
    for profile, mods in profiles.items():
        packages = [*base["packages"], *[f"Data/Mods/{mod}" for mod in mods]]
        dump(installation / f"Profiles/{profile}/Profile.json", dict(base, packages=packages))
        assets = [mod for mod, path in zip(mods, packages[2:], strict=True)
                  if read(installation / path / "Manifest.json").get("assets")]
        assert assets == ([profile] if profile in ("PerId", "Origin") else []), assets

    # One relocated installation serves the entire matrix. Detach KDL from
    # the installed profile while retaining separate fixtures and evidence.
    root = out / "relocated"
    shutil.copytree(installation, root, ignore=shutil.ignore_patterns("*.kdl", "Projects", "Cache"))
    assert not list(root.rglob("*.kdl"))
    assert hash_pack(root / "Data/Game/Assets") == original_pack
    unrelated = out / "unrelated-working-directory"
    unrelated.mkdir()

    control = (CONTROL, "witness")
    query = (*SCULPTURE_PLACEMENTS, *CONTROLS, control)
    cache = Path("Cache/PlacementProof")
    seed_rows, seed = run_placements(check, root, "control-cold", "Control", cache,
                                    [control, (COURTYARD, "sculpture-west"), (OBSERVATORY, "sculpture")],
                                    statuses=["found", "found", "index_unavailable"])
    assert set(seed) == {COURTYARD, CONTROL}, seed
    assert seed[CONTROL]["regenerated"] and seed[CONTROL]["published"], seed
    geo_rows, geometry = run_placements(check, root, "geometry-cold", "Geometry", cache, query)
    assert set(geometry) == {COURTYARD, OBSERVATORY, CONTROL}, geometry
    for room in (COURTYARD, OBSERVATORY):
        state = geometry[room]
        assert state["regenerated"] and state["published"] and state["canonical_scene_bytes"] > 0, state
    assert_same_products(seed[CONTROL], geometry[CONTROL])
    assert seed_rows[control]["authority"] == geo_rows[control]["authority"]

    warm_rows, warm = run_placements(check, root, "geometry-repeat", "Geometry", cache, query)
    rgb_rows, rgb = run_placements(check, root, "rgb-only", "RGB", cache, query)
    origin_rows, origin = run_placements(check, root, "origin-only", "Origin", cache, query)
    for followup in (warm, rgb, origin):
        assert followup.keys() == geometry.keys(), followup
        for room in geometry:
            assert_same_products(geometry[room], followup[room])
    for key in geo_rows:
        assert (warm_rows[key]["authority"] == rgb_rows[key]["authority"] == origin_rows[key]["authority"]
                == geo_rows[key]["authority"]), key

    per_id_queries = (*SCULPTURE_PLACEMENTS, *CONTROLS,
                      (OBSERVATORY, "far-globe-south"), (OBSERVATORY, "not-authored"))
    stock_rows, per_id = run_placements(check, root, "per-id-control", "PerId", Path("Cache/PlacementPerId"),
                                        per_id_queries, statuses=["found"] * len(query[:-1]) +
                                        ["removed", "missing"])
    assert set(per_id) == {COURTYARD, OBSERVATORY}, per_id
    for room in (COURTYARD, OBSERVATORY):
        assert per_id[room]["geometry_key"] != geometry[room]["geometry_key"], (per_id, geometry)
    scenes = {space: {row["id"]: row for row in read(source / f"{SCENE}/{space}.json")["placements"]}
              for space in (COURTYARD, OBSERVATORY, CONTROL)}
    original_meshes = {item["key"]: item["bounds"] for item in read(source / WORLD)["meshes"]}
    for key in query:
        original = scenes[key[0]][key[1]]
        changed = key in SCULPTURE_PLACEMENTS
        before_bounds = original_meshes[SCULPTURE_MESH] if changed else None
        after_bounds = original_meshes[OBELISK_MESH] if changed else None
        if key in stock_rows:
            assert_placement(stock_rows[key], original, before_bounds)
        for rows in (geo_rows, warm_rows, rgb_rows, origin_rows):
            assert_placement(rows[key], original, after_bounds)

    bindings = {binding["id"]: binding for binding in read(source / WORLD)["record_bases"]}
    floor = bindings["courtyard-floor"]["definition"]
    stock = run_objects(check, root, "stock", {
        SCULPTURE: ("mundus.base", SCULPTURE_MESH, MATERIAL),
        OBELISK: ("mundus.base", OBELISK_MESH, MATERIAL),
    }, profile="Default", cwd=unrelated)
    log = check.run("object-floor", [root / "Game.exe", "--lookup-object", floor], cwd=unrelated)
    floor_object, = receipts(log.read_text(encoding="utf-8"), "OBJECT_RECEIPT")
    assert floor_object["key"] == floor and floor_object["provider"] == "mundus.base", floor_object
    assert floor_object["geometry"]["kind"] == "box", floor_object
    assert_color(floor_object["geometry"]["sizeMeters"], [21, 0.4, 13])
    assert_color(floor_object["surface_color"], [0.26, 0.38, 0.45])
    floor_binding, = floor_object["bindings"]
    assert floor_binding["id"] == "courtyard-floor", floor_binding
    assert floor_binding["origin"] == bindings["courtyard-floor"]["origin"], floor_binding

    assert_color(stock[SCULPTURE]["surface_color"], [0.8, 0.6, 0.4])
    assert [row["id"] for row in stock[SCULPTURE]["bindings"]] == ["sculpture", "sculpture-alias"]
    assert stock[SCULPTURE]["bindings"][0]["origin"] == bindings["sculpture"]["origin"]
    assert stock[SCULPTURE]["bindings"][1]["origin"] == "acceptance/alias"
    obelisk_binding, = stock[OBELISK]["bindings"]
    assert obelisk_binding["origin"] == bindings["obelisk"]["origin"], obelisk_binding
    assert len({row["slot"] for row in stock[SCULPTURE]["bindings"]}) == 2, stock
    painted = run_objects(check, root, "geometry-then-paint",
                          {SCULPTURE: ("acceptance.paint", SCULPTURE_MESH, PAINT)},
                          profile="GeometryPaint", cwd=unrelated)
    assert_color(painted[SCULPTURE]["surface_color"], [0.2, 0.7, 0.9])
    geometry_wins = run_objects(check, root, "paint-then-geometry", {
        SCULPTURE: ("acceptance.geometry", OBELISK_MESH, MATERIAL),
        OBELISK: ("mundus.base", OBELISK_MESH, MATERIAL),
    }, profile="PaintGeometry", cwd=unrelated)
    rgb_objects = run_objects(check, root, "rgb-surface", {
        SCULPTURE: ("acceptance.geometry", OBELISK_MESH, MATERIAL),
        OBELISK: ("mundus.base", OBELISK_MESH, MATERIAL),
    }, profile="RGB", cwd=unrelated)
    origin_objects = run_objects(check, root, "origin-binding", {
        SCULPTURE: ("acceptance.geometry", OBELISK_MESH, MATERIAL),
    }, profile="Origin", cwd=unrelated)
    before_binding, before_alias = geometry_wins[SCULPTURE]["bindings"]
    assert before_alias["origin"] == "acceptance/alias", before_alias
    assert origin_objects[SCULPTURE]["bindings"] == [before_binding, before_alias], origin_objects
    for key in (SCULPTURE, OBELISK):
        assert_color(geometry_wins[key]["surface_color"], [0.8, 0.6, 0.4])
        assert_color(rgb_objects[key]["surface_color"], [0.2, 0.7, 0.9])
    assert stock[SCULPTURE]["bindings"] == painted[SCULPTURE]["bindings"]
    assert painted[SCULPTURE]["bindings"] == geometry_wins[SCULPTURE]["bindings"]
    assert set(row["slot"] for row in geometry_wins[SCULPTURE]["bindings"]).isdisjoint(
        row["slot"] for row in geometry_wins[OBELISK]["bindings"])
    for name, key in [("BadGeometry", SCULPTURE), ("RemovedTarget", OBELISK)]:
        log = check.run(f"object-reject-{name}", [root / "Game.exe", "--profile", name,
                        "--lookup-object", key], success=False)
        text = log.read_text(encoding="utf-8")
        assert key in text and "OBJECT_RECEIPT " not in text, text
    recovered_rows, recovered = run_placements(
        check, root, "after-rejected-candidates", "Geometry", cache, query)
    assert recovered.keys() == geometry.keys(), recovered
    for room in geometry:
        assert_same_products(geometry[room], recovered[room])
    for key in query:
        assert geo_rows[key]["authority"] == recovered_rows[key]["authority"], key

    pose = verify_pose_recook(check, out, root, source, stock_rows, stock[SCULPTURE],
                              original_meshes[SCULPTURE_MESH], unrelated)
    assert hash_pack(root / "Data/Game/Assets") == original_pack, "spatial proof changed the shipped world pack"
    dump(out / "proof.json", {
        "pack_sha256": original_pack, "control_cold": seed, "geometry_cold": geometry,
        "geometry_repeat": warm, "rgb_only": rgb, "origin_only": origin, "per_id_control": per_id,
        "after_rejection": recovered,
        "stock_lookup": [{"space": space, "id": key, **row}
                         for (space, key), row in stock_rows.items()],
        "geometry_lookup": [{"space": space, "id": key, **row}
                            for (space, key), row in geo_rows.items()],
        "stock_objects": stock | {floor: floor_object},
        "geometry_then_paint": painted, "paint_then_geometry": geometry_wins,
        "rgb_objects": rgb_objects, "origin_objects": origin_objects, "pose_recook": pose,
    })
