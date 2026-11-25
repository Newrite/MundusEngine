import unittest

from PIL import Image

from verify_portal_lab_terrain_edit import verify_readbacks


class PortalLabTerrainEditReadbacks(unittest.TestCase):
    def test_scaled_garden_captures_distinguish_live_and_held_routes(self):
        before = Image.new("RGB", (480, 300), (10, 10, 10))
        before.putpixel((0, 0), (20, 20, 20))
        after = before.copy()
        after.paste((80, 80, 80), (200, 150, 220, 160))

        self.assertEqual(verify_readbacks(before, after, held=False), 200)
        self.assertEqual(verify_readbacks(before, before, held=True), 0)
        with self.assertRaisesRegex(ValueError, "garden readback disagrees"):
            verify_readbacks(before, after, held=True)

        after = before.copy()
        after.paste((80, 80, 80), (0, 20, 20, 40))
        with self.assertRaisesRegex(ValueError, "garden readback disagrees"):
            verify_readbacks(before, after, held=False)
