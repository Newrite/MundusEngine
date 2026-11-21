import unittest

from analyze_terrain_holds import Pages, RetentionReplay, replay


def event(name, generation, frame=1, x=0):
    return dict(event=name, lod="coarse", edit_epoch="0", generation=generation,
                frame=frame, page_x=x, page_z=0, space="yard")


def lifecycle(x):
    return [event(step, x + 1, x=x) for step in ("request", "read", "uploaded", "gpu_ready")]


def row(leg, guard, coarse, have):
    return dict(space="yard", leg=leg, guard=guard, coarse=coarse, proposed_x=1, proposed_z=0,
                proposed_required=3, proposed_confirmed=have, actual_x=0, actual_z=0,
                required=2, confirmed=2, room_ready_before="true", frame_interval_ms=12)


class GuardReplayTests(unittest.TestCase):
    def test_guard_precedes_same_row_publication(self):
        rows = [row(0, "startup", 2, 0), row(1, "held", 3, 2)]
        events = [*lifecycle(0), event("attach", 1), *lifecycle(1), event("attach", 2, x=1),
                  *lifecycle(2), event("attach", 3, frame=2, x=2)]
        result = replay(rows, events, (0, 0), 1, (3, 1))
        self.assertEqual(result["held_rows_all_missing_gpu_ready_and_attached_this_update"], 1)
        self.assertEqual(result["holds"][0]["missing"], [{"page": (2, 0), "pending": {3: "gpu_ready"},
                                                         "resident_after_update": 3}])
        with self.assertRaisesRegex(ValueError, "proposed coverage"):
            replay([rows[0], {**rows[1], "proposed_confirmed": 3}], events, (0, 0), 1, (3, 1))
        with self.assertRaisesRegex(ValueError, "resident count"):
            replay([{**rows[0], "coarse": 3}, rows[1]], events, (0, 0), 1, (3, 1))

    def test_pre_motion_event_changes_proposed_coverage_before_the_guard(self):
        rows = [row(0, "startup", 2, 0), row(1, "accepted", 3, 3)]
        events = [*lifecycle(0), event("attach", 1), *lifecycle(1), event("attach", 2, x=1),
                  *lifecycle(2), {**event("attach", 3, frame=2, x=2), "before_motion": "true"}]
        result = replay(rows, events, (0, 0), 1, (3, 1))
        self.assertEqual(result["pre_motion_attachments"], 1)
        self.assertEqual(result["accepted_rows_with_pre_motion_attachments"], 1)
        self.assertEqual(result["held_rows"], 0)
        with self.assertRaisesRegex(ValueError, "unexpected pre-motion event"):
            replay(rows, [*events[:-1], {**events[-1], "event": "request"}], (0, 0), 1, (3, 1))

    def test_retention_replay_counts_only_prior_retired_allocations_within_budget(self):
        replay = RetentionReplay(10)
        def emit(step, gen, x):
            replay.event({**event(step, gen, x=x), "logical_bytes": "3", "page_gpu_bytes": "6",
                          "gpu_reserved_bytes": "20"})
        emit("retire", 1, 0)
        emit("retire", 2, 1)
        emit("request", 3, 0)
        emit("request", 4, 1)
        replay.guard(2, [{"page": (1, 0), "pending": {4: "uploaded"}}])
        replay.guard(2, [{"page": (0, 0), "pending": {3: "gpu_ready"}}])
        self.assertEqual((replay.hits, replay.bytes, replay.peak), (1, 0, 6))
        self.assertEqual(replay.report()["eligible_holds_with_unconfirmed_page_by_leg"], {2: 1})
        emit("discard", 4, 1)
        self.assertFalse(replay.candidate)

        replay = RetentionReplay(12)
        emit("retire", 1, 0)
        emit("retire", 2, 1)
        replay.event({**event("retire", 3, x=2), "page_gpu_bytes": 12, "gpu_reserved_bytes": 24})
        self.assertEqual(dict(replay.cached), {(0, 0): 6, (1, 0): 6})

    def test_native_cache_requires_original_generation_material_and_charge(self):
        def emit(page, step, gen=1, handle="a", idle=0):
            page.event({**event(step, gen), "material_handle": handle, "page_gpu_bytes": "12",
                        "retained_coarse_bytes": idle, "gpu_reserved_bytes": 12})
        def populated():
            page = Pages()
            for step in ("request", "read", "uploaded", "gpu_ready", "attach"):
                emit(page, step)
            emit(page, "retain", idle=12)
            return page
        page = populated()
        emit(page, "attach")
        self.assertEqual((page.reused, page.peak_retained, page.retained_bytes), (1, 12, 0))
        emit(page, "retain", idle=12)
        emit(page, "retire_retained")
        self.assertEqual(page.released_retained, {1: ((0, 0), "a", 12)})
        with self.assertRaisesRegex(ValueError, "inactive reservation mismatch"):
            page.event({**event("hold", 2), "lod": "fine", "retained_coarse_bytes": 0,
                        "gpu_reserved_bytes": 0})
        emit(page, "gpu_release")
        self.assertFalse(page.released_retained)
        for step, gen, handle, pattern in [
                ("attach", 2, "a", "generation, material or charge changed"),
                ("attach", 1, "b", "generation, material or charge changed"),
                ("request", 2, "b", "duplicate read"),
                ("gpu_release", 1, "a", "released retained")]:
            with self.assertRaisesRegex(ValueError, pattern):
                emit(populated(), step, gen, handle, idle=12)
        with self.assertRaisesRegex(ValueError, "inactive reservation mismatch"):
            emit(populated(), "attach", idle=12)

    def test_release_of_old_allocation_preserves_replacement(self):
        pages = Pages()
        for e in [*lifecycle(0), event("attach", 1), event("retire", 1), event("request", 2),
                  event("gpu_release", 1)]:
            pages.event(e)
        self.assertEqual(pages.pending[(0, 0)], {2: "request"})
        with self.assertRaisesRegex(ValueError, "uploaded"):
            pages.event(event("uploaded", 2))
        with self.assertRaisesRegex(ValueError, "gpu_ready"):
            pages.event(event("gpu_ready", 1))


if __name__ == "__main__":
    unittest.main()
