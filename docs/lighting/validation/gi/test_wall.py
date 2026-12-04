"""Exercise the reducer with synthetic receipts. Native proof requires the viewer runner."""
import struct
import tempfile
from pathlib import Path
from unittest import TestCase, main
from unittest.mock import patch

from compare_wall import ARMS, compare, geometry


WALL_RECEIPTS = {
    "receiver": {
        "key": "mundus.rtgi-wall:0x5",
        "geometry": {"kind": "mesh", "mesh": "world/portal-lab/meshes/receiver.mesh"},
        "surface_color": [0.65] * 3,
    },
    "donor": {
        "key": "mundus.rtgi-wall:0x4",
        "geometry": {"kind": "box", "sizeMeters": [0.5, 7, 7]},
        "surface_color": [0.85] * 3,
    },
    "shade": {
        "key": "mundus.rtgi-wall:0x6",
        "geometry": {"kind": "box", "sizeMeters": [0.5, 4, 2.5]},
        "surface_color": [0] * 3,
    },
}


def synthetic(root, variant, arm, expected):
    gain = int(arm[0] == "b")
    energy = expected["predicted_plus_z_white_minus_black"] if variant == "white" else 0
    log = [
        "ray_irradiance receiver_region field_min=[16,0,0] field_max=[32,8,16]",
        "ray_irradiance gpu space=wall room_revision=0 crossing=0 primary_rays=32768 hits=2 known=2 "
        "unknown=6 sun_visible=1 sun_occluded=1 covered_lobes=1 lit_lobes=1 max_radiance=1 "
        "rigid_hits=2 rigid_known=2 rigid_lit=1 boundary_unknown=0 unknown_boxes=0 grass_boxes=0 "
        "terrain_hits=0 trace_us=1 generation=2",
        "ray_irradiance publish generation=2",
        "ray_irradiance raster generation=2 bound_atlas=true irradiance_layout=true deferred_opaque=1/1 "
        "deferred_irradiance_pipeline=Some(true) opaque_bins=1 ready_bins=1",
    ]
    for i in range(8):
        for n, role in enumerate(("receiver", "control")):
            gain_term = gain*(1-n)*energy*(164/255)**2.2*expected["exposure"]
            v, = struct.unpack("<e", struct.pack("<e", .04+gain_term))
            pixel = f"UVec2({expected['pixels'][n][0]}, {expected['pixels'][n][1]})"
            point = ",".join(map(str, expected[role]))
            log.extend((
                f"viewport_hdr id={i} frame={i} role={role} volume_identity=active_view_probe "
                f"status=matched_opaque_depth probe_intensity=Some({gain:.1f}) generation=2 eye=1 probe=1 "
                f"atlas=1 texture=1 slot=0 view_binding_array_group=1 pixel={pixel} viewport_min=UVec2(0, 0) size=UVec2(1280, 720) "
                f"eye_position=Vec3(18.5, 3.0, 12.0) eye_rotation=Quat(0.0, 0.0, 0.0, 1.0) jitter={i} exposure={expected['exposure']} main=1 prepass=1 "
                f"opaque_world=Some(Vec3({point})) boundary_weight=Some({1.-n}) scene_linear_rgba={[v]*3+[1]}",
                f"viewport_hdr_probe id={i} frame={i} role={role} pass_id=1 gain={gain} "
                f"gbuffer={[164*0x010101,0,255<<16,0]} normal={[0,0,1,1-n]} lobes={[[energy,energy,energy,.3]]*3}",
            ))
    (root/variant/f"{arm}.log").write_text("\n".join(log))


class WallGate(TestCase):
    @patch("wall_geometry.wall_definitions", return_value=WALL_RECEIPTS)
    def test_registered_transfer_and_wrong_deferred_surface(self, _definitions):
        expected = geometry()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for variant in ("white", "black"):
                (root/variant).mkdir()
                for arm in ARMS:
                    synthetic(root, variant, arm, expected)
            self.assertTrue(compare(root)["wall_donor_transfer"])
            p=root/"white/b1.log"
            p.write_text(p.read_text().replace("pass_id=1", "pass_id=0"))
            with self.assertRaisesRegex(ValueError, "eight registered phases"):
                compare(root)


if __name__ == "__main__":
    main()
