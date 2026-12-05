"""Verify that an installed Records package adds a traversable Portal Lab interior."""

import argparse
import hashlib
import math
import shutil
from pathlib import Path

import verify_stable_placement_move as placement
from gpu_capture import run_cli
from verify_records_object_spatial import hash_pack
from verify_records_slice import Check, ROOT, WORLD, dump, read


AUTHORED = ROOT / "data/portal-lab-interior-mod"
PACKAGE = "acceptance.portal-obelisk"
WORLD_KEY = "mundus.base:0xa0"
GALLERY = "gallery-annex"
GALLERY_KEY = f"{PACKAGE}:0x1"
ENVIRONMENT_KEY = f"{PACKAGE}:0x2"
PORTAL = "courtyard-gallery-annex"
PORTAL_KEY = f"{PACKAGE}:0x3"
STUDY_KEY = f"{PACKAGE}:0x4"
STUDY_SPACE_KEY = f"{PACKAGE}:0x5"
STUDY_HEADER = "world/gallery-study/index.json"
STUDY_SPAWN = {"translation": [1.5, 1.7, 3.0], "rotation": placement.STANDING}
GALLERY_POSE = {"translation": [0, 0.95, -2.75], "rotation": placement.STANDING}
PORTAL_LAUNCH = {
    "initial": {"translation": [-1.6, 1.65, 5.85], "rotation": placement.STANDING},
    "motion": [
        placement.leg(500, [-1.6, 1.65, 5.03], placement.STANDING),
        placement.leg(850, [0, 1.08, 0.4], placement.STANDING),
    ],
}


def install_packages(check, installation, form, origin):
    a = check.out / form / "PlacementA"
    operation = placement.contribution(
        placement.KEY, placement.SPACE_KEYS[placement.COURTYARD],
        origin["definition"], origin["baseAlias"], placement.POSE_A,
        marker="inspectable", origin="acceptance/placementa/records/placements.json",
    )
    dump(a / placement.SECTION, {"version": 2, "operations": [operation]})
    placement.mount_package(check, installation, form, placement.MOD_A, placement.PACKAGE_A, a)

    b = check.out / form / "PlacementB"
    dump(b / placement.SECTION, read(AUTHORED / placement.SECTION))
    shutil.copytree(AUTHORED / "world", b / "world")
    placement.mount_package(check, installation, form, placement.MOD_B, PACKAGE, b,
                            document=AUTHORED / "records/package.kdl", manifest=AUTHORED / "Manifest.json")


def select_world(installation, key):
    profile_path = installation / "Profiles/Default/Profile.json"
    profile = read(profile_path)
    assert profile["version"] == 2, profile
    profile["world"] = key
    dump(profile_path, profile)


def graph_members(graph, family):
    return {entry["label"]: entry for entry in graph[family]}


def verify_graph(a, b, disabled, alternate):
    for state in (a, b, disabled):
        graph = state["graph"]
        assert graph["world_key"] == WORLD_KEY and graph["world"] == "portal-lab", graph
        assert graph["source_key"] == WORLD and graph["spawn"]["space"] == placement.COURTYARD, graph
    assert a["graph"] == disabled["graph"], (a["graph"], disabled["graph"])
    assert a["graph"]["spawn"] == b["graph"]["spawn"]

    before_spaces, after_spaces = [graph_members(state["graph"], "spaces") for state in (a, b)]
    assert set(before_spaces) == {placement.COURTYARD, placement.OBSERVATORY}, before_spaces
    assert set(after_spaces) == {*before_spaces, GALLERY}, after_spaces
    assert all(after_spaces[name] == row for name, row in before_spaces.items())
    gallery = after_spaces[GALLERY]
    assert gallery["key"] == GALLERY_KEY and gallery["environment"] == ENVIRONMENT_KEY, gallery
    assert gallery["provider"] == gallery["environment_provider"] == PACKAGE, gallery
    assert gallery["sun"]["illuminance"] == 38000.0, gallery
    assert gallery["sun"]["illuminance"] != before_spaces[placement.COURTYARD]["sun"]["illuminance"]

    before_edges, after_edges = [graph_members(state["graph"], "portals") for state in (a, b)]
    assert set(before_edges) == {"courtyard-observatory"}, before_edges
    assert set(after_edges) == {*before_edges, PORTAL}, after_edges
    assert all(after_edges[name] == row for name, row in before_edges.items())
    edge = after_edges[PORTAL]
    assert edge["key"] == PORTAL_KEY and edge["provider"] == PACKAGE, edge
    assert edge["ends"] == [placement.SPACE_KEYS[placement.COURTYARD], GALLERY_KEY], edge
    assert edge["a"]["space"] == placement.COURTYARD and edge["b"]["space"] == gallery["room"], edge

    study = alternate["graph"]
    assert study["world_key"] == STUDY_KEY and study["world"] == "gallery-study", study
    assert study["provider"] == PACKAGE, study
    assert study["source_key"] == STUDY_HEADER and study["spawn"]["space"] == "study", study
    assert study["spawn_space_key"] == STUDY_SPACE_KEY, study
    assert placement.pose_bytes(study["spawn"]["pose"]) == placement.pose_bytes(STUDY_SPAWN), study
    assert placement.pose_bytes(study["spawn"]["pose"]) != placement.pose_bytes(read(AUTHORED / STUDY_HEADER)["spawn"]["pose"])
    assert not study["portals"] and set(graph_members(study, "spaces")) == {"study"}, study
    assert graph_members(study, "spaces")["study"]["key"] == STUDY_SPACE_KEY, study


def verify_physical_backings(a, b, disabled, alternate, room):
    assert a["pages"] == disabled["pages"] and a["locator_entries"] == disabled["locator_entries"]
    assert a["locator_buckets"] == disabled["locator_buckets"]
    old_entries, new_entries = a["locator_entries"], b["locator_entries"]
    old_g4, moved_g4 = old_entries[placement.KEY]["Found"], new_entries[placement.KEY]["Found"]
    assert old_g4["room"] == placement.COURTYARD and moved_g4["room"] == room
    assert set(b["pages"]) == {*a["pages"], room}
    old_address = placement.page_label(old_g4["address"]["page"])
    courtyard_changes = placement.actual_page_changes(a, b, placement.COURTYARD)
    assert set(courtyard_changes) == {old_address}, courtyard_changes
    before, after = courtyard_changes[old_address]
    assert after[1] == before[1] - 1
    assert a["pages"][placement.OBSERVATORY] == b["pages"][placement.OBSERVATORY]
    control_room = b["rooms"][placement.OBSERVATORY]
    assert control_room["published_bytes"] == control_room["effective_page_bytes"] == 0, control_room
    for field in ("geometry_key", "page_backing", "locator_backing"):
        assert control_room[field] == a["rooms"][placement.OBSERVATORY][field], control_room
    physical_rooms = {name: row["page_changes"] for name, row in b["rooms"].items()}
    assert len(physical_rooms[placement.COURTYARD]) == 1, physical_rooms
    assert not physical_rooms[placement.OBSERVATORY], physical_rooms
    gallery_changes = physical_rooms[room]
    assert len(gallery_changes) == len(b["pages"][room]) and gallery_changes, gallery_changes
    assert all(change["before"] is None for change in gallery_changes), gallery_changes

    unchanged = a["locator_buckets"]["mundus.base/000001"]
    assert unchanged == b["locator_buckets"]["mundus.base/000001"]
    new_slot = f"{PACKAGE}/000000"
    assert set(b["locator_buckets"]) == {*a["locator_buckets"], new_slot}, b["locator_buckets"]
    assert set(b["locator_buckets"][new_slot]["keys"]) == set(new_entries).difference(old_entries)
    stats = b["locator"]
    assert stats["changed_buckets"] == 2 and stats["buckets_read"] == 1, stats
    assert stats["added_entries"] == len(b["locator_buckets"][new_slot]["keys"]), stats
    target_label = moved_g4["id"]
    copies = [(room, row["id"]) for room, pages in b["pages"].items()
              for page in pages.values() for row in page["rows"]
              if row["id"] in {"obelisk", target_label}]
    assert copies == [(room, target_label)], copies
    assert not alternate["locator_entries"], alternate["locator_entries"]
    shifts = {key: [previous["Found"]["address"]["row"], new_entries[key]["Found"]["address"]["row"]]
              for key, previous in old_entries.items() if key != placement.KEY
              and previous["Found"]["address"]["row"] != new_entries[key]["Found"]["address"]["row"]}
    assert stats["changed_entries"] == len(shifts) + 1 and stats["shifted_rows"] == len(shifts), stats
    return shifts


def check_lifecycle(check, installation, form, editor, room, portal):
    observations = placement.capture_lifecycle(
        check, installation, form, editor, space=room, provider=PACKAGE, pose=GALLERY_POSE,
        marker="inspectable",
    )
    resident = observations[1]
    assert resident["portal_key"] == PORTAL_KEY and resident["space_key"] == GALLERY_KEY, resident
    sun = resident["active_sun"]
    assert sun["owner"] == resident["room_root"] and sun["illuminance"] == 38000.0, sun
    assert sun["shadows"] and all(math.isclose(channel, expected, abs_tol=1e-5)
                                  for channel, expected in zip(sun["color_srgb"], [1, .92, .75], strict=True)), sun
    log = (check.out / f"{form}-lifecycle-{'editor' if editor else 'game'}.log").read_text(encoding="utf-8")
    crossings = [line for line in log.splitlines() if f" via {portal} " in line and "cross " in line]
    assert len(crossings) == 2 and all(PORTAL_KEY in row for row in crossings), crossings
    assert f"{placement.COURTYARD} -> {room}" in crossings[0]
    assert f"{room} -> {placement.COURTYARD}" in crossings[1]
    return observations


def verify_rendered(game_a, game_b, editor_b, gallery_floor, gallery_wall):
    for frame in (game_b, editor_b):
        primitive_colors = {binding["base"]: binding["base_color_srgb"]
                            for binding in frame["draw"]["bindings"] if "primitive_base" in binding["target"]
                            and binding["mesh_handle"] and binding["material_handle"]}
        assert set(primitive_colors) == {gallery_floor, gallery_wall}, primitive_colors
        for base, color in ((gallery_floor, [0.25, 0.37, 0.45, 1]), (gallery_wall, [0.57, 0.41, 0.29, 1])):
            assert all(math.isclose(channel, expected, abs_tol=1e-5)
                       for channel, expected in zip(primitive_colors[base], color, strict=True))
    assert game_b["mesh"] == game_a["mesh"] == editor_b["mesh"]
    assert game_b["texture"] == game_a["texture"] == editor_b["texture"]


def verify(check, installation, form, source, original_rows):
    base_pack = installation / "Data/Game/Assets"
    base_assets = hash_pack(base_pack), placement.loose_base_hashes(installation)
    b_operations = read(AUTHORED / placement.SECTION)["operations"]
    b_mrec = installation / placement.MOD_B / "Records.mrec"
    gallery_objects = tuple(row["key"] for row in b_operations if row["key"] != placement.KEY)
    placement.select_mods(installation, [placement.MOD_A])
    a = placement.probe_phase(check, installation, form, "a", graph=True)
    placement.expect_placement(a["keys"][placement.KEY], placement.COURTYARD, placement.PACKAGE_A,
                               placement.POSE_A, marker="inspectable")
    a_backing = placement.cooked_backing(check, installation, form, "a", source)

    placement.select_mods(installation, [placement.MOD_A, placement.MOD_B])
    b = placement.probe_phase(check, installation, form, "ab", graph=True,
                              queries=(*placement.QUERIES, *gallery_objects), expected_rooms=None)
    room = graph_members(b["graph"], "spaces")[GALLERY]["room"]
    portal = graph_members(b["graph"], "portals")[PORTAL]["id"]
    placement.expect_placement(b["keys"][placement.KEY], room, PACKAGE, GALLERY_POSE, marker="inspectable")
    assert b["keys"][placement.KEY]["world_key"] == WORLD_KEY
    assert b["keys"][placement.KEY]["space_key"] == GALLERY_KEY
    for operation in b_operations:
        placement.expect_placement(b["keys"][operation["key"]], room, PACKAGE, operation["pose"],
                                   marker=operation.get("marker"))
    b_backing = placement.cooked_backing(check, installation, form, "ab", source)
    assert a_backing["payloads"] == b_backing["payloads"], (a_backing, b_backing)
    placement.select_mods(installation, [placement.MOD_A])
    disabled = placement.probe_phase(check, installation, form, "b-disabled", graph=True,
                                     queries=(*placement.QUERIES, *gallery_objects))
    placement.expect_placement(disabled["keys"][placement.KEY], placement.COURTYARD,
                               placement.PACKAGE_A, placement.POSE_A, marker="inspectable")
    assert all(disabled["keys"][key]["status"] == "missing" for key in gallery_objects)
    placement.verify_obelisk_bounds({"a": a, "ab": b, "disabled": disabled}, source)
    placement.verify_neighbors({"base": a, "ab": b, "disabled": disabled}, original_rows)

    placement.select_mods(installation, [placement.MOD_A, placement.MOD_B])
    select_world(installation, STUDY_KEY)
    alternate = placement.probe_phase(check, installation, form, "alternate", graph=True,
                                      queries=(placement.KEY, *gallery_objects), expected_rooms=None)
    assert all(result["status"] == "missing" for result in alternate["keys"].values()), alternate["keys"]
    verify_graph(a, b, disabled, alternate)
    shifted = verify_physical_backings(a, b, disabled, alternate, room)
    for accepted in (a, b, disabled, alternate):
        for host in (accepted, accepted["editor"]):
            resources = host["registered_resources"]
            assert resources["model_geometry_built"] == resources["image_mips_built"] == 0, resources
    before_surfaces = a["native_surfaces"]
    enabled_surfaces = b["native_surfaces"]
    warm_surfaces = b["editor"]["native_surfaces"]
    additional_definitions = {row["definition"] for row in b_operations if row["key"] != placement.KEY}
    assert enabled_surfaces["status"] == "Built" and warm_surfaces["status"] == "Private"
    assert enabled_surfaces["record_bindings"] == before_surfaces["record_bindings"] + len(additional_definitions)
    assert enabled_surfaces["texture_dependencies"] == before_surfaces["texture_dependencies"]
    assert base_assets == (hash_pack(base_pack), placement.loose_base_hashes(installation))
    proof = {"a": a, "ab": b, "b_disabled": disabled, "alternate": alternate,
             "shifted_locator_rows": shifted, "cooked_assets": b_backing["payloads"],
             "base_pack_sha256": base_assets[0],
             "loose_base_sha256": base_assets[1],
             "mod_records": {"bytes": b_mrec.stat().st_size,
                             "sha256": hashlib.sha256(b_mrec.read_bytes()).hexdigest()}}
    dump(check.out / f"startup-{form}.json", proof)

    select_world(installation, WORLD_KEY)
    placement.select_mods(installation, [placement.MOD_A])
    game_a = placement.capture_target(check, installation, form, "a", a["keys"][placement.KEY]["placement"]["id"])
    placement.select_mods(installation, [placement.MOD_A, placement.MOD_B])
    target = b["keys"][placement.KEY]["placement"]["id"]
    gallery_floor = b["keys"][f"{PACKAGE}:0x10"]["placement"]["base"]
    gallery_wall = b["keys"][f"{PACKAGE}:0x11"]["placement"]["base"]
    targets = [{"primitive_base": base} for base in (gallery_floor, gallery_wall)]
    approach = {**PORTAL_LAUNCH, "material_placements": targets}
    game_b = placement.capture_target(check, installation, form, "b", target, interior=True,
                                      space=room, approach=approach)
    editor_b = placement.capture_editor_pick(check, installation, form, target, space=room,
                                             provider=PACKAGE, approach=approach)
    verify_rendered(game_a, game_b, editor_b, gallery_floor, gallery_wall)
    lifecycle = {host: check_lifecycle(check, installation, form, editor, room, portal)
                 for host, editor in (("game", False), ("editor", True))}
    placement.select_mods(installation, [placement.MOD_A])
    return {**proof, "render": {"game_a": game_a, "game_ab": game_b, "editor_ab": editor_b},
            "lifecycle": lifecycle}


def summary_for(proof):
    fields = ("page_changes", "canonical_scene_bytes", "published_bytes", "published_payload_bytes",
              "published_catalog_bytes", "metadata_bytes", "canonical_page_bytes", "effective_page_bytes")
    return {
        "graph_before": proof["a"]["graph"], "graph_enabled": proof["ab"]["graph"],
        "graph_after_disable": proof["b_disabled"]["graph"], "graph_alternate": proof["alternate"]["graph"],
        "lookup_receipts": {phase: len(proof[phase]["keys"]) * 2 for phase in ("a", "ab", "b_disabled", "alternate")},
        "rooms_enabled": {room: {field: row[field] for field in fields} for room, row in proof["ab"]["rooms"].items()},
        "locator_enabled": {field: value for field, value in proof["ab"]["locator"].items() if isinstance(value, int)},
        "shifted_locator_rows": proof["shifted_locator_rows"], "cooked_assets": proof["cooked_assets"],
        "base_pack_sha256": proof["base_pack_sha256"], "mod_records": proof["mod_records"],
        "preparation": {phase: {kind: {"game": proof[phase][kind], "editor": proof[phase]["editor"][kind]}
                                for kind in ("native_surfaces", "registered_resources")}
                        for phase in ("a", "ab", "b_disabled", "alternate")},
        "reads_and_uploads": {phase: {kind: witness[kind] for kind in ("mesh", "texture")}
                             for phase, witness in proof["render"].items()},
        "editor_pick": proof["render"]["editor_ab"]["pick"],
        "lifecycle": proof["lifecycle"],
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
    origin, rows = placement.seed_source(source)
    forms = ("loose", "packed") if args.format == "both" else (args.format,)
    evidence = {}
    for form in forms:
        installation = placement.install(check, form, source)
        install_packages(check, installation, form, origin)
        if not args.prepare_only:
            evidence[form] = verify(check, installation, form, source, rows)
            dump(out / f"proof-{form}.json", evidence[form])
    if len(forms) == 2 and evidence:
        for phase in ("a", "ab", "b_disabled", "alternate"):
            for field in ("graph", "keys", "pages", "locator_entries"):
                assert evidence["loose"][phase][field] == evidence["packed"][phase][field], (phase, field)
    if evidence:
        with check.viewer.open("rb") as stream:
            viewer = hashlib.file_digest(stream, "sha256").hexdigest()
        dump(out / "proof.json", {"viewer_sha256": viewer, **evidence})
        dump(out / "summary.json", {form: summary_for(evidence[form]) for form in forms})


if __name__ == "__main__":
    run_cli(main)
