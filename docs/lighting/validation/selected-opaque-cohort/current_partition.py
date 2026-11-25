"""Join stock/cohort/residual and composed/seed held captures from one current binary."""
import argparse
import json
import re
from pathlib import Path

import numpy as np
from verify import baseline, module, read, same

# Four observed word mismatches on 09eb7372, in physical D32 storage coordinates.
HYPOTHESIS = ((514, 744), (514, 748), (520, 749), (502, 753))
SIZE = 2048


def decomposition(stock, composed, cohort, residual, seed):
    return {
        "exclusive_stock_texels": int(np.count_nonzero(cohort > residual)),
        "cohort_occupied": int(np.count_nonzero(cohort)),
        "stock_max_mismatches": int(np.count_nonzero(stock != np.maximum(cohort, residual))),
        "composed_max_mismatches": int(np.count_nonzero(composed != np.maximum(seed, residual))),
        "seed_vs_cohort_changed": int(np.count_nonzero(seed != cohort)),
        "composed_vs_stock_changed": int(np.count_nonzero(composed != stock)),
        "composed_vs_stock_occupancy_changed": int(np.count_nonzero((composed == 0) != (stock == 0))),
    }


def reduce(recovery, root):
    reference = read(Path(__file__).with_name("west-oak.json"))
    source = baseline(root, ["A", "B"], [(False, True, False), (True, False, False)])
    metrics = module(recovery / "selected-c3-opaque-29-6-proof/compare.py")
    captures = {name: metrics.capture(root / name, name == "B") for name in ("A", "B")}
    a, b = (captures[name][0] for name in ("A", "B"))
    same(a["clip"] == b["clip"] and a["pose"] == b["pose"], "Held primary lattice or pose differs")
    expected = {g["stock_key"]: (g["ordered_pose_hash"], g["instances"]) for g in reference["groups"]}
    same(len(expected) == len(reference["groups"]), "Repeated reference stock key")
    removed = [dict(entry) for entry in (captures["A"][2] - captures["B"][2]).elements()]
    same(not captures["B"][2] - captures["A"][2] and len(removed) == len(expected)
         and all(r["kind"] == "rigid" and not r["mask"] and r["key"] in expected
                 and r["instances"] == expected[r["key"]][1] for r in removed)
         and {r["key"] for r in removed} == expected.keys(), "Different physically removed stock roster")
    same(a["physical_direct_draws"] - b["physical_direct_draws"] == len(expected), "Unexpected stock command delta")
    effective = {r["effective"] for r in removed}
    same(len(effective) == 1, "Mixed effective physical geometry")
    meshes = (row for filename in ("meshes.csv", "mesh-draw-lods.csv")
              for row in metrics.optics.rows(root / "A/route" / filename))
    same({(r["mesh"], int(r["lod"])) for r in meshes if r["mesh_handle"] in effective}
         == {(reference["mesh"], reference["effective_level"])}, "Different stock mesh or tier")
    planes = {"stock": captures["A"][1], "composed": captures["B"][1]}
    locks, scopes = {}, {}
    for name, which in (("A", ("cohort", "residual")), ("B", ("seed",))):
        directory = root / name
        same(read(directory / "cohort-record.json") == reference, "Run selected a different cohort")
        lock, _, _, views = captures[name]
        locks[name] = lock
        log = (directory / "viewer.stderr.log").read_text(encoding="utf-8-sig")
        target, = re.findall(r"c3_depth_probe_issue frame=\d+ owner=\S+ sun=\S+ view=(\S+) ", log)
        for arm in which:
            m = read(directory / (arm + ".json"))
            same(m["arm"] == arm and m["frame"] == lock["app_frame"] and m["view"] == target and m["size"] == [SIZE, SIZE],
                 "Replay frame, size or type differs")
            clip = np.array(json.loads(lock["clip"]), dtype="<f4").view("<u4").tolist()
            same(m["clip_bits"] == clip, "Replay projection differs from native layer")
            same({k: (v["pose"], v["instances"]) for k, v in m["members"].items()} == expected,
                 "Replay writer identities differ")
            direct = {"cohort": len(expected), "residual": b["physical_direct_draws"], "seed": 1}[arm]
            same(m["direct"] == direct and m["raw"] == 0, "Replay physical command count differs")
            if arm == "seed":
                same(bool(m["generation"]) and not m["draws"] and m["visited_phase_items"] == 0,
                     "Missing committed seed generation")
            else:
                same(m["generation"] is None and m["visited_phase_items"] == a["physical_direct_draws"]
                     and m["draws"].keys() == expected.keys(), "Incomplete stock traversal")
                for key, draw in m["draws"].items():
                    current = m["members"][key]
                    same(draw["effective"] in effective and draw["pose"] == expected[key][0]
                         and (current["main"], current["render"]) == (draw["main"], draw["render"])
                         and draw["instances"][1] - draw["instances"][0] == expected[key][1]
                         and draw["indices"][1] - draw["indices"][0] == reference["indices_per_instance"],
                         "Prepared stock index/instance identity differs")
            match, = [r for r in views if r["flight_row"] == r["render_serial"] == str(m["frame"])
                      and r["role"] == "reflection_receiver" and r["camera"] == r["eye"] == lock["camera"]
                      and r["status"] == "confirmed_view" and r["path"].split("/")[-1] == m["timing_path"]
                      and (r["queue_id"], r["submission_id"]) == (lock["queue"], lock["submission"])
                      and int(r["end_tick"]) > int(r["begin_tick"])]
            scopes[arm] = match
            planes[arm] = np.fromfile(directory / (arm + ".d32"), dtype="<u4")
    same(all(len(p) == SIZE**2 and not np.any(p > 0x3f800000) for p in planes.values()), "Invalid D32 plane")
    counts = decomposition(**planes)
    mismatch = np.flatnonzero(planes["composed"] != planes["stock"])
    hypothesis = {y * SIZE + x for x, y in HYPOTHESIS}
    current = set(map(int, mismatch))
    pixels = []
    for x, y in HYPOTHESIS:
        offset = y * SIZE + x
        pixels.append(dict(x=x, y=y,
                           words={k: f"0x{int(v[offset]):08x}" for k, v in planes.items()},
                           depth={k: float(v.view("<f4")[offset]) for k, v in planes.items()},
                           stock_cohort_exclusive=bool(planes["cohort"][offset] > planes["residual"][offset]),
                           seed_wins=bool(planes["seed"][offset] > planes["residual"][offset])))
    return dict(source=source, captures=locks, submissions=scopes, counts=counts,
                stock_partition_exact_positive=counts["stock_max_mismatches"] == 0 and counts["exclusive_stock_texels"] > 0,
                composed_seed_and_residual_exact=counts["composed_max_mismatches"] == 0,
                strict_composed_equals_stock=not current, repeated_09eb_coordinates=current == hypothesis,
                changed_outside_hypothesis=len(current - hypothesis), hypothesis_pixels=pixels)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recovery", type=Path)
    parser.add_argument("runs", type=Path, help="directory containing current capture.py arms A and B")
    args = parser.parse_args()
    result = reduce(args.recovery, args.runs)
    print(json.dumps(result, indent=2))
    if not (result["stock_partition_exact_positive"] and result["composed_seed_and_residual_exact"]):
        raise SystemExit("Physical cohort/seed decomposition unproven")
