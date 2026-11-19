import unittest

from verify_portal_lab_textures import replay


def paired_trace():
    # Each independent, one-pixel image reserves four bytes through release.
    events = [
        (1, "demand", "a", "", 0), (1, "demand", "b", "", 0),
        (1, "request", "a", "", 4), (2, "read", "a", "", 4),
        (2, "request", "b", "", 8), (2, "gpu_ready", "a", "A", 8),
        (3, "bind", "a", "A", 8), (3, "read", "b", "", 8),
        (3, "gpu_ready", "b", "B", 8), (4, "bind", "b", "B", 8),
    ]
    return [
        dict(frame=str(frame), event=event, texture=slot, main_mip="0", portal_mip="",
             mip="0", width="1", height="1", mip_count="1", start="0", end="4",
             logical_bytes="4", read_bound="4", payload_bytes_read="4" if event == "read" else "0",
             gpu_texture=gpu, gpu_reserved_bytes=str(reserved), gpu_budget="8", read_budget="4")
        for frame, event, slot, gpu, reserved in events
    ]


class TexturePipelineTests(unittest.TestCase):
    def test_overlapping_distinct_slots_and_unfinished_cut(self):
        rows = paired_trace()
        result = replay(rows, "pair", require_settled=True)
        self.assertEqual(result["overlaps"], [
            dict(line=6, frame=2, reader_texture="b", reader_mip=0, upload_texture="a", upload_mip=0)
        ])
        self.assertEqual((result["peak_reserved"], result["peak_read_reserved"]), (8, 4))
        cut = replay(rows[:6], "active")
        self.assertEqual((cut["pending_upload"]["gpu"], cut["pending_read"]["texture"]), ("A", "b"))
        with self.assertRaisesRegex(SystemExit, "unfinished"):
            replay(rows[:6], "active", require_settled=True)

    def test_illegal_overlap_or_allocation_rejected(self):
        for name, index, change, reason in [
            ("same slot", 4, {"texture": "a"}, "already uploading"),
            ("second read", 3, {"event": "request", "payload_bytes_read": "0"}, "second simultaneous texture reader"),
            ("second upload", 5, {"event": "read", "texture": "b", "gpu_texture": "", "payload_bytes_read": "4"},
             "second simultaneous texture upload"),
            ("no read reservation", 4, {"gpu_reserved_bytes": "4"}, "reservations disagree"),
            ("wrong bind", 9, {"gpu_texture": "A"}, "exact GPU image"),
        ]:
            with self.subTest(name=name):
                rows = paired_trace()
                rows[index].update(change)
                with self.assertRaisesRegex(SystemExit, reason):
                    replay(rows, "invalid")


if __name__ == "__main__":
    unittest.main()
