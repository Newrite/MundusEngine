"""Prepare and reduce matched native AO and contact-shadow GPU timings."""

import argparse
from collections import Counter, defaultdict
from copy import deepcopy
import hashlib
import json
import math
from pathlib import Path
import re
import runpy
import sys


ARMS = {"off": (False, False), "half": (True, False), "contact": (False, True), "both": (True, True)}
BLOCKS = (("off", "off", "half", "contact", "both", "both"),
          ("both", "both", "contact", "half", "off", "off"))
MIN_ROWS = 80
BUDGETS = {"ao": 0.45, "contact": 0.15}
PREP = ("forward_prepass", "deferred_prepass")
SHADING = ("forward_opaque", "deferred_lighting", "transparent")
LABELS = {
    ("encoder", "render/ssao"): "ssao",
    ("encoder", "render/ssao/ssao_depth_preprocess"): "ao_depth",
    ("encoder", "render/ssao/ssao_evaluate"): "ao_evaluate",
    ("encoder", "render/ssao/ssao_reconstruct_half"): "ao_reconstruct",
    ("encoder", "render/ssao/ssao_spatial_denoise"): "ao_full_denoise",
    ("render", "render/early prepass"): "forward_prepass",
    ("render", "render/early deferred prepass"): "deferred_prepass",
    ("render", "render/main_opaque_pass_3d"): "forward_opaque",
    ("render", "render/deferred_lighting"): "deferred_lighting",
    ("render", "render/main_transparent_pass_3d"): "transparent",
    ("encoder", "render/dlss_super_resolution"): "dlaa",
    ("render", "render/per_view_shadow_pass/shadow_directional_light_0_cascade_3"): "c3_control",
}
AO_LABELS = {"ssao", "ao_depth", "ao_evaluate", "ao_reconstruct"}


def read(path):
    return json.loads(Path(path).read_bytes())


def sha(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def save(path, value):
    Path(path).write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def resource(path):
    return {"path": str(path.resolve()), "sha256": sha(path)}


def verify_pin(pin):
    path = Path(pin["path"])
    require(sha(path) == pin["sha256"], f"Input pin mismatch: {path}")
    return path


def schedule():
    return [{"id": f"b{block}-{ordinal}-{arm}", "arm": arm, "block": block}
            for block, arms in enumerate(BLOCKS, 1) for ordinal, arm in enumerate(arms, 1)]


def configs(base):
    for arm, (ao, contact) in ARMS.items():
        settings = deepcopy(base)
        lighting = settings.setdefault("lighting", {})
        lighting.setdefault("ambient_occlusion", {}).update(enabled=ao, quality="low", resolution="half")
        lighting.setdefault("contact_shadows", {})["enabled"] = contact
        yield arm, settings


def prepare(out, base_path, fixed_path):
    base = read(base_path)
    require(base["dlaa"] is True and base["window"]["resolution"] == [3440, 1440], "Expected native DLAA base")
    require(base.get("static_mesh_batch_deferred") is True, "Expected deferred scenery and forward terrain")
    root = fixed_path.resolve().parents[2]
    helpers = {"native_proof": root / "lighting/integration-base/c3/native_proof.py",
               "native_timing": root / "lighting/integration-base/c3/native_timing.py",
               "standing": root / "rtgi-120/standing-camera-presets/compare.py",
               "submission": root / "rtgi-120/gpu-pass-row-reducer/reduce.py"}
    tools = Path(__file__).resolve().parent
    inputs = {"base": resource(base_path), "fixed": resource(fixed_path),
              "helpers": {name: resource(path) for name, path in helpers.items()},
              "tools": {name: sha(tools / name) for name in (Path(__file__).name, "run_ao_contact_budget.ps1")},
              "budget_ms": BUDGETS, "min_rows_per_run": MIN_ROWS, "series": schedule()}
    out.mkdir(parents=True, exist_ok=False)
    for arm, settings in configs(base):
        save(out / f"{arm}.json", settings)
    inputs["config_sha256"] = {arm: sha(out / f"{arm}.json") for arm in ARMS}
    save(out / "inputs.json", inputs)


def verify_effective(log, run, arm):
    ao, contact = ARMS[arm]
    lines = [line for line in log.splitlines() if "main view lighting settings" in line]
    require(len(lines) == 1, f"Expected one effective-settings receipt: {run}")
    line = lines[0]
    ao_pattern = r"ambient_occlusion: Vbao\([^)]*quality: Low, resolution: Half," if ao else r"ambient_occlusion: Disabled\b"
    contact_pattern = r"contact_shadows: (?:Enabled|Some)\(" if contact else r"contact_shadows: (?:Disabled|None)\b"
    require(re.search(ao_pattern, line) and re.search(contact_pattern, line), f"Wrong effective settings: {run}")


def unique(rows, label):
    result = {}
    for row in rows:
        index = int(row["flight_row"])
        require(index > 0 and index not in result, f"Invalid {label} row: {index}")
        result[index] = row
    return result


def summarize(run, arm, metadata, log, standing, join, sampled_focus):
    ao = ARMS[arm][0]
    route = run / "route"
    read_rows = standing["read"]
    flight = read_rows(route / "flight.csv")
    position, (hold,) = standing["hold_windows"](route, flight, "valley-still")
    require(position == (10016., 250., 5152.), f"Wrong hold pose: {run}")
    focused, focus = sampled_focus(run, metadata, log, read_rows)
    graph = unique(read_rows(route / "gpu_frame_timing.csv"), "GPU graph")
    raw = read_rows(route / "gpu_pass_rows.csv")
    frames = unique((row for row in raw if row["record"] == "frame"), "submission")
    spans = defaultdict(list)
    for row in raw:
        if row["record"] == "span":
            spans[int(row["flight_row"])].append(row)
    identities = {(frame["queue_id"], frame["submission_id"]) for frame in frames.values()
                  if frame["submission_status"] == "confirmed"}
    require(len(identities) == sum(frame["submission_status"] == "confirmed" for frame in frames.values()),
            f"Duplicate submission identities: {run}")
    expected = set(PREP + SHADING + ("dlaa", "c3_control")) | (AO_LABELS if ao else set())
    forbidden = {"ao_full_denoise"} if ao else AO_LABELS | {"ao_full_denoise"}
    samples, invalid, seen = defaultdict(list), Counter(), Counter()
    foreground = 0
    for index in range(hold["first_row"], hold["last_row"] + 1):
        row = flight[index - 1]
        elapsed = float(row["elapsed_ms"])
        if not hold["steady_start_ms"] <= elapsed <= hold["end_ms"] or not focused(elapsed):
            continue
        foreground += 1
        require(row["room_ready"] == "true" and row["guard"] == "stationary"
                and int(row["required"]) == int(row["confirmed"]) > 0, f"Unsettled hold: {run} row {index}")
        frame = frames.get(index)
        graph_status, bounds, period = join["graph_clock"](graph.get(index))
        if not frame or frame["submission_status"] != "confirmed" or graph_status != "ok":
            invalid[f"missing_submission_or_graph_{graph_status}"] += 1
            continue
        items = spans[index]
        if (frame["status"] not in ("mapped", "partial_timestamps") or int(frame["omitted_spans"]) != 0
                or len(items) != int(frame["span_count"]) or len({item["ordinal"] for item in items}) != len(items)):
            invalid["incomplete_recorder"] += 1
            continue
        found, rejected = defaultdict(list), set()
        for span in items:
            label = LABELS.get((span["kind"], span["path"]))
            if label is None:
                continue
            seen[label] += 1
            status = join["classify"](span, frame, bounds, period)
            if span["submission_status"] == "confirmed" and any(
                    span[key] != frame[key] for key in ("submission_id", "queue_id")):
                status = "span_submission_mismatch"
            if status != "ok":
                invalid[f"span_{label}_{status}"] += 1
                rejected.add(label)
            else:
                found[label].append(join["interval"](span))
        require(not forbidden.intersection(seen), f"Unexpected AO variant: {run} row {index}")
        if rejected or expected - found.keys():
            invalid["missing_required_spans"] += 1
            continue
        shading = [span for name in SHADING for span in found[name]]
        prepass = [span for name in PREP for span in found[name]]
        effects = shading + prepass + found.get("ssao", [])
        post_shading = [(max(end for _, end in shading), bounds[1])]
        found.update(shading=shading, prepasses=prepass, ao_prepare=prepass + found.get("ssao", []),
                     effects_union=effects, effects_and_post_union=effects + post_shading,
                     graph=[bounds], after_last_shading=post_shading)
        for label, intervals in found.items():
            samples[label].append(join["length"](intervals) * period / 1e6)
    require(len(samples["graph"]) >= MIN_ROWS, f"Need {MIN_ROWS} joined rows for {run}: {invalid}")
    require(all(math.isfinite(value) and value >= 0 for measures in samples.values() for value in measures)
            and min(samples["dlaa"]) > 0, f"Invalid clock or missing positive DLAA control: {run}")
    return {"run": str(run), "arm": arm, "foreground_rows": foreground, "focus": focus,
            "confirmed_submissions_total": len(identities), "invalid_joins": invalid, "recorded_labels": seen,
            "metrics_ms": {name: {**standing["QUANT"](ms), "min": min(ms), "max": max(ms)}
                           for name, ms in sorted(samples.items())}}


def contrasts(runs):
    same, changes = [], []
    for index, sequence in enumerate(BLOCKS):
        block = defaultdict(list)
        for arm, run in zip(sequence, runs[index * len(sequence):(index + 1) * len(sequence)], strict=True):
            block[arm].append(run)
        for arm in ("off", "both"):
            same.append(contrast(index + 1, f"{arm}_aa", *block[arm]))
        for effect, a, b in (("ao", "off", "half"), ("ao", "contact", "both"),
                             ("contact", "off", "contact"), ("contact", "half", "both")):
            changes.extend(contrast(index + 1, effect, left, right) for left in block[a] for right in block[b])
    repeat = max(abs(pair["delta_ms"]["effects_union"]["p95"]) for pair in same)
    ao_spans = [run["metrics_ms"]["ssao"] for run in runs if "ssao" in run["metrics_ms"]]
    ao_floor = min((span["min"] for span in ao_spans), default=0.0)
    verdicts = {}
    for effect, budget in BUDGETS.items():
        delta = [pair["delta_ms"]["effects_union"]["p95"] for pair in changes if pair["type"] == effect]
        lo, hi = min(delta) - repeat, max(delta) + repeat
        floor = ao_floor if effect == "ao" else 0.0
        verdict = "pass" if floor <= lo and hi <= budget else "fail" if max(lo, floor) > budget else "unresolved"
        verdicts[effect] = {"budget_p95_ms": budget, "observed_p95_range": [min(delta), max(delta)],
                            "repeat_adjusted_range": [lo, hi], "dedicated_cost_floor_ms": floor,
                            "standing_gate": verdict}
    return {"aa_controls": same, "off_on": changes, "effects_union_p95_repeat_spread_ms": repeat, "gates": verdicts}


def contrast(block, kind, left, right):
    a, b = left["metrics_ms"], right["metrics_ms"]
    return {"block": block, "type": kind, "left": left["run"], "right": right["run"],
            "delta_ms": {name: {q: b[name][q] - a[name][q] for q in ("p50", "p95", "p99")}
                         for name in sorted(a.keys() & b.keys())}}


def verify(out, pin_path):
    inputs = read(out / "inputs.json")
    plan = schedule()
    require(inputs["series"] == plan and inputs["budget_ms"] == BUDGETS and inputs["min_rows_per_run"] == MIN_ROWS,
            "Unmatched native cost sequence or gate")
    fixed = read(verify_pin(inputs["fixed"]))
    base = read(verify_pin(inputs["base"]))
    for name, wanted in inputs["tools"].items():
        require(sha(Path(__file__).resolve().parent / name) == wanted, f"Tool pin changed: {name}")
    helpers = {name: verify_pin(pin) for name, pin in inputs["helpers"].items()}
    sys.path.insert(0, str(helpers["native_proof"].parent))
    from native_proof import verify_run
    from native_timing import sampled_focus
    standing, join = (runpy.run_path(str(helpers[name])) for name in ("standing", "submission"))
    pin = read(pin_path)
    for key in ("source", "tree"):
        require(re.fullmatch(r"[0-9a-f]{40}", pin[key]), f"Invalid release {key}")
    for artifact in ("viewer", "dll"):
        verify_pin(pin[artifact])
    require(pin["dll"]["sha256"] == fixed["dll_sha256"], "Unmatched DLAA runtime")
    for arm, expected in configs(base):
        path = out / f"{arm}.json"
        require(read(path) == expected and sha(path) == inputs["config_sha256"][arm], f"Unmatched config: {path}")
    runs = []
    for entry in plan:
        arm = entry["arm"]
        run = out / "runs" / entry["id"]
        for file, original in (("binary.json", pin_path), ("inputs.json", out / "inputs.json")):
            require(sha(run / file) == sha(original), f"Mismatch in {run / file}")
        metadata, log = verify_run(run, out / f"{arm}.json", inputs["config_sha256"][arm], pin, fixed)
        require(metadata["presentmon_exit"] is None and metadata["presentmon_sha256"] is None
                and not (run / "presentation.csv").exists(), f"Unexpected display instrumentation: {run}")
        verify_effective(log, run, arm)
        runs.append(summarize(run, arm, metadata, log, standing, join, sampled_focus))
    report = {"source": pin["source"], "tree": pin["tree"], "viewer_sha256": pin["viewer"]["sha256"],
              "binary_pin_sha256": sha(pin_path), "fixture_sha256": sha(out / "inputs.json"),
              "profile": "RTX 4070 Vulkan native 3440x1440 DLAA Coastal valley-still", "physical_display_intervals": False,
              "labels": [{"kind": kind, "path": path, "metric": name} for (kind, path), name in LABELS.items()],
              "runs": runs, "paired_attribution": contrasts(runs)}
    save(out / "report.json", report)
    gates = report["paired_attribution"]["gates"]
    print(json.dumps(gates, indent=2))
    return all(gate["standing_gate"] == "pass" for gate in gates.values())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    new = commands.add_parser("prepare")
    check = commands.add_parser("verify")
    for command in (new, check):
        command.add_argument("directory", type=Path)
    new.add_argument("--base", type=Path, required=True)
    new.add_argument("--fixed-inputs", type=Path, required=True)
    check.add_argument("--binary-pin", type=Path, required=True)
    args = parser.parse_args()
    if args.action == "prepare":
        prepare(args.directory.resolve(), args.base, args.fixed_inputs)
        return 0
    return 0 if verify(args.directory.resolve(), args.binary_pin.resolve()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
