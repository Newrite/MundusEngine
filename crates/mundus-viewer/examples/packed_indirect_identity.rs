//! Native pixel check for two rigid draw groups sharing a single model page.
use bevy::{
    app::PluginsState,
    asset::RenderAssetUsages,
    camera::{
        RenderTarget, ScalingMode,
        primitives::Aabb,
        visibility::{GpuFrustumCandidate, GpuFrustumView, NoAutoAabb},
    },
    core_pipeline::{prepass::DeferredPrepass, schedule::camera_driver},
    light::GlobalAmbientLight,
    math::Affine3A,
    pbr::{
        DefaultOpaqueRendererMethod, MainViewMeshLodCamera, PreparedMaterial, StaticColorLod,
        StaticColorLods, StaticGpuSceneBudget, StaticMeshInstances, install_main_view_mesh_lods,
    },
    prelude::*,
    render::{
        RenderApp, RenderPlugin,
        dedicated_memory::{DedicatedGpuBudget, DedicatedGpuLease},
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        pipelined_rendering::PipelinedRenderingPlugin,
        render_asset::RenderAssets,
        render_resource::{BufferDescriptor, BufferUsages, TextureFormat, TextureUsages},
        renderer::{RenderContext, RenderDevice, RenderGraph, RenderGraphSystems},
        settings::WgpuSettings,
        view::{NoIndirectDrawing, Tonemapping},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const BLACK: [bool; 3] = [false, false, false];
const RED: [bool; 3] = [true, false, false];
const GREEN: [bool; 3] = [false, true, false];
const BLUE: [bool; 3] = [false, false, true];

#[derive(Resource, Clone)]
struct Output {
    target: AssetId<Image>,
    sample: Arc<Mutex<Option<[[[u8; 4]; 4]; 2]>>>,
}

struct Selection {
    owner: Entity,
    source: AssetId<Mesh>,
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
}

struct Lease;
impl DedicatedGpuLease for Lease {
    fn confirm(&mut self) {}
    fn retire(&mut self) {}
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (backend, force_direct) = match args.as_slice() {
        [backend, mode] => {
            let backend = match backend.as_str() {
                "dx12" => wgpu::Backends::DX12,
                "vulkan" => wgpu::Backends::VULKAN,
                _ => panic!("expected dx12 or vulkan"),
            };
            let direct = match mode.as_str() {
                "counted" => false,
                "direct" => true,
                _ => panic!("expected counted or direct"),
            };
            (backend, direct)
        }
        _ => panic!("usage: packed_indirect_identity dx12|vulkan counted|direct"),
    };
    assert_eq!(
        std::env::var("MUNDUS_STATIC_GPU_SCENE").as_deref() == Ok("direct"),
        force_direct,
        "set MUNDUS_STATIC_GPU_SCENE=direct only for the direct arm"
    );
    let mut settings = WgpuSettings {
        backends: Some(backend),
        ..default()
    };
    settings
        .instance_flags
        .insert(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    println!("requested flags={:?}", settings.instance_flags);
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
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
            .disable::<PipelinedRenderingPlugin>(),
    );
    app.insert_resource(ClearColor(Color::BLACK))
        .insert_resource(GlobalAmbientLight::NONE)
        .insert_resource(DefaultOpaqueRendererMethod::deferred());
    install_main_view_mesh_lods(&mut app);
    let (eye, output, selection) = setup(app.world_mut(), force_direct);
    app.sub_app_mut(RenderApp)
        .insert_resource(output.clone())
        .insert_resource(StaticGpuSceneBudget(Arc::new(DedicatedGpuBudget::new(
            |bytes| {
                (bytes <= 4 * 1024 * 1024).then(|| Box::new(Lease) as Box<dyn DedicatedGpuLease>)
            },
            || 0,
        ))))
        .add_systems(
            RenderGraph,
            read_pixels
                .in_set(RenderGraphSystems::Render)
                .after(camera_driver)
                .before(RenderGraphSystems::Submit),
        );
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
    for (name, x, expected) in [
        ("dense", 0.0, [RED, GREEN, RED, GREEN]),
        ("sparse", 4.0, [RED, GREEN, BLACK, BLACK]),
        ("empty", 12.0, [BLACK; 4]),
        ("repopulated", -4.0, [BLACK, BLACK, RED, GREEN]),
        ("selected_lod", 0.0, [RED, BLUE, RED, BLUE]),
    ] {
        if name == "selected_lod" {
            let render_world = app.sub_app(RenderApp).world();
            assert!(
                render_world
                    .resource::<RenderAssets<RenderMesh>>()
                    .get(selection.mesh.id())
                    .is_some()
            );
            assert!(
                render_world
                    .resource::<ErasedRenderAssets<PreparedMaterial>>()
                    .get(selection.material.id().untyped())
                    .is_some()
            );
            app.world_mut().resource_mut::<StaticColorLods>().set(
                selection.owner,
                Some(StaticColorLod {
                    source: selection.source,
                    mesh: selection.mesh.id(),
                    material: selection.material.id(),
                }),
            );
        }
        app.world_mut()
            .get_mut::<Transform>(eye)
            .unwrap()
            .translation
            .x = x;
        for _ in 0..8 {
            app.update();
            app.sub_app(RenderApp)
                .world()
                .resource::<RenderDevice>()
                .wgpu_device()
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(10)),
                })
                .unwrap();
        }
        let [pixels, high_pixels] = output
            .sample
            .lock()
            .unwrap()
            .take()
            .expect("rendered image");
        let rgb = pixels.map(|pixel| [pixel[0] > 32, pixel[1] > 32, pixel[2] > 32]);
        println!(
            "{name} mode={} pixels={pixels:?} expected={expected:?}",
            if force_direct { "direct" } else { "counted" }
        );
        assert_eq!(rgb, expected, "wrong {name} identities");
        if name == "selected_lod" {
            let high_rgb = high_pixels.map(|[r, g, b, _]| [r > 32, g > 32, b > 32]);
            assert_eq!(
                high_rgb,
                [RED, BLACK, RED, BLACK],
                "the alternate mesh must replace the taller green source mesh",
            );
        }
    }
}

fn setup(world: &mut World, force_direct: bool) -> (Entity, Output, Selection) {
    let mut image = Image::new_target_texture(WIDTH, HEIGHT, TextureFormat::Rgba8UnormSrgb, None);
    image.texture_descriptor.usage |= TextureUsages::COPY_SRC;
    image.asset_usage = RenderAssetUsages::RENDER_WORLD;
    let target = world.resource_mut::<Assets<Image>>().add(image);
    let mut eye = world.spawn((
        Camera3d::default(),
        DeferredPrepass,
        NoIndirectDrawing,
        MainViewMeshLodCamera,
        Msaa::Off,
        Tonemapping::None,
        Projection::Orthographic(OrthographicProjection {
            scaling_mode: ScalingMode::Fixed {
                width: 8.,
                height: 4.,
            },
            ..OrthographicProjection::default_3d()
        }),
        Transform::from_xyz(0., 0., 5.),
        RenderTarget::Image(target.clone().into()),
    ));
    if !force_direct {
        eye.insert(GpuFrustumView);
    }
    let eye = eye.id();
    let mut groups = [[-3., 1.], [-1., 3.]].map(|positions| {
        StaticMeshInstances::new(Arc::new(
            positions.map(|x| Affine3A::from_translation(Vec3::new(x, 0., 0.))),
        ))
        .unwrap()
    });
    StaticMeshInstances::assign_pages(groups.iter_mut(), 4);
    assert_eq!(groups[0].instance_range(), 0..2);
    assert_eq!(groups[1].instance_range(), 2..4);
    let mut source_owner = None;
    for (rows, (x, color)) in groups.into_iter().zip([
        (-1.0, Color::srgb(1., 0., 0.)),
        (1.0, Color::srgb(0., 1., 0.)),
    ]) {
        let mesh = world
            .resource_mut::<Assets<Mesh>>()
            .add(Rectangle::new(0.8, 1.0));
        let material = world
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial {
                base_color: color,
                unlit: true,
                ..default()
            });
        let source = mesh.id();
        let owner = world
            .spawn((
                Mesh3d(mesh),
                MeshMaterial3d(material),
                rows,
                GpuFrustumCandidate,
                NoAutoAabb,
                Aabb::from_min_max(Vec3::new(x - 2.4, -0.5, 0.), Vec3::new(x + 2.4, 0.5, 0.)),
            ))
            .id();
        source_owner = Some((owner, source));
    }
    let (owner, source) = source_owner.unwrap();
    let mesh = world
        .resource_mut::<Assets<Mesh>>()
        .add(Rectangle::new(0.8, 0.5));
    let material = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0., 0., 1.),
            unlit: true,
            ..default()
        });
    (
        eye,
        Output {
            target: target.id(),
            sample: Arc::default(),
        },
        Selection {
            owner,
            source,
            mesh,
            material,
        },
    )
}

fn read_pixels(
    output: Res<Output>,
    images: Res<RenderAssets<bevy::render::texture::GpuImage>>,
    device: Res<RenderDevice>,
    mut context: RenderContext,
) {
    let Some(image) = images.get(output.target) else {
        return;
    };
    let bytes_per_row = WIDTH * 4;
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some("packed identity pixel readback"),
        size: u64::from(bytes_per_row * HEIGHT),
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let encoder = context.command_encoder();
    encoder.copy_texture_to_buffer(
        image.texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(HEIGHT),
            },
        },
        wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
    );
    let mapped = buffer.clone();
    let sample = output.sample.clone();
    encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |result| {
        result.expect("map pixel readback");
        {
            let bytes = mapped.slice(..).get_mapped_range().unwrap();
            let pixels = [HEIGHT / 2, HEIGHT / 2 - 3].map(|y| {
                [8, 24, 40, 56].map(|x| {
                    let start = (y * bytes_per_row + x * 4) as usize;
                    bytes[start..start + 4].try_into().unwrap()
                })
            });
            *sample.lock().unwrap() = Some(pixels);
        }
        mapped.unmap();
    });
}
