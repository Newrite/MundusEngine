"""Summarize the indexed forest geometry submitted in a panorama screenshot."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import struct

from verify_forest_nested_capture import require, uint


PHASES = (
    "early_prepass_opaque", "early_prepass_mask",
    "deferred_opaque", "deferred_mask",
    "forward_opaque", "forward_mask",
)
COUNTS = ("commands", "instances", "triangles", "unsupported_commands")
WIDTHS = (128, 256, 512, 1024)


def phase_counts(rows):
    require(len(rows) == len(PHASES), "expected all six submitted phases")
    counts = []
    for row in rows:
        require(set(row) == set(COUNTS), "missing physical phase count")
        row = {key: uint(row[key]) for key in COUNTS}
        require(row["unsupported_commands"] <= row["commands"],
                "unsupported command count exceeds total")
        counts.append(row)
    return counts


def total(rows):
    return {key: sum(row[key] for row in rows) for key in COUNTS}


def breakdown(rows):
    return {
        "phases": dict(zip(PHASES, rows)),
        "color": total(rows[2:]),
        "early_prepass": total(rows[:2]),
    }


def inspect_image(image, view, expected_blake3):
    try:
        from blake3 import blake3
    except ModuleNotFoundError as error:
        raise ValueError("PNG verification requires the Python blake3 package") from error
    with image.open("rb") as file:
        header = file.read(24)
        require(header[:8] == b"\x89PNG\r\n\x1a\n" and header[12:16] == b"IHDR",
                "expected a captured PNG")
        width, height = struct.unpack(">II", header[16:24])
        require(width > 0 and height > 0, "empty PNG")
        x, y, width_view, height_view = map(uint, view["viewport"])
        require(width_view > 0 and height_view > 0
                and x + width_view <= width and y + height_view <= height,
                "the submitted eye viewport falls outside the captured image")
        file.seek(0)
        digest = hashlib.file_digest(file, blake3).hexdigest()
        require(digest == expected_blake3, "PNG bytes differ from the rendered panorama receipt")
        return {"path": str(image), "blake3": digest,
                "width": width, "height": height}


def reduce(image):
    source = image.with_suffix(".forest-census.json")
    row = json.loads(source.read_text(encoding="utf-8-sig"))
    require(tuple(row["phases"]) == PHASES, "unrecognized physical phases")
    require(re.fullmatch(r"[0-9a-f]{64}", row["image_blake3"]), "missing renderer PNG fingerprint")
    identity = {key: uint(row[key]) for key in
                ("screenshot", "camera", "app_frame", "render_frame",
                 "queue", "graph_submission", "screenshot_copy_submission")}
    identity["render_eye"] = uint(row["view"]["render_eye"])
    require(all(identity.values()), "missing physical image/view/submission identity")
    require(identity["screenshot_copy_submission"] == identity["graph_submission"] + 1,
            "the image copy must follow the geometry submission on the same queue")
    original = {uint(int(level)): breakdown(phase_counts(counts))
                for level, counts in row["original_lods"].items()}
    blank = phase_counts([{key: 0 for key in COUNTS} for _ in PHASES])
    original.setdefault(0, breakdown(blank))
    original.setdefault(1, breakdown(blank))
    tiles = {width: {} for width in WIDTHS}
    for tile in row["hlod_tiles"]:
        width = uint(tile["width_meters"])
        xz = tuple(tile["xz"])
        require(width in tiles and len(xz) == 2 and all(type(v) is int for v in xz)
                and xz not in tiles[width], "unrecognized or duplicate physical HLOD tile")
        counts = phase_counts(tile["phases"])
        require(any(count["commands"] for count in counts), "HLOD tile lacks a physical draw")
        tiles[width][xz] = counts
    hlod = {}
    for width, level_tiles in tiles.items():
        counts = [total([tile[phase] for tile in level_tiles.values()]) for phase in range(len(PHASES))]
        hlod[width] = {
            **breakdown(counts),
            "color_tiles": [xz for xz, counts in sorted(level_tiles.items())
                            if total(counts[2:])["commands"]],
            "tiles": [{"xz": xz, **breakdown(counts)} for xz, counts in sorted(level_tiles.items())],
        }
    unresolved = {
        "forest_unknown_variant": breakdown(phase_counts(row["forest_unknown_variant"])),
        "unclassified_leased_meshes": breakdown(phase_counts(row["unclassified_leased_meshes"])),
    }
    metrics = {
        "LOD0": original[0]["color"], "LOD1": original[1]["color"],
        **{f"HLOD{level}": counts["color"] for level, counts in hlod.items()},
    }
    missing = [level for level, counts in metrics.items() if counts["commands"] == 0]
    unsupported = [f"LOD{level}" for level, counts in original.items()
                   if counts["color"]["unsupported_commands"]]
    unsupported.extend(f"HLOD{level}" for level, counts in hlod.items()
                       if counts["color"]["unsupported_commands"])
    unassigned = [role for role, counts in unresolved.items() if counts["color"]["commands"]]
    photo = inspect_image(image, row["view"], row["image_blake3"])
    return {
        "image": photo,
        "identity": identity,
        "view": row["view"],
        "qualification": {
            "all_six": not (missing or unsupported or unassigned),
            "absent_color_levels": missing,
            "unsupported_geometry": unsupported,
            "unassigned_color_geometry": unassigned,
        },
        "original_lods": original,
        "hlod": hlod,
        **unresolved,
        "other_authored_meshes": breakdown(phase_counts(row["other_authored_meshes"])),
        "unclassified_indexed_meshes": breakdown(phase_counts(row["unclassified_indexed_meshes"])),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    args = parser.parse_args()
    try:
        result = reduce(args.image)
    except (KeyError, OSError, TypeError, ValueError, struct.error) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
