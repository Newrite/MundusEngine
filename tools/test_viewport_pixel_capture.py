import json
import unittest

from verify_editor_picking import match_pixel_requests


class PixelReceiptTests(unittest.TestCase):
    def setUp(self):
        time = "2026-01-01T10:00:00.000000Z"
        self.request = {"command_id": 1, "pixel": [23, 45], "expected": "obelisk"}
        self.receipt = {
            "input": "programmatic_pixel", "command_id": 1, "request_id": 7,
            "pixel": [23, 45], "space": "gallery", "outcome": "accepted",
            "placement": "obelisk", "render_frame": 19, "placement_tag": 42, "gpu_tag": 42,
            "placement_key": "mundus.base:0x4", "placement_provider": "acceptance.portal-obelisk",
        }
        self.gpu_log = "\n".join([
            f"{time} viewport depth submitted request_id=7 pixel_x=23 pixel_y=45",
            f"{time} viewport placement sampled request_id=7 main_depth=Some(0.1) "
            "prepass_depth=Some(0.1) raw_tag=Some(42)",
            f'{time} viewport depth resolved request_id=7 placement=Some("obelisk") '
            'render_frame=Some(19) placement_tag=Some(42) outcome="accepted" sampled_depth=Some(0.1)',
        ])

    def match(self, receipt):
        return match_pixel_requests(self.gpu_log + "\nVIEWPORT_PICK_RECEIPT " + json.dumps(receipt),
                                    [self.request])

    def test_joins_command_and_gpu_request(self):
        row, = self.match(self.receipt)
        self.assertEqual(row["request_id"], 7)
        self.assertEqual(row["raw_tag"], "42")
        self.assertEqual(row["placement_key"], "mundus.base:0x4")
        self.assertNotIn("release_to_result_ms", row)

    def test_rejects_mismatched_gpu_identity(self):
        with self.assertRaisesRegex(ValueError, "disagrees"):
            self.match(dict(self.receipt, gpu_tag=20))

    def test_rejects_receipt_for_different_pixel(self):
        with self.assertRaisesRegex(ValueError, "disagrees"):
            self.match(dict(self.receipt, pixel=[22, 45]))

    def test_requires_pending_submissions_to_have_a_cancellation(self):
        stale = "2026-01-01T10:00:00Z viewport depth submitted request_id=5 pixel_x=23 pixel_y=45"
        final = self.gpu_log + "\nVIEWPORT_PICK_RECEIPT " + json.dumps(self.receipt)
        with self.assertRaisesRegex(ValueError, "unresolved GPU submissions"):
            match_pixel_requests(stale + "\n" + final, [self.request])
        cancelled = stale + "\nviewport depth cancelled request_id=5"
        row, = match_pixel_requests(cancelled + "\n" + final, [self.request])
        self.assertEqual(row["request_id"], 7)
