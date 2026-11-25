import csv
from pathlib import Path
import tempfile
import unittest

from lighting_gpu_timing import merge_ordered_intervals, union_ticks
from lighting_package_ledger import SHADOW_ATLAS, analyze, category, distribute, packet, split_graph


def header():
    return dict(record="frame", status="mapped", omitted_spans="0", span_count="0",
                period_ns="1", queue_id="1", submission_id="41", submission_status="confirmed",
                rtgi_status="ok", rtgi_expected_spans="0", rtgi_command_union_ticks="0",
                rtgi_environment_status="environment_filter_unobserved", rtgi_environment_union_ticks="",
                environment_filter_status="ok", environment_filter_union_ticks="0",
                environment_capture_action="disabled", atmosphere_lut_status="lut_pipeline_unready")


def raw(owner, path, op, b, e, job=""):
    return dict(record="span", ordinal=str(op), status="ok", begin_tick=str(b), end_tick=str(e),
                period_ns="1", kind="encoder", delta_tick=str(e-b), pending_owner=owner,
                path="render/"+path, queue_id="1" if owner else "", submission_id="41" if owner else "",
                submission_status="confirmed" if owner else "unattributed", job_id=job)


def witness(span, role):
    return dict(ordinal=span["ordinal"], path=span["path"][7:], role=role, eye="25",
                camera="46",generation="2",kind=span["kind"], period_ns="1",status="confirmed_view",
                begin_tick=span["begin_tick"], end_tick=span["end_tick"], queue_id="1",submission_id="41")


GRAPH = dict(status="ok",submitted="true",begin_tick="20",end_tick="65",period_ns="1")


class LedgerTest(unittest.TestCase):
    def test_overlapping_capture_copy_filter_and_generic_aux(self):
        f = header()
        spans = [raw("environment_map_filter","lightprobe_irradiance_map",0,10,30),
                 raw("camera_schedule","camera_schedule",1,20,80),
                 raw("","scene_cube_face_copy",2,60,70),
                 raw("camera_schedule","camera_schedule",3,90,110)]
        views = {s["ordinal"]:witness(s, "scene_cube_face_5" if i<3 else "camera")
                 for i,s in enumerate(spans) if i}
        f.update(span_count="4", environment_filter_union_ticks="20")
        m = packet(f,spans,views,GRAPH)
        self.assertEqual(m.intervals,[(10,80)])
        self.assertEqual(m.updates,m.intervals)
        self.assertEqual(union_ticks(m.components["local_probe_update"]),60)
        self.assertIn("camera_schedule/camera",m.unattributed)
        self.assertIn("unobserved/rtgi_atlas_init_and_resident_bytes",m.unattributed)
        self.assertEqual(split_graph(m.intervals,20,65),(10,45,15,1,1))
        self.assertIsNone(category("camera_schedule", "camera_schedule", {"role":"scene_cube_face_1","generation":"","eye":"5"}))

    def test_private_shadow_passes_require_physical_camera_submit_and_generation(self):
        f = header() | {"span_count":"4"}
        c2 = "shadow_overlay_c2"
        c3 = "shadow_overlay_c3"
        spans = [raw("camera_schedule","camera_schedule",0,15,100),
                 raw("","per_view_shadow_pass",1,24,68),
                 raw(c2,"per_view_shadow_pass/"+c2,2,30,40,"19"),
                 raw(c3,c3,3,64,81,"19")]
        views = {s["ordinal"]:witness(s,"main_eye") for s in spans}
        m = packet(f,spans,views,GRAPH)
        self.assertEqual(m.intervals,[(24,81)])
        self.assertEqual(m.updates,[(30,40),(64,81)])
        self.assertEqual(m.jobs,[])
        self.assertEqual([(v["cascade"],v["atlas_generation"],v["ordinal"]) for v in m.overlays],
                         [(2,19,2),(3,19,3)])
        self.assertEqual(m.components[c2],[(30,40)])
        self.assertEqual(m.components[c3],[(64,81)])
        for key,value,error in (("job_id","","generation_or_stage"),
                                ("submission_id","32","owner_submit_mismatch")):
            with self.assertRaisesRegex(ValueError,error):
                packet(f,[*spans[:3],spans[3] | {key:value}],views,GRAPH)
        with self.assertRaisesRegex(ValueError,"unconfirmed_overlay_camera"):
            packet(f,spans,{k:v for k,v in views.items() if k!="3"},GRAPH)
        no_overlay=packet(f | {"span_count":"2"},spans[:2],{k:views[k] for k in ("0","1")},GRAPH)
        self.assertEqual(no_overlay.overlays,[])
        self.assertNotIn(c2,no_overlay.components)

    def test_atomic_shadow_overlay_has_one_owned_interval_for_two_layers(self):
        owner = "shadow_overlay_pair"
        spans = [raw("camera_schedule", "camera_schedule", 0, 15, 100),
                 raw(owner, owner, 1, 30, 49, "19")]
        views = {s["ordinal"]: witness(s, "main_eye") for s in spans}
        m = packet(header() | {"span_count": "2"}, spans, views, GRAPH)
        self.assertEqual(m.intervals, [(30, 49)])
        self.assertEqual(m.updates, [(30, 49)])
        self.assertEqual(m.components[owner], [(30, 49)])
        self.assertEqual(m.overlays[0]["cascades"], [2, 3])

    def test_atlas_chunk_uses_one_owned_encoder_interval_per_job(self):
        f = header() | {"span_count": "3", "app_frame": "88"}
        spans = [raw("camera_schedule", "camera_schedule", 0, 20, 64),
                 raw(SHADOW_ATLAS, SHADOW_ATLAS, 1, 28, 54, "12"),
                 raw("", "per_view_shadow_pass", 2, 28, 34)]
        views = {s["ordinal"]: witness(s, "reflection_receiver") | {"camera": "25"} for s in spans}
        m = packet(f, spans, views, GRAPH)
        self.assertEqual(m.atlas_chunks, [{"job": 12, "camera": 25, "ordinal": 1,
                                           "begin_tick": 28, "end_tick": 54}])
        self.assertEqual(m.updates, [(28, 54)])
        self.assertEqual(m.intervals, [(28, 54)])
        with self.assertRaisesRegex(ValueError, "unconfirmed_atlas_chunk_camera"):
            packet(f, spans, {k: v | {"role": "portal_eye"} for k, v in views.items()}, GRAPH)
        other = raw(SHADOW_ATLAS, SHADOW_ATLAS, 2, 53, 60, "13")
        with self.assertRaisesRegex(ValueError, "overlapping_atlas_chunks"):
            packet(f, [*spans[:2], other], views | {"2": witness(other, "reflection_receiver") |
                   {"camera": "25"}}, GRAPH)

    def test_job_submit_join_and_uncovered_stages(self):
        f = header()
        s = raw("rtgi_blas","rtgi_blas",0,17,32,"7")
        f.update(span_count="1",rtgi_expected_spans="1",rtgi_command_union_ticks="15")
        self.assertEqual(packet(f,[s],{},GRAPH).jobs,[("rtgi_blas",7)])
        for change, match in (({"job_id":""},"missing_rtgi_job"),
                ({"submission_id":"40"},"owner_submit_mismatch")):
            with self.assertRaisesRegex(ValueError,match):
                packet(f,[s | change],{},GRAPH)
        for change, match in (({"rtgi_expected_spans":"2"},"rtgi_union_mismatch"),
                ({"rtgi_status":"pending"},"incomplete_rtgi_join"),
                ({"omitted_spans":"1"},"incomplete_raw_frame")):
            with self.assertRaisesRegex(ValueError,match):
                packet(f | change,[s],{},GRAPH)
        with self.assertRaisesRegex(ValueError,"missing_submitted_graph"):
            packet(f,[s],{},GRAPH | {"submitted":"false"})
        with self.assertRaisesRegex(ValueError,"unconfirmed_view_join"):
            packet(f,[s],{"0":witness(s,"main_eye") | {"submission_id":"42"}},GRAPH)
        with self.assertRaisesRegex(ValueError,"orphan_view_span"):
            packet(f,[s],{"9":witness(s,"main_eye")},GRAPH)

    def test_route_bins_are_execution_rows_with_independent_space_snap_and_hold(self):
        with tempfile.TemporaryDirectory() as tmp:
            route = Path(tmp)
            def write(name, rows, fields=None):
                with (route/name).open("w",newline="") as f:
                    w = csv.DictWriter(f,fields or rows[0].keys())
                    w.writeheader()
                    w.writerows(rows)
            flight, raw_rows, timings = [], [], []
            for i in range(1,6):
                flight.append(dict(space="water" if i<3 else "ice",elapsed_ms=(i-1)*4100,
                                   actual_x=0,actual_y=1,actual_z=2,actual_qx=0,actual_qy=int(i>=3),
                                   actual_qz=0,actual_qw=int(i<3)))
                timings.append(GRAPH | dict(flight_row=i,begin_tick=100*i+20,end_tick=100*i+60))
                f = header()
                b,e = (100*i+48,100*i+79) if i==2 else (100*i+30,100*i+40)
                f.update(flight_row=i,render_serial=i,submission_id=str(i*2),span_count="1",
                         environment_filter_union_ticks=e-b)
                s = raw("environment_map_filter","lightprobe_copy",0,b,e)
                raw_rows.extend([f,s|dict(flight_row=i,render_serial=i,submission_id=str(i*2))])
            write("flight.csv",flight)
            write("standing_events.csv",[
                dict(flight_row=3,elapsed_ms=8200,event="hold_started",hold="1",direction="east",cut="true"),
                dict(flight_row=5,elapsed_ms=16400,event="hold_finished",hold="1",direction="east",cut="false")])
            write("gpu_pass_rows.csv",raw_rows,sorted(set().union(*(r.keys() for r in raw_rows))))
            write("gpu_view_rows.csv",[],["flight_row","render_serial","ordinal"])
            write("gpu_frame_timing.csv",timings)
            write("frame_timeline.csv",[dict(record_type="frame",flight_row=i,render_status="complete",
                                             gpu_request="queued") for i in range(1,6)])
            run = analyze(route,route/"out")
            self.assertEqual(run["execution_cohorts"]["snap"]["rows"],1)
            self.assertEqual(run["execution_cohorts"]["hold"]["rows"],3)
            self.assertEqual(run["execution_cohorts"]["space_cross_end"]["rows"],1)
            self.assertEqual(run["execution_cohorts"]["space_cross_start"]["rows"],1)
            with (route/"out"/"frames.csv").open() as stream:
                frames = list(csv.DictReader(stream))
            self.assertEqual(frames[1]["submitted_union_ticks"],"31")
            self.assertEqual(frames[1]["execution_ticks"],"12")
            self.assertEqual(frames[2]["execution_ticks"],"29")
            self.assertEqual(run["clock_conservation"][1]["all"]["unassigned_ticks"],10)

    def test_execution_cuts_preserve_cost_across_gaps_and_queue_clocks(self):
        bins = [(5,20,60),(6,60,100),(9,130,140)]
        receipts = {}
        for q, seq in {1:[(10,29),(15,70),(70,135)],2:[(66,82)]}.items():
            assigned = {}
            receipt = distribute(merge_ordered_intervals(seq),iter(bins),lambda row,n: assigned.update(
                {row:assigned.get(row,0)+n}))
            receipts[q] = receipt
            if q == 1:
                self.assertEqual(assigned,{5:40,6:40,9:5})
                self.assertEqual(receipt,{"observed_ticks":125,"assigned_ticks":85,"unassigned_ticks":40})
        self.assertEqual(sum(r["observed_ticks"] for r in receipts.values()),141)


if __name__ == "__main__":
    unittest.main()
