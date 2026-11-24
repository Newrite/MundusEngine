"""Check the archived keyed physical stock C/R replay and actual GPU ownership."""
import csv
import json
from pathlib import Path
import sys

import numpy as np


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def checked(root):
    record = read(Path(__file__).with_name("west-oak.json"))
    expected = {(tuple(g["cell"]), g["shard"], g["ordered_pose_hash"]): g["instances"]
                for g in record["groups"]}
    directory = root / "depth"
    names = ["main", "main_c3_covered_stock", "main_c3_residual_stock"]
    a, c, r = [read(directory / (name + ".json")) for name in names]
    # Match every physical attachment/layout field between the three scopes.
    if any({k:v for k,v in tag.items() if k != "partition"} != a for tag in (c,r)):
        raise ValueError("Stock depth scopes have different physical owners")
    if a["size"] != [2048,2048] or a["cascade"] != 3 or a["baked"] or not a["restored_stock_control"]:
        raise ValueError("Expected primary physical stock C3")
    cp, rp = c["partition"], r["partition"]
    if (cp["kind"],rp["kind"],cp["role"],rp["role"]) != ("covered","residual","main","main") or cp["raw_accesses"] or rp["raw_accesses"]:
        raise ValueError("Expected actual direct stock draws")
    if cp["direct_draws"] != cp["issued_draws"] or rp["direct_draws"] != rp["issued_draws"] or (
            cp["direct_draws"] + rp["direct_draws"] != cp["stock_phase_items"] or
            cp["stock_phase_items"] != rp["stock_phase_items"]):
        raise ValueError("Partition does not cover the complete stock phase")
    seen = {}
    for row in cp["source_poses_draws"]:
        writer = row["writer"]
        key = (tuple(writer["page"]), writer["shard"], writer["ordered_pose_hash"])
        n = row["instances"][1] - row["instances"][0]
        if key in seen or row["indices"][1]-row["indices"][0] != record["indices_per_instance"]:
            raise ValueError("Duplicate writer or wrong effective geometry")
        seen[key] = n
    if expected != seen or len(seen) != cp["direct_draws"]:
        raise ValueError("Archive replay did not issue every nominated oak group at L1")
    planes = [np.fromfile(directory / (name + ".d32"), dtype="<u4") for name in names]
    if any(len(plane) != 2048**2 or np.any(plane > 0x3f800000) for plane in planes):
        raise ValueError("Incomplete or invalid physical D32 plane")
    stock, covered, residual = planes
    exclusive = int(np.count_nonzero(covered > residual))
    if not exclusive or not np.array_equal(stock, np.maximum(covered,residual)):
        raise ValueError(f"Physical partition did not reconstruct occupied stock with a positive winner ({exclusive})")
    with (root/"route/gpu_view_rows.csv").open(encoding="utf-8-sig",newline="") as stream:
        scopes = [row for row in csv.DictReader(stream) if row["flight_row"] == str(a["flight_row"])
                  and row["render_serial"] == str(a["app_frame"]) and row["role"] == "reflection_receiver"
                  and row["camera"] == row["eye"] and row["status"] == "confirmed_view"
                  and row["path"].endswith("/shadow_directional_light_0_cascade_3")]
    if len(scopes) != 1 or int(scopes[0]["end_tick"]) <= int(scopes[0]["begin_tick"]):
        raise ValueError("Unconfirmed stock C3 GPU submission")
    scope = scopes[0]
    return {"app":a["app_frame"], "flight":a["flight_row"], "queue":scope["queue_id"],
            "submission":scope["submission_id"], "draws":len(seen), "instances":sum(seen.values()),
            "index_references":sum(seen.values())*record["indices_per_instance"], "exclusive_texels":exclusive}


if __name__ == "__main__":
    print(json.dumps(checked(Path(sys.argv[1])), indent=2))
