"""Exercise editor evidence joins and stale-generation rejection without a GPU."""
import tempfile
from pathlib import Path
from unittest import TestCase, main
from compare_editor import compare, latency, STAGES
from compare_wall import ARMS
from test_wall import synthetic
from wall_geometry import geometry


class EditorGate(TestCase):
    def test_cut_latency_requires_written_atlas_exclusion_and_same_render_frame(self):
        change=dict(issued_us="100",previous="1",space="holding",crossing="1")
        receipt=dict(generation="3")
        rows=[dict(frame=str(i), active=str(int(i>0)), compatible=str(int(i>0)), previous="1",
                   writing_bound="false", target_pose="true", published="Some(3)" if i else "None",
                   write_generation="None" if i else "Some(3)", observed_us=str(i*10+100)) for i in range(9)]
        times={((0,0,0,0,0,i),None):(200+i*10,190+i*10,i,str(i)) for i in range(1,9)}
        result=latency("Turned",receipt,change,rows,times)
        self.assertEqual((result["first_qualified_us"],result["eight_stable_us"],result["passed"]),(110,180,True))
        late={k:(c+260000,e+260000,f,r) for k,(c,e,f,r) in times.items()}
        self.assertFalse(latency("Turned",receipt,change,rows,late)["passed"])
        rows[0]["writing_bound"]="true"
        with self.assertRaisesRegex(ValueError,"incompatible active atlas"):
            latency("Turned",receipt,change,rows,times)
        rows[0]["writing_bound"]="false"
        with self.assertRaisesRegex(ValueError,"missing target render frame"):
            latency("Turned",receipt,change,rows[:2]+rows[3:],times)

    def test_reopened_raster_requires_a_new_generation_and_saved_transfer(self):
        expected=geometry()
        with tempfile.TemporaryDirectory() as tmp:
            directory=Path(tmp)
            for variant in ("white","black"):
                (directory/variant).mkdir()
                for arm in ARMS:
                    synthetic(directory,variant,arm,expected)
            for arm in ARMS:
                log=[]
                for ix,stage in enumerate(STAGES,1):
                    moved = stage in ("Moved","Redone","Reopened")
                    variant = "black" if moved else "white"
                    g=str(2*ix)
                    root=str(1 + (stage=="Reopened"))
                    if ix>1:
                        log.append(f"ray_irradiance withdraw generation={2*(ix-1)}")
                    if stage=="Reopened":
                        log.extend(("ray_editor saved generation=8","ray_editor reopened packed_entries=1 evicted_generation=8"))
                    log.append(f"ray_irradiance editor_source source_generation={ix} terrain=None root={root} scene_revision={ix}")
                    for line in (directory/variant/(arm+".log")).read_text().splitlines():
                        line=line.replace("generation=2",f"generation={g}")
                        if moved: line=line.replace("hits=2","hits=1")
                        if "ray_irradiance raster " in line: line=line.replace("raster ","raster space=wall ")
                        log.append(line)
                    pos = [6,4,8.5] if moved else [25.25,4,8.5]
                    log.append(f"ray_editor sample stage={stage} generation={g} source_generation={ix} room_revision=0 editor_revision={ix} root={root} donor={pos} field_min=[16,0,0] field_max=[32,8,16]")
                (directory/(arm+".log")).write_text("\n".join(log))
            self.assertEqual(compare(directory)["phases"],8)
            log=directory/"b1.log"
            log.write_text(log.read_text().replace("withdraw generation=8","withdraw generation=7"))
            with self.assertRaisesRegex(ValueError,"inherited stale generation"):
                compare(directory)


if __name__=="__main__":
    main()
