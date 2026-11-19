use super::*;
use std::mem::{size_of, swap, take};

const SIZES: [usize; 5] = [4, 8, 16, 32, 64];
const ARMS: [(usize, bool); 6] = [
    (0, false),
    (1, false),
    (2, false),
    (3, false),
    (4, false),
    (2, true),
];

fn clone_subjects(subjects: &[PlacementSubject]) -> Vec<PlacementSubject> {
    subjects
        .iter()
        .map(|s| PlacementSubject {
            bounds: s.bounds,
            mesh: s.mesh,
            texture: s.texture,
        })
        .collect()
}
fn saved(d: &PlacementDemand, world: &WorldIndex) -> Slots {
    let mut ret = Slots::new(world);
    for (to, from) in [
        (&mut ret.textures, &d.textures),
        (&mut ret.meshes, &d.meshes),
    ] {
        for (&slot, bits) in from {
            assert!(bits.portal.is_none() && bits.main.is_some());
            to[slot] = bits.main;
        }
    }
    ret
}

#[derive(Default)]
struct Visits {
    bounds: u32,
    nodes: u32,
    leaves: u32,
    calls: u32,
    best: u32,
}

fn visit(
    tree: &PlacementIndex,
    subjects: &[PlacementSubject],
    i: usize,
    upper: u32,
    upper_first: bool,
    volume: &CullingVolume,
    view: &TextureView,
    visits: &mut Visits,
) {
    if upper <= visits.best {
        return;
    }
    visits.nodes += 1;
    let node = &tree.nodes[i];
    if !node.leaf.is_empty() {
        visits.leaves += 1;
        for &o in &tree.ordinals[node.leaf.clone()] {
            visits.calls += 1;
            visits.best = visits
                .best
                .max(view.pixels(&subjects[o].bounds).unwrap_or(0));
        }
        return;
    }
    let mut children = [i + 1, node.right].map(|j| {
        let n = &tree.nodes[j];
        let (depth, upper) = volume.pixel_bound(n.bounds, n.max_diameter, n.max_widths);
        (j, depth, upper)
    });
    visits.bounds += 2;
    let [(_, ld, lu), (_, rd, ru)] = children;
    if (upper_first && ru > lu) || ((!upper_first || ru == lu) && ld > rd) {
        children.swap(0, 1);
    }
    for (j, _, u) in children {
        visit(tree, subjects, j, u, upper_first, volume, view, visits);
    }
}

fn prove_bounds(tree: &PlacementIndex, volume: &CullingVolume, exact: &[u32]) {
    let mut levels = vec![0; tree.nodes.len()];
    for (i, n) in tree.nodes.iter().enumerate().rev() {
        let maximum = if n.leaf.is_empty() {
            levels[i + 1].max(levels[n.right])
        } else {
            tree.ordinals[n.leaf.clone()]
                .iter()
                .map(|&o| exact[o])
                .max()
                .unwrap()
        };
        levels[i] = maximum;
        assert!(volume.pixel_bound(n.bounds, n.max_diameter, n.max_widths).1 >= maximum);
    }
}

#[test]
#[ignore = "bounded offline CPU tuning"]
fn archived_leaf_sizes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let out = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").unwrap();
    let out = Path::new(&out);
    fs::create_dir(out).unwrap();
    let writer = |name: &str| BufWriter::new(File::create_new(out.join(name)).unwrap());
    let mut slots = writer("slots.csv");
    writeln!(slots, "segment,row,kind,slot,main").unwrap();
    let mut work = writer("work.csv");
    writeln!(
        work,
        "corpus,segment,row,leaf,upper,bounds,nodes,leaves,calls"
    )
    .unwrap();
    let mut times = writer("times.csv");
    writeln!(times, "corpus,segment,row,leaf,upper,rep,order,ns").unwrap();
    let mut builds = writer("build.csv");
    writeln!(builds,"corpus,leaf,rep,ns,nodes,node_capacity,node_capacity_bytes,node_growths,ord_capacity_bytes,group_capacity_bytes,subject_capacity_bytes,room_prepare_ns").unwrap();
    let segments = frames::segments(
        &root
            .join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route/flight.csv"),
    );
    let reverse = std::env::var_os("MUNDUS_LEAF_REVERSE").is_some();
    for corpus in if reverse {
        [5000, 200000]
    } else {
        [200000, 5000]
    } {
        let vfs = Vfs::new(vec![
            Mount::packed(&root.join(format!("local-data/exterior-stress-corpus-{corpus}/pack")))
                .unwrap(),
        ]);
        let world = SceneIndex::new(Arc::new(
            WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
        ));
        assert!(world.0.portals.is_empty() && world.0.spaces.len() == 1);
        let start = Instant::now();
        let room = read_runtime(
            &vfs,
            world.space("exterior-stress").unwrap(),
            &world.0,
            &world.2,
        )
        .unwrap();
        let prepare_ns = start.elapsed().as_nanos();
        let mut reference = room.placements.index;
        assert_eq!(reference.subjects.len(), corpus);
        let mut trees: Vec<_> = SIZES
            .iter()
            .map(|&n| {
                let mut t = PlacementIndex::new_at::<true>(clone_subjects(&reference.subjects), n);
                drop(take(&mut t.subjects));
                t
            })
            .collect();
        assert_eq!(trees[2].ordinals, reference.ordinals);
        assert_eq!(trees[2].nodes.len(), reference.nodes.len());
        for rep in 0..5 {
            for order in 0..5 {
                let arm = (order + rep) % 5;
                let arm = if reverse { 4 - arm } else { arm };
                let size = SIZES[arm];
                let input = clone_subjects(&reference.subjects);
                let start = Instant::now();
                let t = black_box(PlacementIndex::new_at::<false>(black_box(input), size));
                let ns = start.elapsed().as_nanos();
                assert_eq!(t.nodes.capacity(), trees[arm].nodes.capacity());
                writeln!(
                    builds,
                    "{corpus},{size},{rep},{ns},{},{},{},{},{},{},{},{prepare_ns}",
                    t.nodes.len(),
                    t.nodes.capacity(),
                    t.nodes.capacity() * size_of::<Node>(),
                    trees[arm].growths,
                    t.ordinals.capacity() * size_of::<usize>(),
                    t.groups.capacity() * size_of::<PlacementGroup>(),
                    t.subjects.capacity() * size_of::<PlacementSubject>()
                )
                .unwrap();
            }
        }
        let mut canonical = PlacementDemand::default();
        let mut test = PlacementDemand::default();
        let mut jobs = Vec::new();
        for (segment, frames) in &segments {
            for (j, f) in frames.iter().enumerate() {
                let view = TextureView::main(transform(f.pose), UVec2::new(3440, 1440));
                let volume = view.culling_volume().unwrap();
                canonical.replay_main(&reference, &view);
                let expected = saved(&canonical, &world.0);
                if corpus == 200000 {
                    for (kind, arr) in [("texture", &expected.textures), ("mesh", &expected.meshes)]
                    {
                        for (slot, v) in arr.iter().enumerate() {
                            writeln!(
                                slots,
                                "{segment},{},{kind},{slot},{}",
                                f.row,
                                v.map_or_else(String::new, |v| v.to_string())
                            )
                            .unwrap();
                        }
                    }
                }
                if j == 0 {
                    let (baseline, exact) = flat(&reference, &view, &world.0);
                    assert_eq!(expected, baseline);
                    for tree in &trees {
                        prove_bounds(tree, &volume, &exact);
                    }
                }
                for &(arm, upper_first) in &ARMS {
                    let tree = &mut trees[arm];
                    swap(&mut tree.subjects, &mut reference.subjects);
                    if upper_first {
                        test.replay_tuned::<true>(tree, &view);
                    } else {
                        test.replay_tuned::<false>(tree, &view);
                    }
                    swap(&mut tree.subjects, &mut reference.subjects);
                    assert_eq!(saved(&test, &world.0), expected);
                    let mut out = Slots::new(&world.0);
                    for g in &tree.groups {
                        out.pin(g.mesh);
                    }
                    let mut totals = [0u32; 4];
                    for g in &tree.groups {
                        let floor = out.floor(g.texture, g.mesh);
                        let n = &tree.nodes[g.root];
                        let (_, u) = volume.pixel_bound(n.bounds, n.max_diameter, n.max_widths);
                        let mut v = Visits {
                            best: floor,
                            bounds: 1,
                            ..Default::default()
                        };
                        visit(
                            tree,
                            &reference.subjects,
                            g.root,
                            u,
                            upper_first,
                            &volume,
                            &view,
                            &mut v,
                        );
                        if v.best > floor {
                            out.add(g.texture, g.mesh, v.best);
                        }
                        for (a, b) in totals
                            .iter_mut()
                            .zip([v.bounds, v.nodes, v.leaves, v.calls])
                        {
                            *a += b;
                        }
                    }
                    assert_eq!(out, expected);
                    let [b, n, l, c] = totals;
                    writeln!(
                        work,
                        "{corpus},{segment},{},{},{upper_first},{b},{n},{l},{c}",
                        f.row, SIZES[arm]
                    )
                    .unwrap();
                }
                jobs.push((segment, f.row, view, expected));
            }
        }
        assert_eq!(jobs.len(), 216);
        let mut demands: Vec<_> = (0..ARMS.len())
            .map(|_| PlacementDemand::default())
            .collect();
        let mut measured = Vec::with_capacity(jobs.len() * 6 * ARMS.len());
        for rep in 0..=6 {
            for (j, (segment, row, view, expected)) in jobs.iter().enumerate() {
                for order in 0..ARMS.len() {
                    let a = (j + rep + order) % ARMS.len();
                    let a = if reverse { ARMS.len() - 1 - a } else { a };
                    let (arm, upper) = ARMS[a];
                    let tree = &mut trees[arm];
                    swap(&mut tree.subjects, &mut reference.subjects);
                    let demand = &mut demands[a];
                    let start = Instant::now();
                    if upper {
                        demand.replay_tuned::<true>(black_box(tree), black_box(view));
                    } else {
                        demand.replay_tuned::<false>(black_box(tree), black_box(view));
                    }
                    black_box(&*demand);
                    let ns = start.elapsed().as_nanos();
                    swap(&mut tree.subjects, &mut reference.subjects);
                    if rep > 0 {
                        measured.push((*segment, *row, SIZES[arm], upper, rep, order, ns));
                    }
                    // Validate outside every timer without allocating for each slot.
                    for (cache, values) in [
                        (&demand.textures, &expected.textures),
                        (&demand.meshes, &expected.meshes),
                    ] {
                        assert_eq!(cache.len(), values.iter().flatten().count());
                        for (slot, v) in cache {
                            assert_eq!((v.main, v.portal), (values[*slot], None));
                        }
                    }
                }
            }
        }
        for (s, row, n, u, r, o, ns) in measured {
            writeln!(times, "{corpus},{s},{row},{n},{u},{r},{o},{ns}").unwrap();
        }
        eprintln!(
            "{corpus}: 216 views, 36 independent flat scans, all subtree bounds for five shapes, six arms equal, six balanced timing orders"
        );
    }
    for w in [&mut times, &mut work, &mut slots, &mut builds] {
        w.flush().unwrap();
    }
}
