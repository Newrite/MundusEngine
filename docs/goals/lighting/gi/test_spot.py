import json
import math
from pathlib import Path
import tempfile
import unittest

from compare_spot import transfer
from spot_fixture import VARIANTS, SOURCE_LIGHT, expectation, photometry, prepare


class LocalSpot(unittest.TestCase):
    def test_irradiance_range_and_cone(self):
        spot=dict(SOURCE_LIGHT,position=[0,0,0],direction=[1,0,0],lumens=4*math.pi)
        self.assertAlmostEqual(photometry(spot,[2,0,0],[-1,0,0]), (1-(4/81)**2)**2 / 4)
        for point,normal in (([9,0,0],[-1,0,0]),([-2,0,0],[1,0,0]),([2,0,0],[1,0,0])):
            self.assertEqual(photometry(spot,point,normal),0)

    def test_cooked_inputs_and_geometric_controls(self):
        with tempfile.TemporaryDirectory() as tmp:
            d=Path(tmp)/"capture"
            light=prepare(d)
            for actual,expected in zip(light["open"],[117.202149,61.240649,25.086082]):
                self.assertAlmostEqual(actual,expected,places=5)
            self.assertEqual(light["blocked"],[0]*3)
            self.assertEqual(light["offcone"],[0]*3)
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

    def test_physical_reducer_rejects_leak_and_wrong_scale(self):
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
