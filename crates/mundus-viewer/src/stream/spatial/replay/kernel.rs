use super::*;

fn leaf_kernel<const OLD: bool>(
    view: &TextureView,
    index: &PlacementIndex,
    ordinals: &[usize],
) -> u64 {
    ordinals
        .iter()
        .map(|&o| {
            let bounds = &index.subjects[o].bounds;
            let p = if OLD {
                view.replay_old_pixels(bounds)
            } else {
                view.pixels(bounds)
            };
            u64::from(p.unwrap_or(0))
        })
        .sum()
}

fn projector_equal(a: &PlacementDemand, b: &PlacementDemand) {
    for (lhs, rhs) in [(&a.textures, &b.textures), (&a.meshes, &b.meshes)] {
        assert_eq!(lhs.len(), rhs.len());
        for (&slot, p) in lhs {
            let q = &rhs[&slot];
            assert_eq!((p.main, p.portal), (q.main, q.portal), "slot {slot}");
        }
    }
}

#[test]
#[ignore = "paired CPU measurement on the frozen 200k pack"]
fn paired_front_kernel() {
    TextureView::replay_edge_cases();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|p| p.join("artifacts/static-mesh-batches/tracy").is_dir())
        .unwrap();
    let out = std::env::var_os("MUNDUS_DEMAND_REPLAY_OUT").expect("fresh output directory");
    let out = Path::new(&out);
    fs::create_dir(out).unwrap();
    let mut samples = BufWriter::new(File::create_new(out.join("paired.csv")).unwrap());
    writeln!(samples,"segment,row,rotation_row,x,rep,first,old_projector_ns,new_projector_ns,old_leaf_ns,new_leaf_ns,leaf_calls").unwrap();
    let flight =
        root.join("artifacts/static-mesh-batches/tracy/5c00ea4-grouped-3440-run1/route/flight.csv");
    let vfs = Vfs::new(vec![
        Mount::packed(&root.join("local-data/exterior-stress-corpus-200000/pack")).unwrap(),
    ]);
    let world = SceneIndex::new(Arc::new(
        WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
    ));
    let room = read_runtime(
        &vfs,
        world.space("exterior-stress").unwrap(),
        &world.0,
        &world.2,
    )
    .unwrap();
    let index = &room.placements.index;
    assert_eq!(index.subjects.len(), 200_000);
    let mut old = PlacementDemand::default();
    let mut new = PlacementDemand::default();
    let mut production = PlacementDemand::default();
    let mut trial = Trial::new(index, &world.0);
    let segments = frames::segments(&flight);
    let mut checked = 0usize;
    let mut flat_scans = 0;
    let mut checked_leaf = 0;
    let mut prepared = Vec::new();

    // Finish every correctness gate before starting the timing run.
    for (segment, frames) in segments {
        let mut jobs = Vec::new();
        for (i, frame) in frames.into_iter().enumerate() {
            let view = TextureView::main(transform(frame.pose), UVec2::new(WIDTH, HEIGHT));
            let mut ords = Vec::new();
            trial.frame::<true, false>(&view, Some(&mut ords), |_, _, _, _| {});
            old.replay_kernel_main::<true>(index, &view);
            new.replay_kernel_main::<false>(index, &view);
            production.replay_main(index, &view);
            projector_equal(&old, &new);
            projector_equal(&new, &production);
            trial.out.assert_reference(&old);
            if i == 0 {
                let mut all = Output::new(&world.0);
                for s in &index.subjects {
                    if let Some(m) = s.mesh {
                        all.meshes[m].get_or_insert(0);
                    }
                    view.replay_projection_bits(&s.bounds);
                    if let Some(p) = view.replay_old_pixels(&s.bounds) {
                        all.add(s.texture, s.mesh, p);
                    }
                }
                all.assert_reference(&old);
                flat_scans += 1;
            } else {
                for &o in &ords {
                    view.replay_projection_bits(&index.subjects[o].bounds);
                }
            }
            checked_leaf += ords.len();
            checked += 1;
            jobs.push((frame, view, ords));
        }
        prepared.push((segment, jobs));
    }
    assert_eq!((checked, flat_scans), (216, 36));
    for (segment, jobs) in prepared {
        let mut durations = Vec::with_capacity(jobs.len() * 4);
        for rep in 0..=4 {
            for (j, (frame, view, ords)) in jobs.iter().enumerate() {
                let first = (rep + j) % 2;
                let mut t = [[0u128; 2]; 2];
                let mut checksums = [0; 2];
                for stage_order in 0..2 {
                    let stage = (rep / 2 + j + stage_order) % 2;
                    for k in 0..2 {
                        let arm = (first + k) % 2;
                        let start = Instant::now();
                        if stage == 0 {
                            if arm == 0 {
                                old.replay_kernel_main::<true>(index, black_box(view));
                                black_box(&old);
                            } else {
                                new.replay_kernel_main::<false>(index, black_box(view));
                                black_box(&new);
                            }
                        } else if arm == 0 {
                            checksums[0] = black_box(leaf_kernel::<true>(
                                black_box(view),
                                index,
                                black_box(ords),
                            ));
                        } else {
                            checksums[1] = black_box(leaf_kernel::<false>(
                                black_box(view),
                                index,
                                black_box(ords),
                            ));
                        }
                        t[stage][arm] = start.elapsed().as_nanos();
                    }
                }
                assert_eq!(checksums[0], checksums[1]);
                projector_equal(&old, &new);
                if rep > 0 {
                    durations.push((frame, rep, first, t, ords.len()));
                }
            }
        }
        for (frame, rep, first, [[op, np], [ol, nl]], n) in durations {
            writeln!(
                samples,
                "{segment},{},{},{},{rep},{first},{op},{np},{ol},{nl},{n}",
                frame.row, frame.rotation_row, frame.pose.translation[0]
            )
            .unwrap();
        }
    }
    samples.flush().unwrap();
    eprintln!(
        "Matched old/new per-slot outputs for {checked} views, {flat_scans} complete 200k flat scans; {checked_leaf} visited ordinals across all views; clipping rectangle bits and optional pixels checked."
    );
}
