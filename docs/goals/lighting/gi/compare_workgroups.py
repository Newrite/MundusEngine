"""Compare Lane and RayGroup captures of the same executable and authored inputs."""
import argparse
from collections import defaultdict
import hashlib
import json
import math
from pathlib import Path

import compare_editor
import compare_wall
from compare_hdr import fields
from compare_wall import ARMS, need
from wall_geometry import geometry


def read_config(directory, mode, name):
    path = directory / name
    config = json.loads(path.read_bytes())
    need(config["ray_irradiance"].pop("ray_workgroups") is (mode == "group"), f"{path}: wrong trial")
    return config


def manifest(directory):
    rows = json.loads((directory / "hashes.json").read_text(encoding="utf-8-sig"))
    result = {}
    for row in rows:
        path = Path(row["Path"])
        key = path.relative_to(directory) if path.is_relative_to(directory) else path
        if key in (Path("normal.json"), Path("muted.json")):
            actual = hashlib.sha256((directory / key).read_bytes()).hexdigest()
            need(actual == row["Hash"].lower(), f"{path}: post-capture config changed")
        else:
            need(key not in result, f"{key}: duplicate fingerprint")
            result[key] = row["Hash"].lower()
    return result


def batch_receipt(batch, group, first, prior_map, index):
    n = int(batch["probes"])
    groups = n if group else (n + 63) // 64
    need(n > 0 and int(batch["first_probe"]) == first and int(batch["groups"]) == groups
         and int(batch["batch"]) == index, "missing, overlapping or incorrectly dispatched range")
    begin, end = (int(batch[k]) for k in ("gpu_begin", "gpu_end"))
    period = float(batch["ns_per_tick"])
    elapsed = ((end - begin) % (1 << 64)) * period / 1000
    encoded, mapped = (int(batch[k]) for k in ("encoded_us", "mapped_us"))
    need(math.isfinite(elapsed) and elapsed > 0 and period > 0 and 0 <= prior_map <= encoded <= mapped
         and (index != 1 or encoded == 0), "invalid hardware or feedback timestamp")
    return dict(batch=index, first_probe=first, probes=n, groups=groups, gpu_begin=begin, gpu_end=end,
                ns_per_tick=period, gpu_us=elapsed, encoded_us=encoded, mapped_us=mapped,
                encode_to_map_us=mapped - encoded)


def trace_jobs(path, group, samples_per_probe):
    batches, jobs = defaultdict(list), {}
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "ray_irradiance batch " in line:
            row = fields(line)
            batches[row["generation"]].append(row)
        elif "ray_irradiance gpu " in line:
            job = fields(line)
            g = job["generation"]
            need(g not in jobs and job["ray_workgroups"] == str(group).lower(), f"{path}: wrong pipeline or duplicate job")
            reports = []
            first = previous = 0
            for index, row in enumerate(batches.pop(g, ()), 1):
                batch = batch_receipt(row, group, first, previous, index)
                if reports:
                    gap = (batch["gpu_begin"] - reports[-1]["gpu_end"]) % (1 << 64)
                    need(gap < (1 << 63), f"{path}: hardware intervals overlap or are out of order")
                first += batch["probes"]
                previous = batch["mapped_us"]
                reports.append(batch)
            total = sum(b["gpu_us"] for b in reports)
            need(reports and len(reports) == int(job["batches"]) and first * samples_per_probe == int(job["primary_rays"])
                 and abs(total - float(job["trace_us"])) <= .006, f"{path}: incomplete GPU timing for generation {g}")
            jobs[g] = dict(space=job["space"], gpu_budget_us=int(job["gpu_budget_us"]), trace_us=total,
                           batch_count=len(reports), peak_batch_us=max(b["gpu_us"] for b in reports),
                           over_budget_count=sum(b["gpu_us"] > float(job["gpu_budget_us"]) for b in reports),
                           trace_result_us=int(job["trace_result_us"]), batches=reports)
    need(jobs and not batches, f"{path}: absent jobs or unfinished batch series {list(batches)}")
    return jobs


def compare(root):
    expected = geometry()
    modes = ("lane", "group")
    binaries = set()
    jobs, recovery = {}, {}
    for fixture in ("wall", "cut"):
        dirs = [(root / m / fixture).resolve() for m in modes]
        manifests = [manifest(d) for d in dirs]
        need(manifests[0] == manifests[1], f"{fixture}: binary, content, or fixture fingerprint differs")
        binaries.add(tuple((path.name, value) for path, value in sorted(manifests[0].items())
                           if path.name in ("mundus-viewer.exe", "nvngx_dlss.dll")))
        for config in ("normal.json", "muted.json"):
            a, b = (read_config(d, mode, config) for d, mode in zip(dirs, modes))
            need(a == b, f"{fixture}/{config}: changes beyond dispatch layout")
        samples_per_probe = a["ray_irradiance"]["rays_per_probe"]
        paths = [Path(color) / f"{arm}.log" for color in ("white","black") for arm in ARMS] if fixture == "wall" else [Path(f"{arm}.log") for arm in ARMS]
        for m,d in zip(modes, dirs):
            if fixture == "wall":
                compare_wall.compare(d)
            else:
                report = compare_editor.compare(d, cut=True)
                recovery[m] = {k: report[k] for k in ("latency","recovery_within_budget")}
        for path in paths:
            gain = int(path.stem.startswith("b"))
            pair = []
            for m, d in zip(modes, dirs):
                log = d / path
                jobs[f"{m}/{fixture}/{path.as_posix()}"] = trace_jobs(log, m == "group", samples_per_probe)
                evidence = compare_wall.samples(log,gain,expected) if fixture == "wall" else compare_editor.read(log,gain,expected,cut=True)[0]
                pair.append(evidence)
            need(pair[0] == pair[1], f"{fixture}/{path}: job, registered lobes, material, exposure or HDR differs")
    need(len(binaries) == 1 and {p for p,_ in next(iter(binaries))} == {"mundus-viewer.exe","nvngx_dlss.dll"},
         "expected the same pinned viewer and DLAA runtime in every capture")
    return dict(optical_parity=True, binary=dict(next(iter(binaries))), recovery=recovery,
                candidate_within_latency_budget=recovery["group"]["recovery_within_budget"], trace_jobs=jobs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    try:
        report = compare(parser.parse_args().root)
    except (ValueError, OSError, KeyError, IndexError, TypeError) as exc:
        report = dict(optical_parity=False, reason=str(exc))
    print(json.dumps(report, indent=2))
    raise SystemExit(0 if report.get("candidate_within_latency_budget") else 1)
