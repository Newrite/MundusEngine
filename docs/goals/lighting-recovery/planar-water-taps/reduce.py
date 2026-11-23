"""Count observed taps from one submitted, qualified water receipt."""
import argparse
from collections import Counter
import json
from pathlib import Path
import struct


def reduce(path):
    source = json.loads(path.with_suffix(".json").read_text())
    data = path.read_bytes()
    count, samples, reserved = struct.unpack_from("<IQI", data)
    if not count or count != samples or reserved or len(data) != 16 + 48 * count:
        raise ValueError("incomplete depth-tested tap receipt")
    width, height = source["export"]
    seen, first, second, loaded, accepted = set(), set(), set(), set(), set()
    stages = Counter()
    for x, y, pad0, pad1, a, b, ssr, flags, *texels in struct.iter_unpack("<12I", data[16:]):
        if ((x, y) in seen or x >= source["screen"][0] or y >= source["screen"][1]
                or pad0 or pad1 or not flags & 1 or flags & ~8191):
            raise ValueError("invalid or repeated primary pixel")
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
    args = parser.parse_args()
    print(json.dumps(reduce(args.path), indent=2))
