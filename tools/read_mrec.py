#!/usr/bin/env python3
"""Independent MREC 1 inspection for authoring fixtures.

The reader demonstrates portable layout and value decoding. The Rust publisher
remains responsible for BLAKE3 integrity, import signatures and resolution.
"""

import argparse
import json
import math
import struct
from pathlib import Path


UINT32_MAX = (1 << 32) - 1
HEADER = struct.Struct("<8sII32s")
DIRECTORY = struct.Struct("<IIQQ")
INDEX = struct.Struct("<IIIIIIQQ")


class Cursor:
    def __init__(self, data):
        self.data = memoryview(data)
        self.position = 0

    def take(self, length):
        end = self.position + length
        if end > len(self.data):
            raise ValueError(f"truncated section at byte {self.position}")
        result = self.data[self.position:end]
        self.position = end
        return result

    def item(self, layout):
        return layout.unpack(self.take(layout.size))

    def integer(self, width):
        return int.from_bytes(self.take(width), "little")

    def number(self):
        number, = self.item(struct.Struct("<f"))
        if not math.isfinite(number) or (number == 0.0 and math.copysign(1, number) < 0):
            raise ValueError("noncanonical or nonfinite float")
        return number

    def boolean(self):
        value = self.integer(1)
        if value not in (0, 1):
            raise ValueError(f"invalid Boolean {value}")
        return bool(value)

    def count(self, minimum_width):
        count = self.integer(4)
        remaining = len(self.data) - self.position
        if count == UINT32_MAX or count > remaining // minimum_width:
            raise ValueError("list or table extends beyond its containing section")
        return count

    def done(self):
        if self.position != len(self.data):
            raise ValueError(f"unread section bytes at {self.position}")


def depth_limit(depth):
    if depth > 64:
        raise ValueError("nesting limit exceeded")


def package_key(packages, slot, local):
    if local == 0:
        raise ValueError("zero record LocalId")
    return f"{packages[slot]}:0x{local:x}"


def sections(data):
    file = memoryview(data)
    header = Cursor(file)
    magic, version, count, _digest = header.item(HEADER)
    if (magic, version, count) != (b"MUNDREC\0", 1, 5):
        raise ValueError("unsupported MREC header")
    result = []
    end = HEADER.size + count * DIRECTORY.size
    for expected in range(1, count + 1):
        kind, reserved, offset, length = header.item(DIRECTORY)
        aligned = (end + 7) & ~7
        if kind != expected or reserved or offset != aligned or any(file[end:aligned]):
            raise ValueError("invalid section directory")
        end = offset + length
        if end > len(file):
            raise ValueError("invalid file extent")
        result.append(file[offset:end])
    if end != len(file):
        raise ValueError("invalid trailing data")
    return result


def read_kind(cursor, strings, depth):
    depth_limit(depth)
    code = cursor.integer(1)
    names = ("bool", "text", "u16", "u32", "f32", "enum", "ref", "struct", "list")
    kind = {"kind": names[code]}
    if code in (2, 3):
        width = 2 if code == 2 else 4
        kind.update(min=cursor.integer(width), max=cursor.integer(width))
    elif code == 4:
        kind.update(min=cursor.number(), max=cursor.number())
    elif code == 5:
        kind["cases"] = [strings[cursor.integer(4)] for _ in range(cursor.count(4))]
    elif code == 6:
        kind["target_schema"] = strings[cursor.integer(4)]
    elif code == 7:
        kind["fields"] = read_fields(cursor, strings, depth + 1)
    elif code == 8:
        kind.update(min=cursor.integer(4), max=cursor.integer(4))
        kind["item"] = read_kind(cursor, strings, depth + 1)
    return kind


def read_fields(cursor, strings, depth=0):
    depth_limit(depth)
    fields = {}
    for _ in range(cursor.count(9)):
        tag = cursor.integer(2)
        name = strings[cursor.integer(4)]
        optional = cursor.boolean()
        kind = read_kind(cursor, strings, depth + 1)
        field = {"id": tag, "name": name, "optional": optional, **kind}
        if cursor.boolean():
            field["default"] = read_value(cursor, strings, (), field, depth + 1)
        fields[tag] = field
    return fields


def read_value(cursor, strings, packages, kind, depth):
    depth_limit(depth)
    code = kind["kind"]
    if code == "bool":
        return cursor.boolean()
    if code == "text":
        return strings[cursor.integer(4)]
    if code == "enum":
        return kind["cases"][cursor.integer(4)]
    if code == "ref":
        slot = cursor.integer(4)
        local = cursor.integer(4)
        return package_key(packages, slot, local)
    if code == "struct":
        return read_object(cursor, strings, packages, kind["fields"], depth + 1)
    if code == "list":
        count = cursor.count(1)
        if not kind["min"] <= count <= kind["max"]:
            raise ValueError("invalid list count for descriptor")
        return [read_value(cursor, strings, packages, kind["item"], depth + 1)
                for _ in range(count)]
    if code == "f32":
        value = cursor.number()
    else:
        value = cursor.integer(2 if code == "u16" else 4)
    if not kind["min"] <= value <= kind["max"]:
        raise ValueError(f"invalid {code} value for descriptor")
    return value


def read_object(cursor, strings, packages, fields, depth=0):
    depth_limit(depth)
    result = {}
    previous = 0
    for _ in range(cursor.count(3)):
        tag = cursor.integer(2)
        if tag <= previous:
            raise ValueError("duplicate or noncanonical field ID order")
        previous = tag
        field = fields[tag]
        result[field["name"]] = read_value(cursor, strings, packages, field, depth + 1)
    return result


def read_schemas(cursor, strings, packages):
    schemas = []
    for _ in range(cursor.count(13)):
        schema = {
            "id": strings[cursor.integer(4)],
            "owner": packages[cursor.integer(4)],
            "version": cursor.integer(4),
        }
        category = cursor.integer(1)
        if category == 0:
            schema["category"] = "record"
            schema["extensions"] = cursor.boolean()
            schema["components"] = {strings[cursor.integer(4)]: cursor.boolean()
                                    for _ in range(cursor.count(5))}
        elif category == 1:
            schema["category"] = "component"
            schema["applies_to"] = [strings[cursor.integer(4)] for _ in range(cursor.count(4))]
        elif category == 2:
            schema["category"] = "import"
            schema["fingerprint"] = cursor.take(32).hex()
        else:
            raise ValueError(f"unsupported schema category {category}")
        if category != 2:
            schema["fields"] = read_fields(cursor, strings)
        schemas.append(schema)
    cursor.done()
    return schemas


def archive(path):
    strings, manifest, descriptors, index, values = sections(path.read_bytes())
    cursor = Cursor(strings)
    strings = [cursor.take(cursor.count(1)).tobytes().decode("utf-8")
               for _ in range(cursor.count(4))]
    cursor.done()
    cursor = Cursor(manifest)
    packages = [strings[cursor.integer(4)] for _ in range(cursor.count(4))]
    manifest = {
        "id": packages[cursor.integer(4)],
        "release": cursor.integer(4),
        "requires": {packages[cursor.integer(4)]: cursor.integer(4)
                     for _ in range(cursor.count(8))},
    }
    for constraint in ("before", "after"):
        manifest[constraint] = [packages[cursor.integer(4)] for _ in range(cursor.count(4))]
    manifest["ledger"] = {
        "next": cursor.integer(4),
        "exhausted": cursor.boolean(),
        "retired": [cursor.integer(4) for _ in range(cursor.count(4))],
    }
    cursor.done()
    manifest["package_slots"] = packages
    schemas = read_schemas(Cursor(descriptors), strings, packages)
    return manifest, schemas, strings, index, values


def read_packages(paths):
    archives = [archive(path) for path in paths]
    definitions = {}
    for _, schemas, _, _, _ in archives:
        for schema in schemas:
            key = (schema["id"], schema["owner"], schema["version"])
            if schema["category"] != "import":
                if key in definitions:
                    raise ValueError(f"duplicate compiled descriptor {key}")
                definitions[key] = schema
    result = []
    for manifest, schemas, strings, index, values in archives:
        available = [definitions[(schema["id"], schema["owner"], schema["version"])]
                     for schema in schemas]
        decoded = {**manifest, "schemas": schemas, "records": []}
        cursor = Cursor(index)
        packages = manifest["package_slots"]
        end = 0
        for _ in range(cursor.count(INDEX.size)):
            origin, local, slot, editor_id, op, reserved, offset, length = cursor.item(INDEX)
            if reserved or offset != end or offset + length > len(values):
                raise ValueError("invalid record extent")
            end = offset + length
            schema = available[slot]
            row = {
                "key": package_key(packages, origin, local),
                "schema": schema["id"],
                "version": schema["version"],
            }
            if editor_id != UINT32_MAX:
                row["editor_id"] = strings[editor_id]
            if op == 0:
                body = Cursor(values[offset:end])
                row["op"] = "put"
                row["value"] = read_object(body, strings, packages, schema["fields"])
                components = {}
                for _ in range(body.count(8)):
                    component = available[body.integer(4)]
                    components[component["id"]] = read_object(
                        body, strings, packages, component["fields"]
                    )
                if components:
                    row["value"]["$components"] = components
                body.done()
            elif op == 1 and length == 0:
                row["op"] = "remove"
            else:
                raise ValueError(f"unsupported record operation {op}")
            decoded["records"].append(row)
        cursor.done()
        if end != len(values):
            raise ValueError("unindexed value bytes")
        result.append(decoded)
    return result


def check_extension_fixture(packages):
    base = next((package for package in packages if package["id"] == "example.extension"), None)
    if base is None:
        raise ValueError("missing Mod A descriptor package")
    sources = [row for package in packages for row in package["records"]
               if row["key"] == "example.loadout:0x1"]
    if len(sources) != 2:
        raise ValueError("expected Mod B and overlay definitions")
    base_value = next((row["value"] for row in base["records"]
                       if row["key"] == "example.extension:0x1"), {})
    if base_value.get("name") != "Common Gate":
        raise ValueError("incorrect text in the base definition")
    initial, overlay = (row["value"] for row in sources)
    if initial["shared"] != "example.extension:0x1":
        raise ValueError("incorrect package slot in typed reference")
    if (initial["steps"] != [{"kind": "unlock", "enabled": True}]
            or overlay["steps"] != [{"kind": "unlock", "enabled": False}]):
        raise ValueError("incorrect nested list of structures")
    gate_id = "example.extension.gate"
    note_id = "example.extension.note"
    gate = initial["$components"][gate_id]
    if gate["threshold"] != 20 or gate["target"] != "example.extension:0x1":
        raise ValueError("incorrect primitive or typed reference in imported component")
    if (note_id not in initial["$components"] or note_id in overlay["$components"]
            or overlay["$components"][gate_id]["threshold"] != 40):
        raise ValueError("overlay did not encode a full Put without the optional note")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("packages", nargs="+", type=Path, help="MREC files in profile order")
    parser.add_argument("--check-extension-fixture", action="store_true")
    args = parser.parse_args()
    try:
        data = read_packages(args.packages)
        if args.check_extension_fixture:
            check_extension_fixture(data)
    except (ValueError, KeyError, IndexError, OSError) as exc:
        parser.exit(1, f"MREC inspection failed: {exc}\n")
    print(json.dumps(data, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
