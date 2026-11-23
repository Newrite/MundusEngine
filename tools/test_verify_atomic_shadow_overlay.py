import json
import unittest

from verify_atomic_shadow_overlay import CASCADES, check_attempt, physical_frame, read_log, register


class AtomicOverlay(unittest.TestCase):
    def setUp(self):
        self.prep = dict(kind="prepare", proven_opaque_c2=1, proven_opaque_c3=2,
                         atlas_texture=81, generation=7, overlay=82)
        self.discard = dict(kind="discard", expected=7, observed=7, reason="CpuBudgetExhausted",
                            attempted=[6, 0], encode_us=15, discard_us=8, elapsed_us=23)
        self.layers = [dict(kind="layer", layer=i, texture=82, excluded=10) for i in (2, 3)]
        self.armed = dict(kind="armed", submission=6, generation=7, overlay=82, atlas_texture=81,
                          c2_layer=2, c3_layer=3)
        self.headers = {row: {"render_serial": str(row+400)} for row in (1, 2, 3)}
        self.tl = dict(game_rows=3, extract_observed=3, extract_zero=0, extract_repeated=0,
                       extract_mismatch=0, game_writer_dropped=0, render_writer_dropped=0)

    def test_measured_frame_offset_and_gaps(self):
        anchors = [(2, 94)]
        self.assertEqual(register(self.headers, self.tl, anchors)[0], {93:1, 94:2, 95:3})
        self.assertEqual(register(self.headers, self.tl, [])[0], {})
        self.assertEqual(register(self.headers, self.tl | {"extract_repeated":1}, anchors)[0], {94:2})
        self.headers[1]["render_serial"] = "391"
        self.assertEqual(register(self.headers, self.tl, anchors)[0], {94:2})
        self.headers[1]["app_frame"] = "90"
        self.assertEqual(register(self.headers, self.tl | {"extract_zero":1}, anchors)[0], {90:1, 94:2})
        with self.assertRaises(ValueError):
            register(self.headers, self.tl, [(2,90)])

    def test_direct_app_frame_survives_partial_extraction_history(self):
        for row, app_frame in enumerate([807, 810, 823], 1):
            self.headers[row]["app_frame"] = str(app_frame)
        mapping, method = register(self.headers, self.tl | {"extract_repeated":4}, [])
        self.assertEqual(mapping, {807:1, 810:2, 823:3})
        self.assertEqual(method, "direct extracted MainWorld FrameCount")

    def test_discard_needs_clean_packet(self):
        ev = [self.prep, self.discard]
        self.assertEqual(check_attempt(ev, []), "discard")
        for tags in (["shadow_overlay_c2"], ["shadow_overlay_pair"]):
            with self.assertRaises(ValueError):
                check_attempt(ev, tags)
        with self.assertRaises(ValueError):
            check_attempt([self.prep, self.discard | {"expected":8}], [])
        old = [self.prep, {"kind":"legacy_reject", "expected":7, "observed":7}]
        self.assertEqual(check_attempt(old, ["shadow_overlay_c2"]), "rejected_with_submitted_replay")

    def test_armed_pair_exactly_once(self):
        ev = [self.prep, *self.layers, self.armed]
        pair = ["shadow_overlay_pair"]
        self.assertEqual(check_attempt(ev, pair, 7), "armed")
        for tags, gen in (([],7), (pair,9), (pair+pair,7), (["shadow_overlay_c2","shadow_overlay_c3"],7)):
            with self.assertRaises(ValueError):
                check_attempt(ev, tags, gen)
        with self.assertRaises(ValueError):
            check_attempt([self.prep, *reversed(self.layers), self.armed], pair, 7)

    def test_physical_owner_submit_and_ticks(self):
        overlay = dict(camera=50, eye=50, begin_tick=65, end_tick=80)
        f = dict(render_serial="13", queue="2", submission="99", graph_begin="30", graph_end="100",
                 shadow_overlay_passes=json.dumps([overlay]))
        v = dict(render_serial="13", queue_id="2", submission_id="99", camera="50", eye="50",
                 status="confirmed_view", kind="render", begin_tick="50", end_tick="60")
        views = [v | {"path":p} for p in CASCADES]
        self.assertEqual(physical_frame(f, views, ["pair"])["camera"], "50")
        for overrides in ({"camera":51}, {"eye":51}, {"begin_tick":40}, {"end_tick":101}):
            with self.assertRaises(ValueError):
                physical_frame(f | {"shadow_overlay_passes":json.dumps([overlay | overrides])}, views, ["pair"])
        for overrides in ({"submission":"6"}, {"render_serial":"2"}, {"queue":"6"}):
            with self.assertRaises(ValueError):
                physical_frame(f | overrides, views, ["pair"])
        with self.assertRaises(ValueError):
            physical_frame(f, views[:1], ["pair"])

    def test_only_exact_log_targets_qualify(self):
        log = "INFO mundus_viewer::render::shadow_lod::depth_probe::standing: c3_still_extract flight_row=12 mesh_frame=14 app_frame=15"
        reject = "DEBUG mundus_viewer::render::shadow_lod::tile_runtime::optics: cooked sun optical overlay stayed dormant and discarded its encoder frame=15 expected=2 observed=2 reason=CpuBudgetExhausted attempted=[3, 0] encode_us=5 discard_us=1 elapsed_us=6"
        a, events = read_log([log.replace("c3_still_extract", "c3_still_png_request"), log,
                              reject.replace("::optics:", "::other:"), reject])
        self.assertEqual(a, [(12,15)])
        self.assertEqual([e["kind"] for e in events[15]], ["discard"])
        self.assertEqual(events[15][0]["attempted"], [3,0])


if __name__ == "__main__":
    unittest.main()
