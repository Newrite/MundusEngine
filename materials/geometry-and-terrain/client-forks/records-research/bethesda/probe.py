"""Read the selected Starfield 1.16.244.0 examples from an isolated input directory."""

import json
import mmap
from pathlib import Path
import struct
import sys
import zipfile
import zlib


def uint32(data, offset=0):
    return struct.unpack_from("<I", data, offset)[0]


def records(data, start=0, stop=None, cell=None):
    if stop is None:
        stop = len(data)
    while start < stop:
        sig, size, flags, form_id = struct.unpack_from("<4sIII", data, start)
        payload = start + 24
        end = start + size if sig == b"GRUP" else payload + size
        if not payload <= end <= stop:
            raise ValueError(f"Invalid record extent at {start:#x}")
        if sig == b"GRUP":
            child_cell = flags if form_id in (6, 8, 9, 10) else cell
            yield from records(data, payload, end, child_cell)
        else:
            yield sig, form_id, flags, cell, payload, end
        start = end


def fields(payload):
    pos = 0
    extended = None
    while pos < len(payload):
        tag, size = struct.unpack_from("<4sH", payload, pos)
        pos += 6
        if tag == b"XXXX":
            assert size == 4 and extended is None
            extended = uint32(payload, pos)
        else:
            if extended is not None:
                size, extended = extended, None
            assert pos + size <= len(payload)
            yield tag, payload[pos:pos + size]
        pos += size
    assert extended is None


def select(path, wanted):
    result = {}
    with path.open("rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
        for sig, form_id, flags, cell, start, end in records(data):
            if form_id not in wanted:
                continue
            payload = data[start:end]
            if flags & 0x40000:
                payload = zlib.decompress(payload[4:])
                assert len(payload) == uint32(data, start)
            version = struct.unpack_from("<H", data, start - 4)[0]
            result[form_id] = (sig, version, cell, list(fields(payload)))
            if len(result) == len(wanted):
                break
    assert set(result) == wanted, (path, wanted - result.keys())
    return result


def entries(index, form_id, tag):
    return [value for field, value in index[form_id][3] if field == tag]


def value(index, form_id, tag):
    matches = entries(index, form_id, tag)
    assert len(matches) == 1, (f"{form_id:08X}", tag, len(matches))
    return matches[0]


def check_link(index, source, tag, target):
    assert uint32(value(index, source, tag)) == target
    print(f"{source:08X} {tag.decode()} -> {target:08X}")


def check_weather_diff(diff):
    assert diff[:4] == b"BETH" and uint32(diff, 8) == 4
    strings_size = uint32(diff, 20)
    strings = diff[24:24 + strings_size]
    pos = 24 + strings_size
    assert diff[pos:pos + 4] == b"TYPE"
    class_count = uint32(diff, pos + 8)
    pos += 12
    fields_of_weather = []
    for _ in range(class_count):
        tag, size, name, _, _, count = struct.unpack_from("<4sIiiHH", diff, pos)
        assert tag == b"CLAS"
        class_name = strings[name:].split(b"\0", 1)[0]
        if class_name == b"BGSWeatherSettingsForm":
            for i in range(count):
                off = uint32(diff, pos + 20 + i * 12)
                fields_of_weather.append(strings[off:].split(b"\0", 1)[0])
        pos += 8 + size
    assert fields_of_weather[6] == b"pClouds"
    assert diff[pos:pos + 4] == b"DIFF" and uint32(diff, pos + 4) == 38
    # Match the checked fixture's edit for field 6 and its UInt32 representation.
    assert bytes.fromhex("06000dffffff03790b00") in diff[pos + 8:pos + 46]
    print("00040601 RDIF field 6 pClouds -> 000B7903")


def main(root):
    links = (
        (0x0011F14D, b"NAME", 0x003B8F7C),
        (0x003B8F7C, b"CNAM", 0x003B882E),
        (0x002E82AE, b"CNAM", 0x0008D024),
        (0x002E83A7, b"NAME", 0x0003F808),
        (0x001160EF, b"ENAM", 0x0013EC2B),
        (0x00040601, b"RFDP", 0x000E838C),
        (0x0022A8F9, b"NAME", 0x000472D4),
        (0x0001054C, b"LTMP", 0x0006BCF8),
        (0x0003084F, b"WTFM", 0x00062BE5),
        (0x00062BE5, b"ENAM", 0x002C3BC5),
    )
    wanted = {source for source, _, _ in links}
    wanted.update((0x0013EC2B, 0x003B8F7F, 0x000B7903, 0x00014F43, 0x0027DF9E, 0x00310DB1, 0x0000099C, 0x003979B7))
    base = select(root / "Starfield.esm", wanted)
    for source, tag, target in links:
        check_link(base, source, tag, target)
    assert base[0x003B8F7F][2] == 0x003B882E
    assert base[0x002E83A7][2] == 0x0008D024
    pivot_links = entries(base, 0x002E83A7, b"XLKR")
    assert struct.pack("<II", 0x0009FD80, 0x002E838E) in pivot_links
    assert struct.pack("<II", 0x0009FD7F, 0x003A2F57) in pivot_links
    assert value(base, 0x002E83A7, b"VMAD").startswith(b"\x06\0\x02\0")
    assert (0x00040601, 20, 0) in struct.iter_unpack("<IiI", value(base, 0x0013EC2B, b"WSLT"))
    check_weather_diff(value(base, 0x00040601, b"RDIF"))
    assert b"cloud_shadows_PartlyCloudy_02b_opacity.dds" in value(base, 0x000B7903, b"REFL")

    scene = entries(base, 0x00014F43, b"CTDA")
    assert any(data[8:16] == struct.pack("<II", 837, 0x0027DF9E) for data in scene)
    assert len(entries(base, 0x0027DF9E, b"CTDA")) == 3
    assert value(base, 0x0000099C, b"GNAM").endswith(b"rxt_00af6f09.af\0")
    assert value(base, 0x003979B7, b"MODL") == b"SetDressing\\Caution\\Caution_Cone01Static.nif\0"
    assert value(base, 0x0003084F, b"WMAT") == b"materials/water/watersmooth.mat\0"
    rev8 = select(root / "SFBGS004.esm", {0xFE000033})
    assert b"BGSVehicleConfig\0" in entries(rev8, 0xFE000033, b"BFCB")

    with zipfile.ZipFile(root / "ContentResources.zip") as source:
        plastic = json.loads(source.read("Materials/SetDressing/CautionConeAndTape/CautionConeAndTape_Plastic.mat"))
        assert any(path.lower().endswith("\\1layerstandard.mat") for path in plastic["Import"])
        water = json.loads(source.read("Materials/Water/WaterSmooth.mat"))
        assert any(path.lower().endswith("\\watercalm.mat") for path in water["Import"])
        condition = source.read("Scripts/Source/ConditionForm.psc").lower()
        assert b"bool function istrue(" in condition
    print("PackIn, condition, animation, materials and Rev8 checks passed")

    climate = 0x00310DB1
    for name in ("Starfield.esm", "CompleteWeatherOverhaul.esm", "MergePatch.esm"):
        index = base if name == "Starfield.esm" else select(root / name, {0, climate})
        if name != "Starfield.esm":
            assert entries(index, 0, b"MAST")[0].lower() == b"starfield.esm\0"
        choices = list(struct.iter_unpack("<IiI", value(index, climate, b"WSLT")))
        print(f"{name} {climate:08X} form v{index[climate][1]}: " +
              ", ".join(f"{weather:08X}/{weight}" for weather, weight, _ in choices))


if __name__ == "__main__":
    main(Path(sys.argv[1]))