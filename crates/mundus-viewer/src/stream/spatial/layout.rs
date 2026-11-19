//! Research harness: the timed branches run their exact production projector with each
//! index's own node layout. Counting, assertions, file I/O and flat scans are separate.
use super::*;
use crate::{
    SceneIndex,
    stream::{PlacementDemand, read_runtime},
    texture::TextureView,
    transform,
};
use bevy::prelude::UVec2;
use mundus_vfs::{Mount, Vfs};
use mundus_world::{WORLD_INDEX_KEY, WorldIndex};
use std::{
    fs::{self, File},
    hint::black_box,
    io::{BufWriter, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

mod frames;
pub(crate) mod old;

#[derive(Debug, PartialEq, Eq)]
struct Slots {
    textures: Vec<Option<u32>>,
    meshes: Vec<Option<u32>>,
}

impl Slots {
    fn new(world: &WorldIndex) -> Self {
        Self {
            textures: vec![None; world.textures.len()],
            meshes: vec![None; world.meshes.len()],
        }
    }
    fn pin(&mut self, mesh: Option<usize>) {
        if let Some(m) = mesh {
            self.meshes[m].get_or_insert(0);
        }
    }
    fn add(&mut self, texture: Option<usize>, mesh: Option<usize>, pixels: u32) {
        for slot in [
            texture.map(|i| &mut self.textures[i]),
            mesh.map(|i| &mut self.meshes[i]),
        ]
        .into_iter()
        .flatten()
        {
            *slot = Some(slot.unwrap_or(0).max(pixels));
        }
    }
    fn floor(&self, t: Option<usize>, m: Option<usize>) -> u32 {
        t.map(|i| self.textures[i].unwrap_or(0))
            .into_iter()
            .chain(m.map(|i| self.meshes[i].unwrap_or(0)))
            .min()
            .unwrap()
    }
}

fn flat(index: &PlacementIndex, view: &TextureView, world: &WorldIndex) -> (Slots, Vec<u32>) {
    let mut slots = Slots::new(world);
    let mut exact = Vec::with_capacity(index.subjects.len());
    for subject in &index.subjects {
        slots.pin(subject.mesh);
        let pixels = view.pixels(&subject.bounds);
        if let Some(p) = pixels {
            slots.add(subject.texture, subject.mesh, p);
        }
        exact.push(pixels.unwrap_or(0));
    }
    (slots, exact)
}

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    mem::{size_of, swap, take},
};
thread_local! {
    pub(super) static BUILD: Cell<Option<(bool,usize)>> = const {Cell::new(None)};
    pub(super) static OLD_ROOM: Cell<Option<old::PlacementIndex>> = const {Cell::new(None)};
}
const ARMS: [(bool, usize); 4] = [(true, 8), (false, 8), (true, 4), (false, 4)];
enum Tree {
    Old(old::PlacementIndex),
    Compact(PlacementIndex),
}
impl Tree {
    fn new(legacy: bool, size: usize, s: Vec<PlacementSubject>) -> Self {
        if legacy {
            Self::Old(old::PlacementIndex::new_at(s, size))
        } else {
            Self::Compact(PlacementIndex::new_at(s, size))
        }
    }
    fn subjects(&mut self) -> &mut Vec<PlacementSubject> {
        match self {
            Self::Old(t) => &mut t.subjects,
            Self::Compact(t) => &mut t.subjects,
        }
    }
    fn stats(&self) -> [usize; 6] {
        macro_rules! stats {
            ($t:expr,$n:ty,$g:ty) => {
                [
                    $t.nodes.len(),
                    $t.nodes.capacity(),
                    size_of::<$n>(),
                    $t.ordinals.capacity() * size_of::<usize>(),
                    $t.groups.capacity() * size_of::<$g>(),
                    $t.subjects.capacity() * size_of::<PlacementSubject>(),
                ]
            };
        }
        match self {
            Self::Old(t) => stats!(t, old::Node, old::PlacementGroup),
            Self::Compact(t) => stats!(t, Node, PlacementGroup),
        }
    }
    fn project(&self, d: &mut PlacementDemand, v: &TextureView) {
        match self {
            Self::Old(t) => d.replay_old(t, v),
            Self::Compact(t) => d.replay_main(t, v),
        }
    }
    fn record(
        &self,
        world: &WorldIndex,
        v: &TextureView,
        vol: &CullingVolume,
    ) -> (Slots, Vec<(u8, usize)>) {
        let e = RefCell::new(Vec::new());
        let mut out = Slots::new(world);
        macro_rules! visit {
            ($t:expr) => {{
                for g in &$t.groups {
                    out.pin(g.mesh);
                }
                for g in &$t.groups {
                    let floor = out.floor(g.texture, g.mesh);
                    let best = $t.observed(g, Some(vol), floor, &e, |b| v.pixels(b));
                    if best > floor {
                        out.add(g.texture, g.mesh, best);
                    }
                }
            }};
        }
        match self {
            Self::Old(t) => visit!(t),
            Self::Compact(t) => visit!(t),
        }
        (out, e.into_inner())
    }
}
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
    let mut out = Slots::new(world);
    for (values, map) in [
        (&mut out.textures, &d.textures),
        (&mut out.meshes, &d.meshes),
    ] {
        for (&slot, v) in map {
            assert!(v.portal.is_none() && v.main.is_some());
            values[slot] = v.main;
        }
    }
    out
}
fn match_shape(
    a: &old::PlacementIndex,
    b: &PlacementIndex,
    subjects: &[PlacementSubject],
    size: usize,
) {
    let mut authored = BTreeMap::<_, Vec<_>>::new();
    for (i, s) in subjects.iter().enumerate() {
        if s.texture.is_some() || s.mesh.is_some() {
            authored.entry((s.texture, s.mesh)).or_default().push(i);
        }
    }
    assert_eq!(a.ordinals, b.ordinals);
    assert_eq!(a.nodes.len(), b.nodes.len());
    assert_eq!(a.groups.len(), authored.len());
    assert_eq!(a.groups.len(), b.groups.len());
    fn compare(
        i: usize,
        r: Range<usize>,
        a: &old::PlacementIndex,
        b: &PlacementIndex,
        size: usize,
    ) -> usize {
        let x = &a.nodes[i];
        let y = &b.nodes[i];
        let bits = |v: Vec3| v.to_array().map(f32::to_bits);
        assert_eq!(x.bounds.map(bits), y.bounds.map(bits));
        assert_eq!(bits(x.max_widths), bits(y.max_widths));
        assert_eq!(x.max_diameter.to_bits(), y.max_diameter.to_bits());
        if r.len() <= size {
            assert_eq!(x.leaf, r);
            assert!(y.right.is_none());
            return i + 1;
        }
        assert!(x.leaf.is_empty());
        let mid = r.start + r.len() / 2;
        let right = compare(i + 1, r.start..mid, a, b, size);
        assert_eq!(x.right, right);
        assert_eq!(y.right.unwrap().get(), right);
        compare(right, mid..r.end, a, b, size)
    }
    let mut next = 0;
    let mut offset = 0;
    for ((g, h), ((t, m), ord)) in a.groups.iter().zip(&b.groups).zip(authored) {
        assert_eq!((g.texture, g.mesh), (t, m));
        assert_eq!((h.texture, h.mesh), (t, m));
        assert_eq!((g.root, h.root), (next, next));
        let end = offset + ord.len();
        assert_eq!(h.ordinals, offset..end);
        let mut stored = b.ordinals[offset..end].to_vec();
        stored.sort_unstable();
        assert_eq!(stored, ord);
        next = compare(next, offset..end, a, b, size);
        offset = end;
    }
    assert_eq!((next, offset), (b.nodes.len(), b.ordinals.len()));
}
fn prove_bounds(tree: &old::PlacementIndex, volume: &CullingVolume, exact: &[u32]) {
    let mut maxima = vec![0; tree.nodes.len()];
    for (i, n) in tree.nodes.iter().enumerate().rev() {
        let truth = if n.leaf.is_empty() {
            maxima[i + 1].max(maxima[n.right])
        } else {
            tree.ordinals[n.leaf.clone()]
                .iter()
                .map(|&j| exact[j])
                .max()
                .unwrap()
        };
        maxima[i] = truth;
        assert!(volume.pixel_bound(n.bounds, n.max_diameter, n.max_widths).1 >= truth);
    }
}

#[test]
#[ignore = "exclusive CPU reference and layout comparison"]
fn archived_node_layout() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let out = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").unwrap();
    let out = Path::new(&out);
    fs::create_dir(out).unwrap();
    let writer = |name: &str| BufWriter::new(File::create_new(out.join(name)).unwrap());
    let mut slots = writer("slots.csv");
    let mut slots5 = writer("slots5.csv");
    for s in [&mut slots, &mut slots5] {
        writeln!(s, "segment,row,kind,slot,main").unwrap();
    }
    let mut times = writer("times.csv");
    writeln!(times, "corpus,segment,row,leaf,layout,rep,order,ns").unwrap();
    let mut work = writer("work.csv");
    writeln!(
        work,
        "corpus,segment,row,leaf,layout,bounds,nodes,leaves,calls"
    )
    .unwrap();
    let mut builds = writer("build.csv");
    writeln!(builds,"corpus,leaf,layout,rep,ns,nodes,node_capacity,node_stride,node_capacity_bytes,ord_capacity_bytes,group_capacity_bytes,subject_capacity_bytes,room_prepare_ns").unwrap();
    let segments = frames::segments(
        &root
            .join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route/flight.csv"),
    );
    assert_eq!(segments.len(), 36);
    let reverse = std::env::var_os("MUNDUS_LEAF_REVERSE").is_some();
    let name = |old| if old { "old" } else { "compact" };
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
        let load = || {
            read_runtime(
                &vfs,
                world.space("exterior-stress").unwrap(),
                &world.0,
                &world.2,
            )
            .unwrap()
        };
        let mut reference = load().placements.index;
        assert_eq!(reference.subjects.len(), corpus);
        let mut trees: Vec<_> = ARMS
            .iter()
            .map(|&(old, n)| {
                let mut t = Tree::new(old, n, clone_subjects(&reference.subjects));
                drop(take(t.subjects()));
                t
            })
            .collect();
        for pair in trees.chunks_exact(2) {
            let [Tree::Old(a), Tree::Compact(b)] = pair else {
                unreachable!()
            };
            match_shape(
                a,
                b,
                &reference.subjects,
                if a.nodes.len() == reference.nodes.len() {
                    8
                } else {
                    4
                },
            );
        }
        for rep in 0..4 {
            for order in 0..4 {
                let i = (rep + order) % 4;
                let i = if reverse { 3 - i } else { i };
                let (old, n) = ARMS[i];
                let input = clone_subjects(&reference.subjects);
                let start = Instant::now();
                let built = black_box(Tree::new(old, n, black_box(input)));
                let ns = start.elapsed().as_nanos();
                let [used, cap, stride, ords, groups, subjs] = built.stats();
                drop(built);
                BUILD.set(Some((old, n)));
                let start = Instant::now();
                let room = black_box(load());
                let room_ns = start.elapsed().as_nanos();
                BUILD.set(None);
                let from_room = if old {
                    Tree::Old(OLD_ROOM.take().unwrap())
                } else {
                    Tree::Compact(room.placements.index)
                };
                assert_eq!(from_room.stats(), [used, cap, stride, ords, groups, subjs]);
                writeln!(builds,"{corpus},{n},{},{rep},{ns},{used},{cap},{stride},{},{ords},{groups},{subjs},{room_ns}",name(old),cap*stride).unwrap();
            }
        }
        let mut jobs = Vec::new();
        let mut canonical = PlacementDemand::default();
        for (segment, group) in &segments {
            for (pos, f) in group.iter().enumerate() {
                assert!(f.rotation_row > 0);
                let view = TextureView::main(transform(f.pose), UVec2::new(3440, 1440));
                let volume = view.culling_volume().unwrap();
                canonical.replay_main(&reference, &view);
                let expected = saved(&canonical, &world.0);
                let s = if corpus == 200000 {
                    &mut slots
                } else {
                    &mut slots5
                };
                for (kind, arr) in [("texture", &expected.textures), ("mesh", &expected.meshes)] {
                    for (slot, v) in arr.iter().enumerate() {
                        writeln!(
                            s,
                            "{segment},{},{kind},{slot},{}",
                            f.row,
                            v.map_or_else(String::new, |v| v.to_string())
                        )
                        .unwrap();
                    }
                }
                if pos == 0 {
                    let (all, exact) = flat(&reference, &view, &world.0);
                    assert_eq!(all, expected);
                    for tree in &trees {
                        if let Tree::Old(old) = tree {
                            prove_bounds(old, &volume, &exact);
                        }
                    }
                }
                let mut prior = Vec::new();
                for (i, tree) in trees.iter_mut().enumerate() {
                    let (old, n) = ARMS[i];
                    swap(tree.subjects(), &mut reference.subjects);
                    let (out, events) = tree.record(&world.0, &view, &volume);
                    let mut d = PlacementDemand::default();
                    tree.project(&mut d, &view);
                    assert_eq!(saved(&d, &world.0), expected);
                    swap(tree.subjects(), &mut reference.subjects);
                    assert_eq!(out, expected);
                    let mut counts = [0; 4];
                    for &(kind, _) in &events {
                        counts[kind as usize] += 1;
                    }
                    if old {
                        prior = events;
                    } else {
                        assert_eq!(events, prior);
                    }
                    let [b, v, l, c] = counts;
                    writeln!(
                        work,
                        "{corpus},{segment},{},{n},{},{b},{v},{l},{c}",
                        f.row,
                        name(old)
                    )
                    .unwrap();
                }
                jobs.push((segment, f.row, view, expected));
            }
        }
        assert_eq!(jobs.len(), 216);
        let mut ds: Vec<_> = (0..4).map(|_| PlacementDemand::default()).collect();
        let mut samples = Vec::with_capacity(216 * 4 * 8);
        for rep in 0..=8 {
            for (j, (segment, row, view, expected)) in jobs.iter().enumerate() {
                for order in 0..4 {
                    let a = (j + rep + order) % 4;
                    let a = if reverse { 3 - a } else { a };
                    let tree = &mut trees[a];
                    let d = &mut ds[a];
                    swap(tree.subjects(), &mut reference.subjects);
                    let start = Instant::now();
                    black_box(&*tree).project(d, black_box(view));
                    black_box(&*d);
                    let ns = start.elapsed().as_nanos();
                    swap(tree.subjects(), &mut reference.subjects);
                    if rep > 0 {
                        samples.push((*segment, *row, a, rep, order, ns));
                    }
                    for (map, values) in [
                        (&d.textures, &expected.textures),
                        (&d.meshes, &expected.meshes),
                    ] {
                        assert_eq!(map.len(), values.iter().flatten().count());
                        for (slot, v) in map {
                            assert_eq!((v.main, v.portal), (values[*slot], None));
                        }
                    }
                }
            }
        }
        for (segment, row, a, rep, order, ns) in samples {
            let (old, n) = ARMS[a];
            writeln!(
                times,
                "{corpus},{segment},{row},{n},{},{rep},{order},{ns}",
                name(old)
            )
            .unwrap();
        }
        eprintln!(
            "corpus {corpus}: four exact arms, 216 pose maps, 36 full scans, two exhaustive shapes, matched bound/node/leaf/ordinal visit vectors, eight measured rotations"
        );
    }
    for w in [&mut slots, &mut slots5, &mut work, &mut times, &mut builds] {
        w.flush().unwrap();
    }
}
