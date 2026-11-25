//! Compare effective stock C3 geometry with packed raster on the same D32 grid.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{RenderTarget, ScalingMode, primitives::Aabb},
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    light::CascadeShadowConfigBuilder,
    math::Affine3A,
    pbr::{
        LATE_SHADOW_PASS, OpaqueShadowDraw, OpaqueShadowSource, Shadow, ShadowOverlayView,
        StaticMeshInstanceBuffers, StaticMeshInstances, StaticMeshShadowLods, ViewLightEntities,
        ViewShadowBindings, per_view_shadow_pass, prepare_lights,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_phase::{PhaseItem, ViewBinnedRenderPhases},
        renderer::{RenderContext, RenderQueue, ViewQuery},
        settings::{Backends, WgpuSettings},
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    error::Error,
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

#[path = "tile_mixed/input.rs"]
mod input;
#[path = "tile_mixed/raster.rs"]
mod raster;
#[path = "tile_stage/readback.rs"]
mod readback;
#[allow(dead_code)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[allow(dead_code)]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;
#[allow(dead_code)]
#[path = "../src/render/shadow_lod/tile_payload.rs"]
mod tile_payload;
#[allow(dead_code)]
#[path = "../src/render/shadow_lod/tile_pipeline.rs"]
mod tile_pipeline;

const TILE_SIDE: u32 = 512;
const TILE_BYTES: u64 = TILE_SIDE as u64 * TILE_SIDE as u64 * 4;
const TIER_COUNT: usize = 3;
const READ_LIMIT: u64 = 2 << 20;
const SOURCE_TIERS: [usize; 2] = [0, 1];
const EFFECTIVE_TIERS: [usize; 2] = [0, 2];

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Control {
    WrongTier,
    WrongRange,
}

#[derive(Resource)]
struct Run {
    output: PathBuf,
    started: Instant,
    data: Arc<input::Case>,
    control: Control,
}

#[derive(Clone, Resource, ExtractResource)]
#[extract_app(RenderApp)]
struct Sources {
    camera: Entity,
    sun: Entity,
    casters: [Entity; 2],
    mesh: [Handle<Mesh>; TIER_COUNT],
    material: AssetId<StandardMaterial>,
    poses: [Weak<[Affine3A]>; 2],
    data: Arc<input::Case>,
    control: Control,
}

#[derive(Clone, Default, Resource)]
struct Outcome(Arc<Mutex<Option<Result<Report, String>>>>);

#[derive(Default, Resource)]
struct Progress(Mutex<Option<Capture>>);

struct Capture {
    stock: String,
    private: [String; 2],
    view: ShadowOverlayView,
    physical_draws: [OpaqueShadowDraw; 2],
    render: raster::Proof,
    period_ns: f32,
}

#[derive(Serialize)]
struct Report {
    accepted: bool,
    pack: String,
    mesh_slot: usize,
    mesh_resource: String,
    page: mundus_world::PlacementPageId,
    placements: [String; 2],
    rays: [f32; 3],
    tier_ranges: serde_json::Value,
    source_tiers: [usize; 2],
    effective_tiers: [usize; 2],
    physical_draws: [String; 2],
    layer: u32,
    frame: u32,
    clip_from_world: [u32; 16],
    stock_texture: String,
    private_textures: [String; 2],
    control: Control,
    packed_triangle_counts: [[u32; 2]; 2],
    nominal_stage_bytes: u64,
    stock_written_words: usize,
    stock_words_by_caster: [usize; 2],
    stock_difference_words: usize,
    stock_coverage_difference_words: usize,
    stock_max_depth_ulp: u32,
    negative_difference_words: usize,
    negative_words_outside_changed_caster: usize,
    raw_ticks: [u64; 4],
    timing_period_ns: f32,
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let pack = args
        .next()
        .ok_or("expected canonical cooked pack directory")?;
    let output = args.next().ok_or("expected new JSON report path")?.into();
    let control = match args.next().as_deref().and_then(|a| a.to_str()) {
        Some("wrong-tier") => Control::WrongTier,
        Some("wrong-range") => Control::WrongRange,
        _ => return Err("expected wrong-tier or wrong-range control".into()),
    };
    let five_degrees = match args.next().as_deref().and_then(|a| a.to_str()) {
        None => false,
        Some("--five-degrees") if args.next().is_none() => true,
        _ => return Err("expected only --five-degrees".into()),
    };
    let data = Arc::new(input::open(Path::new(&pack), five_degrees)?);
    let mut app = App::new();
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
    let outcome = Outcome::default();
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ))
    .add_plugins(ExtractResourcePlugin::<Sources>::default())
    .insert_resource(bevy::light::DirectionalLightShadowMap {
        size: TILE_SIDE as usize,
    })
    .insert_resource(Run {
        output,
        started: Instant::now(),
        data,
        control,
    })
    .insert_resource(outcome.clone())
    .add_systems(Startup, setup)
    .add_systems(Update, finish);
    app.sub_app_mut(RenderApp)
        .insert_resource(outcome)
        .init_resource::<Progress>()
        .init_resource::<StaticMeshShadowLods>()
        .add_systems(
            Render,
            choose_lod
                .after(prepare_lights)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Core3d,
            probe
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
    Ok(app.run())
}

fn setup(
    mut commands: Commands,
    run: Res<Run>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
) {
    let mesh = run
        .data
        .geometry
        .each_ref()
        .map(|geometry| meshes.add(input::stock_mesh(geometry)));
    let material = materials.add(StandardMaterial::default());
    let transforms = run
        .data
        .affines
        .map(|affine| Arc::<[Affine3A]>::from([affine]));
    let casters = std::array::from_fn(|i| {
        let affine = run.data.affines[i];
        commands
            .spawn((
                Mesh3d(mesh[SOURCE_TIERS[i]].clone()),
                MeshMaterial3d(material.clone()),
                Aabb {
                    center: affine.translation,
                    half_extents: Vec3::splat(run.data.radius).into(),
                },
                StaticMeshInstances::new(transforms[i].clone()).expect("validated rigid page pose"),
            ))
            .id()
    });
    let center = (run.data.affines[0].translation + run.data.affines[1].translation) * 0.5;
    let extent = run.data.radius + (run.data.affines[0].translation - center).length();
    let distance = 2. * extent + 4.;
    let center = Vec3::from(center);
    let rays = run.data.rays;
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
                    viewport_height: 2. * (extent + 1.),
                },
                far: 2. * distance,
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_translation(center - rays * distance).looking_to(rays, Vec3::Y),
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
                first_cascade_far_bound: distance * 0.1,
                maximum_distance: distance * 1.6,
                ..default()
            }
            .build(),
            Transform::IDENTITY.looking_to(rays, Vec3::Y),
        ))
        .id();
    commands.insert_resource(Sources {
        camera,
        sun,
        casters,
        mesh,
        material: material.id(),
        poses: transforms.each_ref().map(Arc::downgrade),
        data: run.data.clone(),
        control: run.control,
    });
}

fn choose_lod(
    frame: Res<FrameCount>,
    source: Option<Res<Sources>>,
    views: Query<(Entity, &ExtractedView), With<bevy::pbr::ShadowView>>,
    mut lods: ResMut<StaticMeshShadowLods>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
) {
    let view = source.as_ref().and_then(|source| {
        views.iter().find_map(|(id, view)| {
            let owner = view.retained_view_entity;
            (owner.main_entity.id() == source.sun
                && owner.subview_index == 3
                && owner.auxiliary_entity.map(|eye| eye.id()) == Some(source.camera))
            .then_some(id)
        })
    });
    lods.begin(frame.0, view);
    if let (Some(source), Some(view)) = (source, view) {
        // Deliberately exercise one compatible stock substitution in this fixture.
        lods.try_insert(
            view,
            source.mesh[SOURCE_TIERS[1]].id(),
            source.mesh[EFFECTIVE_TIERS[1]].id(),
            &meshes,
            &allocator,
        );
    }
}

fn prepared_draws(
    world: &World,
    view: &ShadowOverlayView,
    source: &Sources,
) -> Result<[OpaqueShadowDraw; 2], &'static str> {
    let phase = world
        .resource::<ViewBinnedRenderPhases<Shadow>>()
        .get(&view.retained)
        .ok_or("C3 phase absent")?;
    let models = world.resource::<StaticMeshInstanceBuffers>();
    let mut draws = [None, None];
    let complete = phase.visit_prepared(world, |item, kind| {
        let i = source
            .casters
            .iter()
            .position(|&e| e == item.main_entity().id())
            .ok_or("unexpected C3 caster")?;
        if !models.matches_cooked_poses(item.main_entity(), &source.poses[i]) {
            return Err("prepared model pose mismatch");
        }
        let claim = OpaqueShadowSource {
            mesh: source.mesh[SOURCE_TIERS[i]].id(),
            material: source.material,
            members: 1,
        };
        let draw = OpaqueShadowDraw::resolved(world, view, &item, kind, claim)
            .ok_or("prepared opaque draw unavailable")?;
        let tier = EFFECTIVE_TIERS[i];
        if draws[i].is_some()
            || draw.effective_mesh != source.mesh[tier].id()
            || draw.index_format != wgpu::IndexFormat::Uint32
            || draw.indices.len() != source.data.tiers[tier].indices as usize
        {
            return Err("prepared effective tier or index range mismatch");
        }
        draws[i] = Some(draw);
        Ok(true)
    })?;
    if !complete {
        return Err("prepared C3 phase stopped early");
    }
    let [a, b] = draws;
    Ok([
        a.ok_or("LOD0 group absent")?,
        b.ok_or("substituted LOD2 group absent")?,
    ])
}

fn probe(
    world: &World,
    eye: ViewQuery<(&ExtractedView, &ViewLightEntities, &ViewShadowBindings)>,
    mut ctx: RenderContext,
    mut gates: Local<BTreeSet<&'static str>>,
) {
    let Some(source) = world.get_resource::<Sources>() else {
        return;
    };
    let (eye, lights, bindings) = eye.into_inner();
    if eye.retained_view_entity.main_entity.id() != source.camera {
        return;
    }
    let mut pending = world
        .resource::<Progress>()
        .0
        .lock()
        .expect("mixed depth capture");
    let result = &world.resource::<Outcome>().0;
    if let Some(capture) = pending.as_ref() {
        if let Some(mapped) = capture.render.map.lock().expect("mixed depth map").take() {
            *result.lock().expect("mixed depth result") =
                Some(mapped.map(|data| verify(source, capture, data)));
        }
        return;
    }
    let Some(view) = lights.lights.iter().find_map(|&id| {
        let view = ShadowOverlayView::current(world, id)?;
        (view.retained.main_entity.id() == source.sun && view.retained.subview_index == 3)
            .then_some(view)
    }) else {
        return;
    };
    let stock = &bindings.directional_light_depth_texture;
    if stock.id() != view.stock_texture
        || view.size != [TILE_SIDE; 2]
        || view.retained.auxiliary_entity.map(|eye| eye.id()) != Some(source.camera)
    {
        return;
    }
    let physical_draws = match prepared_draws(world, &view, source) {
        Ok(draws) => draws,
        Err(reason) => {
            if gates.insert(reason) {
                info!(reason, "mixed-tier C3 waiting for current prepared draw");
            }
            return;
        }
    };
    let effective = physical_draws.each_ref().map(|draw| {
        source
            .mesh
            .iter()
            .position(|mesh| mesh.id() == draw.effective_mesh)
            .expect("validated tier ID")
    });
    let [a, b] = &physical_draws;
    info!(frame = view.frame, first = ?a, second = ?b, "prepared mixed-tier C3 ranges");
    match raster::encode(
        &mut ctx,
        stock,
        &view,
        &source.data,
        effective,
        source.control,
    ) {
        Ok((private, render)) => {
            *pending = Some(Capture {
                stock: format!("{:?}", stock.id()),
                private,
                view,
                physical_draws,
                render,
                period_ns: world.resource::<RenderQueue>().get_timestamp_period(),
            });
        }
        Err(error) => *result.lock().expect("mixed depth result") = Some(Err(error.to_owned())),
    }
}

fn verify(source: &Sources, capture: &Capture, snapshot: readback::Snapshot) -> Report {
    let plane = (TILE_SIDE * TILE_SIDE) as usize;
    let (stock, rest) = snapshot.words.split_at(plane);
    let (packed, negative) = rest.split_at(plane);
    let stock_written_words = stock.iter().filter(|&&word| word != 0).count();
    let stock_difference_words = stock.iter().zip(packed).filter(|(a, b)| a != b).count();
    let stock_coverage_difference_words = stock
        .iter()
        .zip(packed)
        .filter(|&(a, b)| (*a == 0) != (*b == 0))
        .count();
    let stock_max_depth_ulp = stock
        .iter()
        .copied()
        .zip(packed.iter().copied())
        .filter(|&(a, b)| a != 0 && b != 0)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    let negative_difference_words = stock.iter().zip(negative).filter(|(a, b)| a != b).count();
    let clip = Mat4::from_cols_array(&capture.view.clip_from_world.map(f32::from_bits));
    let caster_x = source.data.affines.map(|affine| {
        input::corners(source.data.local_bounds, affine)
            .into_iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), point| {
                let x = clip.project_point3(point).x;
                (lo.min(x), hi.max(x))
            })
    });
    let pixel = 2. / TILE_SIDE as f32;
    let within = |i: usize, caster: usize| {
        let x = ((i % TILE_SIDE as usize) as f32 + 0.5) * pixel - 1.;
        let (lo, hi) = caster_x[caster];
        (lo - pixel..=hi + pixel).contains(&x)
    };
    let stock_words_by_caster = std::array::from_fn(|caster| {
        stock
            .iter()
            .enumerate()
            .filter(|&(i, word)| *word != 0 && within(i, caster))
            .count()
    });
    let negative_words_outside_changed_caster = stock
        .iter()
        .zip(negative)
        .enumerate()
        .filter(|&(i, (a, b))| a != b && !within(i, 1))
        .count();
    let timestamps = snapshot
        .ticks
        .chunks_exact(2)
        .all(|pair| pair[0] != 0 && pair[1] >= pair[0]);
    Report {
        accepted: stock_words_by_caster.into_iter().all(|words| words > 0)
            && stock_difference_words == 0
            && negative_difference_words > 0
            && negative_words_outside_changed_caster == 0
            && capture.period_ns.is_finite()
            && capture.period_ns > 0.
            && timestamps,
        pack: source.data.pack.clone(),
        mesh_slot: source.data.slot,
        mesh_resource: source.data.key.clone(),
        page: source.data.page,
        placements: source
            .data
            .placements
            .each_ref()
            .map(|placement| placement.id.clone()),
        rays: source.data.rays.to_array(),
        tier_ranges: serde_json::to_value(&source.data.tiers).expect("tier receipts"),
        source_tiers: SOURCE_TIERS,
        effective_tiers: EFFECTIVE_TIERS,
        physical_draws: capture
            .physical_draws
            .each_ref()
            .map(|draw| format!("{draw:?}")),
        layer: capture.view.layer,
        frame: capture.view.frame,
        clip_from_world: capture.view.clip_from_world,
        stock_texture: capture.stock.clone(),
        private_textures: capture.private.clone(),
        control: source.control,
        packed_triangle_counts: capture.render.triangles,
        nominal_stage_bytes: capture.render.bytes,
        stock_written_words,
        stock_words_by_caster,
        stock_difference_words,
        stock_coverage_difference_words,
        stock_max_depth_ulp,
        negative_difference_words,
        negative_words_outside_changed_caster,
        raw_ticks: snapshot.ticks,
        timing_period_ns: capture.period_ns,
    }
}

fn finish(run: Res<Run>, outcome: Res<Outcome>, mut exit: MessageWriter<AppExit>) {
    if let Some(result) = outcome.0.lock().expect("mixed depth outcome").take() {
        let write = || -> Result<bool, Box<dyn Error>> {
            let report = result?;
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&run.output)?;
            serde_json::to_writer_pretty(file, &report)?;
            Ok(report.accepted)
        };
        match write() {
            Ok(true) => {
                exit.write(AppExit::Success);
            }
            Ok(false) => {
                error!("mixed-tier C3 failed D32 acceptance");
                exit.write(AppExit::error());
            }
            Err(error) => {
                error!("mixed-tier C3 failed: {error}");
                exit.write(AppExit::error());
            }
        }
    } else if run.started.elapsed() > Duration::from_secs(45) {
        error!(
            "mixed-tier C3 timed out waiting for both physical prepared tier ranges or readback"
        );
        exit.write(AppExit::error());
    }
}
