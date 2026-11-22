import csv
import json
from pathlib import Path
import tempfile
import unittest

from lighting_memory_ledger import analyze, physical


def snapshot(row, count):
    allocations = [{"block":i,"offset":0,"bytes":512,"owner":"fog/medium"} for i in range(count)]
    return dict(row=row,serial=row,queue=1,submission=row*2,
        status="observed" if count else "no_owned_labels",census=dict(
        device_allocated_bytes=512*count+1024,device_reserved_bytes=4096,
        device_allocation_count=count+1,owned_bytes=512*count,allocations=allocations))


class MemoryTest(unittest.TestCase):
    def test_aliasing_and_empty_label_coverage(self):
        sample = snapshot(1,2)
        self.assertEqual(physical(sample),{"fog/medium":1024})
        sample["census"]["allocations"][1]["block"] = 0
        with self.assertRaisesRegex(ValueError, "overlapping physical"):
            physical(sample)
        empty = snapshot(1,0)
        self.assertEqual(physical(empty),{})
        with self.assertRaisesRegex(ValueError,"invalid empty"):
            physical(empty | {"status":"observed"})

    def test_repeated_turns_compare_all_observed_tails_and_report_uncovered(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def write(name,rows):
                with (root/name).open("w",newline="") as stream:
                    writer = csv.DictWriter(stream,rows[0])
                    writer.writeheader()
                    writer.writerows(rows)
            flight, submits, events, samples = [], [], [], []
            for i in range(1,10):
                hold = (i-1)//3+1
                opposite = int(hold==2)
                elapsed = (i-1)*4100
                flight.append(dict(space="outside",elapsed_ms=elapsed,actual_x=1,actual_y=2,actual_z=3,
                    actual_qx=0,actual_qy=opposite,actual_qz=0,actual_qw=1-opposite))
                submits.append(dict(record="frame",flight_row=i,render_serial=i,queue_id=1,
                    submission_id=2*i,submission_status="confirmed",rtgi_atlas_resident_bytes=0))
                s = snapshot(i,0 if i==1 else 2 if i==2 else 1)
                samples.append(s)
                if i % 3 != 2:
                    events.append(dict(flight_row=i,elapsed_ms=elapsed,hold=hold,
                        event="hold_started" if i%3==1 else "hold_finished",
                        cut="true" if i in (4,7) else "false",direction="E" if opposite else "W"))
            write("flight.csv",flight)
            write("gpu_pass_rows.csv",submits)
            write("standing_events.csv",events)
            def capture(items):
                (root/"lighting_allocator.jsonl").write_text("\n".join(json.dumps(r) for r in [
                    *items,dict(offered=9,written=len(items),dropped=9-len(items))]))
            capture(samples)
            report = analyze(root,root/"out")
            self.assertEqual(report["observed_lighting_peak_bytes"],1024)
            self.assertEqual(report["row_status"],{"no_owned_labels":1,"observed":8})
            self.assertTrue(report["repeated_pose_comparisons"][0]["exact_observed_byte_plateau"])
            self.assertTrue(report["repeated_pose_comparisons"][0]["exact_observed_class_plateau"])
            # The same number of bytes need not mean the same resource layout.
            changed = snapshot(9,1)
            changed["census"]["allocations"][0]["owner"] = "reflection/planar_export"
            capture([*samples[:-1],changed])
            swap = analyze(root,root/"out")["repeated_pose_comparisons"][0]
            self.assertTrue(swap["exact_observed_byte_plateau"])
            self.assertFalse(swap["exact_observed_class_plateau"])
            capture(samples[:-1])
            partial = analyze(root,root/"out")
            self.assertEqual(partial["row_status"]["missing_snapshot"],1)
            self.assertIsNone(partial["repeated_pose_comparisons"][0]["exact_observed_byte_plateau"])
            capture([samples[0] | {"submission":3},*samples[1:]])
            with self.assertRaisesRegex(ValueError,"submission witness"):
                analyze(root,root/"out")


if __name__ == "__main__":
    unittest.main()
