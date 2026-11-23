"""Count observed taps from one submitted, qualified water receipt."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import struct


def visibility_match(source, path, samples):
    expected = {field: str(source[field]) for field in ("eye", "mirror", "generation", "order")}
    expected.update(app_frame=str(source["frame"]), depth_id=source["depth_texture"],
                    width=str(source["screen"][0]), height=str(source["screen"][1]))
    matches = []
    for line in path.read_text(encoding="utf-8-sig", errors="replace").splitlines():
        if "planar water visibility submitted" not in line:
            continue
        fields = dict(re.findall(r"\b(\w+)=(\S+)", line))
        if all(fields.get(key) == value for key, value in expected.items()):
            matches.append(fields)
    if len(matches) != 1:
        raise ValueError("expected one same-frame stock water query with matching command digest")
    receipt = matches[0]
    full_real, full_clear = (int(receipt[key]) for key in ("raw_depth_test", "raw_clear_depth"))
    real, clear = full_real, full_clear
    if source["roi"] is not None:
        scoped = [re.fullmatch(r"Some\((\d+)\)", receipt.get(key, ""))
                  for key in ("raw_roi_depth_test", "raw_roi_clear_depth")]
        if not all(scoped):
            raise ValueError("missing stock ROI controls")
        real, clear = [int(field[1]) for field in scoped]
    if (real != samples or real > clear or clear == 0 or full_real > full_clear
            or real > full_real or clear > full_clear):
        raise ValueError("tap count or forced-clear control did not match stock D32")
    return {"full_d32": full_real, "full_clear": full_clear, "scope_d32": real, "scope_clear": clear}


def reduce(path, visibility_log):
    source = json.loads(path.with_suffix(".json").read_text())
    data = path.read_bytes()
    count, samples, reserved = struct.unpack_from("<IQI", data)
    if count != samples or reserved or len(data) != 16 + 48 * count:
        raise ValueError("incomplete depth-tested tap receipt")
    original = visibility_match(source, visibility_log, samples)
    width, height = source["export"]
    seen, first, second, loaded, accepted = set(), set(), set(), set(), set()
    stages = Counter()
    for x, y, pad0, pad1, a, b, ssr, flags, *texels in struct.iter_unpack("<12I", data[16:]):
        if ((x, y) in seen or x >= source["screen"][0] or y >= source["screen"][1]
                or pad0 or pad1 or not flags & 1 or flags & ~8191):
            raise ValueError("invalid or repeated primary pixel")
        if source["roi"] is not None:
            x0, y0, w, h = source["roi"]
            if not (x0 <= x < x0 + w and y0 <= y < y0 + h):
                raise ValueError("recorded primary pixel outside declared ROI")
        seen.add((x, y))
        confidence = struct.unpack("<f", struct.pack("<I", ssr))[0]
        if not 0 <= confidence <= 1:
            raise ValueError("out-of-range SSR confidence")
        if flags & 4:
            key = "ssr_full" if confidence == 1 else ("ssr_partial" if confidence > 0 else "ssr_miss")
            stages[key] += 1
        for bit, stage in (
            (16, "first_attempt"), (32, "first_load"), (64, "first_positive_depth"),
            (128, "ray_admitted"), (256, "second_projection"), (512, "second_volume_reject"),
            (1024, "second_load"), (2048, "second_depth_reject"), (4096, "second_depth_accept"),
        ):
            stages[stage] += bool(flags & bit)
        for address, into in ((a, first), (b, second)):
            if address == 0xffffffff:
                continue
            coord = (address & 65535, address >> 16)
            if coord[0] >= width or coord[1] >= height:
                raise ValueError("recorded atlas address outside its physical extent")
            into.add(coord)
        if flags & 1024:
            loaded.add(b)
        if flags & 4096:
            accepted.add(b)
    observed = first | second
    return {
        "source": source,
        "raster_samples": count,
        "matched_stock_queries": original,
        "depth_rejected_entire_declared_scope": count == 0,
        "branches": dict(stages),
        "unique_first_texels": len(first),
        "unique_second_candidate_texels": len(second),
        "unique_second_loaded_texels": len(loaded),
        "unique_second_accepted_texels": len(accepted),
        "observed_tiles": {str(size): len({(x // size, y // size) for x, y in observed})
                           for size in (16, 32, 64)},
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    parser.add_argument("--visibility-log", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(reduce(args.path, args.visibility_log), indent=2))
