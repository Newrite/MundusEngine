//! Native headless proof of the private stock C2/C3 overlay.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    asset::RenderAssetUsages,
    camera::{RenderTarget, ScalingMode, primitives::Aabb},
    core_pipeline::{Core3d, Core3dSystems},
    image::ImageSampler,
    light::CascadeShadowConfigBuilder,
    math::Affine3A,
    pbr::{
        LATE_SHADOW_PASS, OpaqueShadowSource, PreparedShadowOverlay, Shadow, ShadowBinKey,
        ShadowOverlayError, ShadowOverlaySpan, ShadowOverlayTarget, ShadowOverlayView, ShadowView,
        StaticMeshInstances, ViewLightEntities, ViewShadowBindings, per_view_shadow_pass,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        render_phase::{PhaseItem, ViewBinnedRenderPhases},
        render_resource::{RenderPassTimestampWrites, TextureId},
        renderer::{RenderContext, RenderQueue, ViewQuery},
        settings::{Backends, WgpuSettings},
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use bevy_wilderness::streamed::{self, StreamedTerrainPlugin};
use serde::Serialize;
use std::{
    error::Error,
    fs::OpenOptions,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[path = "tile_stage/readback.rs"]
mod readback;

const TILE_SIDE: u32 = 256;
const TILE_BYTES: u64 = (TILE_SIDE as u64) * (TILE_SIDE as u64) * 4;
const EPOCH: u64 = 37;
// Inside the C2/C3 overlap for this camera and the four fixed proof cascades.
const Z: f32 = 3.;
const CERTIFIED: [[f32; 2]; 2] = [[-3., -1.], [-3., 1.]];
const PARTIAL: [[f32; 2]; 2] = [[0., -1.], [0., 1.]];
const MASKED: [[f32; 2]; 2] = [[3., -1.], [3., 1.]];
const TERRAIN: [f32; 2] = [0., -3.];
const UNKNOWN: [f32; 2] = [0., 3.];
const HALF: f32 = 0.6;
const CPU_ALLOWANCE: Duration = Duration::from_millis(25);

#[derive(Resource)]
struct Run {
    path: PathBuf,
    started: Instant,
    cascade: u32,
}

#[derive(Clone, Resource, ExtractResource)]
#[extract_app(RenderApp)]
struct Sources {
    camera: Entity,
    sun: Entity,
    entities: [Entity; 5],
    claims: [OpaqueShadowSource; 3],
    cascade: u32,
}

#[derive(Resource, Default, Clone)]
struct ResultSlot(Arc<Mutex<Option<Result<Report, String>>>>);

#[derive(Resource, Default)]
struct Pending(Mutex<Option<Capture>>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Span {
    ordinal: u32,
    entity: String,
    kind: String,
    phase_instances: Range<u32>,
    excluded_instances: Option<Range<u32>>,
    physical_draw: Option<String>,
}

impl Span {
    fn new(span: ShadowOverlaySpan<'_>) -> Self {
        Self {
            ordinal: span.ordinal,
            entity: format!("{:?}", span.item.main_entity().id()),
            kind: format!("{:?}", span.kind),
            phase_instances: span.item.batch_range().clone(),
            excluded_instances: span.excluded.map(|draw| draw.instances.clone()),
            physical_draw: span.excluded.map(|draw| format!("{draw:?}")),
        }
    }
}

struct Capture {
    view: ShadowOverlayView,
    textures: [TextureId; 2],
    spans: [Vec<Span>; 2],
    counts: [u64; 2],
    resolved_rigid_draws: [u64; 2],
    aborted_first_stage_draws: u64,
    prepared_capture_bytes: usize,
    bytes: u64,
    period_ns: f32,
    map: readback::PendingMap,
}

#[derive(Serialize)]
struct Report {
    accepted: bool,
    cascade: u32,
    frame: u32,
    physical_layer: u32,
    stock_texture: String,
    private_textures: [String; 2],
    clip_from_world: [u32; 16],
    depth_and_normal_bias: [u32; 2],
    atlas_generation: u64,
    stale_generation_rejected: bool,
    stock_alias_rejected: bool,
    nominal_allocated_bytes: u64,
    prepared_spans: [Vec<Span>; 2],
    actual_draws: [u64; 2],
    resolved_rigid_draws: [u64; 2],
    aborted_first_stage_draws: u64,
    prepared_capture_bytes: usize,
    stock_vs_control_different_words: usize,
    stock_vs_overlay_different_words: usize,
    outside_certified_region: usize,
    mandatory_same_nonzero_words: [usize; 4],
    mask_interior_holes: usize,
    raw_ticks: [u64; 4],
    period_ns: f32,
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .ok_or("expected a new JSON receipt path")?
        .into();
    let cascade = match args.next().and_then(|v| v.into_string().ok()).as_deref() {
        Some("2") => 2,
        Some("3") => 3,
        _ => return Err("expected cascade 2 or 3".into()),
    };
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let slot = ResultSlot::default();
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
                features: wgpu::Features::TIMESTAMP_QUERY,
                ..default()
            }
            .into(),
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .disable::<WinitPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    let mut app = App::new();
    app.add_plugins((
        plugins,
        bevy_grass::GrassPlugin::default(),
        bevy_grass::FarGrassPlugin,
        StreamedTerrainPlugin,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ))
    .insert_resource(bevy::light::DirectionalLightShadowMap {
        size: TILE_SIDE as usize,
    })
    .insert_resource(Run {
        path,
        started: Instant::now(),
        cascade,
    })
    .insert_resource(slot.clone())
    .add_plugins(ExtractResourcePlugin::<Sources>::default())
    .add_systems(Startup, setup)
    .add_systems(Update, finish);
    app.sub_app_mut(RenderApp)
        .insert_resource(slot)
        .init_resource::<Pending>()
        .add_systems(
            Render,
            request_retained_capture
                .after(RenderSystems::PhaseSort)
                .before(RenderSystems::PrepareResourcesBatchPhases),
        )
        .add_systems(
            Core3d,
            probe
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
    Ok(app.run())
}

fn request_retained_capture(world: &mut World) {
    let Some(source) = world.get_resource::<Sources>() else {
        return;
    };
    if world
        .resource::<Pending>()
        .0
        .lock()
        .expect("proof state")
        .is_some()
    {
        return;
    }
    let bins = source
        .claims
        .iter()
        .map(|claim| ShadowBinKey {
            asset_id: claim.mesh.untyped(),
        })
        .collect();
    let (sun, camera, cascade) = (source.sun, source.camera, source.cascade);
    let mut views = world.query_filtered::<Entity, With<ShadowView>>();
    let Some(view) = views.iter(world).find_map(|id| {
        let view = ShadowOverlayView::current(world, id)?;
        (view.retained.main_entity.id() == sun
            && view.retained.subview_index == cascade
            && view.retained.auxiliary_entity.map(|eye| eye.id()) == Some(camera))
        .then_some(view)
    }) else {
        return;
    };
    if let Some(phase) = world
        .resource_mut::<ViewBinnedRenderPhases<Shadow>>()
        .get_mut(&view.retained)
    {
        phase.request_direct_capture(view.frame, bins, CPU_ALLOWANCE, 1 << 20);
    }
}

fn setup(
    mut commands: Commands,
    run: Res<Run>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut terrain_materials: ResMut<Assets<streamed::SurfaceMaterial>>,
    mut patch_meshes: ResMut<streamed::PatchMeshes>,
) {
    let mut alpha = Image::new(
        wgpu::Extent3d {
            width: 8,
            height: 8,
            depth_or_array_layers: 1,
        },
        wgpu::TextureDimension::D2,
        (0..64)
            .flat_map(|i| {
                [
                    255,
                    255,
                    255,
                    if (i / 8 + i % 8) % 2 == 0 { 255 } else { 0 },
                ]
            })
            .collect(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    );
    alpha.sampler = ImageSampler::nearest();
    let solid = materials.add(StandardMaterial::default());
    let masked = materials.add(StandardMaterial {
        cull_mode: None,
        alpha_mode: AlphaMode::Mask(0.5),
        base_color_texture: Some(images.add(alpha)),
        ..default()
    });
    let rectangle = meshes.add(Rectangle::new(2. * HALF, 2. * HALF));
    let mut group = |poses: [[f32; 2]; 2], material: &Handle<StandardMaterial>| {
        let points = poses.map(|[x, y]| Vec3::new(x, y, Z));
        let center = (points[0] + points[1]) / 2.;
        let half = (points[1] - points[0]).abs() / 2. + Vec3::splat(HALF);
        commands
            .spawn((
                Mesh3d(rectangle.clone()),
                MeshMaterial3d(material.clone()),
                Aabb {
                    center: center.into(),
                    half_extents: half.into(),
                },
                StaticMeshInstances::new(Arc::new(points.map(Affine3A::from_translation)))
                    .expect("valid rigid group"),
            ))
            .id()
    };
    let certified = group(CERTIFIED, &solid);
    let partial = group(PARTIAL, &solid);
    let cutout = group(MASKED, &masked);
    let unknown = commands
        .spawn((
            Mesh3d(rectangle.clone()),
            MeshMaterial3d(solid.clone()),
            Transform::from_xyz(UNKNOWN[0], UNKNOWN[1], Z),
        ))
        .id();

    // A physical Wilderness streamed terrain draw, arranged to face the proof light.
    let page = streamed::Page::new(
        [[-HALF, -HALF], [-HALF, HALF], [HALF, -HALF], [HALF, HALF]]
            .into_iter()
            .map(|[x, z]| streamed::Sample {
                position: [x, 0., z],
                normal: [0., 1., 0.],
                albedo: [0.4; 3],
                far_cover: [0.; 4],
            }),
        vec![0, 1, 2, 2, 1, 3],
    )
    .expect("valid test terrain");
    let aabb = page.bounds();
    let (geometry, _, terrain_material) = page.upload(
        &mut patch_meshes,
        &mut meshes,
        &mut images,
        &mut terrain_materials,
    );
    let terrain = commands
        .spawn((
            Mesh3d(geometry.handle.clone()),
            MeshMaterial3d(terrain_material),
            aabb,
            Transform::from_xyz(TERRAIN[0], TERRAIN[1], Z)
                .with_rotation(Quat::from_rotation_x(core::f32::consts::FRAC_PI_2)),
        ))
        .id();
    let target = images.add(Image::new_target_texture(
        TILE_SIDE,
        TILE_SIDE,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    let camera = commands
        .spawn((
            Camera3d::default(),
            RenderTarget::Image(target.into()),
            Msaa::Off,
            NoIndirectDrawing,
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 12.,
                },
                far: 40.,
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0., 0., 12.),
        ))
        .id();
    let sun = commands
        .spawn((
            DirectionalLight {
                shadow_maps_enabled: true,
                ..default()
            },
            CascadeShadowConfigBuilder {
                num_cascades: 4,
                first_cascade_far_bound: 1.,
                maximum_distance: 30.,
                ..default()
            }
            .build(),
            Transform::IDENTITY,
        ))
        .id();
    commands.insert_resource(Sources {
        camera,
        sun,
        cascade: run.cascade,
        entities: [certified, partial, cutout, terrain, unknown],
        claims: [
            OpaqueShadowSource {
                mesh: rectangle.id(),
                material: solid.id(),
                members: 2,
            },
            OpaqueShadowSource {
                mesh: rectangle.id(),
                material: solid.id(),
                members: 1,
            },
            OpaqueShadowSource {
                mesh: rectangle.id(),
                material: masked.id(),
                members: 2,
            },
        ],
    });
}

fn probe(
    world: &World,
    eye: ViewQuery<(&ExtractedView, &ViewLightEntities, &ViewShadowBindings)>,
    mut ctx: RenderContext,
) {
    let Some(source) = world.get_resource::<Sources>() else {
        return;
    };
    let (eye, lights, bindings) = eye.into_inner();
    if eye.retained_view_entity.main_entity.id() != source.camera {
        return;
    }
    let mut pending = world.resource::<Pending>().0.lock().expect("proof state");
    if let Some(capture) = pending.as_ref() {
        let Some(mapped) = capture.map.lock().expect("readback mutex").take() else {
            return;
        };
        let result = mapped.map(|snapshot| verify(capture, snapshot));
        *world
            .resource::<ResultSlot>()
            .0
            .lock()
            .expect("result mutex") = Some(result);
        return;
    }
    let Some(view) = lights.lights.iter().copied().find_map(|view| {
        let stamp = ShadowOverlayView::current(world, view)?;
        (stamp.retained.main_entity.id() == source.sun
            && stamp.retained.subview_index == source.cascade)
            .then_some(stamp)
    }) else {
        return;
    };
    let stock = &bindings.directional_light_depth_texture;
    if stock.id() != view.stock_texture
        || view.layer != source.cascade
        || view.retained.auxiliary_entity.map(|eye| eye.id()) != Some(source.camera)
    {
        return;
    }
    let Some(control) =
        PreparedShadowOverlay::prepare(world, view.view, EPOCH, CPU_ALLOWANCE, |_| None)
    else {
        return;
    };
    let Some(filtered) =
        PreparedShadowOverlay::prepare_retained(world, view.view, EPOCH, CPU_ALLOWANCE, |entity| {
            source.entities[..3]
                .iter()
                .position(|&e| entity.id() == e)
                .map(|i| source.claims[i])
        })
    else {
        return;
    };
    if filtered.eligible_draw_count() != 1 {
        return;
    }
    let phase = &world.resource::<ViewBinnedRenderPhases<Shadow>>()[&view.retained];
    if phase
        .prepared_direct_capture(view.frame.wrapping_sub(1))
        .is_some()
    {
        return;
    }
    let prepared_capture_bytes = filtered.census().capture_bytes;
    let device = ctx.render_device().clone();
    let private = [0, 1].map(|_| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("proof isolated private shadow overlay"),
            size: stock.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    });
    let queries = device
        .wgpu_device()
        .create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("private shadow overlay proof timing"),
            ty: wgpu::QueryType::Timestamp,
            count: 4,
        });
    let resolve_rigid = std::env::var_os("MUNDUS_STATIC_SUN_RESOLVE_RIGID").as_deref()
        == Some(std::ffi::OsStr::new("1"));
    let target = |texture, atlas_generation, timestamps| ShadowOverlayTarget {
        texture,
        atlas_generation,
        cpu_budget: CPU_ALLOWANCE,
        timestamps,
        resolve_rigid,
    };
    assert!(matches!(
        filtered.encode(
            world,
            &mut ctx,
            target(&private[1], EPOCH - 1, None),
            |_| {}
        ),
        Err(ShadowOverlayError::StaleViewOrAtlas)
    ));
    assert!(matches!(
        filtered.encode(world, &mut ctx, target(stock, EPOCH, None), |_| {}),
        Err(ShadowOverlayError::IncompatibleTarget)
    ));
    let mut spans = [Vec::new(), Vec::new()];
    let mut counts = [0; 2];
    let mut resolved_rigid_draws = [0; 2];
    let mut accepted = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("accepted shadow overlay proof pair"),
    });
    for (i, plan) in [&control, &filtered].into_iter().enumerate() {
        let start = (i * 2) as u32;
        let (_, encoded) = plan.stage(
            world,
            &device,
            &mut accepted,
            target(
                &private[i],
                EPOCH,
                Some(RenderPassTimestampWrites {
                    query_set: &queries,
                    beginning_of_pass_write_index: Some(start),
                    end_of_pass_write_index: Some(start + 1),
                }),
            ),
            |span| spans[i].push(Span::new(span)),
        );
        let Ok(encoded) = encoded else {
            return;
        };
        if encoded.commands.raw_accesses != 0
            || encoded.commands.direct_draws != encoded.commands.draws
            || encoded.excluded != i as u32
            || encoded.commands.draws != (5 - i) as u64
        {
            return;
        }
        counts[i] = encoded.commands.draws;
        resolved_rigid_draws[i] = encoded.resolved_rigid_draws;
    }
    if resolved_rigid_draws != [0, if resolve_rigid { 2 } else { 0 }] {
        return;
    }
    for (i, entity) in source.entities.iter().enumerate() {
        let entity = format!("{entity:?}");
        let present = |lane: usize| spans[lane].iter().any(|span| span.entity == entity);
        if !present(0) || present(1) != (i != 0) {
            return;
        }
    }
    let certified = format!("{:?}", source.entities[0]);
    if spans[0]
        .iter()
        .filter(|span| span.entity != certified)
        .ne(&spans[1])
    {
        return;
    }
    ctx.add_command_encoder(accepted);
    // If this rejected encoder reached the submit it would overwrite the
    // accepted full control with a filtered layer, changing real D32 words.
    let mut aborted = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("rejected shadow overlay proof pair"),
    });
    let (aborted_first_stage_draws, first) = filtered.stage(
        world,
        &device,
        &mut aborted,
        target(&private[0], EPOCH, None),
        |_| {},
    );
    let (_, second) = control.stage(
        world,
        &device,
        &mut aborted,
        ShadowOverlayTarget {
            cpu_budget: Duration::ZERO,
            ..target(&private[1], EPOCH, None)
        },
        |_| {},
    );
    if first.is_err()
        || aborted_first_stage_draws != 4
        || !matches!(second, Err(ShadowOverlayError::CpuBudgetExhausted))
    {
        return;
    }
    drop(aborted);
    let layers = [stock, &private[0], &private[1]].map(|texture| {
        texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2),
            aspect: wgpu::TextureAspect::DepthOnly,
            base_array_layer: view.layer,
            array_layer_count: Some(1),
            ..default()
        })
    });
    let map = readback::encode(&mut ctx, [&layers[0], &layers[1], &layers[2]], &queries);
    *pending = Some(Capture {
        view,
        textures: private.map(|target| target.id()),
        spans,
        counts,
        resolved_rigid_draws,
        aborted_first_stage_draws,
        prepared_capture_bytes,
        bytes: 2 * TILE_BYTES * u64::from(stock.size().depth_or_array_layers)
            + readback::STAGING_BYTES
            - 2 * TILE_BYTES,
        period_ns: world.resource::<RenderQueue>().get_timestamp_period(),
        map,
    });
}

fn screen_box(matrix: Mat4, [x, y]: [f32; 2], half: f32) -> [Vec2; 2] {
    let screen = |p: Vec4| {
        let q = matrix * p;
        Vec2::new(q.x * 0.5 + 0.5, 0.5 - q.y * 0.5) * TILE_SIDE as f32
    };
    let corners = [
        [x - half, y - half],
        [x - half, y + half],
        [x + half, y - half],
        [x + half, y + half],
    ]
    .map(|[x, y]| screen(Vec4::new(x, y, Z, 1.)));
    [
        corners
            .iter()
            .copied()
            .reduce(Vec2::min)
            .expect("four corners"),
        corners
            .iter()
            .copied()
            .reduce(Vec2::max)
            .expect("four corners"),
    ]
}

fn verify(capture: &Capture, snapshot: readback::Snapshot) -> Report {
    let matrix = Mat4::from_cols_array(&capture.view.clip_from_world.map(f32::from_bits));
    let area = TILE_SIDE as usize * TILE_SIDE as usize;
    let lanes: [&[u32]; 3] = std::array::from_fn(|i| &snapshot.words[i * area..(i + 1) * area]);
    let mut stock_difference = 0;
    let mut overlay_difference = 0;
    let mut outside = 0;
    let mut same = [0; 4];
    let mut holes = 0;
    let certified = CERTIFIED.map(|p| screen_box(matrix, p, HALF));
    let mandatory = [PARTIAL, MASKED, [TERRAIN; 2], [UNKNOWN; 2]]
        .map(|pair| pair.map(|p| screen_box(matrix, p, HALF)));
    let mask_inside = MASKED.map(|p| screen_box(matrix, p, HALF * 0.90));
    for i in 0..area {
        let pixel = Vec2::new(
            (i % TILE_SIDE as usize) as f32 + 0.5,
            (i / TILE_SIDE as usize) as f32 + 0.5,
        );
        let in_box = |b: &[Vec2; 2], slack: f32| {
            pixel.cmpge(b[0] - Vec2::splat(slack)).all()
                && pixel.cmple(b[1] + Vec2::splat(slack)).all()
        };
        let [stock, control, overlay] = lanes.map(|words| words[i]);
        stock_difference += usize::from(stock != control);
        if stock != overlay {
            overlay_difference += 1;
            outside +=
                usize::from(stock == 0 || overlay != 0 || !certified.iter().any(|b| in_box(b, 1.)));
        }
        if stock > 0 && stock == overlay {
            for (count, region) in same.iter_mut().zip(&mandatory) {
                *count += usize::from(region.iter().any(|b| in_box(b, 0.)));
            }
        }
        if stock == 0 && overlay == 0 && mask_inside.iter().any(|b| in_box(b, 0.)) {
            holes += 1;
        }
    }
    let accepted = stock_difference == 0
        && overlay_difference > 0
        && outside == 0
        && same.into_iter().all(|n| n > 0)
        && holes > 0
        && snapshot.ticks[0] < snapshot.ticks[1]
        && snapshot.ticks[2] < snapshot.ticks[3];
    Report {
        accepted,
        cascade: capture.view.retained.subview_index,
        frame: capture.view.frame,
        physical_layer: capture.view.layer,
        stock_texture: format!("{:?}", capture.view.stock_texture),
        private_textures: capture.textures.map(|id| format!("{id:?}")),
        clip_from_world: capture.view.clip_from_world,
        depth_and_normal_bias: [capture.view.depth_bias, capture.view.normal_bias],
        atlas_generation: EPOCH,
        stale_generation_rejected: true,
        stock_alias_rejected: true,
        nominal_allocated_bytes: capture.bytes,
        prepared_spans: capture.spans.clone(),
        actual_draws: capture.counts,
        resolved_rigid_draws: capture.resolved_rigid_draws,
        aborted_first_stage_draws: capture.aborted_first_stage_draws,
        prepared_capture_bytes: capture.prepared_capture_bytes,
        stock_vs_control_different_words: stock_difference,
        stock_vs_overlay_different_words: overlay_difference,
        outside_certified_region: outside,
        mandatory_same_nonzero_words: same,
        mask_interior_holes: holes,
        raw_ticks: snapshot.ticks,
        period_ns: capture.period_ns,
    }
}

fn finish(run: Res<Run>, result: Res<ResultSlot>, mut exit: MessageWriter<AppExit>) {
    let result = result.0.lock().expect("result slot").take();
    if let Some(result) = result {
        let verdict = || -> Result<bool, Box<dyn Error>> {
            let report = result?;
            let output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&run.path)?;
            serde_json::to_writer_pretty(output, &report)?;
            Ok(report.accepted)
        };
        match verdict() {
            Ok(true) => {
                exit.write(AppExit::Success);
            }
            Ok(false) => {
                error!("private shadow overlay proof mismatch");
                exit.write(AppExit::error());
            }
            Err(error) => {
                error!("private shadow overlay proof error: {error}");
                exit.write(AppExit::error());
            }
        }
    } else if run.started.elapsed() > Duration::from_secs(20) {
        error!("private shadow overlay never obtained all five stock casters");
        exit.write(AppExit::error());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        pbr::{Shadow, ShadowBatchSetKey, ShadowBinKey},
        render::{
            batching::gpu_preprocessing::GpuPreprocessingMode,
            render_phase::{
                BinnedRenderPhaseType, DrawFunctionId, PreparedBinnedItemKind,
                ViewBinnedRenderPhases,
            },
            render_resource::CachedRenderPipelineId,
            view::RetainedViewEntity,
        },
    };
    use core::convert::Infallible;

    #[test]
    fn prepared_shadow_traversal_keeps_unknown_order_and_can_abort() {
        let mut world = World::new();
        let entities = [0, 1, 2, 3].map(|_| world.spawn_empty().id());
        let retained = RetainedViewEntity::new(entities[0].into(), None, 3);
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        phases.prepare_for_new_frame(retained, GpuPreprocessingMode::PreprocessingOnly);
        let phase = phases.get_mut(&retained).unwrap();
        for (i, kind) in [
            BinnedRenderPhaseType::NonMesh,
            BinnedRenderPhaseType::UnbatchableMesh,
            BinnedRenderPhaseType::NonMesh,
            BinnedRenderPhaseType::BatchableMesh,
        ]
        .into_iter()
        .enumerate()
        {
            phase.add(
                ShadowBatchSetKey {
                    pipeline: CachedRenderPipelineId::INVALID,
                    draw_function: DrawFunctionId(i as u32),
                    material_bind_group_index: None,
                    slabs: default(),
                },
                ShadowBinKey {
                    asset_id: AssetId::<Mesh>::default().untyped(),
                },
                (entities[i], entities[i].into()),
                default(),
                kind,
            );
        }
        // The two mesh bins have not been physically prepared. Both actual
        // custom items remain eligible and preserve their stock traversal order.
        let mut actual = vec![];
        assert!(
            phase
                .visit_prepared::<Infallible>(&world, |item, kind| {
                    assert_eq!(kind, PreparedBinnedItemKind::NonMesh);
                    assert_eq!(item.batch_range(), &(0..1));
                    actual.push(item.entity());
                    Ok(true)
                })
                .unwrap()
        );
        assert_eq!(actual, [entities[0], entities[2]]);
        actual.clear();
        assert!(
            !phase
                .visit_prepared::<Infallible>(&world, |item, _| {
                    actual.push(item.entity());
                    Ok(false)
                })
                .unwrap()
        );
        assert_eq!(actual, [entities[0]]);
    }
}
