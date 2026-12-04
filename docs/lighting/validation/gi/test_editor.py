"""Exercise editor evidence joins and stale-generation rejection without a GPU."""
import tempfile
from pathlib import Path
from unittest import TestCase, main
from unittest.mock import patch
from compare_editor import compare, latency, STAGES
from compare_wall import ARMS
from test_wall import WALL_RECEIPTS, synthetic
from wall_geometry import geometry


class EditorGate(TestCase):
    def test_cut_latency_requires_written_atlas_exclusion_and_same_render_frame(self):
        change=dict(issued_us="100",app_frame="19",previous="1",space="holding",crossing="1")
        next_change=dict(issued_us="191",app_frame="29")
        receipt=dict(generation="3",source_generation="11",room_revision="9",editor_revision="8",donor="[2,3,4]")
        rows=[dict(frame=str(20+i),extracted_frame=str(20+i),active=str(int(i>0)),compatible=str(int(i>0)),
                   previous="1",issued_us="100",extracted_us=str(100+i*10),observed_us=str(120+i*10),
                   writing_bound="false",target_pose="true" if i else "false",published="Some(3)" if i else "None",
                   source_generation="11",room_revision="9",editor_revision="8",authored_donor="Some([2,3,4])",
                   raster_donor="Some([2,3,4])",bound_probe="Some(2v0)",bound_texture="Some(TextureId(8))",
                   write_generation="None" if i>1 else "Some(3)") for i in range(10)]
        rows[1]["active"]=rows[1]["compatible"]="0"
        # The outgoing frame was extracted at 190, before the next mutation at 191,
        # then its graph observed it at 210. Its physical binding still belongs to the old draw.
        times={((0,0,0,0,0,i),None):(200+i*10,106+i*10,20+i,str(i),"2v0","Some(TextureId(8))") for i in range(2,10)}
        result=latency("Turned",receipt,change,rows,times,next_change)
        self.assertEqual((result["first_qualified_us"],result["eight_stable_us"],result["passed"]),(120,190,True))
        late={k:(c+260000,e,f,r,p,t) for k,(c,e,f,r,p,t) in times.items()}
        self.assertFalse(latency("Turned",receipt,change,rows,late,next_change)["passed"])
        for index,key,bad,reason in ((0,"writing_bound","true","incompatible active atlas"),
                                      (0,"active","1","incompatible active atlas"),
                                      (-1,"extracted_us","192","extraction belongs"),
                                      (-1,"extracted_frame","30","extraction belongs"),
                                      (-1,"source_generation","1","active atlas disagrees"),
                                      (-1,"raster_donor","Some([7,3,4])","active atlas disagrees"),
                                      (-1,"bound_texture","Some(TextureId(7))","accepted HDR frame lacks")):
            with self.subTest(change=key), self.assertRaisesRegex(ValueError,reason):
                changed=[r.copy() for r in rows]
                changed[index][key]=bad
                latency("Turned",receipt,change,changed,times,next_change)
        with self.assertRaisesRegex(ValueError,"missing target render frame"):
            latency("Turned",receipt,change,rows[:2]+rows[3:],times,next_change)

    @patch("wall_geometry.wall_definitions", return_value=WALL_RECEIPTS)
    def test_reopened_raster_requires_a_new_generation_and_saved_transfer(self, _definitions):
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
