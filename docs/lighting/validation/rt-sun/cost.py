"""Reduce exact submitted render frames from the two held-room arms."""
import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def stats(samples):
    values = sorted(samples)
    return {
        "n": len(values),
        "p50_ms": values[math.ceil(.50 * len(values)) - 1],
        "p95_ms": values[math.ceil(.95 * len(values)) - 1],
        "max_ms": values[-1],
    }


def interval(span, period):
    begin, end = span["begin"], span["end"]
    require(span["status"] == "ok" and isinstance(begin, int) and
            isinstance(end, int) and 0 < begin < end and math.isfinite(period) and period > 0,
            f"invalid GPU timestamps: {span}")
    return (end - begin) * period / 1e6


def measure(directory, direct):
    proof = json.loads((directory / "receiver.json").read_text())
    job = proof["certified_generation"]
    require(proof["direct_enabled"] == direct and job is not None, "bad pixel witness")
    rows = [json.loads(line) for line in (directory / "submissions.jsonl").read_text().splitlines()]
    by_serial = {row["serial"]: row for row in rows}
    require(len(by_serial) == len(rows), "duplicate extracted render update")
    for name, phase in (("held_serial", "Held"), ("stale_serial", "SourceChanged")):
        row = by_serial[proof[name]]
        require(row["phase"] == phase and row["proof_read"], f"missing matching {name} HDR copy")
        gi = proof["held_gi" if phase == "Held" else "stale_gi"]
        require(row["hdr_gi"] == gi, f"{name}: HDR copy and recorded GI state diverge")
        if phase == "Held":
            require(gi["state"] == "active" and gi["job"] == job and gi["slot"] == 0 and
                    gi["intensity"] == 0 and all(gi[k] > 0 for k in ("probe","texture","view","group","bytes")),
                    "held HDR lacks its active single muted GI binding")
        else:
            require(gi == {"state":"withdrawn"}, "fallback HDR retained a GI binding")

    eye = by_serial[proof["held_serial"]]["eye"]
    owner = by_serial[proof["held_serial"]]["owner"]
    require(owner and owner[0] == "wall" and eye is not None, "missing live room or eye")
    counters, rejected = Counter(), Counter()
    measurements, builds = defaultdict(list), []
    max_output = 0
    live_shared = None
    observed_queues = set()
    for row in sorted(rows, key=lambda r:r["serial"]):
        phase = row["phase"]
        require(row["direct_enabled"] == direct, "arm changed")
        counters[phase] += 1
        spans = row["spans"]
        max_output = max(max_output, row["private_output_bytes"])
        geo_expected = {s:row["gi_expected"][s] for s in ("rtgi_blas","rtgi_tlas")}
        encoded = row["issued"]
        active_phase = phase in {"Held","SourceChanged"}
        render_ok = row["status"] == "mapped" and row["omitted"] == 0 and "submit" in row["queue"]
        if not render_ok:
            reason=row["queue"].get("error", row["status"] if not row["omitted"] else "omitted")
            rejected[f"{phase}/{reason}"] += 1
            require(not active_phase and not any(geo_expected.values()) and not encoded,
                    f"unattributed active submission {row['serial']}: {reason}")
            continue
        queue = (row["queue"]["id"],row["queue"]["submit"])
        require(queue not in observed_queues, f"duplicate queue submit {queue}")
        observed_queues.add(queue)
        period = row["period_ns"]
        for stage, expected in geo_expected.items():
            recorded = [s for s in spans if s["label"] == stage]
            require(len(recorded) == expected, f"missing or unsolicited shared {stage}")
            for s in recorded:
                require(s["job"] == job and s["producer"] == stage, f"wrong shared source {stage}")
                measurements["cold_" + stage].append(interval(s,period))
        if row["shared_build"]:
            build = row["shared_build"]
            require(build["job"] == job and geo_expected["rtgi_tlas"] == 1, "TLAS ownership mismatch")
            builds.append(build)
        segments = [s for s in spans if s["label"] == "rt_sun_segments"]
        require(len(segments) == int(encoded is not None), "unsolicited or missing ray dispatch")
        if not direct:
            require(not encoded and not row["retained_shared"] and not row["private_output_bytes"],
                    "reference allocated direct-sun resources")
        if phase == "SourceChanged":
            require(not encoded, "direct visibility used after source withdrawal")
        if not encoded and not active_phase:
            continue
        main = [s for s in spans if s["label"] == "camera_schedule" and s["role"] == "main_eye"
                and s["camera"] == eye and s["producer"] == "camera_schedule"]
        require(len(main) == 1, "missing unique main camera queue envelope")
        camera_ms = interval(main[0],period)
        if encoded:
            require(direct and encoded[0] == job == row["current_job"] and row["eye"] == eye and
                    row["owner"] == owner and encoded[1:] == [128, [96,16]], "wrong ray workload or owner")
            seg=segments[0]
            segment_ms=interval(seg,period)
            require(seg["job"] == job and seg["producer"] == seg["label"] and seg["camera"] == eye and
                    seg["role"] == "main_eye" and
                    main[0]["begin"] <= seg["begin"] < seg["end"] <= main[0]["end"],
                    "ray interval is outside the producing main eye or job")
            retained=row["retained_shared"]
            require(retained and retained["job"] == job and retained["tlas_handles"] == 1,
                    "ray source allocation missing")
            live_shared=retained
            if phase == "Shadowed":
                measurements["cold_segment"].append(segment_ms)
        if phase == "SourceChanged":
            if row["serial"] == proof["stale_serial"]:
                require(row["retained_shared"] is None and row["current_job"] != job,
                        "source still retained in witnessed fallback frame")
            if not row["proof_read"]:
                measurements["withdrawn_camera"].append(camera_ms)
                if direct:
                    clear=[s for s in spans if s["label"] == "rt_sun_invalidate"]
                    require(len(clear)==1, "withdrawn root still needs result reset")
                    measurements["withdrawn_reset"].append(interval(clear[0],period))
        if phase == "Held":
            require(row["settled"] and row["current_job"] == job and row["eye"] == eye and
                    row["owner"] == owner and bool(encoded) == direct and row["gi_update_seen"],
                    "held owner is not the confirmed workload")
            if row["proof_read"]:
                counters["held_hdr_readback"] += 1
                continue
            measurements["held_camera"].append(camera_ms)
            if direct:
                measurements["held_segment"].append(segment_ms)
                clear=[s for s in spans if s["label"] == "rt_sun_invalidate"]
                require(len(clear)==1, "missing direct result reset")
                measurements["held_reset"].append(interval(clear[0],period))
    require(len(builds) == 1 and measurements["cold_rtgi_blas"] and measurements["cold_rtgi_tlas"],
            "missing unique cold shared build or measured AS work")
    require(measurements["withdrawn_camera"] and measurements["held_camera"], "missing held or withdrawn observations")
    if direct:
        require(live_shared and all(live_shared[k] == builds[0][k] for k in
                ("handles","surface_bytes","normal_bytes","unknown_bytes")), "retained shared metadata diverged")
        require(max_output == 6176 and measurements["held_segment"] and measurements["cold_segment"], "missing private output or rays")
    return {"phases":counters,"rejected":rejected,"measurements":{k:stats(v) for k,v in measurements.items() if v},
            "shared_build":builds[0],"retained_shared":live_shared,"private_output_bytes":max_output,
            "private_uniform_bytes_per_dispatch":128 if direct else 0,
            "held_gi":proof["held_gi"],"held_hdr":proof["shadowed_and_clear_hdr"],
            "withdrawn_hdr":proof["fallback_hdr"],"source":owner,"proof_serials":[proof["held_serial"],proof["stale_serial"]]}


def compare_hdr(ref, direct):
    held_ref, held_direct = ref["held_hdr"], direct["held_hdr"]
    fallback_ref, fallback_direct = ref["withdrawn_hdr"], direct["withdrawn_hdr"]
    for pair in (held_ref, held_direct, fallback_ref, fallback_direct):
        require(len(pair) == 2 and all(math.isfinite(v) and v >= 0 for v in pair), "invalid HDR witness")
    require(ref["held_gi"]["bytes"] == direct["held_gi"]["bytes"], "different held GI volume sizes")

    def same_fp16(a, b):
        # Allow two representable Rgba16Float steps at the larger magnitude.
        value = max(a, b)
        ulp = 2.0 ** max(-24, math.frexp(value)[1] - 11) if value else 2.0 ** -24
        return abs(a - b) <= 2 * ulp

    require(held_ref[1] > 0 and same_fp16(held_ref[1],held_direct[1]),
            "clear control differs across the two held GI states")
    require(held_ref[0] - held_direct[0] > .15 * held_ref[1],
            "certified blocker did not reduce held HDR relative to the GI reference")
    require(all(b > 0 and same_fp16(a,b) for a,b in zip(fallback_direct,fallback_ref)),
            "withdrawn HDR differs from the matched raster fallback")
    return {"held_blocker_delta":held_ref[0]-held_direct[0],
            "held_control_delta":held_direct[1]-held_ref[1],
            "withdrawn_deltas":[a-b for a,b in zip(fallback_direct,fallback_ref)]}


def run(root):
    direct_config=json.loads((root / "config.json").read_text(encoding="utf-8-sig"))
    require(direct_config["ray_irradiance"].pop("direct_sun",None) is not None, "missing direct config")
    require(direct_config==json.loads((root / "reference.json").read_text(encoding="utf-8-sig")),
            "paired configurations differ outside direct_sun")
    result={name:measure(root / name,direct) for name,direct in (("reference",False),("direct",True))}
    ref, direct = result["reference"], result["direct"]
    def work(arm):
        return {k:v for k,v in arm["shared_build"].items() if k not in ("handles","job")}
    require(work(ref) == work(direct) and ref["source"] == direct["source"],
            "source build or room changed between arms")
    result["paired_hdr"] = compare_hdr(ref,direct)
    result["main_camera_p95_delta_ms"] = (
        direct["measurements"]["held_camera"]["p95_ms"] - ref["measurements"]["held_camera"]["p95_ms"])
    (root / "cost.json").write_text(json.dumps(result,indent=2)+"\n")
    print(json.dumps(result,indent=2))


if __name__ == "__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    run(parser.parse_args().root)
