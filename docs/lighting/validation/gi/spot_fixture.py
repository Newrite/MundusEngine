"""Prepare and independently integrate a finite colored spot illuminating an offscreen donor."""
import argparse
import copy
import json
import math
from pathlib import Path
import shutil

from wall_geometry import CONFIG, SOURCE, WALL_PACKAGE, add, geometry, intersect, linear, lobe_samples, normalize, scene_boxes
from native_record_authoring import DEFAULT_COOKER, add_visual_records

VARIANTS=("open","blocked","offcone")
SOURCE_LIGHT=dict(id="wall-spot",position=[22.5,4,8.5],direction=[1,0,0],color=[1,.75,.5],
                  lumens=5_000_000,range_meters=9,inner_angle_degrees=28,outer_angle_degrees=45,
                  shadows=True,volumetric=False)
SPOT_BLOCK = {"geometry": {"kind": "box", "sizeMeters": [.125, 2, 2]}, "color": [0, 0, 0]}


def photometry(spot, point, normal):
    delta=[b-a for a,b in zip(point,spot["position"])]
    d2=sum(v*v for v in delta)
    l=normalize(delta)
    forward=normalize(spot["direction"])
    outer=math.cos(math.radians(spot["outer_angle_degrees"]))
    inner=math.cos(math.radians(spot["inner_angle_degrees"]))
    cone=min(1,max(0,(-sum(a*b for a,b in zip(forward,l))-outer)/max(inner-outer,1e-4)))
    falloff=max(0,1-(d2/spot["range_meters"]**2)**2)
    ndl=max(0,sum(a*b for a,b in zip(normal,l)))
    return spot["lumens"]/(4*math.pi)*ndl*cone**2*falloff**2/max(d2,.0001)


def records(variant):
    index=json.loads((SOURCE/"index.json").read_text())
    scene=json.loads((SOURCE/"wall.json").read_text())
    spot=copy.deepcopy(SOURCE_LIGHT)
    if variant=="offcone":
        spot["direction"]=[-1,1,0]
    if variant=="blocked":
        scene["placements"].append(dict(id="spot-block",base="spot-block",
                                        pose=dict(translation=[23,4,8.5],rotation=[0,0,0,1])))
    return index,scene,spot


def expectation(variant):
    index,scene,spot=records(variant)
    base,boxes=scene_boxes(index,scene, {"spot-block": SPOT_BLOCK} if variant == "blocked" else None)
    expected=geometry()
    cfg=json.loads(CONFIG.read_text())["ray_irradiance"]
    bounds=expected["field"]
    def trace(origin,direction):
        hits=[(h[0],key,h[1]) for key,b in boxes.items() if (h:=intersect(origin,direction,b))]
        return min(hits,default=None)
    # The declared camera pixels are unlit by the spot. The donor wall lies outside the view.
    for p in (expected["receiver"],expected["control"]):
        assert photometry(spot,p,[0,0,1])==0
    sun=normalize([-x for x in scene["sun"]["direction"]])
    world=index["spaces"][0]["bounds"]
    value=0
    for origin,direction,weight in lobe_samples(expected["receiver"],bounds,cfg["grid"],cfg["rays_per_probe"]):
        hit=trace(origin,direction)
        if not hit or hit[1]!="offscreen-wall" or hit[2]!=(0,-1):
            continue
        point=add(origin,direction,hit[0])
        pos=add(point,[-1,0,0],.002)
        if not trace(pos,sun):
            domain_exit=min(((hi if s>0 else lo)-p)/s for p,(lo,hi),s in zip(pos,bounds,sun))
            world_exit=min(((hi if s>0 else lo)-p)/s for p,lo,hi,s in zip(pos,world["min"],world["max"],sun))
            if domain_exit+1e-6 < world_exit:
                continue
        delta=[b-a for a,b in zip(pos,spot["position"])]
        obstruction=trace(pos,normalize(delta))
        if obstruction and obstruction[0] <= math.hypot(*delta):
            continue
        value+=weight*photometry(spot,point,[-1,0,0])*linear(base["donor"]["color"][0])/math.pi
    return [value*linear(c) for c in spot["color"]]


def prepare(directory, cooker=DEFAULT_COOKER):
    directory.mkdir(parents=True,exist_ok=False)
    config=json.loads(CONFIG.read_text())
    config["ray_irradiance"]["receiver"]["sample_period_ms"]=1
    config["ray_irradiance"].update(local_spot_id=SOURCE_LIGHT["id"],spot_source_probe=True,ray_workgroups=True)
    for name,muted in (("normal",False),("muted",True)):
        config["ray_irradiance"]["receiver"]["hdr_mute_probe_rgb"]=muted
        (directory/f"{name}.json").write_text(json.dumps(config,indent=2))
    for variant in VARIANTS:
        target=directory/variant/"source"
        shutil.copytree(SOURCE.parents[1],target)
        index,scene,spot=records(variant)
        if variant == "blocked":
            add_visual_records(
                cooker, target, index, WALL_PACKAGE,
                materials={"spot-block": {"color": SPOT_BLOCK["color"]}},
                objects={"spot-block": {"geometry": SPOT_BLOCK["geometry"], "material": "spot-block"}},
            )
        for path,value in (("world/portal-lab/index.json",index),("world/portal-lab/wall.json",scene),
                           ("local-lights/wall.json",dict(version=2,space="wall",point_lights=[],spot_lights=[spot]))):
            dest=target/path
            dest.parent.mkdir(parents=True,exist_ok=True)
            dest.write_text(json.dumps(value,indent=2))
    return {v:expectation(v) for v in VARIANTS}


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path,nargs="?")
    parser.add_argument("--cooker", type=Path, default=DEFAULT_COOKER)
    args=parser.parse_args()
    print(json.dumps(prepare(args.directory, args.cooker) if args.directory else {v:expectation(v) for v in VARIANTS},indent=2))
