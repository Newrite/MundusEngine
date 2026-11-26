//! Native proof of both directions of an already-resident deferred material LOD transition.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    asset::RenderAssetUsages,
    camera::{RenderTarget, ScalingMode},
    core_pipeline::{
        deferred::EarlyDeferredMaskProbe,
        prepass::{DeferredPrepass, ViewPrepassTextures},
    },
    light::GlobalAmbientLight,
    math::Affine3A,
    pbr::{
        DefaultOpaqueRendererMethod, MainViewMeshLodCamera, PreparedMaterial, StaticColorLod,
        StaticColorLods, StaticGpuSceneBudget, StaticMeshInstanceBuffers, StaticMeshInstances,
        install_main_view_mesh_lods,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp, RenderPlugin, RenderStartup,
        dedicated_memory::{DedicatedGpuBudget, DedicatedGpuLease},
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_resource::*,
        renderer::{RenderContext, RenderDevice},
        settings::{Backends, WgpuSettings},
        sync_world::MainEntity,
        view::{
            ExtractedView, NoIndirectDrawing, Tonemapping,
            screenshot::{Screenshot, ScreenshotCaptured},
        },
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

const SIDE: u32 = 128;
const POINTS: [u32; 4] = [20, 43, 85, 117];

#[derive(Resource)]
struct Scene {
    source: usize,
    owner: Entity,
    meshes: [Handle<Mesh>; 2],
    materials: [Handle<StandardMaterial>; 2],
    target: Handle<Image>,
}

#[derive(Default)]
struct Sample {
    pixels: Option<[[u8; 3]; 4]>,
    mask_invocations: Option<u64>,
}

#[derive(Clone)]
struct Request {
    serial: u32,
    result: Arc<Mutex<Sample>>,
}

#[derive(Resource)]
struct Proof {
    started: Instant,
    resident: Arc<AtomicBool>,
    step: usize,
    confirmed: usize,
    serial: u32,
    request: Option<Request>,
    source_ticks: Option<[[u32; 2]; 3]>,
    last_sample: Option<([[u8; 3]; 4], u64)>,
}

#[derive(Default, Resource)]
struct RenderRequest {
    resident: Option<Arc<AtomicBool>>,
    source: Option<(MainEntity, usize)>,
    request: Option<Request>,
    meshes: Option<[AssetId<Mesh>; 2]>,
    materials: Option<[AssetId<StandardMaterial>; 2]>,
}

#[derive(Resource)]
struct QueryBuffers {
    serial: AtomicU32,
    stock_binding: Mutex<Option<(Range<u32>, BufferId, u64)>>,
    statistics: QuerySet,
    resolve: Buffer,
    readback: Buffer,
}

struct Lease;

impl DedicatedGpuLease for Lease {
    fn confirm(&mut self) {}
    fn retire(&mut self) {}
}

fn main() -> AppExit {
    let source = match std::env::args().nth(1).as_deref() {
        Some("opaque") => 0,
        Some("mask") => 1,
        _ => panic!("usage: static_color_lod opaque|mask"),
    };
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
                features: WgpuFeatures::PIPELINE_STATISTICS_QUERY,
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
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(2)),
    ))
    .insert_resource(ClearColor(Color::BLACK))
    .insert_resource(DefaultOpaqueRendererMethod::deferred())
    .insert_resource(GlobalAmbientLight::NONE)
    .insert_resource(Proof {
        started: Instant::now(),
        resident: Arc::default(),
        step: 0,
        confirmed: 0,
        serial: 0,
        request: None,
        source_ticks: None,
        last_sample: None,
    })
    .add_systems(Startup, move |world: &mut World| setup(world, source))
    .add_systems(Update, drive);
    install_main_view_mesh_lods(&mut app);
    app.sub_app_mut(RenderApp)
        .insert_resource(StaticGpuSceneBudget(Arc::new(DedicatedGpuBudget::new(
            |bytes| (bytes <= 1024 * 1024).then(|| Box::new(Lease) as Box<dyn DedicatedGpuLease>),
            || 0,
        ))))
        .insert_resource(EarlyDeferredMaskProbe { begin, finish })
        .init_resource::<RenderRequest>()
        .add_systems(RenderStartup, setup_query)
        .add_systems(ExtractSchedule, extract);
    app.run()
}

fn setup(world: &mut World, source: usize) {
    let mut images = world.resource_mut::<Assets<Image>>();
    let target = images.add(Image::new_target_texture(
        SIDE,
        SIDE,
        TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    let mut alpha = Image::new(
        Extent3d {
            width: 2,
            height: 1,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        vec![255, 255, 255, 255, 255, 255, 255, 0],
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::all(),
    );
    alpha.sampler = bevy::image::ImageSampler::nearest();
    let alpha = images.add(alpha);
    let mut meshes = world.resource_mut::<Assets<Mesh>>();
    let meshes = [
        meshes.add(Rectangle::new(2.9, 1.6)),
        meshes.add(Rectangle::new(2., 1.6)),
    ];
    let mut materials = world.resource_mut::<Assets<StandardMaterial>>();
    let surface = StandardMaterial {
        unlit: true,
        ..default()
    };
    let materials = [
        materials.add(StandardMaterial {
            base_color: Color::srgb(1., 0., 0.),
            ..surface.clone()
        }),
        materials.add(StandardMaterial {
            base_color: Color::srgb(0., 1., 0.),
            base_color_texture: Some(alpha),
            alpha_mode: AlphaMode::Mask(0.5),
            ..surface
        }),
    ];
    world.spawn((
        Camera3d::default(),
        DeferredPrepass,
        NoIndirectDrawing,
        MainViewMeshLodCamera,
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
    ));
    let mut rows = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
    StaticMeshInstances::assign_pages([&mut rows], 1);
    let owner = world
        .spawn((
            Mesh3d(meshes[source].clone()),
            MeshMaterial3d(materials[source].clone()),
            rows,
        ))
        .id();
    world.insert_resource(Scene {
        source,
        owner,
        meshes,
        materials,
        target,
    });
}

fn drive(world: &mut World) {
    world.resource_scope(|world, mut proof: Mut<Proof>| {
        assert!(proof.started.elapsed() < Duration::from_secs(20), "physical LOD proof timed out in step {}, last sample {:?}", proof.step, proof.last_sample);
        if !proof.resident.load(Ordering::Acquire) {
            return;
        }
        let scene = world.resource::<Scene>();
        let owner = world.entity(scene.owner);
        assert_eq!(owner.get::<Mesh3d>().unwrap().id(), scene.meshes[scene.source].id());
        assert_eq!(owner.get::<MeshMaterial3d<StandardMaterial>>().unwrap().id(), scene.materials[scene.source].id());
        let ticks = [
            owner.get_change_ticks::<Mesh3d>().unwrap(),
            owner.get_change_ticks::<MeshMaterial3d<StandardMaterial>>().unwrap(),
            owner.get_change_ticks::<StaticMeshInstances>().unwrap(),
        ].map(|ticks| [ticks.added.get(), ticks.changed.get()]);
        assert_eq!(*proof.source_ticks.get_or_insert(ticks), ticks, "source bindings or rows rewritten");
        if let Some(request) = &proof.request {
            let result = request.result.lock().unwrap();
            let Some((pixels, mask_invocations)) = result.pixels.zip(result.mask_invocations) else { return; };
            let expects_mask = if proof.step == 1 { 1 - scene.source } else { scene.source } == 1;
            let colors = pixels.map(|rgb| rgb.map(|channel| channel > 32));
            let black = [false; 3];
            let red = [true, false, false];
            let green = [false, true, false];
            let expected = if expects_mask { [black, green, black, black] } else { [red, red, red, black] };
            let matches = colors == expected && (mask_invocations > 0) == expects_mask;
            drop(result);
            proof.last_sample = Some((pixels, mask_invocations));
            proof.request = None;
            if matches {
                proof.confirmed += 1;
            } else {
                proof.confirmed = 0;
            }
            if proof.confirmed == 2 {
                println!("source={} step={} masked={expects_mask} pixels={pixels:?} mask_invocations={mask_invocations}", scene.source, proof.step);
                proof.step += 1;
                proof.confirmed = 0;
                if proof.step == 3 {
                    world.write_message(AppExit::Success);
                    return;
                }
                let alternate = 1 - scene.source;
                let selection = (proof.step == 1).then_some(StaticColorLod {
                    source: scene.meshes[scene.source].id(),
                    mesh: scene.meshes[alternate].id(),
                    material: scene.materials[alternate].id(),
                });
                let owner = scene.owner;
                world.resource_mut::<StaticColorLods>().set(owner, selection);
            }
        }
        proof.serial += 1;
        let result = Arc::new(Mutex::new(Sample::default()));
        proof.request = Some(Request { serial: proof.serial, result: result.clone() });
        let target = world.resource::<Scene>().target.clone();
        world.spawn(Screenshot::image(target)).observe(move |mut event: On<ScreenshotCaptured>| {
            let image = std::mem::take(&mut event.image).try_into_dynamic().unwrap().to_rgb8();
            result.lock().unwrap().pixels = Some(POINTS.map(|x| image.get_pixel(x, SIDE / 2).0));
        });
    });
}

fn setup_query(device: Res<RenderDevice>, mut commands: Commands) {
    assert!(
        device
            .features()
            .contains(WgpuFeatures::PIPELINE_STATISTICS_QUERY),
        "fixture needs native pipeline statistics"
    );
    let statistics = device
        .wgpu_device()
        .create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("material LOD mask invocation query"),
            ty: wgpu::QueryType::PipelineStatistics(
                wgpu::PipelineStatisticsTypes::FRAGMENT_SHADER_INVOCATIONS,
            ),
            count: 1,
        });
    let buffer = |usage| {
        device.create_buffer(&BufferDescriptor {
            label: None,
            size: 8,
            usage,
            mapped_at_creation: false,
        })
    };
    commands.insert_resource(QueryBuffers {
        statistics,
        serial: AtomicU32::new(0),
        stock_binding: Mutex::new(None),
        resolve: buffer(BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC),
        readback: buffer(BufferUsages::MAP_READ | BufferUsages::COPY_DST),
    });
}

fn extract(
    proof: Extract<Res<Proof>>,
    scene: Extract<Option<Res<Scene>>>,
    mut render: ResMut<RenderRequest>,
) {
    render.request.clone_from(&proof.request);
    render.resident = Some(proof.resident.clone());
    if let Some(scene) = scene.as_ref() {
        render.source = Some((scene.owner.into(), scene.source));
        render.meshes = Some(scene.meshes.each_ref().map(Handle::id));
        render.materials = Some(scene.materials.each_ref().map(Handle::id));
    }
}

fn begin<'w>(world: &'w World, _: Entity, _: &ExtractedView) -> Option<&'w QuerySet> {
    let state = world.resource::<RenderRequest>();
    let resident = state.resident.as_ref()?;
    let (owner, source) = state.source?;
    let meshes = state.meshes?;
    let materials = state.materials?;
    let query = world.resource::<QueryBuffers>();
    let binding = world
        .resource::<StaticMeshInstanceBuffers>()
        .prepared_model_binding(owner, meshes[source], materials[source]);
    if !resident.load(Ordering::Acquire) {
        let prepared_meshes = world.resource::<RenderAssets<RenderMesh>>();
        let prepared_materials = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
        if binding.is_none()
            || !meshes.iter().all(|&id| prepared_meshes.get(id).is_some())
            || !materials
                .iter()
                .all(|id| prepared_materials.get(id.untyped()).is_some())
        {
            return None;
        }
        query.stock_binding.lock().unwrap().clone_from(&binding);
        resident.store(true, Ordering::Release);
    }
    let request = state.request.as_ref()?;
    assert_eq!(
        *query.stock_binding.lock().unwrap(),
        binding,
        "stock model allocation changed"
    );
    (query.serial.swap(request.serial, Ordering::Relaxed) != request.serial)
        .then_some(&query.statistics)
}

fn finish(
    world: &World,
    _: Entity,
    _: &ExtractedView,
    _: &ViewPrepassTextures,
    complete: bool,
    attachments: Result<(), &'static str>,
    context: &mut RenderContext<'_, '_>,
) {
    assert!(
        complete && attachments.is_ok(),
        "incomplete physical deferred pass"
    );
    let query = world.resource::<QueryBuffers>();
    let result = world
        .resource::<RenderRequest>()
        .request
        .as_ref()
        .unwrap()
        .result
        .clone();
    let encoder = context.command_encoder();
    encoder.resolve_query_set(&query.statistics, 0..1, &query.resolve, 0);
    encoder.copy_buffer_to_buffer(&query.resolve, 0, &query.readback, 0, Some(8));
    let readback = query.readback.clone();
    encoder.map_buffer_on_submit(&query.readback, MapMode::Read, .., move |status| {
        status.unwrap();
        let value = {
            let bytes = readback.slice(..).get_mapped_range().unwrap();
            u64::from_le_bytes(bytes[..8].try_into().unwrap())
        };
        readback.unmap();
        result.lock().unwrap().mask_invocations = Some(value);
    });
}
