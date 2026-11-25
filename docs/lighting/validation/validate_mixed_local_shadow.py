"""Compare physically submitted mixed local shadow work on matched native runs."""

import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
from statistics import median

from validate_local_shadow_motion import validate
from validate_local_spot_fixture import log_lines, require


PHASES = {"point": 4, "spot": 0}
HOLDS = ("cold", "warm-clear", "warm-block", "warm-return")
PROJECTION = ("world_from_view", "clip_from_view", "viewport")


def load(path):
    return json.loads(path.read_bytes())


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def option(manifest, name):
    options = manifest["options"]
    require(options.count(name) == 1, f"native manifest needs one {name}")
    return Path(options[options.index(name) + 1]).resolve()


def shared_options(manifest):
    options = manifest["options"].copy()
    for name in ("--config", "--local-shadow-motion-route", "--hlod-cache", "--editor"):
        if name in options:
            options[options.index(name) + 1] = None
    return options


def matched_launch(root, off, on, mode):
    manifests = [load(arm / "receipt.json") for arm in (off, on)]
    a, b = manifests
    require(a["exit_code"] == b["exit_code"] == 0, "a native arm failed")
    require(a.get("binary_sha256") and a.get("revision") and shared_options(a) == shared_options(b)
            and all(a.get(key) == b.get(key) for key in (
                "binary_sha256", "revision", "tracing", "readiness_script", "fragment_samples", "forest_order",
            )), "native arms used different builds or profiling settings")
    for arm, manifest, name in zip((off, on), manifests, ("off", "on")):
        config = root / f"viewer-{name}.json"
        require(option(manifest, "--config") == config
                and manifest["config_sha256"].lower() == digest(config), f"{name}: wrong viewer config")
        require(option(manifest, "--local-shadow-motion-fixture") == root / "motion.json"
                and option(manifest, "--local-shadow-motion-route") == arm / "route",
                f"{name}: unrelated motion fixture or receipt")
        if mode == "game":
            require(option(manifest, "--pack") == root / "pack"
                    and manifest["pack_catalog_sha256"].lower() == digest(root / "pack/active.idx"),
                    f"{name}: unrelated packed content")
        else:
            require(option(manifest, "--loose") == root / "authoring"
                    and option(manifest, "--editor").parent == arm,
                    f"{name}: unrelated loose content or editor layer")
    baseline, mixed = (load(root / f"viewer-{name}.json") for name in ("off", "on"))
    policy = mixed.get("exterior_shadows", {}).pop("mixed_local_seed", None)
    if mixed.get("exterior_shadows") == {} and "exterior_shadows" not in baseline:
        mixed.pop("exterior_shadows")
    require(policy and baseline == mixed and "mixed_local_seed" not in baseline.get("exterior_shadows", {}),
            "viewer arms must differ only by enabling the mixed cache")
    return a["binary_sha256"], policy


def phases(submission):
    return {(phase["kind"], phase["face"]): phase for phase in submission["prepared"]}


def duration_us(submission, spans, pass_name):
    spans = [span for span in spans if span["pass"] == pass_name]
    require(len(spans) == 1 and spans[0]["end_tick"] > spans[0]["begin_tick"] > 0,
            f"missing or duplicate physical GPU interval for {pass_name}")
    span = spans[0]
    return (span["end_tick"] - span["begin_tick"]) * submission["timestamp_period_ns"] / 1_000


def verify_seed(frame, phase, seeds):
    mixed = phase["mixed"]
    depth = phase["depth"]
    address = mixed["seed_texture"]
    producer = mixed["producer_frame"]
    width, height = phase["viewport"][2:4]
    require(mixed["frame"] == frame and (mixed["texture"], mixed["layer"]) == (depth["texture"], depth["layer"])
            and depth["action"] == "raster" and address > 0 and address != depth["texture"]
            and mixed["seed_bytes"] == width * height * 4 and mixed["static_triangles"] > 0 and mixed["groups"] > 0,
            "mixed cache does not identify its exact destination and immutable D32 source")
    require(isinstance(mixed["built"], bool) and 0 <= producer <= frame
            and (producer == frame) == mixed["built"], "mixed seed claims an invalid producer frame")
    full = [0, 0, width, height]
    restored = mixed.get("restored_rect", full)
    for rect in (restored, mixed.get("residual_rect")):
        if rect is not None:
            x, y, w, h = rect
            require(all(type(component) is int for component in rect)
                    and min(x, y) >= 0 and min(w, h) > 0
                    and x + w <= width and y + h <= height,
                    "mixed rectangle is outside the physical attachment")
    require(not mixed["built"] or restored == full, "cold seed did not initialize the full attachment")
    key = address, producer
    signature = tuple(phase[k] for k in ("kind", "face", "light", "view", *PROJECTION)) + (
        mixed["texture"], mixed["layer"], mixed["groups"], mixed["static_triangles"],
    )
    require(seeds.setdefault(key, signature) == signature, "a seed producer was reused after its physical projection changed")
    return key


def compare_hold(off_sub, on_sub, kind, hold):
    name = f"mixed-{kind}-{hold}"
    key = kind, PHASES[kind]
    off, on = phases(off_sub)[key], phases(on_sub)[key]
    mixed = on.get("mixed")
    cold = hold == "cold"
    require(mixed is not None and mixed["built"] == cold and off["depth"]["action"] == "raster"
            and off["queued"][2] and on["queued"][2], f"{name}: missing current mixed receiver or moving caster")
    counts = off["direct_static"]
    off_stock = off.get("stock_commands")
    require(off_stock is not None, f"{name}: OFF has no issued stock draw census")
    off_residual = off_stock["draws"] - counts["draws"]
    require(counts["draws"] == mixed["groups"] > 0 and counts["triangles"] == mixed["static_triangles"] > 0,
            f"{name}: certified static caster load differs from the actual stock draw load")
    require(off_residual == mixed["residual_draws"] > 0 and mixed["residual_items"] > 0,
            f"{name}: issued residual draw count changed or lost the moving caster")
    expected = counts if cold else dict(draws=0, triangles=0)
    require(on["direct_static"] == expected, f"{name}: warm reuse still submits static work or cold build omitted it")
    stock_us = duration_us(off_sub, off_sub["submitted"], off["pass"])
    compose_us = duration_us(on_sub, on_sub["submitted"], on["pass"])
    build_pass = on["pass"] + "_mixed_static_build"
    intervals = on_sub["mixed_build_spans"]
    build_us = duration_us(on_sub, intervals, build_pass) if cold else 0
    require(cold or not any(s["pass"] == build_pass for s in intervals), f"{name}: warm reuse timed another build")
    width, height = on["viewport"][2:4]
    restored = mixed.get("restored_rect", [0, 0, width, height])
    return dict(hold=hold, viewport=[width, height], static_draws_off=counts["draws"],
                static_triangles_off=counts["triangles"], static_draws_on=on["direct_static"]["draws"],
                static_triangles_on=on["direct_static"]["triangles"], residual_draws=off_residual,
                residual_items_on=mixed["residual_items"], seed_bytes=mixed["seed_bytes"],
                seed=[mixed["seed_texture"], mixed["producer_frame"]],
                restored_rect=restored, restored_texels=restored[2] * restored[3],
                residual_rect=mixed.get("residual_rect"),
                residual_bounds_cpu_ns=mixed.get("residual_bounds_cpu_ns"),
                stock_us=stock_us, restore_and_residual_us=compose_us, static_build_us=build_us,
                total_on_us=compose_us + build_us,
                static_triangles_per_megapixel=counts["triangles"] * 1024 ** 2 / (width * height))


def verify(fixture, workload, off_receipt, off_log, on_receipt, on_log, mode):
    off_optics = validate(fixture, off_receipt, off_log, mode)
    on_optics = validate(fixture, on_receipt, on_log, mode)
    stages = ({stage["stage"]: stage for stage in arm["completed_stages"]} for arm in (off_receipt, on_receipt))
    off, on = stages
    seeds, frame_bytes = {}, {}
    maximum_rgb_delta = 0.0
    for name in off:
        off_sub, on_sub = (arm[name]["submission"] for arm in (off, on))
        off_phases, on_phases = phases(off_sub), phases(on_sub)
        require(off_phases.keys() == on_phases.keys() and not off_sub["mixed_build_spans"],
                f"{name}: mismatched physical phase set or cache active in OFF")
        seed_bytes = {}
        for key, a in off_phases.items():
            b = on_phases[key]
            require(a.get("mixed") is None and all(a[field] == b[field] for field in (*PROJECTION, "queued")),
                    f"{name}: cache arms disagree on receiver projection or caster membership")
            if b.get("mixed") is not None:
                address, _ = verify_seed(on_sub["frame"], b, seeds)
                seed_bytes[address] = b["mixed"]["seed_bytes"]
        frame_bytes[on_sub["frame"]] = sum(seed_bytes.values())
        for a, b in zip(off_optics["scene_linear_rgb"][name], on_optics["scene_linear_rgb"][name]):
            difference = max(abs(x - y) for x, y in zip(a, b))
            # The scene-linear attachment uses f16. Allow a small rounding difference at the fixed exposure.
            require(difference <= 0.00075, f"{name}: cache changes the submitted receiver or control HDR by {difference}")
            maximum_rgb_delta = max(maximum_rgb_delta, difference)

    crossover = {}
    for kind, channel in (("point", 0), ("spot", 1)):
        names = [f"mixed-{kind}-{hold}" for hold in HOLDS]
        rows = [compare_hold(off[name]["submission"], on[name]["submission"], kind, hold)
                for name, hold in zip(names, HOLDS)]
        require(all(row["seed"] == rows[0]["seed"] for row in rows),
                f"{kind}: receiver phases did not reuse the exact cold seed through mover motion")
        for optics in (off_optics, on_optics):
            samples = [[role[channel] for role in optics["direct_light_signal"][name]] for name in names]
            cold, clear, blocked, returned = (row[0] for row in samples)
            require(clear > 1e-4 and blocked < clear * 0.45
                    and math.isclose(cold, clear, rel_tol=0.06, abs_tol=1e-4)
                    and math.isclose(returned, clear, rel_tol=0.06, abs_tol=1e-4)
                    and all(math.isclose(row[1], samples[0][1], rel_tol=0.05, abs_tol=1e-4) for row in samples),
                    f"{kind}: residual shadow did not follow the moving caster or changed the fixed control")
        saved = median(row["stock_us"] - row["total_on_us"] for row in rows[1:])
        cold_extra = rows[0]["total_on_us"] - rows[0]["stock_us"]
        crossover[kind] = dict(samples=rows, median_warm_savings_us=saved, cold_extra_us=cold_extra,
                               break_even_additional_warm_frames=math.ceil(max(0, cold_extra) / saved) if saved > 0 else None)
    return dict(mode=mode, workload=workload, matched_optical_holds=len(off), maximum_scene_linear_rgb_delta=maximum_rgb_delta,
                peak_observed_seed_bytes=max(frame_bytes.values()), crossover=crossover)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("off", type=Path, help="OFF run directory with native manifest, log and route")
    parser.add_argument("on", type=Path, help="ON run directory with native manifest, log and route")
    parser.add_argument("mode", choices=("game", "editor"))
    args = parser.parse_args()
    root, off, on = (path.resolve() for path in (args.fixture, args.off, args.on))
    binary, policy = matched_launch(root, off, on, args.mode)
    report = verify(load(root / "motion.json"), load(root / "mixed-workload.json"),
                    load(off / "route/local-shadow-motion.json"), log_lines(off / "native.log"),
                    load(on / "route/local-shadow-motion.json"), log_lines(on / "native.log"), args.mode)
    print(json.dumps(dict(binary_sha256=binary, mixed_policy=policy, **report), indent=2))
