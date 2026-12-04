"""Prepare editor-native primitives from the certified paged wall receiver geometry."""
import argparse
import copy
import json
from pathlib import Path
import shutil
from wall_geometry import SOURCE, CONFIG, WALL_PACKAGE, diagnostic_viewer, geometry, receiver_panel, wall_definitions
from native_record_authoring import DEFAULT_COOKER, add_visual_records


def prepare(directory, cut=False, cooker=DEFAULT_COOKER):
    directory.mkdir(parents=True, exist_ok=False)
    source = directory / "source/world/portal-lab"
    source.mkdir(parents=True)
    mount = source.parents[1]
    shutil.copytree(SOURCE.parents[1] / "records", mount / "records")
    index = json.loads((SOURCE / "index.json").read_text())
    scene = json.loads((SOURCE / "wall.json").read_text())
    config = json.loads(CONFIG.read_text())
    expected = geometry()
    mesh, = index.pop("meshes")
    bounds = receiver_panel(mesh)
    index["meshes"] = []
    receiver = wall_definitions(diagnostic_viewer())["receiver"]
    add_visual_records(cooker, mount, index, WALL_PACKAGE, materials={}, objects={
        "receiver": {
            "geometry": {"kind": "box", "sizeMeters": [b-a for a,b in bounds]},
            "material_key": receiver["material"],
        },
    })
    index["id"] = "rtgi-wall-editor"
    index["spaces"].append(dict(id="holding", scene="world/portal-lab/holding.json", bounds=index["spaces"][0]["bounds"]))
    # A committed terrain room uses the ordinary bounded field. This terrain is behind
    # the camera and disjoint from its ray domain in both donor positions.
    scene["terrain"] = dict(origin=[4,13], dimensions=[2,2], spacing=1,
                            samples=[dict(height=0, material=0)]*4)
    assert 5 < expected["field"][0][0] and 13 > expected["camera"][2]
    assert 6 + .25 < expected["field"][0][0]  # moved donor has no overlap either
    holding = dict(version=scene["version"], space="holding", placements=[scene["placements"][0]],
                   water_surfaces=[], grass_patches=[])
    if cut:
        index["id"] += "-cut"
        index["spaces"][1]["bounds"] = {"min":[0,0,0], "max":[28,8,16]}
        holding = copy.deepcopy(scene)
        holding["space"] = "holding"
        for placement in holding["placements"]:
            x,y,z = placement["pose"]["translation"]
            placement["pose"] = dict(translation=[32-x,y,16-z], rotation=[0,1,0,0])
        x,y,z = scene["sun"]["direction"]
        holding["sun"]["direction"] = [-x,y,-z]
        holding["terrain"]["origin"] = [27,2]
    for path,record in (("index.json",index),("wall.json",scene),("holding.json",holding)):
        (source/path).write_text(json.dumps(record,indent=2)+"\n")
    config["static_mesh_batch_deferred"] = False
    config["ray_irradiance"]["receiver"]["hdr_deferred_probe"] = False
    for name,muted in (("normal",False),("muted",True)):
        config["ray_irradiance"]["receiver"]["hdr_mute_probe_rgb"]=muted
        (directory/(name+".json")).write_text(json.dumps(config,indent=2)+"\n")


if __name__ == "__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory",type=Path)
    p.add_argument("--cut",action="store_true")
    p.add_argument("--cooker",type=Path,default=DEFAULT_COOKER)
    args=p.parse_args()
    prepare(args.directory,args.cut,args.cooker)
