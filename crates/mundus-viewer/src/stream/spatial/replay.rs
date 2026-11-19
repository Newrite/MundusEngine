//! Bounded CPU experiment for the archived 3440×1440 horizon flight.
use super::*;
use crate::stream::{PlacementDemand, read_runtime};
use crate::texture::TextureView;
use crate::{SceneIndex, transform};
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

const WIDTH: u32 = 3440;
const HEIGHT: u32 = 1440;

#[derive(Default)]
struct Counts {
    bounds: usize,
    zero: usize,
    near: usize,
    pruned_by_floor: usize,
    leaves: usize,
    leaf_calls: usize,
    visible: usize,
    improvements: usize,
    seed_calls: usize,
    seed_pixels: u32,
}

struct Search<'a, 'b> {
    visited: Option<&'b mut Vec<usize>>,
    index: &'a PlacementIndex,
    volume: &'a CullingVolume,
    view: &'a TextureView,
    best: u32,
    witness: Option<usize>,
    counts: Counts,
}

impl Search<'_, '_> {
    fn bound<const COUNT: bool>(&mut self, node: usize) -> (f64, u32) {
        let n = &self.index.nodes[node];
        let (depth, upper) = self.volume.pixel_bound(n.bounds, n.max_diameter);
        if COUNT {
            self.counts.bounds += 1;
            self.counts.zero += usize::from(upper == 0);
            // This fixed, finite corpus has neither invalid nor astronomical bounds.
            self.counts.near +=
                usize::from(upper == WIDTH && depth <= f64::from(crate::portal::MAIN_NEAR));
        }
        (depth, upper)
    }

    fn visit<const COUNT: bool>(&mut self, i: usize, upper: u32) {
        if upper <= self.best {
            if COUNT && upper > 0 {
                self.counts.pruned_by_floor += 1;
            }
            return;
        }
        let node = &self.index.nodes[i];
        if !node.leaf.is_empty() {
            if COUNT {
                self.counts.leaves += 1;
            }
            for &ord in &self.index.ordinals[node.leaf.clone()] {
                let size = self.view.pixels(&self.index.subjects[ord].bounds);
                if COUNT {
                    self.counts.leaf_calls += 1;
                    if let Some(ids) = self.visited.as_deref_mut() {
                        ids.push(ord);
                    }
                    self.counts.visible += usize::from(size.is_some());
                }
                if let Some(pixels) = size
                    && pixels > self.best
                {
                    self.best = pixels;
                    self.witness = Some(ord);
                    if COUNT {
                        self.counts.improvements += 1;
                    }
                }
            }
            return;
        }
        let right = node.right;
        let left = i + 1;
        let (ld, lu) = self.bound::<COUNT>(left);
        let (rd, ru) = self.bound::<COUNT>(right);
        if ld > rd {
            self.visit::<COUNT>(right, ru);
            self.visit::<COUNT>(left, lu);
        } else {
            self.visit::<COUNT>(left, lu);
            self.visit::<COUNT>(right, ru);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Output {
    textures: Vec<Option<u32>>,
    meshes: Vec<Option<u32>>,
}

impl Output {
    fn new(world: &WorldIndex) -> Self {
        Self {
            textures: vec![None; world.textures.len()],
            meshes: vec![None; world.meshes.len()],
        }
    }

    fn reset(&mut self, index: &PlacementIndex) {
        self.textures.fill(None);
        self.meshes.fill(None);
        for group in &index.groups {
            if let Some(m) = group.mesh {
                self.meshes[m] = Some(0);
            }
        }
    }

    fn floor(&self, g: &PlacementGroup) -> u32 {
        g.texture
            .map(|i| self.textures[i].unwrap_or(0))
            .into_iter()
            .chain(g.mesh.map(|i| self.meshes[i].unwrap_or(0)))
            .min()
            .unwrap()
    }

    fn add(&mut self, texture: Option<usize>, mesh: Option<usize>, p: u32) {
        if let Some(i) = texture {
            self.textures[i] = Some(self.textures[i].unwrap_or(0).max(p));
        }
        if let Some(i) = mesh {
            self.meshes[i] = Some(self.meshes[i].unwrap_or(0).max(p));
        }
    }

    fn assert_reference(&self, reference: &PlacementDemand) {
        for (slots, map) in [
            (&self.textures, &reference.textures),
            (&self.meshes, &reference.meshes),
        ] {
            assert_eq!(slots.iter().flatten().count(), map.len());
            for (i, actual) in slots.iter().enumerate() {
                assert_eq!(*actual, map.get(&i).and_then(|p| p.main), "slot {i}");
                assert!(map.get(&i).is_none_or(|p| p.portal.is_none()));
            }
        }
    }
}

// Witnesses belong to exactly one immutable index, group order and view stream.
struct Trial<'a> {
    index: &'a PlacementIndex,
    witnesses: Vec<Option<usize>>,
    out: Output,
}

impl<'a> Trial<'a> {
    fn new(index: &'a PlacementIndex, world: &WorldIndex) -> Self {
        Self {
            index,
            witnesses: vec![None; index.groups.len()],
            out: Output::new(world),
        }
    }

    fn frame<const COUNT: bool, const SEED: bool>(
        &mut self,
        view: &TextureView,
        mut visited: Option<&mut Vec<usize>>,
        mut observe: impl FnMut(usize, u32, u32, &Counts),
    ) {
        self.out.reset(self.index);
        let volume = view.culling_volume().unwrap();
        for (i, group) in self.index.groups.iter().enumerate() {
            let floor = self.out.floor(group);
            let mut s = Search {
                visited: visited.as_deref_mut(),
                index: self.index,
                volume: &volume,
                view,
                best: floor,
                witness: None,
                counts: Counts::default(),
            };
            if SEED && let Some(ord) = self.witnesses[i] {
                let current = view.pixels(&self.index.subjects[ord].bounds);
                if COUNT {
                    s.counts.seed_calls = 1;
                    s.counts.seed_pixels = current.unwrap_or(0);
                }
                if let Some(p) = current
                    && p > floor
                {
                    s.best = p;
                    s.witness = Some(ord);
                }
            }
            let (_, upper) = s.bound::<COUNT>(group.root);
            s.visit::<COUNT>(group.root, upper);
            if SEED && let Some(ord) = s.witness {
                self.witnesses[i] = Some(ord);
            }
            if s.best > floor {
                self.out.add(group.texture, group.mesh, s.best);
            }
            if COUNT {
                observe(i, floor, s.best, &s.counts);
            }
        }
    }
}

fn calibration(
    index: &PlacementIndex,
    world: &WorldIndex,
    view: &TextureView,
    segment: &str,
    row: usize,
    sink: &mut impl Write,
) -> (Output, Vec<u32>) {
    // Independent full scan in authoring order; no BVH, witness, or cross-slot floor.
    let mut result = Output::new(world);
    let mut subject_max = Vec::with_capacity(index.subjects.len());
    for s in &index.subjects {
        if let Some(m) = s.mesh {
            result.meshes[m].get_or_insert(0);
        }
        let current = view.pixels(&s.bounds);
        if let Some(p) = current {
            result.add(s.texture, s.mesh, p);
        }
        subject_max.push(current.unwrap_or(0));
    }
    let volume = view.culling_volume().unwrap();
    let mut exact = vec![0; index.nodes.len()];
    for (i, n) in index.nodes.iter().enumerate().rev() {
        exact[i] = if n.leaf.is_empty() {
            exact[i + 1].max(exact[n.right])
        } else {
            index.ordinals[n.leaf.clone()]
                .iter()
                .map(|&o| subject_max[o])
                .max()
                .unwrap()
        };
    }
    let mut pair_max = Vec::new();
    for (g, group) in index.groups.iter().enumerate() {
        pair_max.push(exact[group.root]);
        let end = index
            .groups
            .get(g + 1)
            .map_or(index.nodes.len(), |next| next.root);
        let mut classes = [[0u64; 4]; 3];
        for (offset, n) in index.nodes[group.root..end].iter().enumerate() {
            let (d, u) = volume.pixel_bound(n.bounds, n.max_diameter);
            let true_max = exact[group.root + offset];
            assert!(
                u >= true_max,
                "{segment} {g}: unsafe upper bound {u} < {true_max}"
            );
            let class = if u == 0 {
                0
            } else if u == WIDTH && d <= f64::from(crate::portal::MAIN_NEAR) {
                1
            } else {
                2
            };
            let values = &mut classes[class];
            values[0] += 1;
            values[1] += u64::from(true_max == 0);
            values[2] += u64::from(u - true_max);
            values[3] += u64::from(u);
        }
        for (class, [nodes, empty, gap, upper]) in ["rejected", "near_window", "finite_front"]
            .into_iter()
            .zip(classes)
        {
            writeln!(
                sink,
                "{segment},{row},{g},{class},{nodes},{empty},{gap},{upper},{}",
                exact[group.root]
            )
            .unwrap();
        }
    }
    (result, pair_max)
}

#[test]
#[ignore = "offline fixed-corpus CPU replay; run only with the measurement slot"]
fn archived_horizon_demand() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let output = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").expect("fresh artifact directory");
    let output = Path::new(&output);
    fs::create_dir(output).unwrap();
    let pack = root.join("local-data/exterior-stress-corpus-200000/pack");
    let source = root.join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route");
    let segments = frames::segments(&source.join("flight.csv"));
    let vfs = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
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
    let index = &room.placements.index;
    assert_eq!(index.subjects.len(), 200_000);

    let mut raw = BufWriter::new(File::create_new(output.join("groups.csv")).unwrap());
    let mut times = BufWriter::new(File::create_new(output.join("timings.csv")).unwrap());
    writeln!(raw, "segment,row,mode,group,texture,mesh,population,floor,effective_max,bounds,zero,near_window,pruned_by_floor,leaves,leaf_calls,visible,improvements,seed_calls,seed_pixels").unwrap();
    writeln!(
        times,
        "segment,row,rotation_row,x,y,z,qx,qy,qz,qw,rep,arm,ns"
    )
    .unwrap();
    let mut population = std::collections::HashMap::new();
    for s in &index.subjects {
        *population.entry((s.texture, s.mesh)).or_insert(0usize) += 1;
    }
    let mut cal = BufWriter::new(File::create_new(output.join("bounds.csv")).unwrap());
    writeln!(cal, "segment,row,group,class,nodes,exact_zero_nodes,sum_upper_minus_exact,sum_upper,pair_exact_max").unwrap();
    let mut kernel = BufWriter::new(File::create_new(output.join("kernel.csv")).unwrap());
    writeln!(
        kernel,
        "segment,row,rep,leaves_projected,fully_front,near_crossing,fully_behind,ns"
    )
    .unwrap();
    let mut checked = 0;
    let mut scans = 0;
    let mut reference = PlacementDemand::default();
    for (segment, frames) in &segments {
        let views: Vec<_> = frames
            .iter()
            .map(|f| TextureView::main(transform(f.pose), UVec2::new(WIDTH, HEIGHT)))
            .collect();
        let mut a = Trial::new(index, &world.0);
        let mut b = Trial::new(index, &world.0);
        for (j, (frame, view)) in frames.iter().zip(&views).enumerate() {
            reference.replay_main(index, view);
            let flat =
                (j == 0).then(|| calibration(index, &world.0, view, segment, frame.row, &mut cal));
            let mut visited = Vec::new();
            for arm in ["base", "witness"] {
                let mut write = |i: usize, floor: u32, best: u32, c: &Counts| {
                    if let Some((_, exact)) = &flat {
                        assert_eq!(
                            best,
                            floor.max(exact[i]),
                            "{segment} group {i} exceeds or misses the flat maximum"
                        );
                    }
                    let g = &index.groups[i];
                    let pop = population[&(g.texture, g.mesh)];
                    writeln!(raw,"{segment},{},{arm},{i},{},{},{pop},{floor},{best},{},{},{},{},{},{},{},{},{},{}",frame.row,
                        g.texture.map_or(-1,|v| v as i64),g.mesh.map_or(-1,|v| v as i64),c.bounds,c.zero,c.near,c.pruned_by_floor,
                        c.leaves,c.leaf_calls,c.visible,c.improvements,c.seed_calls,c.seed_pixels).unwrap();
                };
                if arm == "base" {
                    a.frame::<true, false>(view, (j == 0).then_some(&mut visited), &mut write);
                } else {
                    b.frame::<true, true>(view, None, &mut write);
                }
            }
            a.out.assert_reference(&reference);
            assert_eq!(a.out, b.out, "{segment} row {}", frame.row);
            if let Some((independent, _)) = flat {
                assert_eq!(independent, a.out);
                let mut classifications = [0; 3];
                for &ord in &visited {
                    classifications[view.replay_near_class(&index.subjects[ord].bounds)] += 1;
                }
                for rep in 0..3 {
                    let start = Instant::now();
                    let checksum: u64 = visited
                        .iter()
                        .map(|&ord| {
                            u64::from(
                                black_box(view)
                                    .pixels(&index.subjects[ord].bounds)
                                    .unwrap_or(0),
                            )
                        })
                        .sum();
                    black_box(checksum);
                    let ns = start.elapsed().as_nanos();
                    let [front, crossing, behind] = classifications;
                    writeln!(
                        kernel,
                        "{segment},{},{rep},{},{front},{crossing},{behind},{ns}",
                        frame.row,
                        visited.len()
                    )
                    .unwrap();
                }
                scans += 1;
            }
            checked += 1;
        }
    }
    raw.flush().unwrap();
    cal.flush().unwrap();
    kernel.flush().unwrap();

    // Preallocate all state and time only the indicated projection. The engine arm
    // calls the unmodified projector; the two experimental arms share a dense slot
    // scratch representation. Measure one warm pass and three rotated orders.
    for (segment, frames) in &segments {
        let views: Vec<_> = frames
            .iter()
            .map(|f| TextureView::main(transform(f.pose), UVec2::new(WIDTH, HEIGHT)))
            .collect();
        let mut a = Trial::new(index, &world.0);
        let mut b = Trial::new(index, &world.0);
        let mut samples = Vec::with_capacity(9 * frames.len());
        for rep in 0..=3 {
            a.witnesses.fill(None);
            b.witnesses.fill(None);
            for (j, view) in views.iter().enumerate() {
                for order in 0..3 {
                    let arm = (order + rep) % 3;
                    let start = Instant::now();
                    match arm {
                        0 => {
                            reference.replay_main(index, black_box(view));
                            black_box(&reference);
                        }
                        1 => {
                            a.frame::<false, false>(black_box(view), None, |_, _, _, _| {});
                            black_box(&a.out);
                        }
                        _ => {
                            b.frame::<false, true>(black_box(view), None, |_, _, _, _| {});
                            black_box(&b.out);
                        }
                    }
                    let ns = start.elapsed().as_nanos();
                    if rep > 0 {
                        samples.push((j, rep, arm, ns));
                    }
                }
                a.out.assert_reference(&reference);
                assert_eq!(a.out, b.out, "timing arms diverged");
            }
        }
        for (j, rep, arm, ns) in samples {
            let frame = &frames[j];
            let [x, y, z] = frame.pose.translation;
            let [qx, qy, qz, qw] = frame.pose.rotation;
            let name = ["engine", "trial_base", "trial_witness"][arm];
            writeln!(
                times,
                "{segment},{},{},{x},{y},{z},{qx},{qy},{qz},{qw},{rep},{name},{ns}",
                frame.row, frame.rotation_row
            )
            .unwrap();
        }
    }

    times.flush().unwrap();
    eprintln!(
        "exact reference matched {checked} frames; {scans} independent 200k-subject scans; {} groups",
        index.groups.len()
    );
}

mod kernel;
