"""Publish diagnostic geometry as ordinary KDL Records in a fixture's source."""

import argparse
import json
import os
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
EXE = ".exe" if os.name == "nt" else ""
DEFAULT_COOKER = ROOT / "target/release" / f"mundus-cook{EXE}"
DEFAULT_VIEWER = ROOT / "target/release" / f"mundus-viewer{EXE}"
WORLD_INDEX = "world/portal-lab/index.json"
TEXTURE_ROLES = ("baseColorTexture", "normalTexture", "metallicRoughnessTexture")
TEXTURE = "mundus.native.texture"
IMAGE = "mundus.native.image"
MATERIAL = "mundus.native.material"
OBJECT = "mundus.native.base-object"


def scalar(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False)


def field(name, value, depth):
    return f'{"    " * depth}field {scalar(name)} {scalar(value)}'


def number_list(name, values, depth):
    indent = "    " * depth
    return [
        f"{indent}list {scalar(name)} {{",
        *(f"{indent}    item {scalar(float(value))}" for value in values),
        f"{indent}}}",
    ]


def operation(schema, version, name, key, body):
    return [
        f"    put {scalar(key)} {scalar(schema)} version={version} editor-id={scalar(name)} {{",
        *body,
        "    }",
    ]


def allocate(cooker, source, package, requests):
    """Rust owns PackageDocument parsing, stable allocation, and ledger serialization."""
    completed = subprocess.run(
        [str(cooker.resolve(strict=True)), "records-allocate", str(source), package],
        input=json.dumps(requests),
        check=True,
        text=True,
        encoding="utf-8",
        stdout=subprocess.PIPE,
    )
    result = json.loads(completed.stdout)
    keys = dict(zip(requests, result["keys"], strict=True))
    prefix, end = result["packageKdl"][:-2], result["packageKdl"][-2:]
    if end != "}\n":
        raise ValueError("unexpected Records package output")
    return keys, prefix, result["predecessor"]


def publish(cooker, source, predecessor, document):
    subprocess.run(
        [str(cooker.resolve(strict=True)), "records-write", str(source), predecessor],
        input=document,
        check=True,
        text=True,
        encoding="utf-8",
    )


def add_visual_records(cooker, source, index, package, *, materials, objects, textures=()):
    """Append authored definitions and matching world bindings using the fixture ledger.

    The generator supplies prepared image payloads and binds each Texture to its Image.
    """
    requests = [
        (schema, f"{label}:{name}")
        for schema, label, rows in (
            (IMAGE, "image", textures),
            (TEXTURE, "texture", textures),
            (MATERIAL, "material", materials),
            (OBJECT, "object", objects),
        )
        for name in sorted(rows)
    ]
    keys, prefix, predecessor = allocate(cooker, source, package, requests)
    descriptors = {asset["id"]: asset for asset in index["textures"]}
    operations = []
    for name in sorted(textures):
        label = f"texture:{name}"
        asset = descriptors[name]
        image = keys[IMAGE, f"image:{name}"]
        operations.extend(operation(IMAGE, 1, f"image:{name}", image, [
            field("payload", asset["key"], 2),
            field("interpretation", asset["format"], 2),
            '        field "prepared" #true',
        ]))
        operations.extend(operation(TEXTURE, 3, label, keys[TEXTURE, label], [
            field("image", image, 2),
            field("interpretation", asset["format"], 2),
        ]))
    for name, material in sorted(materials.items()):
        label = f"material:{name}"
        body = number_list("color", material["color"], 2)
        if alpha := material.get("alpha"):
            body.extend([
                '        struct "alpha" {',
                *(field(name, value, 3) for name, value in alpha.items()),
                "        }",
            ])
        for role in TEXTURE_ROLES:
            if role in material:
                body.append(field(role, keys[TEXTURE, f"texture:{material[role]}"], 2))
        operations.extend(operation(MATERIAL, 1, label, keys[MATERIAL, label], body))
    bindings = {binding["id"]: binding for binding in index["record_bases"]}
    for name, obj in sorted(objects.items()):
        label = f"object:{name}"
        key = keys[OBJECT, label]
        body = ['        struct "visual" {', '            struct "geometry" {']
        for field_name, value in obj["geometry"].items():
            if field_name == "sizeMeters":
                body.extend(number_list(field_name, value, 4))
            else:
                body.append(field(field_name, value, 4))
        material_key = obj.get("material_key")
        if material_key is None:
            material_key = keys[MATERIAL, f'material:{obj["material"]}']
        body.extend([
            "            }",
            field("material", material_key, 3),
            "        }",
        ])
        operations.extend(operation(OBJECT, 3, label, key, body))
        binding = bindings.get(name)
        if binding is None:
            bindings[name] = {"id": name, "definition": key}
        elif binding["definition"] != key:
            raise ValueError(f"{name} already has a different published definition")
    publish(cooker, source, predecessor, prefix + "\n".join(operations) + "\n}\n")
    index["record_bases"] = list(bindings.values())


def inspect_objects(viewer, source, index, ids):
    """Resolve the selected local bindings with the installed native Object reader."""
    bindings = {binding["id"]: binding["definition"] for binding in index["record_bases"]}
    selected = {name: bindings[name] for name in ids}
    definitions = {}
    keys = sorted(set(selected.values()))
    for offset in range(0, len(keys), 32):
        batch = keys[offset:offset + 32]
        command = [str(viewer.resolve(strict=True)), "--loose", str(source)]
        for key in batch:
            command.extend(["--lookup-object", key])
        output = subprocess.check_output(command, encoding="utf-8")
        receipts = [json.loads(line.removeprefix("OBJECT_RECEIPT ")) for line in output.splitlines()
                    if line.startswith("OBJECT_RECEIPT ")]
        if {row["key"] for row in receipts} != set(batch):
            raise ValueError("checked lookup did not acknowledge every requested object")
        for row in receipts:
            if row["status"] != "found":
                raise ValueError(f"missing authored object binding: {row}")
            definitions[row["key"]] = row
    result = {}
    for name, key in selected.items():
        if not any(row["id"] == name for row in definitions[key]["bindings"]):
            raise ValueError(f"checked receipt for {key} does not bind {name}")
        result[name] = definitions[key]
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Publish a complete opaque diagnostic material")
    parser.add_argument("source", type=Path)
    parser.add_argument("package")
    parser.add_argument("material")
    parser.add_argument("color", type=float, nargs=3)
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
    args = parser.parse_args()
    index = json.loads((args.source / WORLD_INDEX).read_bytes())
    add_visual_records(args.cooker, args.source, index, args.package,
                       materials={args.material: {"color": args.color}}, objects={})
