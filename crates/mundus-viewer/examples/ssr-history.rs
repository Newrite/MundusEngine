//! Headless raster control of the exact radiance/depth texture traced by water SSR.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{Hdr, RenderTarget},
    core_pipeline::schedule::{Core3d, Core3dSystems},
    pbr::{
        OpaqueSnapshot, OpaqueSnapshotPlugin, SnapshotTexture, SsrHistoryBudget, SsrHistoryPass,
    },
    prelude::*,
    render::{
        RenderApp, RenderPlugin,
        extract_component::{ExtractComponent, ExtractComponentPlugin},
        render_resource::*,
        renderer::{RenderContext, ViewQuery},
        settings::{Backends, WgpuSettings},
        view::Tonemapping,
    },
    shader::{Shader, ShaderRef},
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Asset, TypePath, AsBindGroup, Clone)]
struct Signal {
    #[uniform(0)]
    unused: f32,
}
const DONOR_SHADER: Handle<Shader> =
    bevy::asset::uuid_handle!("27da67f6-15b5-41c8-bb11-e539370db8f2");

impl Material for Signal {
    fn fragment_shader() -> ShaderRef {
        DONOR_SHADER.into()
    }
    fn enable_prepass() -> bool {
        false
    }
    fn enable_shadows() -> bool {
        false
    }
}

const CASES: [&str; 10] = [
    "warm",
    "smooth camera motion",
    "newly exposed wall",
    "warm wall",
    "camera cut",
    "warm after cut",
    "space revision",
    "warm in new space",
    "budget exhausted",
    "absent donor",
];
#[derive(Component, Clone, ExtractComponent)]
#[extract_app(RenderApp)]
struct Case {
    step: usize,
    result: Arc<Mutex<Option<([u16; 2], SsrHistoryPass)>>>,
}
#[derive(Resource)]
struct Scene {
    eye: Entity,
    near: Entity,
    far: Entity,
    started: Instant,
}

fn main() -> AppExit {
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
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
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
        MaterialPlugin::<Signal>::default(),
        OpaqueSnapshotPlugin,
        ExtractComponentPlugin::<Case>::default(),
    ));
    app.world_mut()
        .resource_mut::<Assets<Shader>>()
        .insert(
            DONOR_SHADER.id(),
            Shader::from_wesl(
                include_str!("ssr_history/donor.wesl"),
                "embedded://ssr_history/donor.wesl",
            ),
        )
        .expect("register fixture donor shader");
    app.add_systems(Startup, setup).add_systems(Update, advance);
    app.sub_app_mut(RenderApp)
        .add_systems(Core3d, measure.in_set(Core3dSystems::EarlyPostProcess));
    app.run()
}

fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<Signal>>,
) {
    let mut camera = Camera3d::default();
    camera.depth_texture_usages.0 |= TextureUsages::TEXTURE_BINDING.bits();
    let image = images.add(Image::new_target_texture(
        64,
        64,
        TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    let eye = commands
        .spawn((
            camera,
            Hdr,
            Msaa::Off,
            Tonemapping::None,
            RenderTarget::Image(image.into()),
            OpaqueSnapshot { space_revision: 1 },
            SsrHistoryBudget {
                max_bytes: 32 * 1024,
                max_gpu_us: 250,
                estimated_ns_per_pixel: 8,
            },
            Case {
                step: 0,
                result: default(),
            },
        ))
        .id();
    let mesh = meshes.add(Cuboid::new(70., 70., 0.1));
    let material = materials.add(Signal { unused: 0. });
    let mut wall = |x, z| {
        commands
            .spawn((
                Mesh3d(mesh.clone()),
                MeshMaterial3d(material.clone()),
                Transform::from_xyz(x, 0., z),
            ))
            .id()
    };
    // The initial center sees the far wall. After a small pan it sees the
    // foreground previously visible to the right. Reusing the same pixel
    // would fail the depth test and return an unfiltered alternating value.
    let near = wall(35.12, -2.);
    let far = wall(0., -4.);
    commands.insert_resource(Scene {
        eye,
        near,
        far,
        started: Instant::now(),
    });
}

fn measure(
    view: ViewQuery<(&Case, &SnapshotTexture)>,
    mut ctx: RenderContext,
    mut frames: Local<Option<(usize, u32)>>,
) {
    let (case, snapshot) = view.into_inner();
    let warmup = if matches!(case.step, 0 | 3 | 5 | 7) {
        24
    } else {
        0
    };
    if frames.is_none_or(|(step, _)| step != case.step) {
        *frames = Some((case.step, 0));
    }
    let (_, count) = frames.as_mut().unwrap();
    *count += 1;
    if *count != warmup + 1 {
        return;
    }
    let buffer = ctx.render_device().create_buffer(&BufferDescriptor {
        label: Some("SSR control center HDR+depth"),
        size: 8,
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let encoder = ctx.command_encoder();
    let mut src = snapshot.texture().as_image_copy();
    src.origin = Origin3d { x: 16, y: 16, z: 0 };
    encoder.copy_texture_to_buffer(
        src,
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout::default(),
        },
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    let read = buffer.clone();
    let result = case.result.clone();
    let pass = snapshot.history_pass();
    encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |mapped| {
        mapped.expect("map SSR donor");
        let slice = read.slice(..);
        let data = slice.get_mapped_range().unwrap();
        *result.lock().unwrap() = Some((
            [
                u16::from_le_bytes([data[0], data[1]]),
                u16::from_le_bytes([data[6], data[7]]),
            ],
            pass,
        ));
        drop(data);
        read.unmap();
    });
}

fn advance(
    mut commands: Commands,
    scene: Res<Scene>,
    mut case: Single<&mut Case>,
    mut exit: MessageWriter<AppExit>,
) {
    assert!(
        scene.started.elapsed() < Duration::from_secs(120),
        "SSR control expired in {}",
        CASES[case.step]
    );
    let sample = case.result.lock().unwrap().take();
    let Some(([color, depth], pass)) = sample else {
        return;
    };
    // Positive finite half floats are ordered by their unsigned bits.
    let raw = color.abs_diff(0x3400) <= 1 || color.abs_diff(0x3c00) <= 1;
    let filtered = (0x3600..0x3b00).contains(&color);
    let valid = match case.step {
        1 => filtered && (0x3f00..0x4000).contains(&depth),
        0 | 3 | 5 | 7 => filtered && (0x4300..0x4400).contains(&depth),
        2 | 4 | 6 | 8 => raw && (0x4300..0x4400).contains(&depth),
        9 => color == 0 && depth == 0,
        _ => unreachable!(),
    };
    let expected_pass = match case.step {
        4 | 6 => SsrHistoryPass::Seeded,
        8 | 9 => SsrHistoryPass::Unallocated,
        _ => SsrHistoryPass::Reprojected,
    };
    println!(
        "{} pass={pass:?} color=f16:{color:04x} depth=f16:{depth:04x}",
        CASES[case.step]
    );
    assert_eq!(
        pass, expected_pass,
        "unexpected history pass in {}",
        CASES[case.step]
    );
    assert!(valid, "failed {}", CASES[case.step]);
    case.step += 1;
    match case.step {
        1 => {
            commands
                .entity(scene.eye)
                .insert(Transform::from_xyz(0.4, 0., 0.));
        }
        2 => {
            commands.entity(scene.near).insert(Visibility::Hidden);
        }
        4 => {
            commands
                .entity(scene.eye)
                .insert(Transform::from_xyz(3.5, 0., 0.));
        }
        6 => {
            commands
                .entity(scene.eye)
                .insert(OpaqueSnapshot { space_revision: 2 });
        }
        8 => {
            commands.entity(scene.eye).insert(SsrHistoryBudget {
                max_bytes: 1,
                max_gpu_us: 1,
                estimated_ns_per_pixel: 8,
            });
        }
        9 => {
            commands.entity(scene.far).insert(Visibility::Hidden);
        }
        10 => {
            exit.write(AppExit::Success);
        }
        _ => {}
    }
}
