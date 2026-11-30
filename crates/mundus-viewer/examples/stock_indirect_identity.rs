//! Offscreen stock Bevy opaque indirect test. Run with `dx12` or `vulkan`.
//! JSONL reports the prepared ranges, GPU argument/count words and raster pixels.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    asset::RenderAssetUsages,
    camera::{RenderTarget, ScalingMode, visibility::NoCpuCulling},
    core_pipeline::{core_3d::Opaque3d, schedule::camera_driver},
    diagnostic::FrameCount,
    material::OpaqueRendererMethod,
    mesh::Indices,
    prelude::*,
    render::{
        RenderApp, RenderPlugin,
        batching::gpu_preprocessing::{
            GpuPreprocessingMode, GpuPreprocessingSupport, IndirectBatchSet,
            IndirectParametersBuffers, IndirectParametersBuffersSettings,
            IndirectParametersIndexed, IndirectParametersNonIndexed,
        },
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        pipelined_rendering::PipelinedRenderingPlugin,
        render_asset::RenderAssets,
        render_phase::{PhaseItemBatchSetKey, PhaseItemExtraIndex, ViewBinnedRenderPhases},
        render_resource::*,
        renderer::{RenderAdapterInfo, RenderContext, RenderGraph, RenderGraphSystems},
        settings::{Backends, WgpuSettings},
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, Tonemapping},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde::Serialize;
use std::{
    any::TypeId,
    error::Error,
    ops::Range,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SIDE: u32 = 64;
const ROW_BYTES: u32 = 4 * SIDE;
const PIXEL_BYTES: u64 = ROW_BYTES as u64 * SIDE as u64;
const SITES: [(u32, u32); 4] = [(16, 16), (48, 16), (16, 48), (48, 48)];
const CASES: [(&str, u8); 5] = [
    ("dense", 0b1111),
    ("sparse", 0b1001),
    ("empty", 0),
    ("repopulated", 0b0110),
    ("dense_again", 0b1111),
];

type Mailbox = Arc<Mutex<Option<Result<Sample, String>>>>;

#[derive(Clone, Resource, ExtractResource)]
#[extract_app(RenderApp)]
struct Probe {
    eye: Entity,
    target: Handle<Image>,
    step: usize,
    mailbox: Mailbox,
}

#[derive(Resource)]
struct Scene {
    entities: [Entity; 4],
    started: Instant,
    check: bool,
    failed: bool,
}

#[derive(Serialize)]
struct PreparedRange {
    representative: u64,
    mesh: String,
    phase_kind: String,
    indexed: bool,
    slots: Range<u32>,
    count_slot: Option<u32>,
}

#[derive(Serialize)]
struct CommandsSample {
    representative: u64,
    mesh: String,
    phase_kind: String,
    indexed: bool,
    slots: Range<u32>,
    count_slot: Option<u32>,
    count: Option<u32>,
    args: Vec<Vec<u32>>,
    drawn_instances: u32,
}

#[derive(Serialize)]
struct Sample {
    case: &'static str,
    frame: u32,
    backend: String,
    adapter: String,
    device_counted_feature: bool,
    expected_mask: u8,
    pixel_mask: u8,
    pixels_match: bool,
    pixels: [[u8; 4]; 4],
    ranges: Vec<CommandsSample>,
    // [count, base] for each live descriptor, including fixed-range draws.
    count_tables: [Vec<[u32; 2]>; 2],
    indirect_buffers: [String; 4],
    family_drawn_instances: [u32; 2],
    two_multibin_ranges: bool,
    effective_counts_match: bool,
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let backends = match args.next().as_deref() {
        Some("dx12") => Backends::DX12,
        Some("vulkan") => Backends::VULKAN,
        _ => return Err("usage: stock_indirect_identity dx12|vulkan [--check]".into()),
    };
    let check = match args.next().as_deref() {
        None => false,
        Some("--check") if args.next().is_none() => true,
        _ => return Err("usage: stock_indirect_identity dx12|vulkan [--check]".into()),
    };
    let mut settings = WgpuSettings {
        backends: Some(backends),
        ..default()
    };
    settings.instance_flags |=
        wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL;
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: settings.into(),
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .disable::<WinitPlugin>()
        .disable::<PipelinedRenderingPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    let mut app = App::new();
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
        ExtractResourcePlugin::<Probe>::default(),
    ))
    .add_systems(
        Startup,
        move |commands: Commands,
              images: ResMut<Assets<Image>>,
              meshes: ResMut<Assets<Mesh>>,
              materials: ResMut<Assets<StandardMaterial>>| {
            setup(commands, images, meshes, materials, check);
        },
    )
    .add_systems(Update, advance);
    app.sub_app_mut(RenderApp)
        .insert_resource(IndirectParametersBuffersSettings {
            allow_copies_from_indirect_parameter_buffers: true,
        })
        .add_systems(
            RenderGraph,
            capture
                .in_set(RenderGraphSystems::Render)
                .after(camera_driver)
                .before(RenderGraphSystems::Submit),
        );
    Ok(app.run())
}

fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    check: bool,
) {
    let mut image = Image::new_target_texture(SIDE, SIDE, TextureFormat::Rgba8UnormSrgb, None);
    image.texture_descriptor.usage |= TextureUsages::COPY_SRC;
    let target = images.add(image);
    let eye = commands
        .spawn((
            Camera3d::default(),
            Camera {
                clear_color: ClearColorConfig::Custom(Color::BLACK),
                ..default()
            },
            Msaa::Off,
            Tonemapping::None,
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::Fixed {
                    width: 4.,
                    height: 4.,
                },
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0., 0., 5.),
            RenderTarget::Image(target.clone().into()),
        ))
        .id();
    let material = materials.add(StandardMaterial {
        base_color: Color::WHITE,
        unlit: true,
        opaque_render_method: OpaqueRendererMethod::Forward,
        cull_mode: None,
        ..default()
    });
    let entities = std::array::from_fn(|i| {
        let (color, indexed): ([f32; 4], bool) = match i {
            0 => ([1., 0., 0., 1.], true),
            1 => ([0., 1., 0., 1.], true),
            2 => ([1., 0., 0., 1.], false),
            _ => ([0., 1., 0., 1.], false),
        };
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[-0.48, -0.4, 0.], [0.48, -0.4, 0.], [0., 0.48, 0.]],
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0., 0., 1.]; 3])
        .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, vec![color; 3]);
        if indexed {
            mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
        }
        commands
            .spawn((
                Mesh3d(meshes.add(mesh)),
                MeshMaterial3d(material.clone()),
                NoCpuCulling,
                position(i, CASES[0].1),
            ))
            .id()
    });
    commands.insert_resource(Probe {
        eye,
        target,
        step: 0,
        mailbox: default(),
    });
    commands.insert_resource(Scene {
        entities,
        started: Instant::now(),
        check,
        failed: false,
    });
}

fn position(index: usize, mask: u8) -> Transform {
    let x = if mask & (1 << index) == 0 {
        100.
    } else if index % 2 == 0 {
        -1.
    } else {
        1.
    };
    let y = if index < 2 { 1. } else { -1. };
    Transform::from_xyz(x, y, 0.)
}

fn advance(
    mut scene: ResMut<Scene>,
    mut probe: ResMut<Probe>,
    mut transforms: Query<&mut Transform>,
    mut exit: MessageWriter<AppExit>,
) {
    assert!(
        scene.started.elapsed() < Duration::from_secs(45),
        "stock indirect fixture timed out in {}",
        CASES[probe.step].0
    );
    let sample = probe.mailbox.lock().unwrap().take();
    let Some(sample) = sample else { return };
    let sample = sample.expect("stock indirect readback");
    println!(
        "{}",
        serde_json::to_string(&sample).expect("serialize evidence")
    );
    scene.failed |=
        !sample.pixels_match || !sample.two_multibin_ranges || !sample.effective_counts_match;
    probe.step += 1;
    let Some(&(_, mask)) = CASES.get(probe.step) else {
        exit.write(if scene.check && scene.failed {
            AppExit::error()
        } else {
            AppExit::Success
        });
        return;
    };
    for (index, entity) in scene.entities.iter().copied().enumerate() {
        *transforms.get_mut(entity).expect("caster transform") = position(index, mask);
    }
}

fn capture(world: &World, mut ctx: RenderContext, mut sampled: Local<Option<usize>>) {
    let Some(probe) = world.get_resource::<Probe>() else {
        return;
    };
    let frame = world.resource::<FrameCount>().0;
    if frame < 8 || *sampled == Some(probe.step) || probe.step >= CASES.len() {
        return;
    }
    let adapter = world.resource::<RenderAdapterInfo>();
    assert!(
        matches!(
            world
                .resource::<GpuPreprocessingSupport>()
                .max_supported_mode,
            GpuPreprocessingMode::Culling
        ),
        "stock preprocessing unavailable on {:?}",
        adapter.backend
    );
    let mut views = world
        .try_query::<(&MainEntity, &ExtractedView)>()
        .expect("view components");
    let Some((_, eye)) = views
        .iter(world)
        .find(|(entity, _)| entity.id() == probe.eye)
    else {
        return;
    };
    let Some(phase) = world
        .resource::<ViewBinnedRenderPhases<Opaque3d>>()
        .get(&eye.retained_view_entity)
    else {
        return;
    };
    let mut ranges = Vec::new();
    phase
        .visit_prepared::<std::convert::Infallible>(world, |item, kind| {
            if let PhaseItemExtraIndex::IndirectParametersIndex {
                range,
                batch_set_index,
            } = item.extra_index
            {
                ranges.push(PreparedRange {
                    representative: item.representative_entity.1.id().to_bits(),
                    mesh: format!("{:?}", item.bin_key.asset_id),
                    phase_kind: format!("{kind:?}"),
                    indexed: item.batch_set_key.indexed(),
                    slots: range,
                    count_slot: batch_set_index.map(u32::from),
                });
            }
            Ok(true)
        })
        .unwrap();
    if ranges.is_empty() {
        return;
    }
    let images = world.resource::<RenderAssets<GpuImage>>();
    let Some(image) = images.get(&probe.target) else {
        return;
    };
    let params = world.resource::<IndirectParametersBuffers>();
    let Some(phase_buffers) = params.get(&TypeId::of::<Opaque3d>()) else {
        return;
    };
    let sources = [
        phase_buffers.indexed.data_buffer(),
        phase_buffers.indexed.batch_sets_buffer(),
        phase_buffers.non_indexed.data_buffer(),
        phase_buffers.non_indexed.batch_sets_buffer(),
    ];
    let [
        Some(indexed),
        Some(indexed_counts),
        Some(nonindexed),
        Some(nonindexed_counts),
    ] = sources
    else {
        return;
    };
    let sources = [indexed, indexed_counts, nonindexed, nonindexed_counts];
    let indirect_buffers = sources.map(|buffer| format!("{:?}", buffer.id()));
    let batch_set_counts = [
        phase_buffers.batch_set_count(true),
        phase_buffers.batch_set_count(false),
    ];
    let mut size = PIXEL_BYTES;
    let sections: [Range<usize>; 4] = std::array::from_fn(|i| {
        let start = size;
        size += sources[i].size();
        start as usize..size as usize
    });
    let readback = ctx.render_device().create_buffer(&BufferDescriptor {
        label: Some("stock indirect arguments, counts and pixels"),
        size,
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let device_counted_feature = ctx
        .render_device()
        .features()
        .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT);
    let encoder = ctx.command_encoder();
    for (source, section) in sources.into_iter().zip(&sections) {
        encoder.copy_buffer_to_buffer(source, 0, &readback, section.start as u64, source.size());
    }
    encoder.copy_texture_to_buffer(
        image.texture.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: &readback,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(ROW_BYTES),
                rows_per_image: Some(SIDE),
            },
        },
        Extent3d {
            width: SIDE,
            height: SIDE,
            depth_or_array_layers: 1,
        },
    );
    let map = readback.clone();
    let mailbox = probe.mailbox.clone();
    let (case, expected_mask) = CASES[probe.step];
    let backend = format!("{:?}", adapter.backend);
    let adapter = adapter.name.clone();
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        let sample = result.map_err(|error| error.to_string()).map(|()| {
            let data = map
                .slice(..)
                .get_mapped_range()
                .expect("mapped stock readback");
            let pixels = SITES.map(|(x, y)| {
                let start = (y * ROW_BYTES + 4 * x) as usize;
                data[start..start + 4].try_into().unwrap()
            });
            let pixel_mask =
                pixels
                    .iter()
                    .enumerate()
                    .fold(0u8, |mask, (i, pixel): (_, &[u8; 4])| {
                        let channel = i % 2;
                        mask | (u8::from(
                            pixel[channel] > 128 && pixel[1 - channel] < 16 && pixel[2] < 16,
                        ) << i)
                    });
            let pixels_match = pixel_mask == expected_mask
                && pixels.iter().enumerate().all(|(i, pixel)| {
                    expected_mask & (1 << i) != 0 || pixel[..3].iter().all(|&channel| channel < 16)
                });
            let count_tables = std::array::from_fn(|family| {
                let count_words = &data[sections[family * 2 + 1].clone()];
                count_words
                    .chunks_exact(size_of::<IndirectBatchSet>())
                    .take(batch_set_counts[family])
                    .map(|row| [word(&row[..4]), word(&row[4..8])])
                    .collect::<Vec<_>>()
            });
            let mut family_drawn_instances = [0u32; 2];
            let ranges: Vec<_> = ranges
                .into_iter()
                .map(|record| {
                    let family = usize::from(!record.indexed);
                    let stride = if record.indexed {
                        size_of::<IndirectParametersIndexed>()
                    } else {
                        size_of::<IndirectParametersNonIndexed>()
                    };
                    let command_words = &data[sections[family * 2].clone()];
                    let args: Vec<Vec<u32>> = record
                        .slots
                        .clone()
                        .map(|slot| {
                            let start = slot as usize * stride;
                            command_words[start..start + stride]
                                .chunks_exact(4)
                                .map(word)
                                .collect()
                        })
                        .collect();
                    let count = record
                        .count_slot
                        .map(|slot| count_tables[family][slot as usize][0]);
                    let command_count = count.map_or(args.len(), |count| count as usize);
                    let drawn_instances = args.iter().take(command_count).map(|args| args[1]).sum();
                    family_drawn_instances[family] += drawn_instances;
                    CommandsSample {
                        representative: record.representative,
                        mesh: record.mesh,
                        phase_kind: record.phase_kind,
                        indexed: record.indexed,
                        slots: record.slots,
                        count_slot: record.count_slot,
                        count,
                        args,
                        drawn_instances,
                    }
                })
                .collect();
            let two_multibin_ranges = ranges.len() == 2
                && ranges.iter().all(|range| range.slots.len() == 2)
                && ranges[0].indexed != ranges[1].indexed;
            let effective_counts_match = family_drawn_instances
                == [
                    (expected_mask & 3).count_ones(),
                    (expected_mask & 12).count_ones(),
                ];
            Sample {
                case,
                frame,
                backend,
                adapter,
                device_counted_feature,
                expected_mask,
                pixel_mask,
                pixels_match,
                pixels,
                ranges,
                count_tables,
                indirect_buffers,
                family_drawn_instances,
                two_multibin_ranges,
                effective_counts_match,
            }
        });
        if sample.is_ok() {
            map.unmap();
        }
        *mailbox.lock().unwrap() = Some(sample);
    });
    *sampled = Some(probe.step);
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four bytes per GPU word"))
}
