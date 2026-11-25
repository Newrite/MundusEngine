from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from compare_workgroups import trace_jobs


class WorkgroupReceipts(unittest.TestCase):
    def test_gpu_dispatch_ranges_clock_wrap_and_async_map(self):
        with TemporaryDirectory() as root:
            path = Path(root) / "a1.log"
            fragments = [
                f"ray_irradiance batch generation=7 batch=1 first_probe=0 probes=65 groups=65 gpu_begin={(1 << 64)-50} gpu_end=50 ns_per_tick=10 encoded_us=0 mapped_us=1000",
                "ray_irradiance batch generation=7 batch=2 first_probe=65 probes=1 groups=1 gpu_begin=200 gpu_end=400 ns_per_tick=10 encoded_us=1400 mapped_us=2400",
                "ray_irradiance gpu generation=7 ray_workgroups=true batches=2 primary_rays=8448 trace_us=3.00 space=wall gpu_budget_us=300 trace_result_us=2450",
            ]
            source = "\n".join(fragments)
            path.write_text(source)
            receipt = trace_jobs(path, True, 128)["7"]
            self.assertEqual(receipt["trace_us"], 3)
            self.assertEqual(receipt["batches"][1]["encode_to_map_us"], 1000)
            lane = source.replace("ray_workgroups=true","ray_workgroups=false").replace("groups=65","groups=2")
            path.write_text(lane)
            self.assertEqual(trace_jobs(path, False, 128)["7"]["batch_count"], 2)
            for old, new in (("groups=65","groups=2"), ("first_probe=65","first_probe=66"),
                             ("gpu_begin=200","gpu_begin=40"), ("encoded_us=1400","encoded_us=900"),
                             ("gpu_end=400","gpu_end=800"), ("primary_rays=8448","primary_rays=8000")):
                path.write_text(source.replace(old, new))
                with self.subTest(change=old), self.assertRaises(ValueError):
                    trace_jobs(path, True, 128)

    def test_warm_whole_field_matches_prior_completed_gpu_time(self):
        with TemporaryDirectory() as root:
            path = Path(root)/"run.log"
            batch="ray_irradiance batch generation={} batch={} first_probe={} probes={} groups={} gpu_begin=0 gpu_end={} ns_per_tick=1 encoded_us={} mapped_us={}"
            # Two separate submissions use monotonically increasing device ticks.
            source="\n".join((
                batch.format(1,1,0,1,1,1000,0,100),
                batch.format(1,2,1,63,63,4000,150,300).replace("gpu_begin=0","gpu_begin=2000"),
                "ray_irradiance gpu generation=1 space=wall ray_workgroups=true first_learned=false first_batch_probes=1 batches=2 primary_rays=8192 trace_us=3 gpu_budget_us=300 trace_result_us=350 merged_final_timestamp=true trace_timing_maps=1 calibrated_full_us=None",
                batch.format(3,1,0,64,64,2000,0,100),
                "ray_irradiance gpu generation=3 space=wall ray_workgroups=true first_learned=true first_batch_probes=64 batches=1 primary_rays=8192 trace_us=2 gpu_budget_us=300 trace_result_us=110 merged_final_timestamp=true trace_timing_maps=0 calibrated_full_us=Some(3.0)",
            ))
            path.write_text(source)
            self.assertTrue(trace_jobs(path,True,128,adaptive=True)["3"]["warm_full_field"])
            for old,new in (("Some(3.0)","Some(2.0)"),("maps=0","maps=1"),("probes=64 batches=1","probes=63 batches=1")):
                path.write_text(source.replace(old,new))
                with self.subTest(change=old),self.assertRaises(ValueError):
                    trace_jobs(path,True,128,adaptive=True)


if __name__ == "__main__":
    unittest.main()
