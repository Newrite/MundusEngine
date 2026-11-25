"""Compare standing planar exports; each receipt sits beside native.log and the GPU CSVs."""
import argparse
import csv
import json
import math
from pathlib import Path
import re
import statistics
import struct


def require(condition, message):
    if not condition:
        raise ValueError(message)


def rows(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream)


def exactly_one(items, label):
    items = list(items)
    require(len(items) == 1, f"{label}: expected one, got {len(items)}")
    return items[0]


def submission(path, sample):
    frame = exactly_one((r for r in rows(path / "gpu_pass_rows.csv")
                         if r["record"] == "frame" and r["app_frame"] == str(sample["frame"])
                         and r["flight_row"] == str(sample["flight_row"]) and r["status"] == "mapped"
                         and r["submission_status"] == "confirmed"), "mapped graphics frame")
    spans = [r for r in rows(path / "gpu_view_rows.csv")
             if all(r[key] == frame[key] for key in ("render_serial", "queue_id", "submission_id", "flight_row"))
             and r["status"] == "confirmed_view" and int(r["end_tick"]) > int(r["begin_tick"])]
    def span(role, suffix, camera, mirror_scissor=False):
        names = {suffix, suffix + "_mirror_scissor"} if mirror_scissor else {suffix}
        return exactly_one((r for r in spans if r["role"] == role and r["path"].split("/")[-1] in names
                            and r["camera"] == str(camera) and r["eye"] == str(sample["eye_bits"])
                            and r["generation"] == str(sample["revision"])), suffix + " " + role)
    mirror = sample["mirror_bits"]
    export = span("planar_mirror", "planar_water_export", mirror)
    receiver = span("reflection_receiver", "main_transparent_pass_3d", sample["eye_bits"])
    shadow = sample["mirror_shadow"]
    def raster(role, camera, light):
        return span(role, f"shadow_directional_light_{light}_cascade_3", camera,
                    mirror_scissor=role == "planar_mirror" and not sample["shared_owner"])
    draw = raster("planar_mirror", mirror, shadow["light_index"])
    require(int(draw["end_tick"]) <= int(export["begin_tick"]) and
            int(export["end_tick"]) <= int(receiver["begin_tick"]), "out-of-order C3/export/receiver")
    if sample["shared_owner"]:
        require(not any(r["role"] == "reflection_receiver" and
                        r["path"].endswith(f"shadow_directional_light_{sample['main_shadow']['light_index']}_cascade_3")
                        for r in spans), "the receiver rerasterized C3")
    else:
        raster("reflection_receiver", sample["eye_bits"], sample["main_shadow"]["light_index"])
    return {k: frame[k] for k in ("queue_id", "submission_id", "render_serial")}


def physical(path, sample):
    censuses, records, consumptions = [], [], []
    with (path / "native.log").open(encoding="utf-8-sig") as stream:
        for line in stream:
            if not any(s in line for s in ("directional shadow pass census", "shared directional layer ")):
                continue
            f = dict(re.findall(r"\b(\w+)=([^\s,]+)", line))
            if f.get("frame") != str(sample["frame"]):
                continue
            if "directional shadow pass census" in line:
                censuses.append(f)
            elif "shared directional layer recorded" in line:
                records.append(f)
            elif "shared directional layer consumed" in line:
                consumptions.append(f)
    a, b = sample["main_shadow"], sample["mirror_shadow"]
    require(sample["shared_owner"] == (a["render_view"] == b["render_view"]), "inconsistent C3 ownership")
    require(a["retained_eye_bits"] == sample["eye_bits"], "foreign primary owner")
    require(b["retained_eye_bits"] == (sample["eye_bits"] if sample["shared_owner"] else sample["mirror_bits"]),
            "foreign mirror owner")
    for view in {a["render_view"], b["render_view"]}:
        f = exactly_one((r for r in censuses if r["cascade"] == "3" and r["view"] == view), "physical " + view)
        require(f["complete"] == "true" and f["seeded"] == "false" and f["raw_pass_accesses"] == "0"
                and int(f["physical_draws"]) > 0, "incomplete, empty or seeded C3")
    if sample["shared_owner"]:
        require(a == b, "shared owner texture, layer or projection differs")
        r = exactly_one((r for r in records if r["view_light_entity"] == a["render_view"]), "C3 writer")
        require(r["cascade"] == "3" and r["seeded"] == "false" and r["camera"] == sample["mirror"]
                and r["primary"] == sample["eye"] and r["texture"] == a["texture"] and r["layer"] == str(a["layer"]),
                "shared raster disagrees with bound mirror C3")
        exactly_one((r for r in consumptions if r["view_light_entity"] == a["render_view"] and
                     r["camera"] == sample["eye"]), "C3 consumer")
    return submission(path, sample)


def pixels(sample, key):
    n = sample["edge"] ** 2 * 4
    words = sample[key]
    require(len(words) == n, f"short {key} readback")
    result = list(struct.iter_unpack("<4e", struct.pack(f"<{n}H", *words)))
    require(all(math.isfinite(x) for pixel in result for x in pixel), f"nonfinite {key} data")
    return result


def read(path, shared, control=False):
    s = json.loads(path.read_text(encoding="utf-8"))
    require(s["version"] == 1 and s["edge"] == 32 and s["shared_owner"] is shared
            and s["material_planar_control"] is control, f"unexpected capture arm {path}")
    require(len(s["splits"]) == 4 and all(x < y for x, y in zip(s["splits"], s["splits"][1:])), "invalid C3 bounds")
    data = {k: pixels(s, k + "_rgba16f") for k in ("export", "water", "control")}
    ranges = s["splits"]
    eligible = {i for i, p in enumerate(data["export"]) if ranges[2] <= p[3] < ranges[3]}
    require(eligible, f"{path}: mirror export has no written C3-only receiver")
    return s, data, eligible, physical(path.parent, s)


def same_inputs(a, b, primary=False):
    keys = ["water_world", "control_world", "plane_y", "sun_rays", "splits", "mirror_optics", "edge", "wave_seconds"]
    require(all(a[k] == b[k] for k in keys) and a["origins"][0] == b["origins"][0], "mirror optics/pose/sun changed")
    if primary:
        require(a["main"] == b["main"] and a["origins"] == b["origins"], "receiver pose, jitter or ROI changed")


def differences(left, right, indices, exposure):
    require(math.isfinite(exposure) and exposure > 0, "invalid exposure")
    d = [max(abs(l - r) for l, r in zip(left[i][:3], right[i][:3])) / exposure for i in indices]
    return {"pixels":len(d), "changed_pixels":sum(x > 0 for x in d),
            "median_max_channel_scene_linear":statistics.median(d), "max_channel_scene_linear":max(d)}


def compare(independent, shared, control):
    a, av, ai, ap = read(independent, False)
    b, bv, bi, bp = read(shared, True)
    same_inputs(a, b)
    stable = sorted(i for i in ai & bi if av["export"][i][3] == bv["export"][i][3])
    require(stable, "no matching C3 donor depth at the same mirror pixel")
    result = {"independent_submission":ap, "shared_submission":bp,
              "c3_pixels_independent":len(ai), "c3_pixels_shared":len(bi),
              "matched_export":differences(av["export"], bv["export"], stable, b["mirror_optics"]["exposure"])}
    if a["main"] == b["main"] and a["origins"] == b["origins"]:
        result["composited_water"] = differences(av["water"], bv["water"], range(len(av["water"])), b["main"]["exposure"])
    if control:
        n, nv, _, np = read(control, True, True)
        same_inputs(b, n, primary=True)
        result["control_submission"] = np
        for k in ("export", "control"):
            require(bv[k] == nv[k], "matched material-control arms changed " + k)
        water = differences(bv["water"], nv["water"], range(len(bv["water"])), b["main"]["exposure"])
        require(water["changed_pixels"] > 0, "no positive composited effect from planar sampling")
        result["material_toggle_water"] = water
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("independent", type=Path)
    parser.add_argument("shared", type=Path)
    parser.add_argument("--material-control", type=Path)
    args = parser.parse_args()
    print(json.dumps(compare(args.independent, args.shared, args.material_control), indent=2))
