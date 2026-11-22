//! Offscreen comparison of the packed oak and a two-normal masked deferred card stream.
mod asset;
mod capture;
#[path = "../../src/texture/raster_image.rs"]
mod raster_image;
use bevy::{
    app::PluginsState,
    camera::{Exposure, RenderTarget, visibility::RenderLayers},
    core_pipeline::prepass::{DeferredPrepass, DepthPrepass, MotionVectorPrepass, NormalPrepass},
    material::OpaqueRendererMethod,
    mesh::{MeshVertexAttribute, MeshVertexBufferLayoutRef},
    pbr::{
        ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline,
        MeshPipelineKey,
    },
    prelude::*,
    render::{
        RenderPlugin,
        pipelined_rendering::PipelinedRenderingPlugin,
        render_resource::{
            AsBindGroup, RenderPipelineDescriptor, SpecializedMeshPipelineError, TextureFormat,
            VertexFormat,
        },
        settings::{Backends, WgpuSettings},
        view::{DebandDither, Tonemapping},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    error::Error,
    path::PathBuf,
    time::{Duration, Instant},
};

const SIZE: u32 = 256;
const BACK_NORMAL: MeshVertexAttribute = MeshVertexAttribute::new(
    "PairedBackNormal",
    0x504149524e4f524d,
    VertexFormat::Float32x3,
);
#[derive(Asset, AsBindGroup, TypePath, Clone, Default)]
struct Card {}
type Candidate = ExtendedMaterial<StandardMaterial, Card>;
impl MaterialExtension for Card {
    fn specialize(
        _: &MaterialExtensionPipeline,
        desc: &mut RenderPipelineDescriptor,
        layout: &MeshVertexBufferLayoutRef,
        key: MaterialExtensionKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        if key.mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS)
            && desc.vertex.shader_defs.contains(&"PREPASS_PIPELINE".into())
        {
            let attributes = [
                Mesh::ATTRIBUTE_POSITION.at_shader_location(0),
                Mesh::ATTRIBUTE_UV_0.at_shader_location(1),
                Mesh::ATTRIBUTE_NORMAL.at_shader_location(3),
                BACK_NORMAL.at_shader_location(8),
            ];
            desc.vertex.buffers = vec![layout.0.get_layout(&attributes)?];
            desc.vertex.shader_defs.push("PAIRED_DEFERRED_CARD".into());
            desc.fragment
                .as_mut()
                .expect("deferred material fragment")
                .shader_defs
                .push("PAIRED_DEFERRED_CARD".into());
            desc.primitive.cull_mode = None;
        }
        Ok(())
    }
}

struct Scene {
    eyes: [Entity; 2],
    models: [Entity; 2],
    targets: [Handle<Image>; 2],
    mask: Handle<Image>,
    stock: Handle<StandardMaterial>,
    alt: Handle<Candidate>,
}

fn setup(world: &mut World, oak: asset::Oak) -> (Scene, [asset::Pair; 3], Vec3, Vec3, f32) {
    let all = &oak.geometry.indices;
    // This real source face spans an alpha edge and its second normal differs from -first.
    let face = &all[8 * 6..9 * 6];
    let [a, b, c] = [0, 1, 2].map(|i| Vec3::from(oak.geometry.vertices[face[i] as usize].position));
    let center = (a + b + c) / 3.;
    let direction = (b - a).cross(c - a).normalize();
    let radius = [a, b, c]
        .map(|p| p.distance(center))
        .into_iter()
        .fold(0., f32::max);
    let pairs = [
        asset::pair(&oak.geometry, face, false),
        asset::pair(&oak.geometry, face, true),
        asset::pair(&oak.geometry, all, false),
    ]
    .map(|p| p.expect("source paired-card certificate"));
    let mask = world.resource_mut::<Assets<Image>>().add(oak.mask);
    let [r, g, b] = oak.color;
    let base = StandardMaterial {
        base_color: Color::srgb(r, g, b),
        base_color_texture: Some(mask.clone()),
        alpha_mode: AlphaMode::Mask(oak.cutoff),
        perceptual_roughness: 0.85,
        opaque_render_method: OpaqueRendererMethod::Deferred,
        ..default()
    };
    let stock = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(base.clone());
    let alt = world.resource_mut::<Assets<Candidate>>().add(Candidate {
        base,
        extension: Card {},
    });
    let targets = std::array::from_fn(|_| {
        world
            .resource_mut::<Assets<Image>>()
            .add(Image::new_target_texture(
                SIZE,
                SIZE,
                TextureFormat::Rgba8UnormSrgb,
                None,
            ))
    });
    let eyes = std::array::from_fn(|i| {
        world
            .spawn((
                Camera3d::default(),
                Camera {
                    order: i as isize,
                    ..default()
                },
                RenderTarget::Image(targets[i].clone().into()),
                Exposure { ev100: 10. },
                Tonemapping::None,
                DebandDither::Disabled,
                Msaa::Off,
                RenderLayers::layer(i),
                DepthPrepass,
                NormalPrepass,
                MotionVectorPrepass,
                DeferredPrepass,
            ))
            .id()
    });
    let models = [
        world
            .spawn((
                Mesh3d::default(),
                MeshMaterial3d(stock.clone()),
                RenderLayers::layer(0),
            ))
            .id(),
        world
            .spawn((
                Mesh3d::default(),
                MeshMaterial3d(alt.clone()),
                RenderLayers::layer(1),
            ))
            .id(),
    ];
    world.spawn((
        DirectionalLight {
            illuminance: 12000.,
            shadows_enabled: false,
            ..default()
        },
        Transform::from_xyz(5., 14., 10.).looking_at(Vec3::ZERO, Vec3::Y),
        RenderLayers::from_layers(&[0, 1]),
    ));
    (
        Scene {
            eyes,
            models,
            targets,
            mask,
            stock,
            alt,
        },
        pairs,
        center,
        direction,
        radius,
    )
}

#[derive(Debug, serde::Serialize)]
struct ResultRow {
    case: &'static str,
    covered: [usize; 2],
    colored: [usize; 2],
    moving: usize,
    gbuffer: usize,
    normal: usize,
    depth: usize,
    motion: usize,
    light_id: usize,
    color: usize,
}
impl ResultRow {
    fn measure(case: &'static str, both: &[u8]) -> Self {
        let (a, b) = both.split_at(both.len() / 2);
        let mut s = Self {
            case,
            covered: [0; 2],
            colored: [0; 2],
            moving: 0,
            gbuffer: 0,
            normal: 0,
            depth: 0,
            motion: 0,
            light_id: 0,
            color: 0,
        };
        for (a, b) in a.as_chunks::<64>().0.iter().zip(b.as_chunks::<64>().0) {
            for (i, v) in [a, b].into_iter().enumerate() {
                if v[32..36] != [0; 4] {
                    s.covered[i] += 1;
                    s.colored[i] += usize::from(v[48..60] != [0; 12]);
                }
            }
            s.moving += usize::from(
                a[32..36] != [0; 4]
                    && a[36..44]
                        .chunks_exact(4)
                        .any(|v| f32::from_le_bytes(v.try_into().unwrap()).abs() > 0.00001),
            );
            s.gbuffer += usize::from(a[..16] != b[..16]);
            s.normal += usize::from(a[16..32] != b[16..32]);
            s.depth += usize::from(a[32..36] != b[32..36]);
            s.motion += usize::from(a[36..44] != b[36..44]);
            s.light_id += usize::from(a[44..48] != b[44..48]);
            s.color += usize::from(a[48..] != b[48..]);
        }
        s
    }
}
fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let out = args
        .next()
        .ok_or("usage: paired-oak NEW-OUTPUT-DIR PACK [PACK ...]")?;
    let oak = asset::Oak::read(&args.collect::<Vec<_>>())?;
    std::fs::create_dir(&out)?;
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
                ..default()
            }
            .into(),
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .disable::<WinitPlugin>()
        .disable::<PipelinedRenderingPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    app.add_plugins((plugins, MaterialPlugin::<Candidate>::default()));
    app.insert_resource(ClearColor(Color::BLACK));
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
    let (scene, pairs, center, front, radius) = setup(app.world_mut(), oak);
    let meshes = pairs.map(|p| {
        let mut assets = app.world_mut().resource_mut::<Assets<Mesh>>();
        [assets.add(p.original), assets.add(p.paired)]
    });
    let reader = capture::Reader::new(&app);
    let mut errors = Vec::new();
    let mut masked_front = 0;
    let mut masked_back = 0;
    let cutoff = match app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&scene.stock)
        .unwrap()
        .alpha_mode
    {
        AlphaMode::Mask(c) => c,
        _ => unreachable!(),
    };
    for (case, set, axis, moving) in [
        ("front", 0, 1., false),
        ("back", 0, -1., false),
        ("wrong_back", 1, -1., false),
        ("front_envelope", 0, 1., false),
        ("back_envelope", 0, -1., false),
        ("whole", 2, 1., false),
        ("whole_mirrored_clip", 2, 1., false),
        ("whole_moving", 2, 1., true),
    ] {
        let mode = AlphaMode::Mask(if case.ends_with("envelope") {
            0.
        } else {
            cutoff
        });
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(&scene.stock)
            .unwrap()
            .alpha_mode = mode;
        app.world_mut()
            .resource_mut::<Assets<Candidate>>()
            .get_mut(&scene.alt)
            .unwrap()
            .base
            .alpha_mode = mode;
        let cam = if set == 2 {
            Transform::from_xyz(14., 13., 16.).looking_at(Vec3::new(0., 8., 0.), Vec3::Y)
        } else {
            let up = if front.y.abs() > 0.94 {
                Vec3::X
            } else {
                Vec3::Y
            };
            Transform::from_translation(center + axis * front * radius * 2.8).looking_at(center, up)
        };
        for i in 0..2 {
            app.world_mut().entity_mut(scene.eyes[i]).insert((
                cam,
                Projection::Perspective(PerspectiveProjection {
                    near: if case == "whole_mirrored_clip" {
                        21.5
                    } else {
                        0.1
                    },
                    ..default()
                }),
            ));
            app.world_mut()
                .entity_mut(scene.models[i])
                .insert((Mesh3d(meshes[set][i].clone()), Transform::IDENTITY));
        }
        let start = Instant::now();
        let mut frames = 0;
        let mut last = None;
        let (bytes, result) = loop {
            if start.elapsed() > Duration::from_secs(30) {
                return Err(format!(
                    "no prepared nonempty frame in {case}, last attachments {last:?}"
                )
                .into());
            }
            let t = if set == 2 {
                Transform::from_scale(Vec3::new(
                    if case == "whole_mirrored_clip" {
                        -1.15
                    } else {
                        1.15
                    },
                    0.83,
                    1.04,
                ))
                .with_rotation(Quat::from_rotation_y(0.3))
                .with_translation(Vec3::X * if moving && frames % 2 == 0 { 0.32 } else { 0. })
            } else {
                Transform::IDENTITY
            };
            for id in scene.models {
                app.world_mut().entity_mut(id).insert(t);
            }
            app.update();
            frames += 1;
            if frames < 4 {
                continue;
            }
            let Some(bytes) = reader.frame(&mut app, &scene)? else {
                continue;
            };
            let result = ResultRow::measure(case, &bytes);
            if result.covered.into_iter().min().unwrap() > 0
                && (!moving || result.moving > 0)
                && (case.ends_with("envelope") || result.colored.into_iter().min().unwrap() > 0)
            {
                break (bytes, result);
            }
            last = Some(result);
        };
        let alpha_verified = match case {
            "front" => {
                masked_front = result.covered[0];
                true
            }
            "back" => {
                masked_back = result.covered[0];
                true
            }
            "front_envelope" => result.covered[0] > masked_front,
            "back_envelope" => result.covered[0] > masked_back,
            _ => true,
        };
        let equal = alpha_verified
            && result.depth + result.motion + result.light_id == 0
            && if case == "wrong_back" {
                result.normal > 0 && result.gbuffer > 0
            } else {
                result.normal + result.gbuffer + result.color == 0
            };
        println!("{}", serde_json::to_string(&result)?);
        std::fs::write(
            out.join(format!("{case}.json")),
            serde_json::to_vec_pretty(&result)?,
        )?;
        std::fs::write(out.join(format!("{case}-both.bin")), bytes)?;
        if !equal {
            errors.push(case);
        }
    }
    if !errors.is_empty() {
        return Err(format!("attachment comparison failed for {errors:?}").into());
    }
    Ok(())
}
