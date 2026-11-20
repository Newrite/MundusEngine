use super::*;
use crate::{
    SceneIndex,
    stream::{PlacementDemand, read_runtime},
    texture::TextureView,
    transform,
};
use bevy::prelude::UVec2;
use mundus_vfs::{Mount, Vfs};
use mundus_world::{BaseGeometry, WORLD_INDEX_KEY, WorldIndex};
use std::{
    cell::Cell,
    collections::HashMap,
    fs::{self, File},
    hint::black_box,
    io::{BufWriter, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

mod frames;

thread_local! {
    pub(super) static PERMUTATION_BYTES: Cell<usize> = const { Cell::new(0) };
}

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
        if let Some(slot) = mesh {
            self.meshes[slot].get_or_insert(0);
        }
    }

    fn add(&mut self, texture: Option<usize>, mesh: Option<usize>, pixels: u32) {
        for entry in [
            texture.map(|i| &mut self.textures[i]),
            mesh.map(|i| &mut self.meshes[i]),
        ]
        .into_iter()
        .flatten()
        {
            *entry = Some(entry.unwrap_or(0).max(pixels));
        }
    }

    fn floor(&self, texture: Option<usize>, mesh: Option<usize>) -> u32 {
        texture
            .map(|i| self.textures[i].unwrap_or(0))
            .into_iter()
            .chain(mesh.map(|i| self.meshes[i].unwrap_or(0)))
            .min()
            .unwrap()
    }

    fn check(&self, demand: &PlacementDemand) {
        for (map, values) in [
            (&demand.textures, &self.textures),
            (&demand.meshes, &self.meshes),
        ] {
            assert_eq!(map.len(), values.iter().flatten().count());
            for (slot, value) in map {
                assert_eq!((value.main, value.portal), (values[*slot], None));
            }
        }
    }
}

fn bits(v: Vec3) -> [u32; 3] {
    v.to_array().map(f32::to_bits)
}

fn compare_subject(a: &PlacementSubject, b: &PlacementSubject) {
    assert_eq!((a.mesh, a.texture), (b.mesh, b.texture));
    assert_eq!(bits(a.bounds.center), bits(b.bounds.center));
    assert_eq!(a.bounds.radius.to_bits(), b.bounds.radius.to_bits());
    assert_eq!(
        a.bounds.world_bounds().map(bits),
        b.bounds.world_bounds().map(bits)
    );
}

fn compare_index(baseline: &compact4::PlacementIndex, candidate: &PlacementIndex) {
    assert_eq!(size_of::<compact4::Node>(), size_of::<Node>());
    assert_eq!(baseline.nodes.len(), candidate.nodes.len());
    for (a, b) in baseline.nodes.iter().zip(&candidate.nodes) {
        assert_eq!(a.right, b.right);
        assert_eq!(a.bounds.map(bits), b.bounds.map(bits));
        assert_eq!(bits(a.max_widths), bits(b.max_widths));
        assert_eq!(a.max_diameter.to_bits(), b.max_diameter.to_bits());
    }
    assert_eq!(baseline.groups.len(), candidate.groups.len());
    for (a, b) in baseline.groups.iter().zip(&candidate.groups) {
        assert_eq!((a.mesh, a.texture, a.root), (b.mesh, b.texture, b.root));
        assert_eq!(a.ordinals, b.subjects);
    }
    for (position, &ordinal) in baseline.ordinals.iter().enumerate() {
        assert_eq!(candidate.subject_positions[ordinal], position);
    }
}

fn clone_subjects(subjects: &[PlacementSubject]) -> Vec<PlacementSubject> {
    subjects
        .iter()
        .map(|s| PlacementSubject {
            bounds: s.bounds,
            texture: s.texture,
            mesh: s.mesh,
        })
        .collect()
}

#[test]
#[ignore = "exclusive offline CPU comparison against compact4"]
fn archived_leaf_locality() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let out = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").unwrap();
    let out = Path::new(&out);
    fs::create_dir(out).unwrap();
    let writer = |name| BufWriter::new(File::create_new(out.join(name)).unwrap());
    let mut outputs = [writer("slots.csv"), writer("slots5.csv")];
    for output in &mut outputs {
        writeln!(output, "segment,row,kind,slot,main").unwrap();
    }
    let mut times = writer("times.csv");
    writeln!(times, "corpus,segment,row,arm,rep,order,ns").unwrap();
    let mut builds = writer("build.csv");
    writeln!(builds, "corpus,arm,rep,index_ns,nodes,node_capacity_bytes,group_capacity_bytes,subject_capacity_bytes,ordinal_retained_bytes,ordinal_scratch_bytes,peak_ordinal_bytes").unwrap();
    let segments = frames::segments(
        &root
            .join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route/flight.csv"),
    );
    assert_eq!(segments.len(), 36);
    let reverse = std::env::var_os("MUNDUS_LEAF_REVERSE").is_some();
    let corpus_order = if reverse {
        [5000, 200000]
    } else {
        [200000, 5000]
    };
    let arms = ["compact4", "contiguous"];
    for corpus in corpus_order {
        let vfs = Vfs::new(vec![
            Mount::packed(&root.join(format!("local-data/exterior-stress-corpus-{corpus}/pack")))
                .unwrap(),
        ]);
        let world = SceneIndex::new(Arc::new(
            WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
        ));
        assert!(world.0.portals.is_empty() && world.0.spaces.len() == 1);
        let room = read_runtime(
            &vfs,
            world.space("exterior-stress").unwrap(),
            &world.0,
            &world.2,
        )
        .unwrap();
        let source = room
            .placements
            .records
            .iter()
            .map(|p| {
                let base = &world.0.base_objects[world.2.bases[&p.base]];
                let pose = transform(p.pose);
                let (bounds, mesh) = match &base.geometry {
                    BaseGeometry::Primitive { primitive } => {
                        (SubjectBounds::new(pose, *primitive), None)
                    }
                    BaseGeometry::Mesh { mesh } => {
                        let slot = world.2.meshes[mesh];
                        (
                            SubjectBounds::mesh(pose, world.0.meshes[slot].bounds),
                            Some(slot),
                        )
                    }
                };
                PlacementSubject {
                    bounds,
                    mesh,
                    texture: base
                        .base_color_texture
                        .as_ref()
                        .map(|id| world.2.textures[id]),
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(source.len(), corpus);
        let candidate = room.placements.index;
        drop(room.placements.records);
        let baseline = compact4::PlacementIndex::new(clone_subjects(&source));
        compare_index(&baseline, &candidate);
        let mut ordinal_at_position = vec![usize::MAX; corpus];
        for (ordinal, s) in source.iter().enumerate() {
            compare_subject(s, candidate.subject(ordinal));
            ordinal_at_position[candidate.subject_positions[ordinal]] = ordinal;
        }
        assert!(!ordinal_at_position.contains(&usize::MAX));

        for rep in 0..8 {
            for order in 0..2 {
                let arm = (rep + order + usize::from(reverse)) % 2;
                let input = clone_subjects(&source);
                PERMUTATION_BYTES.set(0);
                let start = Instant::now();
                macro_rules! measure {
                    ($tree:expr, $ordinals:ident, $node:ty, $group:ty) => {{
                        let t = black_box($tree);
                        let ns = start.elapsed().as_nanos();
                        (
                            ns,
                            t.nodes.len(),
                            t.nodes.capacity() * size_of::<$node>(),
                            t.groups.capacity() * size_of::<$group>(),
                            t.subjects.capacity() * size_of::<PlacementSubject>(),
                            t.$ordinals.capacity() * size_of::<usize>(),
                        )
                    }};
                }
                let (ns, nodes, node_bytes, group_bytes, subject_bytes, retained) = if arm == 0 {
                    measure!(
                        compact4::PlacementIndex::new(black_box(input)),
                        ordinals,
                        compact4::Node,
                        compact4::PlacementGroup
                    )
                } else {
                    measure!(
                        PlacementIndex::new(black_box(input)),
                        subject_positions,
                        Node,
                        PlacementGroup
                    )
                };
                let scratch = PERMUTATION_BYTES.get();
                writeln!(builds, "{corpus},{},{rep},{ns},{nodes},{node_bytes},{group_bytes},{subject_bytes},{retained},{scratch},{}", arms[arm], retained + scratch).unwrap();
            }
        }
        let mut demands: [PlacementDemand; 2] = Default::default();
        demands[1].textures = HashMap::with_hasher(demands[0].textures.hasher().clone());
        demands[1].meshes = HashMap::with_hasher(demands[0].meshes.hasher().clone());
        let mut jobs = Vec::new();
        let slot_output = &mut outputs[usize::from(corpus == 5000)];
        for (segment, frames) in &segments {
            for (pos, frame) in frames.iter().enumerate() {
                assert!(frame.rotation_row > 0);
                let view = TextureView::main(transform(frame.pose), UVec2::new(3440, 1440));
                let volume = view.culling_volume().unwrap();
                macro_rules! record {
                    ($index:ident, $ordinal:expr) => {{
                        let mut slots = Slots::new(&world.0);
                        let mut visits = Vec::new();
                        let first = std::ptr::from_ref(&$index.subjects[0].bounds).addr();
                        for group in &$index.groups {
                            slots.pin(group.mesh);
                        }
                        for group in &$index.groups {
                            let floor = slots.floor(group.texture, group.mesh);
                            let size = $index.maximum(group, Some(&volume), floor, |bounds| {
                                let offset = std::ptr::from_ref(bounds).addr() - first;
                                assert_eq!(offset % size_of::<PlacementSubject>(), 0);
                                let position = offset / size_of::<PlacementSubject>();
                                let pixels = view.pixels(bounds);
                                visits.push((($ordinal)(position), pixels));
                                pixels
                            });
                            if size > floor {
                                slots.add(group.texture, group.mesh, size);
                            }
                        }
                        (slots, visits)
                    }};
                }
                let (expected, visits) = record!(baseline, |p| p);
                let (actual, candidate_visits) = record!(candidate, |p| ordinal_at_position[p]);
                assert_eq!(expected, actual);
                assert_eq!(visits, candidate_visits);
                if pos == 0 {
                    let mut flat = Slots::new(&world.0);
                    for s in &source {
                        flat.pin(s.mesh);
                        if let Some(pixels) = view.pixels(&s.bounds) {
                            flat.add(s.texture, s.mesh, pixels);
                        }
                    }
                    assert_eq!(flat, expected);
                }
                for (kind, slots) in [("texture", &expected.textures), ("mesh", &expected.meshes)] {
                    for (slot, pixels) in slots.iter().enumerate() {
                        writeln!(
                            slot_output,
                            "{segment},{},{kind},{slot},{}",
                            frame.row,
                            pixels.map_or_else(String::new, |v| v.to_string())
                        )
                        .unwrap();
                    }
                }
                jobs.push((segment, frame.row, view, expected));
            }
        }
        assert_eq!(jobs.len(), 216);
        let mut samples = Vec::with_capacity(jobs.len() * 2 * 8);
        for rep in 0..=8 {
            for (job, (segment, row, view, expected)) in jobs.iter().enumerate() {
                for order in 0..2 {
                    let arm = (rep + job + order + usize::from(reverse)) % 2;
                    let demand = &mut demands[arm];
                    let start = Instant::now();
                    if arm == 0 {
                        demand.replay_compact4(black_box(&baseline), black_box(view));
                    } else {
                        demand.replay_main(black_box(&candidate), black_box(view));
                    }
                    black_box(&*demand);
                    let ns = start.elapsed().as_nanos();
                    if rep > 0 {
                        samples.push((segment, row, arm, rep, order, ns));
                    }
                    expected.check(demand);
                }
            }
        }
        for (segment, row, arm, rep, order, ns) in samples {
            writeln!(
                times,
                "{corpus},{segment},{row},{},{rep},{order},{ns}",
                arms[arm]
            )
            .unwrap();
        }
        eprintln!(
            "{corpus}: 216 exact demand maps and ordered (original ordinal, Option<u32>) projection traces, 36 full scans, 8 measured rotations"
        );
    }
    for output in [&mut outputs[0], &mut times, &mut builds] {
        output.flush().unwrap();
    }
    outputs[1].flush().unwrap();
}
