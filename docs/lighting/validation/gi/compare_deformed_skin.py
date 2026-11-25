"""Check native deformed BLAS, pose-dependent receiver RGB, and live revocation."""

import argparse
import json
from pathlib import Path

from compare_hdr import fields, signature
from compare_skin import TRACE, display_sample, receipt
from compare_wall import geometry, need


VARIANTS = ("box-05", "pose-0", "pose-05", "motion")
ARMS = ("muted-1", "normal-1", "normal-2", "muted-2")


def one(log, item):
    matches = [(n, fields(line)) for n, line in enumerate(log) if f"ray_irradiance {item} " in line]
    need(len(matches) == 1, f"expected one {item}, got {len(matches)}")
    return matches[0]


def compare(root):
    physical = geometry()
    report = {}
    for variant in VARIANTS:
        samples, observations = [], []
        for arm in ARMS:
            path = root / f"{variant}-{arm}.log"
            posed = variant.startswith("pose")
            job, _, _ = receipt(path, "crossing", "pack", physical["primary_rays"], posed=posed)
            log = path.read_text(encoding="utf-8", errors="replace").splitlines()
            observed = {"captured_job": dict(zip(TRACE.split(), signature(job, TRACE))),
                        "generation": job["generation"]}
            if posed or variant == "motion":
                _, held = one(log, "skin_pose_proof_held")
                _, assembly = one(log, "skin_pose_geometry")
                need(held["epoch"] == assembly["epoch"] and int(assembly["faces"]) == 160
                     and int(assembly["vertex_bytes"]) == 160 * 36 and int(assembly["read_bytes"]) > 0,
                     f"{path}: wrong held pose triangle product")
                observed["pose_geometry"] = assembly
                if posed:
                    need(job["generation"] == held["generation"], f"{path}: captured a different generation than the held pose")
                else:
                    held_job, _, _ = receipt(path, "crossing", "pack", physical["primary_rays"], posed=True,
                                             gate="ray_irradiance skin_pose_proof_held ")
                    bound_at, bound = one(log, "skin_pose_raster_bound")
                    revoked_at, revoked = one(log, "skin_pose_withdraw")
                    dropped_at, dropped = one(log, "skin_pose_raster_drop")
                    moving_at, moving = one(log, "skin_pose_proof_motion")
                    identity = "eye probe atlas texture view"
                    need(held_job["generation"] == held["generation"] == bound["generation"] == revoked["generation"] == dropped["generation"] == moving["previous"]
                         and moving["generation"] == job["generation"] and bound_at < revoked_at < dropped_at < moving_at
                         and int(moving["generation"]) > int(moving["previous"])
                         and signature(bound, identity) == signature(dropped, identity)
                         and int(bound["render_frame"]) <= int(dropped["last_bound_frame"]) < int(revoked["app_frame"])
                         and revoked["app_frame"] == dropped["app_frame"] == dropped["prepared_frame"] == dropped["render_frame"]
                         and dropped["active"] == "0" and int(dropped["views"]) > 0
                         and not any("skin_pose_raster_audit_failed" in line for line in log),
                         f"{path}: prior exact atlas was not physically suppressed before conservative recovery")
                    observed["revocation"] = {"bound": bound, "old": revoked, "suppressed": dropped, "current": moving}
            else:
                _, envelope = one(log, "skin_pose_proof_envelope")
                need(job["generation"] == envelope["generation"], f"{path}: envelope capture used the wrong generation")
            observations.append(observed)
            samples.append(display_sample(root / f"{variant}-{arm}.png", physical["pixels"], physical["resolution"]))
        report[variant] = {"captures": observations}
        if variant == "motion":
            continue
        counters = [key for key in TRACE.split() if key not in ("blas_new", "blas_reused")]
        need(all(all(o["captured_job"][k] == observations[0]["captured_job"][k] for k in counters)
                 for o in observations),
             f"{variant}: ABBA jobs differ")
        a, b, bb, aa = samples
        need(max(abs(x-y) for p, q in ((a, aa), (b, bb)) for x, y in zip(p, q)) <= 1,
             f"{variant}: receiver display repeats differ")
        report[variant]["centre_rgb"] = samples
        report[variant]["delta_rgb"] = [tuple(y-x for x, y in zip(muted, normal))
                                        for muted, normal in ((a, b), (aa, bb))]
    old, moved, boxed = (report[v]["delta_rgb"] for v in ("pose-0", "pose-05", "box-05"))
    for a, b, box in zip(old, moved, boxed):
        need(min(a) >= 1 and min(b) >= 2 and sum(b) >= sum(a) + 3 and sum(box) < .65 * sum(b),
             "receiver does not distinguish the current 0.5 s geometry from 0.0 s and the envelope")
    control = json.loads((root / "control.json").read_text(encoding="utf-8"))
    return {"deformed_skin": True, "predicted_donor_plus_z": control["predicted_donor_plus_z"], "observations": report}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(compare(args.output), indent=2))
    except (KeyError, OSError, ValueError) as error:
        print(json.dumps({"deformed_skin": False, "reason": str(error)}, indent=2))
        raise SystemExit(1)
