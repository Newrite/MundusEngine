//! Opt-in, single-threaded experiment for the complete dirty rebuild system.
use super::*;
use std::alloc::Global;
use std::cell::Cell;
#[cfg(not(feature = "probe-count"))]
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
enum Writer {
    Fresh,
    Reuse,
    Stack,
    Direct,
    DirectExact,
    #[cfg(feature = "scoped-rebuild")]
    Scoped,
}

const WRITERS: [Writer; 5 + cfg!(feature = "scoped-rebuild") as usize] = [
    Writer::Fresh,
    Writer::Reuse,
    Writer::Stack,
    Writer::Direct,
    Writer::DirectExact,
    #[cfg(feature = "scoped-rebuild")]
    Writer::Scoped,
];
#[cfg(feature = "scoped-rebuild")]
const DEFAULT_WRITER: Writer = Writer::Scoped;
#[cfg(not(feature = "scoped-rebuild"))]
const DEFAULT_WRITER: Writer = Writer::DirectExact;
thread_local! { static WRITER: Cell<Writer> = const { Cell::new(DEFAULT_WRITER) }; }

#[cfg(feature = "scoped-rebuild")]
pub(in crate::fields) fn uses_scoped_allocator() -> bool {
    matches!(WRITER.get(), Writer::Scoped)
}

pub(in crate::fields) fn entries(
    plans: &[Plan],
    old: &FieldTables,
    styles: &HashSet<AssetId<GrassStyle>>,
    images: &HashSet<AssetId<Image>>,
) -> Built {
    match WRITER.get() {
        Writer::Fresh => entries_for(plans, old, styles, images, old.fields.len(), |plan, out| {
            out.extend(field_entries(plan).collect::<Vec<_>>());
        }),
        Writer::Reuse => {
            let mut scratch = Vec::new();
            entries_for(plans, old, styles, images, old.fields.len(), |plan, out| {
                scratch.extend(field_entries(plan));
                out.append(&mut scratch);
            })
        }
        Writer::Stack => {
            let mut scratch = stack_allocator::HybridAllocator::<2048, Global>::new(Global);
            let built = entries_for(plans, old, styles, images, old.fields.len(), |plan, out| {
                let mut entries = Vec::with_capacity_in(1 + plan.species.len(), &scratch);
                entries.extend(field_entries(plan));
                out.extend_from_slice(&entries);
            });
            // Returning the latest block can leave its leading alignment padding.
            assert!(scratch.current_offset() < align_of::<FieldGpu>());
            scratch.reset();
            assert_eq!(scratch.current_offset(), 0);
            built
        }
        #[cfg(feature = "scoped-rebuild")]
        Writer::Scoped => entries_for(
            plans,
            old,
            styles,
            images,
            planned_entries(plans),
            |plan, out| out.extend(field_entries(plan)),
        ),
        Writer::DirectExact => entries_for(
            plans,
            old,
            styles,
            images,
            planned_entries(plans),
            |plan, out| {
                out.extend(field_entries(plan));
            },
        ),
        Writer::Direct => entries_for(plans, old, styles, images, old.fields.len(), |plan, out| {
            out.extend(field_entries(plan));
        }),
    }
}

fn bytes<
    T: bevy::render::render_resource::encase::ShaderType
        + bevy::render::render_resource::encase::internal::WriteInto,
>(
    data: &T,
) -> Vec<u8> {
    let mut buffer = bevy::render::render_resource::encase::StorageBuffer::new(Vec::new());
    buffer.write(data).unwrap();
    buffer.into_inner()
}

fn same(a: &FieldTables, b: &FieldTables) {
    assert_eq!(bytes(a.fields.as_ref()), bytes(b.fields.as_ref()));
    assert_eq!(bytes(a.chunks.as_ref()), bytes(b.chunks.as_ref()));
    same_tables(a, b, "writer results");
    assert!(
        a.heights
            .iter()
            .map(|v| v.to_bits())
            .eq(b.heights.iter().map(|v| v.to_bits()))
    );
    assert_eq!(
        (a.features, a.version, a.structure_version),
        (b.features, b.version, b.structure_version)
    );
}

#[test]
#[ignore = "release experiment; run separately with --nocapture"]
fn dirty_rebuild() {
    println!(
        "SCRATCH_BYTES,field_row,{},input,{},plan,{}",
        size_of::<FieldInputs>(),
        size_of::<Input>(),
        size_of::<Plan>()
    );
    #[cfg(feature = "scoped-rebuild")]
    println!("RESERVED_PER_SYSTEM,{}", size_of::<RebuildScratch>());
    let mut app = app();
    let meadow = add_style(&mut app, GrassStyle::MEADOW);
    // All 16 entries force the 2 KiB hybrid buffer onto its fallback.
    let mixed = add_style(
        &mut app,
        GrassStyle::MEADOW.with_species(
            (1..MAX_SPECIES)
                .map(|_| GrassSpecies::new(GrassBlade::CLOVER, 0.02))
                .collect::<Vec<_>>(),
        ),
    );
    let mask = add_image(&mut app, 8, 200);
    let height = add_image(&mut app, 8, 128);
    let sys = app.world_mut().register_system(rebuild);
    let mut entities = Vec::new();
    for (phase, count, samples) in [
        ("ordinary", 21, 1200),
        ("outlier", 1024, 120),
        ("recovery", 21, 1200),
    ] {
        while entities.len() > count {
            app.world_mut().despawn(entities.pop().unwrap());
        }
        while entities.len() < count {
            let i = entities.len();
            entities.push(
                app.world_mut()
                    .spawn((
                        GrassField {
                            size: Vec2::splat(32.0),
                            style: if i >= 21 && i % 8 == 0 {
                                mixed.clone()
                            } else {
                                meadow.clone()
                            },
                            density_map: Some(mask.clone()),
                            ground: GrassGround::Heightmap {
                                image: height.clone(),
                                height_scale: 1.0,
                            },
                        },
                        GlobalTransform::from_xyz(i as f32 * 32.0, 0.0, 0.0),
                    ))
                    .id(),
            );
        }
        let before = tables_now(&app);
        let mut oracle = None;
        for writer in WRITERS {
            WRITER.set(writer);
            app.world_mut().insert_resource(before.clone());
            app.world_mut().resource_mut::<TablesDirty>().mark_fields();
            app.world_mut()
                .resource_mut::<TablesDirty>()
                .styles
                .extend([meadow.id(), mixed.id()]);
            #[cfg(feature = "probe-count")]
            {
                let info = allocation_counter::measure(|| {
                    app.world_mut().run_system(sys).unwrap();
                });
                println!(
                    "TRANSITION,{phase},{writer:?},{},{},{},{}",
                    info.count_total, info.bytes_total, info.bytes_max, info.bytes_current
                );
            }
            #[cfg(not(feature = "probe-count"))]
            app.world_mut().run_system(sys).unwrap();
            let result = tables_now(&app);
            println!(
                "PUBLISHED,{phase},{writer:?},{},{}",
                result.fields.capacity() * size_of::<FieldGpu>(),
                result.slots.capacity() * size_of::<FieldSlot>()
            );
            if let Some(reference) = &oracle {
                same(reference, &result);
            } else {
                oracle = Some(result);
            }
        }
        WRITER.set(Writer::DirectExact);
        drop(oracle);
        drop(before);
        let mut times: [Vec<u128>; WRITERS.len()] =
            std::array::from_fn(|_| Vec::with_capacity(samples));
        let mut last = [0; WRITERS.len()];
        for round in 0..(samples + 64) {
            // Rotate order. Each path sees the same size and an equal mix of density values.
            for offset in 0..WRITERS.len() {
                let index = (round + offset) % WRITERS.len();
                WRITER.set(WRITERS[index]);
                let density = 2.0 + ((round * WRITERS.len() + offset) % 3) as f32;
                for style in [&meadow, &mixed] {
                    app.world_mut()
                        .resource_mut::<Assets<GrassStyle>>()
                        .get_mut(style)
                        .unwrap()
                        .density = density;
                    app.world_mut()
                        .resource_mut::<TablesDirty>()
                        .styles
                        .insert(style.id());
                }
                #[cfg(feature = "probe-count")]
                let info = allocation_counter::measure(|| {
                    app.world_mut().run_system(sys).unwrap();
                });
                #[cfg(feature = "probe-count")]
                if round == 64 {
                    println!(
                        "HEAP,{phase},{:?},{},{},{},{}",
                        WRITERS[index],
                        info.count_total,
                        info.bytes_total,
                        info.bytes_max,
                        info.bytes_current
                    );
                }
                #[cfg(not(feature = "probe-count"))]
                {
                    let started = Instant::now();
                    app.world_mut().run_system(sys).unwrap();
                    if round >= 64 {
                        times[index].push(started.elapsed().as_nanos());
                    }
                }
                let table = app.world().resource::<FieldTables>();
                last[index] = table.fields.capacity();
                assert_eq!(table.slots.len(), count);
                assert_eq!(table.fields[0].shape.w, density);
            }
        }
        for (i, results) in times.iter_mut().enumerate() {
            if results.is_empty() {
                continue;
            }
            if std::env::var_os("MUNDUS_GRASS_RAW").is_some() {
                println!("SAMPLES_NS,{phase},{:?},{results:?}", WRITERS[i]);
            }
            results.sort_unstable();
            println!(
                "TIME,{phase},{:?},{},{},{},{},{}",
                WRITERS[i],
                results.len(),
                results[(results.len() * 50).div_ceil(100) - 1],
                results[(results.len() * 95).div_ceil(100) - 1],
                results[(results.len() * 99).div_ceil(100) - 1],
                last[i] * size_of::<FieldGpu>()
            );
        }
    }
}
