"""Reduce an isolated primary-mask calibration joined to physical forest draws."""

import argparse
import json
from pathlib import Path
from statistics import median

from verify_forest_nested_capture import cpu_receipts, footprint_tiles, node, require, sha256, uint


def read(path):
    with path.open(encoding="utf-8-sig") as stream:
        return json.load(stream)


def receipt_node(value):
    return node([value["width_meters"], *value["xz"]])


def covers_footprint(tiles, footprint):
    leaves = set()
    for tile in tiles:
        current = footprint_tiles(receipt_node(tile), 128)
        require(not leaves.intersection(current), "physical scope has overlapping tile coverage")
        leaves.update(current)
    return leaves == footprint_tiles(footprint, 128)


def eye_frame(row, main_camera):
    return tuple(uint(row[name]) for name in ("app_frame", main_camera, "render_eye"))


def certify(sample, receipt, stock):
    cohort = sample["cohort"]
    require(sample["fragment_status"] == sample["coverage_status"] == "mapped"
            and cohort["whole_mask_phase"] is True, "missing complete physical mask and G-buffer proof")
    scope = receipt["alpha_scope"]
    require(uint(scope["mask_forward_draws"]) == 0, "physical forward masks need their own scoped probe")
    draws = uint(scope["mask_deferred_draws"])
    prepared = cohort.get("mask_main_entities")
    require(prepared is not None, "mask phase has no complete direct roster")
    roster = set(map(uint, prepared))
    scoped = set(map(uint, scope["main_entities"]))
    require(len(scoped) == len(scope["main_entities"]), "duplicate physical scope owner")
    require(len(roster) == len(prepared) == draws == cohort["mask_prepared_items"] > 0,
            "masked phase has commands outside the verified footprint or lacks distinct owners")
    if stock:
        require(receipt["stock_draws"][3] == draws and receipt["stock_draws"][5] == 0,
                "stock scope phase counters disagree")
        require(roster <= scoped, "masked phase contains an ordinary owner outside the selected footprint")
    else:
        require(roster == scoped, "masked phase differs from physically submitted HLOD representatives")
    invocations = uint(sample["fragment_shader_invocations"])
    visible = uint(sample["unique_visible_marked_mask_pixels"])
    require(invocations >= visible > 0, "no positive scoped passing mask coverage")
    return {
        "app_frame": sample["app_frame"], "packet": receipt["packet"],
        "mask_deferred_draws": draws, "mask_forward_draws": 0,
        "fragment_invocations": invocations, "visible_mask_pixels": visible,
        "invocations_per_visible_pixel": invocations / visible,
    }


def arm(directory, fixture, footprint, stock):
    phase = "scoped_stock" if stock else "render_admission"
    report = read(directory / fixture["probe"])
    require(report["clock"] == "app_frame" and report["pass"] == "primary early AlphaMask3dDeferred",
            "expected the actual primary early deferred mask sample")
    samples = report["samples"]
    keys = {eye_frame(sample, "main_camera") for sample in samples}
    require(keys and len(keys) == len(samples), "duplicated or absent exact native mask sample")
    observed = {}
    for row in cpu_receipts(directory / fixture["log"]):
        if row["stage"] != phase or row["view"] != "main" or "alpha_scope" not in row:
            continue
        key = eye_frame(row, "camera")
        if key not in keys or receipt_node(row["footprint"]) != footprint:
            continue
        require(key not in observed and covers_footprint(row["proxy_tiles"], footprint),
                "duplicate or incomplete covered footprint in one eye/frame")
        observed[key] = row
    require(observed.keys() == keys, "physical packet or stock control missing for a sampled eye/frame")
    poses = {(tuple(sample["world_from_view"]), tuple(sample["clip_from_view"]),
              tuple(map(uint, sample["viewport"])), uint(sample["viewport_pixels"]))
             for sample in samples}
    values = [certify(sample, observed[eye_frame(sample, "main_camera")], stock) for sample in samples]
    return poses, {
        "recorded": values,
        "median": {metric: median([sample[metric] for sample in values])
                   for metric in ("mask_deferred_draws", "fragment_invocations",
                                  "visible_mask_pixels", "invocations_per_visible_pixel")},
    }


def compare(path):
    case = read(path)
    footprint = node(case["footprint"])
    arms = case["arms"]
    require(set(arms) == {"A", "B", "A2"}, "expected stock A/A2 and HLOD B")
    for key in ("binary", "pack", "config"):
        expected = sha256(case["pins"][key])
        require(all(arm["pins"][key] == expected for arm in arms.values()),
                f"unmatched {key} input")
    observed = {name: arm(path.parent, fixture, footprint, name != "B")
                for name, fixture in arms.items()}
    require(observed["A"][0] == observed["B"][0] == observed["A2"][0],
            "camera pose, projection, or viewport differed")
    return {
        "footprint": footprint,
        "pass": "primary early deferred mask",
        "arms": {name: measurement for name, (_, measurement) in observed.items()},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", type=Path)
    arguments = parser.parse_args()
    try:
        result = compare(arguments.case)
    except (KeyError, OSError, TypeError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
