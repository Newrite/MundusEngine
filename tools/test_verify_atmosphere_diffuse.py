"""Registered atmosphere readback tests. The real GPU supplies all maps in scene runs."""
import json
from pathlib import Path
import tempfile
import unittest

import numpy as np

from verify_atmosphere_diffuse import registered_proofs


class RegisteredProofs(unittest.TestCase):
    def test_requires_same_source_eye_light_and_complete_ggx_chain(self):
        with tempfile.TemporaryDirectory() as tmp:
            dirs = [Path(tmp) / mode for mode in ["cosine", "sh2"]]
            cube = np.ones((6, 2, 2, 4), dtype="<f2").tobytes()
            record = dict(row=3, source_eye=[1, 2, 3], current_eye=[1, 2, 4],
                          source_age_epochs=1, directional_lights=[dict(dir_to_light=[1., 0., 0.])], format="rgba16float_le",
                          face_order=["+X", "-X", "+Y", "-Y", "+Z", "-Z"],
                          textures=[dict(name=name, mip=0, size=2) for name in ["source", "diffuse", "specular"]] + [dict(name="specular", mip=1, size=1)])
            for d in dirs:
                d.mkdir()
                (d / "manifest.json").write_text(json.dumps(dict(record, actual_filter=d.name)), encoding="utf-8")
                for name in ["source", "diffuse", "specular-mip-0"]:
                    (d / f"{name}.rgba16f").write_bytes(cube)
                (d / "specular-mip-1.rgba16f").write_bytes(cube[:6*8])
            with self.assertRaisesRegex(ValueError, "expected one sun at 5"):
                registered_proofs(*dirs, 5.0)
            report = registered_proofs(*dirs, 0.0)
            self.assertEqual(report["identical_ggx_mips"], 2)
            self.assertEqual(report["sh2_gpu_vs_cosine"]["max_abs_luminance"], 0)
            for file, message in [("source", "source cubemaps differ"), ("specular-mip-0", "GGX mip 0 differs")]:
                target = dirs[1] / f"{file}.rgba16f"
                target.write_bytes(bytes(len(cube)))
                with self.assertRaisesRegex(ValueError, message):
                    registered_proofs(*dirs)
                target.write_bytes(cube)
            manifest = dirs[1] / "manifest.json"
            for field, value in [("current_eye", [2, 2, 4]), ("directional_lights", [1]), ("actual_filter", "cosine")]:
                modified = dict(record, actual_filter="sh2")
                modified[field] = value
                manifest.write_text(json.dumps(modified), encoding="utf-8")
                with self.assertRaises(ValueError):
                    registered_proofs(*dirs)


if __name__ == "__main__":
    unittest.main()
