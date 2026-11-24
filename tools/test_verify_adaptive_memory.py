"""Native trace fixtures for the pressure verifier and its negative controls."""

import json
from pathlib import Path
import tempfile
import unittest

from verify_adaptive_memory import HOST_COUNTERS, METRICS, ROUTE, pressure_report


class PressureEvidenceTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        phases = ["baseline", "pressure", "recovery", "pressure", "recovery"]
        caps = [None, 70, None, 60, None]
        self.stages = [dict(name=f"stage-{index}", phase=phase, streaming_limit_bytes=cap, hold_frames=10)
                       for index, (phase, cap) in enumerate(zip(phases, caps, strict=True))]
        self.route = self.root / "route.json"
        self.route.write_text(json.dumps(dict(ready_timeout_ms=1000, stages=self.stages)), encoding="utf-8")

    def write_log(self, mode, transform=lambda events: None, placements=50, *, stages=None, states=None):
        def event(kind, frame, limit, texture, mesh, released, replacements, confirmed, retiring, **fields):
            return dict.fromkeys(METRICS, 0) | dict(
                event=kind, mode=mode, room="room", translation=[1, 2, 3], rotation=[0, 0, 0, 1],
                world_ready=True, frame=frame, elapsed_ms=frame * 10, limit=limit, hard_limit=200,
                texture=texture, mesh=mesh, reserved=texture + mesh, released=released,
                replacements=replacements, confirmed=confirmed, texture_confirmed=confirmed - 40, mesh_confirmed=40,
                retiring=retiring,
            ) | fields

        stages = self.stages if stages is None else stages
        if states is None:
            states = [(60, 40, 0, 0, 100, 0), (60, 40, 0, 0, 100, 5), (45, 25, 50, 1, 120, 2),
                      (60, 40, 53, 1, 150, 0), (40, 20, 113, 1, 170, 0), (60, 40, 113, 1, 210, 0)]
        events = [event("ready", 0, 150, *states[0])]
        for index, stage in enumerate(stages):
            fields = dict(stage=index, name=stage["name"], phase=stage["phase"],
                          requested=stage["streaming_limit_bytes"])
            limit = fields["requested"] or 150
            start = event("start", index * 11, limit, *states[index], **fields)
            end = event("end", index * 11 + 10, limit, *states[index + 1],
                        held_frames=10, held_ms=100, **fields)
            keys = ("released", "replacements", "confirmed", "texture_confirmed", "mesh_confirmed")
            end["delta"] = {key: end[key] - start[key] for key in keys}
            events.extend((start, end))
        events.append(event("complete", events[-1]["frame"], 150, *states[-1]))
        transform(events)
        log = self.root / (mode + ".log")
        lines = [
            "INFO mundus_viewer::memory: memory adapter selected name=GPU backend=Vulkan",
            "INFO mundus_viewer::stream: GPU ready room view=main shadows_enabled=true",
            f"INFO mundus_viewer::stream: mounted effective packed placements space=room source_epoch=x placements={placements}"
            if mode == "game" else
            f"INFO mundus_viewer::stream: static_mesh_batches event=gpu_ready space=room batches=0 instances=0 "
            f"mesh_draws={placements} mesh_placements={placements} reserved_bytes=0",
        ]
        lines.extend(f"INFO mundus_viewer::memory::pressure_route: {ROUTE}{json.dumps(event)}" for event in events)
        log.write_text("\n".join(lines) + "\n", encoding="utf-8")
        return log

    def test_matches_two_pressure_recovery_cycles(self):
        result = pressure_report(self.route, self.write_log("game"), self.write_log("editor"))
        self.assertTrue(result["verified"], result["findings"])
        constrained = result["runs"]["editor"]["stages"][1]
        self.assertEqual(constrained["released_after_fence_bytes"], 50)
        self.assertEqual(constrained["minimum_newly_retired_bytes_released"], 45)
        self.assertEqual(constrained["end"]["retiring"], 2)
        self.assertEqual(constrained["replacement_count"], 1)

    def test_rejects_unexercised_or_unmatched_evidence(self):
        game = self.write_log("game")
        cases = [
            (lambda events: events.pop(), 50, "event sequence"),
            (lambda events: events[3].update(reserved=70, texture=45, mesh=25), 50, "no outstanding pressure"),
            (lambda events: events[4].update(retiring=71), 50, "do not reconcile with reservations"),
            (lambda events: events[4].update(reserved=71, texture=46), 50, "end still exceeds the admission target"),
            (lambda events: events[5].update(retiring=0), 50, "retiring bytes disappeared"),
            (lambda events: events[4].update(limit=60, texture=35, reserved=60), 50, "requested cap did not bind"),
            (lambda events: events[6].update(texture=45, mesh=25, reserved=70, pending=2),
             50, "no confirmed live residency"),
            (lambda events: events[6].update(translation=[2, 2, 3]), 50, "camera or room changed"),
            (lambda events: None, 0, "populated mesh placements"),
            (lambda events: None, 51, "differ in placements"),
        ]
        for transform, placements, expected in cases:
            with self.subTest(expected=expected):
                editor = self.write_log("editor", transform, placements)
                result = pressure_report(self.route, game, editor)
                self.assertFalse(result["verified"])
                self.assertIn(expected, " ".join(result["findings"]))

    def test_rejects_fenced_release_shortfall_during_recovery(self):
        def carry_retirement_into_next_window(events):
            for index in (4, 5, 6, 7):
                events[index]["retiring"] = 4

        result = pressure_report(self.route, self.write_log("game"),
                                 self.write_log("editor", carry_retirement_into_next_window))
        self.assertFalse(result["verified"])
        self.assertEqual(result["findings"], [
            "editor: stage-2: fenced releases did not cover the opening retirement bytes within the stage window",
        ])

    def test_rejects_pressure_with_only_enough_release_for_opening_retirement(self):
        def release_only_opening_retirement(events):
            events[4]["delta"]["released"] = 5
            for event in events[4:]:
                event["released"] -= 45

        result = pressure_report(self.route, self.write_log("game"),
                                 self.write_log("editor", release_only_opening_retirement))
        self.assertFalse(result["verified"])
        self.assertEqual(result["findings"], ["editor: stage-1: no new fenced release during pressure"])

    def test_rejects_pressure_without_a_replacement_witness(self):
        def remove_replacements(events):
            for event in events:
                event["replacements"] = 0
                if event["event"] == "end":
                    event["delta"]["replacements"] = 0

        result = pressure_report(self.route, self.write_log("game"), self.write_log("editor", remove_replacements))
        self.assertFalse(result["verified"])
        self.assertIn("editor: no successful active replacement during pressure", result["findings"])

    def host_route(self, transform=lambda events: None, *, extra_gpu_cap=None):
        stages = [*self.stages[:2], self.stages[3] | {"streaming_limit_bytes": None, "host_limit_bytes": 8},
                  self.stages[4]]
        states = [(60, 40, 0, 0, 100, 0), (60, 40, 0, 0, 100, 5), (45, 25, 50, 1, 120, 2),
                  (47, 26, 53, 1, 125, 0), (60, 40, 53, 1, 150, 0)]
        stage_charges = [(5, 1, 0), (4, 2, 2), (3, 8, 2), (1, 1, 4), (0, 0, 9)]
        if extra_gpu_cap is not None:
            stages.extend([self.stages[3] | {"name": "extra-shrink", "streaming_limit_bytes": extra_gpu_cap},
                           self.stages[4] | {"name": "extra-restore"}])
            states.extend([(40, 20, 113, 2, 170, 0), (60, 40, 113, 2, 210, 0)])
            stage_charges.extend([(2, 1, 0), (0, 0, 9)])
        self.route.write_text(json.dumps(dict(ready_timeout_ms=1000, stages=stages)), encoding="utf-8")

        def with_host(events):
            for index, event in enumerate(events):
                stage = event.get("stage")
                pending, uploading, retained = stage_charges[index // 2]
                if stage == 2:
                    event["requested_host"] = 8
                event["host"] = dict(limit=8 if stage == 2 else 128, reserved=pending + uploading + retained,
                                     pending=pending, uploading=uploading, retained=retained, retiring=0,
                                     committed=retained, unified_limit=None, unified_hard_limit=None)
                if event["event"] == "end":
                    before, after = events[index - 1]["host"], event["host"]
                    peak = max(before["reserved"], after["reserved"])
                    event["host_window"] = dict(
                        peak_reserved=peak, peak_pending=max(before["pending"], after["pending"]),
                        peak_transient=max(before["pending"] + before["uploading"],
                                           after["pending"] + after["uploading"]),
                        peak_post_carry_reserved=after["reserved"] if stage == 2 else peak,
                        admitted_bytes=12 if stage == 3 else 0,
                        denied_attempts=2 if stage == 2 else 0,
                        upload_completed_bytes=8 if stage == 3 else before["uploading"],
                    )
            transform(events)
            counters = dict.fromkeys(HOST_COUNTERS, 0)
            for event in events:
                for key in counters:
                    counters[key] += event.get("host_window", {}).get(key, 0)
                event["host"].update(counters)

        game = self.write_log("game", stages=stages, states=states, transform=with_host)
        editor = self.write_log("editor", stages=stages, states=states, transform=with_host)
        return pressure_report(self.route, game, editor, host_pressure=True)

    def test_host_pressure_accepts_opening_carry_then_maps_uploads_on_recovery(self):
        result = self.host_route()
        self.assertTrue(result["verified"], result["findings"])
        clamped = result["runs"]["editor"]["stages"][2]
        self.assertEqual(clamped["host_start"]["reserved"], 13)
        self.assertEqual(clamped["host_window"]["peak_post_carry_reserved"], 6)
        self.assertEqual(clamped["host_window"]["admitted_bytes"], 0)

    def test_host_pressure_checks_an_appended_gpu_pair(self):
        result = self.host_route(extra_gpu_cap=60)
        self.assertTrue(result["verified"], result["findings"])
        self.assertEqual([stage["requested"] for stage in result["runs"]["editor"]["stages"][-2:]], [60, None])

        result = self.host_route(lambda events: events[10].update(limit=59), extra_gpu_cap=60)
        self.assertFalse(result["verified"])
        self.assertIn("editor: extra-shrink: requested cap did not bind the admission target", result["findings"])

        result = self.host_route(lambda events: events[11]["host"].update(limit=8), extra_gpu_cap=60)
        self.assertFalse(result["verified"])
        self.assertIn("editor: host cap was active outside its pressure stage", result["findings"])

        with self.assertRaisesRegex(ValueError, "GPU pressure must request a distinct cap"):
            self.host_route(extra_gpu_cap=70)

    def test_host_pressure_rejects_incomplete_or_unisolated_evidence(self):
        cases = [
            (lambda events: events.pop(), "native event sequence differs"),
            (lambda events: events[5].update(requested_host=9), "requested host cap differs"),
            (lambda events: events[6]["host"].update(reserved=5), "host charge does not reconcile"),
            (lambda events: events[6]["host"].update(limit=7), "requested host cap did not bind"),
            (lambda events: events[5].update(limit=70), "GPU admission ceiling did not lift"),
            (lambda events: events[5]["host"].update(unified_limit=80, unified_hard_limit=100),
             "unified admission had no headroom"),
            (lambda events: events[6]["host_window"].update(peak_transient=12), "transient peak exceeded"),
            (lambda events: events[6]["host_window"].update(peak_post_carry_reserved=9), "cap after opening carry"),
            (lambda events: events[6]["host_window"].update(denied_attempts=0), "no actionable host admission denial"),
            (lambda events: events[6]["host_window"].update(upload_completed_bytes=0),
             "uploading bytes disappeared without completion"),
            (lambda events: events[8]["host_window"].update(admitted_bytes=0), "no host admission and mapped upload"),
            (lambda events: events[8].update(texture=47, mesh=53), "no confirmed live texture and GPU byte recovery"),
        ]
        for transform, expected in cases:
            with self.subTest(expected=expected):
                result = self.host_route(transform)
                self.assertFalse(result["verified"])
                self.assertIn(expected, " ".join(result["findings"]))


if __name__ == "__main__":
    unittest.main()
