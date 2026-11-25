import unittest

from verify_portal_lab_textures import observatory_departed, replay


def row(frame, event, texture, gpu="", reserved=0, *, main="0", portal="", mip="0",
        width=1, levels=1, start=0, end=4, allowance=64, read_budget=16, read_bound=None,
        read_window=2, upload_window=4):
    logical = end - start
    return dict(frame=str(frame), event=event, texture=texture, main_mip=main, portal_mip=portal,
                mip=mip, width=str(width), height=str(int(bool(mip))),
                mip_count=str(levels), start=str(start), end=str(end),
                logical_bytes=str(logical), read_bound=str(logical if read_bound is None else read_bound),
                payload_bytes_read=str(logical if event in {"read", "discard_read"} else 0),
                gpu_texture=gpu, gpu_reserved_bytes=str(reserved), gpu_budget=str(allowance),
                read_budget=str(read_budget), read_window=str(read_window),
                upload_window=str(upload_window))


def paired_trace():
    # Each independent, one-pixel image reserves four bytes through release.
    events = [
        (1, "demand", "a", "", 0), (1, "demand", "b", "", 0),
        (1, "request", "a", "", 4), (2, "read", "a", "", 4),
        (2, "request", "b", "", 8), (2, "gpu_ready", "a", "A", 8),
        (3, "bind", "a", "A", 8), (3, "read", "b", "", 8),
        (3, "gpu_ready", "b", "B", 8), (4, "bind", "b", "B", 8),
    ]
    return [row(*event, allowance=8, read_budget=4) for event in events]


def pressure_request():
    def level_zero(frame, event, gpu="", reserved=0, portal=""):
        return row(frame, event, "a", gpu, reserved, portal=portal, width=2, levels=2, end=12)

    rows = [
        level_zero(1, "demand"), level_zero(1, "request", reserved=12),
        level_zero(2, "read", reserved=12), level_zero(3, "gpu_ready", "A", 12),
        level_zero(4, "bind", "A", 12),
        row(5, "request_pressure_downgrade", "a", reserved=16, mip="1", start=8, end=12),
        row(6, "demand", "b", reserved=16, main="", portal="0"),
    ]
    return rows, level_zero


class TexturePipelineTests(unittest.TestCase):
    def test_observatory_must_use_then_unbind_its_gpu_image(self):
        used = row(1, "material_portal", "solar", "A", main="", portal="0")
        leave = row(2, "texture_standby", "solar", "A", main="")
        for event in ("texture_standby", "evict"):
            self.assertTrue(observatory_departed([used, {**leave, "event": event}]))
        for events in ([], [leave], [used], [used, {**leave, "gpu_texture": "B"}],
                       [used, {**leave, "portal_mip": "1"}], [used, leave, {**used, "event": "texture_reuse"}]):
            self.assertFalse(observatory_departed(events))

    def test_overlapping_distinct_slots_and_unfinished_cut(self):
        rows = paired_trace()
        result = replay(rows, "pair", require_settled=True)
        self.assertEqual(result["overlaps"], 1)
        self.assertEqual((result["peak_reserved"], result["peak_read_reserved"]), (8, 4))
        cut = replay(rows[:6], "active")
        self.assertEqual(cut["pending_uploads"][0]["gpu"], "A")
        self.assertEqual(cut["pending_reads"][0]["texture"], "b")
        with self.assertRaisesRegex(SystemExit, "unfinished"):
            replay(rows[:6], "active", require_settled=True)

    def test_illegal_overlap_or_allocation_rejected(self):
        for name, index, change, reason in [
            ("same slot", 4, {"texture": "a"}, "already reading or uploading"),
            ("regressed frame", 4, {"frame": "1"}, "texture frame regressed"),
            ("payload exceeds range", 3, {"payload_bytes_read": "5"}, "invalid VFS range read"),
            ("upload batch exceeds byte budget", 5,
             {"event": "read", "texture": "b", "gpu_texture": "", "payload_bytes_read": "4"},
             "upload staging wave exceeds byte budget"),
            ("no read reservation", 4, {"gpu_reserved_bytes": "4"}, "reservations disagree"),
            ("wrong bind", 9, {"gpu_texture": "A"}, "exact GPU image"),
        ]:
            with self.subTest(name=name):
                rows = paired_trace()
                rows[index].update(change)
                with self.assertRaisesRegex(SystemExit, reason):
                    replay(rows, "invalid")

    def test_read_window_counts_independent_slots(self):
        rows = [row(1, "demand", slot) for slot in ("a", "b", "c")]
        rows.append(row(1, "request", "a", reserved=4))
        rows.append(row(2, "request", "b", reserved=8))
        self.assertEqual(len(replay(rows, "window")["pending_reads"]), 2)
        rows.append(row(3, "request", "c", reserved=12))
        with self.assertRaisesRegex(SystemExit, "read window exceeded"):
            replay(rows, "full window")

    def test_same_frame_requests_and_staging_within_budget(self):
        rows = [row(1, "demand", slot, read_budget=8) for slot in ("a", "b")]
        rows += [
            row(1, "request", "a", reserved=4, read_budget=8),
            row(1, "request", "b", reserved=8, read_budget=8),
            row(2, "read", "a", reserved=8, read_budget=8),
            row(2, "read", "b", reserved=8, read_budget=8),
        ]
        self.assertEqual(len(replay(rows, "batch")["pending_uploads"]), 2)
        for entry in rows:
            entry["read_budget"] = "7"
        with self.assertRaisesRegex(SystemExit, "request wave exceeds read budget"):
            replay(rows, "over-budget batch")

    def test_pressure_replacement_survives_other_slots_demand_change(self):
        rows, level_zero = pressure_request()
        rows += [
            level_zero(6, "demand", "A", 16, portal="0"),
            row(7, "read", "a", reserved=16, portal="0", mip="1", start=8, end=12),
            row(8, "gpu_ready", "a", "B", 16, portal="0", mip="1", start=8, end=12),
            level_zero(9, "retire", "A", 16, portal="0"),
            row(9, "downgrade_pressure", "a", "B", 16, portal="0", mip="1", start=8, end=12),
            level_zero(10, "gpu_release", "A", 16, portal="0"),
            row(11, "material_main", "a", "B", 4, portal="0", mip="1", start=8, end=12,
                allowance=4),
        ]
        result = replay(rows, "pressure", require_settled=True)
        self.assertEqual(result["tiers"], {("a", "downgrade")})
        self.assertEqual(result["limited"], set())
        self.assertEqual(result["peak_reserved"], 16)
        request = level_zero(12, "request", reserved=16, portal="0")
        warm = replay([*rows, request], "upgrade from an incumbent")
        self.assertFalse(warm["pending_reads"][0]["after_release"])

        rows[-1]["gpu_reserved_bytes"] = "17"
        with self.assertRaisesRegex(SystemExit, "reservations disagree"):
            replay(rows, "unattributed bytes")

    def test_pressure_replacement_goes_stale_when_its_main_view_leaves(self):
        rows, level_zero = pressure_request()
        demand = level_zero(6, "demand", "A", 16, portal="0")
        demand["main_mip"] = ""
        rows.append(demand)
        rows.append(row(7, "discard_read", "a", reserved=12,
                        main="", portal="0", mip="1", start=8, end=12))
        replay(rows, "discard pressure", require_settled=True)

        rows[-1].update(event="read", gpu_reserved_bytes="16")
        with self.assertRaisesRegex(SystemExit, "stale reader published"):
            replay(rows, "stale pressure completed")

    def test_reuse_of_rg8_tail_keeps_the_existing_charge(self):
        def normal(frame, event, gpu="", reserved=0, main="0", mip="0"):
            return row(frame, event, "normal", gpu, reserved, main=main, mip=mip, end=2)

        rows = [
            normal(1, "demand"), normal(1, "request", reserved=2),
            normal(2, "read", reserved=2), normal(3, "gpu_ready", "A", 2),
            normal(4, "bind", "A", 2),
            row(5, "demand", "normal", "A", 2, main="", mip="", width=0, levels=0, end=0),
            normal(5, "texture_standby", "A", 2, main=""),
            normal(6, "demand", reserved=2), normal(6, "texture_reuse", "A", 2),
        ]
        result = replay(rows, "reuse", require_settled=True)
        self.assertEqual(result["read_bytes"], 2)
        self.assertEqual(result["peak_reserved"], 2)
        rows[-1]["gpu_texture"] = "B"
        with self.assertRaisesRegex(SystemExit, "matching standby image"):
            replay(rows, "wrong standby")

    def test_mip_refinement_survives_demand_change_and_satisfies_later_coarser_demand(self):
        def fine(frame, event, gpu="", reserved=32, main="0"):
            return row(frame, event, "a", gpu, reserved, main=main, width=4,
                       levels=3, end=28, read_budget=32)

        def coarse(frame, event, gpu="", reserved=4, main="2"):
            return row(frame, event, "a", gpu, reserved, main=main, mip="2",
                       start=24, end=28, read_budget=32)

        rows = [
            coarse(1, "demand", reserved=0), coarse(1, "request"), coarse(2, "read"),
            coarse(3, "gpu_ready", "A"), coarse(4, "bind", "A"),
            fine(5, "demand", "A", 4), fine(5, "request"), fine(6, "read"),
            row(7, "demand", "a", "A", 32, main="1", mip="1", width=2, levels=2,
                start=16, end=28, read_budget=32),
            fine(7, "gpu_ready", "B", main="1"),
            coarse(8, "texture_standby", "A", 32, main="1"),
            fine(8, "upgrade", "B", main="1"),
            coarse(9, "demand", "B", 32),
        ]
        result = replay(rows, "sufficient tail", require_settled=True)
        self.assertEqual(result["sufficient_tails"], {"a"})
        self.assertEqual(result["tiers"], {("a", "upgrade")})
        rows.append(coarse(9, "request", reserved=36))
        with self.assertRaisesRegex(SystemExit, "ordinary request did not refine"):
            replay(rows, "redundant downgrade")


if __name__ == "__main__":
    unittest.main()
