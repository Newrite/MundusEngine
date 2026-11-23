import csv
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from lighting_package_ledger import SHADOW_ATLAS
from test_lighting_package_ledger import GRAPH, header, raw, witness
from verify_shadow_atlas_attribution import ENCODED, TIMING, UPLOAD, read_log, upload_receipt, verify


PRODUCER = "2026-11-23T00:00:00Z  INFO mundus_viewer::render::shadow_lod::tile_producer: "
RECEIVER = PRODUCER.replace("tile_producer", "tile_atlas_gpu")
UPLOAD_LOG = (f"{RECEIVER}{UPLOAD} app_frame=15 camera=25 table_bytes=224 reset_bytes=8 selection_bytes=8 "
              "before_queue=1 before_submit=40 after_queue=1 after_submit=40")


def chunk(job=12, frame=15, recorded="true", readback="true"):
    return (f"{PRODUCER}{ENCODED} job_id={job} app_frame={frame} camera=25 atlas_generation=3 "
            f"tile_x=-2 tile_y=7 layer=0 issued_frame=80 depth_recorded={recorded} readback={readback}")


def timing(job=12, ticks="31, 33, 38, 44", accepted="false"):
    return (f"{PRODUCER}{TIMING} tile_x=-2 tile_y=7 layer=0 issued_frame=80 "
            f"raw_ticks=[{ticks}] timestamp_period_ns=1.0 accepted={accepted} job_id={job}")


def write(path, rows):
    with path.open("w", newline="", encoding="utf-8") as stream:
        fields = dict.fromkeys(k for row in rows for k in row)
        writer = csv.DictWriter(stream, fieldnames=fields)
        writer.writeheader()
        writer.writerows(rows)


def fixture(case, log):
    route = case / "route"
    route.mkdir()
    (case / "viewer.stderr.log").write_text("\n".join(log) + "\n", encoding="utf-8")
    span_rows = [raw("camera_schedule", "camera_schedule", 0, 22, 63),
                 raw(SHADOW_ATLAS, SHADOW_ATLAS, 1, 28, 49, "12"),
                 raw(SHADOW_ATLAS, SHADOW_ATLAS, 2, 51, 56, "13")]
    stamp = {"flight_row": 1, "render_serial": 22}
    write(route / "gpu_pass_rows.csv",
          [header() | {"span_count": "3", "app_frame": "15"} | stamp]
          + [s | stamp for s in span_rows])
    write(route / "gpu_view_rows.csv", [witness(s, "main_eye") | {"camera": "25"} | stamp for s in span_rows])
    write(route / "gpu_frame_timing.csv", [GRAPH | stamp])
    write(route / "flight.csv", [dict(space="coastal", elapsed_ms=0, actual_x=0, actual_y=1,
                                     actual_z=2, actual_qx=0, actual_qy=0, actual_qz=0, actual_qw=1)])
    write(route / "frame_timeline.csv",
          [dict(record_type="frame", flight_row=1, render_status="complete", gpu_request="queued")])


class AtlasAttributionTest(unittest.TestCase):
    def test_rejected_commands_are_charged_once_and_upload_bytes_are_exact(self):
        with TemporaryDirectory() as directory:
            case = Path(directory)
            fixture(case, [UPLOAD_LOG, chunk(), chunk(13, recorded="false", readback="false"),
                           timing(), chunk(14, 16)])
            out = case / "out"
            report = verify(case, out)
            self.assertEqual(report["atlas_chunks"]["gpu_time_ns"], 26)
            self.assertEqual(report["atlas_chunks"]["statuses"], {"confirmed": 2, "missing_raw_packet": 1})
            self.assertEqual(report["atlas_chunks"]["confirmed_outcomes"], {"rejected": 2})
            self.assertEqual(report["receiver_uploads"]["attributed_bytes"],
                             {"table_bytes": 224, "reset_bytes": 8, "selection_bytes": 8, "queue_write_bytes": 232})
            self.assertIsNone(report["receiver_uploads"]["gpu_time_ns"])
            first, second, missing, upload = map(json.loads, (out/"atlas-attempts.jsonl").read_text().splitlines())
            self.assertEqual((first["tile_x"], first["layer"], first["app_frame"], first["submission"]),
                             (-2, 0, 15, 41))
            self.assertEqual(first["tile_query_ticks"], [31, 33, 38, 44])
            self.assertEqual(second["gpu_time_ns"], 5)
            self.assertIsNone(missing["gpu_time_ns"])
            self.assertEqual(upload["submission"], 41)

    def test_receiver_attribution_requires_the_immediate_confirmed_submit(self):
        _, _, uploads, _ = read_log([UPLOAD_LOG])
        upload = uploads[15]
        frame = header() | {"render_serial": "22", "flight_row": "4", "status": "pending_at_exit", "app_frame": "15"}
        self.assertEqual(upload_receipt(upload, frame)["status"], "confirmed")
        for changed_upload, changed_frame in (({"before_queue": 2}, {}), ({"after_submit": 41}, {}),
                ({}, {"submission_id": "42"}), ({}, {"submission_status": "unconfirmed"})):
            row = upload_receipt(upload | changed_upload, frame | changed_frame)
            self.assertEqual(row["status"], "unconfirmed_queue_serial")
            self.assertEqual(row["queue_write_bytes"], 232)
            self.assertIsNone(row["gpu_time_ns"])
            self.assertNotIn("submission", row)

    def test_foreign_frame_or_outside_timestamp_cannot_claim_a_tile(self):
        for logs, reason in (([chunk().replace("camera=25", "camera=99"),
                               chunk(13, recorded="false", readback="false")], "frame, camera"),
                             ([chunk(frame=18), chunk(13, recorded="false", readback="false")], "frame, camera"),
                             ([chunk(), timing(ticks="25, 33, 38, 44"),
                               chunk(13, recorded="false", readback="false")], "query outside")):
            with self.subTest(reason=reason), TemporaryDirectory() as directory:
                case = Path(directory)
                fixture(case, logs)
                with self.assertRaisesRegex(ValueError, reason):
                    verify(case, case / "out")

    def test_historical_timing_alone_cannot_claim_a_job_or_upload(self):
        chunks, timings, uploads, untagged = read_log([timing(0), timing().partition(" job_id")[0]])
        self.assertEqual((chunks, timings, uploads, untagged), ({}, {}, {}, 2))
        with self.assertRaisesRegex(ValueError, "without a command receipt"):
            read_log([timing()])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            read_log([chunk(), chunk()])


if __name__ == "__main__":
    unittest.main()
