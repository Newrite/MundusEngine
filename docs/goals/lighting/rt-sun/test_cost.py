"""Tiny raw recorder cases for the frame, owner, resource and interval joins."""
import copy
import json
from pathlib import Path
import tempfile
import unittest

from cost import measure


def span(label, start, end, *, camera=None, producer=None, job=None):
    return {"label":label,"begin":start,"end":end,"status":"ok","camera":camera,
            "role":"main_eye" if camera else None,"producer":producer,"job":job}


def fixture():
    builds = {"job":1,"blas_built":2,"blas_referenced":2,"tlas_instances":3,
              "handles":[4,5,6,7],"surface_bytes":96,"normal_bytes":384,"unknown_bytes":32}
    shared = {k:builds[k] for k in ("job","handles","surface_bytes","normal_bytes","unknown_bytes")}
    shared["tlas_handles"] = 1
    base = {"phase":"Held","proof_read":False,"direct_enabled":True,"settled":True,
            "gi_update_seen":True,"eye":2,"owner":["wall",1,0],"current_job":1,"status":"mapped",
            "omitted":0,"period_ns":1.0,"private_output_bytes":6176,"retained_shared":shared,
            "issued":[1,128,[96,16]],"shared_build":None,"gi_expected":{"rtgi_tlas":0,"rtgi_blas":0},
            "spans":[span("camera_schedule",10,50,camera=2,producer="camera_schedule"),
                     span("rt_sun_invalidate",1,5),
                     span("rt_sun_segments",20,30,camera=2,producer="rt_sun_segments",job=1)]}
    rows=[copy.deepcopy(base) for _ in range(5)]
    for i,r in enumerate(rows):
        r.update(serial=i+1,queue={"id":3,"submit":30+i})
    rows[0].update(phase="Shadowed",shared_build=builds,gi_expected={"rtgi_tlas":1,"rtgi_blas":1})
    for stage in ("rtgi_blas","rtgi_tlas"):
        rows[0]["spans"].append(span(stage,60,62,producer=stage,job=1))
    rows[2]["proof_read"]=True
    for r in rows[3:]:
        r.update(phase="SourceChanged",issued=None,retained_shared=None,current_job=None,settled=False)
        r["spans"].pop()
    rows[-1]["proof_read"]=True
    return rows


class Joins(unittest.TestCase):
    def reduce(self, rows):
        with tempfile.TemporaryDirectory() as tmp:
            p=Path(tmp)
            (p/"receiver.json").write_text(json.dumps({"certified_generation":1,"direct_enabled":True,
                                                       "held_serial":3,"stale_serial":5}))
            (p/"submissions.jsonl").write_text("\n".join(map(json.dumps,rows)))
            return measure(p, True)

    def test_live_and_cold_separate_and_readbacks_excluded(self):
        summary=self.reduce(fixture())
        self.assertEqual(summary["measurements"]["held_segment"]["n"],1)
        self.assertEqual(summary["measurements"]["cold_rtgi_tlas"]["n"],1)
        self.assertEqual(summary["measurements"]["withdrawn_reset"]["n"],1)

    def test_invalid_generation_view_submit_interval_or_reused_handles_rejected(self):
        for field, value in (("camera",91),("job",20),("begin",5),("producer","other")):
            rows=fixture()
            rows[1]["spans"][-1][field]=value
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.reduce(rows)
        for mutate in (
            lambda rows: rows[1].update(queue={"error":"queue_changed"}),
            lambda rows: rows[1]["spans"].pop(),
            lambda rows: rows[-1].update(issued=[1,128,[96,16]]),
            lambda rows: rows[0]["shared_build"].update(handles=[8,5,6,7]),
        ):
            rows=fixture()
            mutate(rows)
            with self.assertRaises(ValueError):
                self.reduce(rows)


if __name__ == "__main__":
    unittest.main()
