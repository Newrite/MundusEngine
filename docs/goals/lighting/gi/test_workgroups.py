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


if __name__ == "__main__":
    unittest.main()
