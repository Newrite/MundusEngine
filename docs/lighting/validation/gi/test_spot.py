import json
import math
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch

from compare_spot import transfer
from spot_fixture import VARIANTS, SOURCE_LIGHT, expectation, photometry, prepare
from test_wall import WALL_RECEIPTS


def allocate_fixture(_cooker, root, package, requests):
    source = (root / "records/package.kdl").read_text(encoding="utf-8")
    next_id = int(re.search(r'next="([^"]+)"', source)[1], 16)
    keys = {request: f"{package}:{i:#x}" for i, request in enumerate(requests, next_id)}
    prefix = re.sub(r'next="[^"]+"', f'next="{next_id+len(keys):#x}"', source[:-2], count=1)
    return keys, prefix, "test-predecessor"


def publish_fixture(_cooker, root, predecessor, document):
    assert predecessor == "test-predecessor"
    (root / "records/package.kdl").write_text(document, encoding="utf-8")


class LocalSpot(unittest.TestCase):
    def test_irradiance_range_and_cone(self):
        spot=dict(SOURCE_LIGHT,position=[0,0,0],direction=[1,0,0],lumens=4*math.pi)
        self.assertAlmostEqual(photometry(spot,[2,0,0],[-1,0,0]), (1-(4/81)**2)**2 / 4)
        for point,normal in (([9,0,0],[-1,0,0]),([-2,0,0],[1,0,0]),([2,0,0],[1,0,0])):
            self.assertEqual(photometry(spot,point,normal),0)

    @patch("wall_geometry.wall_definitions", return_value=WALL_RECEIPTS)
    @patch("native_record_authoring.publish", side_effect=publish_fixture)
    @patch("native_record_authoring.allocate", side_effect=allocate_fixture)
    def test_cooked_inputs_and_geometric_controls(self, allocator, writer, _definitions):
        with tempfile.TemporaryDirectory() as tmp:
            d=Path(tmp)/"capture"
            light=prepare(d)
            for actual,expected in zip(light["open"],[117.202149,61.240649,25.086082]):
                self.assertAlmostEqual(actual,expected,places=5)
            self.assertEqual(light["blocked"],[0]*3)
            self.assertEqual(light["offcone"],[0]*3)
            allocator.assert_called_once()
            writer.assert_called_once()
            generated = (d/"blocked/source/records/package.kdl").read_text(encoding="utf-8")
            self.assertIn('editor-id="object:spot-block"', generated)
            for v in VARIANTS:
                lights=json.loads((d/v/"source/local-lights/wall.json").read_bytes())
                self.assertEqual((lights["version"],lights["point_lights"]),(2,[]))
                source=lights["spot_lights"][0]
                self.assertEqual(source["id"],"wall-spot")
                self.assertEqual(source["lumens"],5_000_000)
            normal=json.loads((d/"normal.json").read_bytes())
            muted=json.loads((d/"muted.json").read_bytes())
            self.assertFalse(normal["ray_irradiance"]["receiver"].pop("hdr_mute_probe_rgb"))
            self.assertTrue(muted["ray_irradiance"]["receiver"].pop("hdr_mute_probe_rgb"))
            self.assertEqual(normal,muted)

    @patch("wall_geometry.wall_definitions", return_value=WALL_RECEIPTS)
    def test_physical_reducer_rejects_leak_and_wrong_scale(self, _definitions):
        keys=[((None,None,None,None,None,p),()) for p in range(8)]
        def data(gain,incident):
            base=(0.1,0.1,0.1)
            def row(rgb,light):
                estimate=tuple(c*.00015 for c in light)
                return ((*rgb,1.),(),(),(),(*light,1.),estimate)
            def pair(light):
                color=tuple(v+gain*c*.00015 for v,c in zip(base,light))
                return {k:((),row(color,light),row(base,[0]*3)) for k in keys}
            return [pair(incident),pair([0]*3)]
        prediction=expectation("open")
        muted,normal=data(0,prediction),data(1,prediction)
        self.assertEqual(len(transfer(muted,normal,"open")["phases"]),8)
        with self.assertRaisesRegex(ValueError,"leak"):
            transfer(muted,normal,"blocked")
        with self.assertRaisesRegex(ValueError,"scale"):
            transfer(data(0,[0]*3),data(1,[0]*3),"open")
