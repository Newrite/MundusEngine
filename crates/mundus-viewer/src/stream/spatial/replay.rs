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

mod baseline;
mod frames;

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

#[test]
#[ignore = "exclusive CPU slot for frozen 200k corpus"]
fn archived_axis_bounds() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let output = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").unwrap();
    let output = Path::new(&output);
    fs::create_dir(output).unwrap();
    let writer = |name: &str| BufWriter::new(File::create_new(output.join(name)).unwrap());
    let mut slots = writer("slots.csv");
    writeln!(slots, "segment,row,kind,slot,main").unwrap();
    let mut work = writer("groups.csv");
    writeln!(work, "segment,row,arm,group,floor,effective_max,leaf_calls").unwrap();
    let mut bounds = writer("bounds.csv");
    writeln!(bounds, "segment,row,nodes,tighter,base_gap,candidate_gap").unwrap();
    let mut times = writer("timings.csv");
    writeln!(times, "segment,row,rep,order,arm,ns").unwrap();
    let mut builds = writer("build.csv");
    writeln!(builds, "rep,arm,ns,nodes,node_bytes,allocated_node_bytes").unwrap();
    let source =
        root.join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route/flight.csv");
    let pack = root.join("local-data/exterior-stress-corpus-200000/pack");
    let segments = frames::segments(&source);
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
    let old = baseline::PlacementIndex::new(&index.subjects);
    assert_eq!(old.ordinals, index.ordinals);
    assert_eq!(old.nodes.len(), index.nodes.len());
    for rep in 0..6 {
        for order in 0..2 {
            let original = (rep + order) % 2 == 0;
            // Input copy for both arms is outside the timer; output destruction is also excluded.
            let subjects: Vec<_> = index
                .subjects
                .iter()
                .map(|s| PlacementSubject {
                    texture: s.texture,
                    mesh: s.mesh,
                    bounds: s.bounds,
                })
                .collect();
            let start = Instant::now();
            let (ns, n, sz, cap) = if original {
                let built = black_box(baseline::PlacementIndex::new(black_box(&subjects)));
                (
                    start.elapsed().as_nanos(),
                    built.nodes.len(),
                    size_of::<baseline::Node>(),
                    built.nodes.capacity(),
                )
            } else {
                let built = black_box(PlacementIndex::new(black_box(subjects)));
                (
                    start.elapsed().as_nanos(),
                    built.nodes.len(),
                    size_of::<Node>(),
                    built.nodes.capacity(),
                )
            };
            writeln!(
                builds,
                "{rep},{},{ns},{n},{sz},{}",
                if original { "base" } else { "axis" },
                cap * sz
            )
            .unwrap();
        }
    }
    let mut base = baseline::PlacementDemand::default();
    let mut cand = PlacementDemand::default();
    let mut checked = 0;
    let mut scans = 0;
    for (segment, frames) in &segments {
        let views: Vec<_> = frames
            .iter()
            .map(|f| TextureView::main(transform(f.pose), UVec2::new(3440, 1440)))
            .collect();
        for (j, (frame, view)) in frames.iter().zip(&views).enumerate() {
            let row = frame.row;
            let volume = view.culling_volume().unwrap();
            base.replay_main(&old, view);
            cand.replay_main(index, view);
            macro_rules! saved {
                ($d:expr) => {{
                    let mut s = Slots::new(&world.0);
                    for (&k, v) in &$d.textures {
                        assert!(v.portal.is_none() && v.main.is_some());
                        s.textures[k] = v.main;
                    }
                    for (&k, v) in &$d.meshes {
                        assert!(v.portal.is_none() && v.main.is_some());
                        s.meshes[k] = v.main;
                    }
                    s
                }};
            }
            let expected = saved!(base);
            assert_eq!(expected, saved!(cand), "{segment}/{row}");
            for (kind, arr) in [("texture", &expected.textures), ("mesh", &expected.meshes)] {
                for (slot, value) in arr.iter().enumerate() {
                    writeln!(
                        slots,
                        "{segment},{row},{kind},{slot},{}",
                        value.map(|v| v.to_string()).unwrap_or_default()
                    )
                    .unwrap();
                }
            }
            macro_rules! count {
                ($tree:expr,$arm:expr) => {{
                    let mut out = Slots::new(&world.0);
                    for g in &$tree.groups {
                        out.pin(g.mesh);
                    }
                    for (i, g) in $tree.groups.iter().enumerate() {
                        let floor = out.floor(g.texture, g.mesh);
                        let mut calls = 0;
                        let high = $tree.maximum(g, Some(&volume), floor, |s| {
                            calls += 1;
                            view.pixels(s)
                        });
                        if high > floor {
                            out.add(g.texture, g.mesh, high);
                        }
                        writeln!(work, "{segment},{row},{},{i},{floor},{high},{calls}", $arm)
                            .unwrap();
                    }
                    assert_eq!(out, expected);
                }};
            }
            count!(old, "base");
            count!(index, "axis");
            if j == 0 {
                let (independent, exact) = flat(index, view, &world.0);
                assert_eq!(expected, independent);
                let mut maxima = vec![0; index.nodes.len()];
                let mut gaps = [0u64; 2];
                let mut tighter = 0;
                for (i, n) in index.nodes.iter().enumerate().rev() {
                    let actual = if n.leaf.is_empty() {
                        maxima[i + 1].max(maxima[n.right])
                    } else {
                        index.ordinals[n.leaf.clone()]
                            .iter()
                            .map(|&o| exact[o])
                            .max()
                            .unwrap()
                    };
                    maxima[i] = actual;
                    let (d0, b) = volume.replay_diameter_bound(n.bounds, n.max_diameter);
                    let (d1, a) = volume.pixel_bound(n.bounds, n.max_diameter, n.max_widths);
                    assert_eq!(d0, d1);
                    assert!(
                        b >= a && a >= actual,
                        "{segment}/{row} node {i}: {b} {a} {actual}"
                    );
                    tighter += usize::from(a < b);
                    gaps[0] += u64::from(b - actual);
                    gaps[1] += u64::from(a - actual);
                }
                writeln!(
                    bounds,
                    "{segment},{row},{},{tighter},{},{}",
                    maxima.len(),
                    gaps[0],
                    gaps[1]
                )
                .unwrap();
                scans += 1;
            }
            checked += 1;
        }
    }
    // Warm pass, then six alternate-order repeats for the same 216 recorded poses.
    for (segment, frames) in &segments {
        let views: Vec<_> = frames
            .iter()
            .map(|f| TextureView::main(transform(f.pose), UVec2::new(3440, 1440)))
            .collect();
        let mut samples = Vec::with_capacity(frames.len() * 2 * 6);
        for rep in 0..=6 {
            for (j, view) in views.iter().enumerate() {
                for order in 0..2 {
                    let original = (rep + order + j) % 2 == 0;
                    let start = Instant::now();
                    if original {
                        base.replay_main(black_box(&old), black_box(view));
                        black_box(&base);
                    } else {
                        cand.replay_main(black_box(index), black_box(view));
                        black_box(&cand);
                    }
                    let ns = start.elapsed().as_nanos();
                    if rep > 0 {
                        samples.push((j, rep, order, if original { "base" } else { "axis" }, ns));
                    }
                }
            }
        }
        for (j, rep, order, arm, ns) in samples {
            writeln!(
                times,
                "{segment},{},{rep},{order},{arm},{ns}",
                frames[j].row
            )
            .unwrap();
        }
    }
    assert_eq!((checked, scans), (216, 36));
    eprintln!(
        "{checked} exact frames; {scans} full scans; {} groups; {} nodes",
        index.groups.len(),
        index.nodes.len()
    );
}

mod leaf;

mod leaf;
