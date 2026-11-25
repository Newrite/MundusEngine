//! Raster integration fixture: hardware rays write the 3D texture sampled by stock forward PBR.

#[cfg(feature = "dlaa")]
#[path = "../../src/dlaa.rs"]
mod dlaa;
mod field;
#[cfg(feature = "dlaa")]
#[path = "../../src/spawn_capture/gpu_timing.rs"]
mod gpu_timing;
#[path = "../../src/rtgi/raster_binding.rs"]
mod raster_binding;
#[path = "../../src/rtgi/retire.rs"]
mod retire;

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{Exposure, Hdr, RenderTarget, visibility::RenderLayers},
    light::{EnvironmentMapLight, GlobalAmbientLight, IrradianceVolume},
    pbr::{IrradianceVolumeCoverage, PreparedMaterial, RenderViewLightProbes},
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        erased_render_asset::ErasedRenderAssets,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::RenderAssets,
        render_resource::Sampler,
        renderer::RenderDevice,
        settings::{Backends, WgpuSettings},
        texture::GpuImage,
        view::{
            DebandDither, Tonemapping,
            screenshot::{Screenshot, ScreenshotCaptured},
        },
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use bevy_wilderness::streamed::{
    Page, PatchMeshes, Sample, StreamedTerrainPlugin, SurfaceMaterial,
};
use field::Field;
use image::GenericImageView;
use std::{
    error::Error,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

const WIDTH: u32 = 480;
const HEIGHT: u32 = 360;
const USAGE: &str = "usage: raster-irradiance NEW_OUTPUT_DIR [--dlaa]";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum Stage {
    #[default]
    Lit,
    OtherOwner,
    BeforeRebind,
    OverlapEmpty,
    RetiredOverlap,
    RejectedBinding,
    Stale,
    Empty,
    Legacy,
    Partial,
    Replaced,
    DirectOff,
    Specular,
}

#[derive(Resource)]
struct Proof {
    #[cfg(feature = "dlaa")]
    dlaa: bool,
    directory: PathBuf,
    start: Instant,
    stage: Stage,
    frames: u32,
    requested: bool,
    pixels: [Option<[[f64; 3]; 2]>; 2],
    full_red: [f64; 2],
    baked_reference: [[f64; 3]; 2],
}

#[derive(Resource)]
struct Fixture {
    volume: Entity,
    baked: Entity,
    empty: Handle<Image>,
    source: MaterialSource,
    targets: [Handle<Image>; 2],
    blue_specular: Handle<Image>,
}

#[derive(Clone, Copy)]
struct MaterialSource {
    image: AssetId<Image>,
    material: AssetId<StandardMaterial>,
}

#[derive(Resource, Clone, Default, ExtractResource)]
#[extract_app(RenderApp)]
struct Suppressed(Option<(Entity, AssetId<Image>, MaterialSource)>);

#[derive(Resource, Default, Clone, ExtractResource)]
#[extract_app(RenderApp)]
struct RetireOverlap(Option<Handle<Image>>);

fn retire_overlap(
    request: Res<RetireOverlap>,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
    pipeline: Res<retire::AtlasFill>,
    mut ctx: bevy::render::renderer::RenderContext,
    mut retired: Local<bool>,
) {
    if *retired {
        return;
    }
    let Some(image) = request.0.as_ref().and_then(|id| images.get(id)) else {
        return;
    };
    let group = pipeline.bind(&device, &image.texture_view);
    pipeline.encode(ctx.command_encoder(), &group, image.texture.size());
    *retired = true;
}

fn suppress(
    target: Res<Suppressed>,
    mut views: Query<&mut RenderViewLightProbes<IrradianceVolume>>,
    mut images: ResMut<RenderAssets<GpuImage>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocators: Res<MaterialBindGroupAllocators>,
    device: Res<RenderDevice>,
    mut original: Local<Option<(AssetId<Image>, Sampler)>>,
) {
    let Some((entity, atlas, source)) = target.0 else {
        if let Some((id, sampler)) = original.take() {
            images.get_mut(id).unwrap().sampler = sampler;
        }
        return;
    };
    let image = images.get_mut(source.image).unwrap();
    if original.is_none() {
        let before = raster_binding::prepared_pair(source.material, image, &materials, &allocators)
            .expect("the original prepared material must sample the image");
        let replacement = device.create_sampler(&wgpu::SamplerDescriptor::default());
        let sampler = std::mem::replace(&mut image.sampler, replacement);
        info!(
            "in-place ray albedo rejection image={:?} texture={:?} view={:?} prepared_sampler={:?} current_sampler={:?}",
            source.image,
            image.texture.id(),
            before.0,
            before.1,
            image.sampler.id()
        );
        *original = Some((source.image, sampler));
    }
    assert!(
        raster_binding::prepared_pair(source.material, image, &materials, &allocators).is_none()
    );
    for mut probes in &mut views {
        probes.suppress_coverage_volume(entity.into(), atlas);
    }
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let directory: PathBuf = args.next().ok_or(USAGE)?.into();
    let enable_dlaa = match args.next() {
        None => false,
        Some(flag) if flag == "--dlaa" && args.next().is_none() => true,
        _ => return Err(USAGE.into()),
    };
    if enable_dlaa && !cfg!(feature = "dlaa") {
        return Err("--dlaa requires --features dlaa".into());
    }
    fs::create_dir(&directory)?;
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
    let mut app = App::new();
    #[cfg(feature = "dlaa")]
    let plugins = if enable_dlaa {
        app.insert_resource(dlaa::project_id());
        plugins
    } else {
        plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>()
    };
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ))
    .add_plugins(bevy::render::diagnostic::RenderDiagnosticsPlugin)
    .add_plugins((
        bevy_grass::GrassPlugin::default(),
        bevy_grass::FarGrassPlugin,
        StreamedTerrainPlugin,
    ))
    .insert_resource(Proof {
        #[cfg(feature = "dlaa")]
        dlaa: enable_dlaa,
        directory,
        start: Instant::now(),
        stage: Stage::Lit,
        frames: 0,
        requested: false,
        pixels: [None; 2],
        full_red: [0.0; 2],
        baked_reference: [[0.0; 3]; 2],
    })
    .insert_resource(ClearColor(Color::BLACK))
    .insert_resource(GlobalAmbientLight::NONE)
    .add_systems(Startup, setup)
    .add_systems(Update, capture);
    field::install(&mut app);
    app.init_resource::<RetireOverlap>()
        .add_plugins(ExtractResourcePlugin::<RetireOverlap>::default());
    app.sub_app_mut(RenderApp)
        .add_systems(bevy::render::RenderStartup, retire::init)
        .add_systems(
            bevy::render::renderer::RenderGraph,
            retire_overlap.before(bevy::core_pipeline::schedule::camera_driver),
        );
    app.init_resource::<Suppressed>()
        .add_plugins(ExtractResourcePlugin::<Suppressed>::default());
    app.sub_app_mut(RenderApp)
        .add_systems(Render, suppress.in_set(RenderSystems::PrepareMeshes));
    #[cfg(feature = "dlaa")]
    if enable_dlaa {
        dlaa::observe_resolution::<bevy::anti_alias::dlss::DlssSuperResolutionFeature>(&mut app);
    }
    Ok(app.run())
}

fn probe(field: &Field) -> IrradianceVolume {
    IrradianceVolume {
        voxels: field.atlas.clone(),
        intensity: 1.,
        ..default()
    }
}

fn cubemap(images: &mut Assets<Image>, color: [u8; 4]) -> Handle<Image> {
    let mut image = Image::new_fill(
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 6,
        },
        wgpu::TextureDimension::D2,
        &color,
        wgpu::TextureFormat::Rgba8Unorm,
        bevy::asset::RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_view_descriptor = Some(wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::Cube),
        ..default()
    });
    images.add(image)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the assets and resources for this fixture independently"
)]
fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
    mut patches: ResMut<PatchMeshes>,
    mut terrain_materials: ResMut<Assets<SurfaceMaterial>>,
    device: Res<bevy::render::renderer::RenderDevice>,
    #[cfg(feature = "dlaa")] proof: Res<Proof>,
    #[cfg(feature = "dlaa")] ngx: Option<Res<bevy::anti_alias::dlss::DlssSuperResolutionSupported>>,
    mut exit: MessageWriter<AppExit>,
) {
    if !device.features().contains(
        wgpu::Features::EXPERIMENTAL_RAY_QUERY
            | wgpu::Features::TIMESTAMP_QUERY
            | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
    ) {
        error!(
            "The raster integration fixture requires Vulkan hardware ray queries and command-encoder timestamps"
        );
        exit.write(AppExit::error());
        return;
    }
    #[cfg(feature = "dlaa")]
    if proof.dlaa && ngx.is_none() {
        error!("This test requested native DLAA but NGX Super Resolution is unavailable");
        exit.write(AppExit::error());
        return;
    }
    let atlas = Field::new(&mut images);
    let environment = EnvironmentMapLight {
        diffuse_map: cubemap(&mut images, [0, 96, 0, 255]),
        specular_map: cubemap(&mut images, [0, 0, 0, 255]),
        intensity: 1.0,
        ..default()
    };
    let volume = commands
        .spawn((
            Transform::from_scale(Vec3::new(3., 3., 0.4)),
            RenderLayers::layer(0),
            IrradianceVolumeCoverage,
        ))
        .id();
    let mesh = meshes.add(Cuboid::new(2., 2., 0.05));
    let white = images.add(Image::new_fill(
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        wgpu::TextureDimension::D2,
        &[255; 4],
        wgpu::TextureFormat::Rgba8UnormSrgb,
        bevy::asset::RenderAssetUsages::RENDER_WORLD,
    ));
    let source_image = white.id();
    let material = materials.add(StandardMaterial {
        base_color: Color::linear_rgb(0.65, 0.65, 0.65),
        base_color_texture: Some(white),
        perceptual_roughness: 1.,
        reflectance: 0.5,
        ..default()
    });
    // Place a displaced Wilderness patch in front of the upper half of the
    // mesh. The distinct red albedo proves the terrain pixel came from it.
    let page = Page::new(
        [[-0.7, -0.23], [-0.7, 0.23], [0.7, -0.23], [0.7, 0.23]].map(|[x, z]| Sample {
            position: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            albedo: [0.28, 0.65, 0.65],
            far_cover: [0.0; 4],
        }),
        vec![0, 1, 2, 2, 1, 3],
    )
    .expect("valid planar terrain fixture");
    let bounds = page.bounds();
    let (terrain, _, terrain_material) = page.upload(
        &mut patches,
        &mut meshes,
        &mut images,
        &mut terrain_materials,
    );
    let targets = std::array::from_fn(|layer| {
        let target = images.add(Image::new_target_texture(
            WIDTH,
            HEIGHT,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ));
        let camera = commands
            .spawn((
                Camera3d::default(),
                Camera {
                    order: layer as isize,
                    ..default()
                },
                RenderTarget::Image(target.clone().into()),
                Transform::from_xyz(0., 0., 3.),
                Msaa::Off,
                Tonemapping::None,
                DebandDither::Disabled,
                Exposure { ev100: 0. },
                RenderLayers::layer(layer),
                Hdr,
                environment.clone(),
            ))
            .id();
        #[cfg(feature = "dlaa")]
        if proof.dlaa && layer == 0 {
            commands.entity(camera).insert(dlaa::native::<
                bevy::anti_alias::dlss::DlssSuperResolutionFeature,
            >());
        }
        #[cfg(not(feature = "dlaa"))]
        let _ = camera;
        commands.spawn((
            Mesh3d(mesh.clone()),
            MeshMaterial3d(material.clone()),
            Transform::from_xyz(0., 0., -0.025),
            RenderLayers::layer(layer),
        ));
        commands.spawn((
            Mesh3d(terrain.handle.clone()),
            MeshMaterial3d(terrain_material.clone()),
            Transform::from_xyz(0., 0.60, 0.025)
                .with_rotation(Quat::from_rotation_x(std::f32::consts::FRAC_PI_2)),
            bounds,
            RenderLayers::layer(layer),
        ));
        target
    });
    commands.spawn((
        DirectionalLight {
            color: Color::linear_rgb(0., 0., 1.),
            illuminance: 1.0,
            ..default()
        },
        Transform::IDENTITY,
        RenderLayers::from_layers(&[0, 1]),
    ));
    commands.insert_resource(atlas);
    let blue_specular = cubemap(&mut images, [0, 0, 255, 255]);
    let baked = commands
        .spawn((
            Transform::from_scale(Vec3::new(3., 3., 0.4)),
            RenderLayers::layer(0),
        ))
        .id();
    commands.insert_resource(Fixture {
        volume,
        baked,
        empty: Field::new(&mut images).atlas,
        source: MaterialSource {
            image: source_image,
            material: material.id(),
        },
        targets,
        blue_specular,
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "The Bevy system observes the GPU receipt, camera assets, and test stage"
)]
fn capture(
    mut commands: Commands,
    fixture: Option<Res<Fixture>>,
    field: Option<ResMut<Field>>,
    mut proof: ResMut<Proof>,
    mut sun: Query<&mut DirectionalLight>,
    mut environments: Query<&mut EnvironmentMapLight, With<Camera3d>>,
    diagnostics: Res<bevy::diagnostic::DiagnosticsStore>,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.start.elapsed() > Duration::from_secs(60) {
        error!("raster irradiance capture timed out in {:?}", proof.stage);
        exit.write(AppExit::error());
        return;
    }
    let (Some(fixture), Some(mut field)) = (fixture, field) else {
        return;
    };
    match field.ready() {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            error!("probe timestamp readback failed: {error}");
            exit.write(AppExit::error());
            return;
        }
    }
    if proof.frames == 0 && matches!(proof.stage, Stage::Lit | Stage::Empty) {
        commands.entity(fixture.volume).insert(probe(&field));
    }
    if let [Some(layer0), Some(layer1)] = proof.pixels {
        println!(
            "{:?} layer0={layer0:?} layer1={layer1:?} (mesh, terrain mean sRGB8)",
            proof.stage
        );
        let (owner, other) = if proof.stage == Stage::Lit {
            (layer0, layer1)
        } else {
            (layer1, layer0)
        };
        if proof.stage == Stage::Lit {
            proof.full_red = owner.map(|pixel| srgb_to_linear(pixel[0]));
        }
        if proof.stage == Stage::BeforeRebind {
            proof.baked_reference = other;
        }
        let baked_changed = matches!(
            proof.stage,
            Stage::OverlapEmpty | Stage::RetiredOverlap | Stage::RejectedBinding
        ) && other
            .into_iter()
            .flatten()
            .zip(proof.baked_reference.into_iter().flatten())
            .any(|(a, b)| (a - b).abs() >= 1.);
        if (proof.stage == Stage::Lit && owner[0][0] < owner[1][0] + 20.0)
            || baked_changed
            || owner.into_iter().zip(other).zip(proof.full_red).any(
                |((own, neighbor), full_red)| !valid_pixel(proof.stage, own, neighbor, full_red),
            )
        {
            error!(
                "forward raster coverage readback failed in {:?}",
                proof.stage
            );
            exit.write(AppExit::error());
            return;
        }
        proof.stage = match proof.stage {
            Stage::Lit => {
                // Symmetric positive control: the same cached atlas must also
                // light a non-default layer without leaking back to layer zero.
                commands
                    .entity(fixture.volume)
                    .insert(RenderLayers::layer(1));
                Stage::OtherOwner
            }
            Stage::OtherOwner => {
                // The other eye uses the identical still-lit atlas as a baked
                // probe through both captures. Only the owning runtime probe
                // should lose its contribution when the source sampler changes.
                commands.entity(fixture.baked).insert(probe(&field));
                Stage::BeforeRebind
            }
            Stage::BeforeRebind => {
                // Overlapping live zero-coverage divides the runtime weights.
                // Compare its signed, GPU-retired replacement at the same pose.
                commands.spawn((
                    Transform::from_scale(Vec3::new(3., 3., 0.4)),
                    RenderLayers::layer(1),
                    IrradianceVolumeCoverage,
                    IrradianceVolume {
                        voxels: fixture.empty.clone(),
                        intensity: 1.,
                        ..default()
                    },
                ));
                Stage::OverlapEmpty
            }
            Stage::OverlapEmpty => {
                #[cfg(feature = "dlaa")]
                if proof.dlaa {
                    commands.insert_resource(RetireOverlap(Some(fixture.empty.clone())));
                }
                Stage::RetiredOverlap
            }
            Stage::RetiredOverlap => {
                // Native DLAA accumulates history. Give that arm convergence
                // frames; the plain raster arm rejects on the captured frame.
                #[cfg(feature = "dlaa")]
                if proof.dlaa {
                    commands.insert_resource(Suppressed(Some((
                        fixture.volume,
                        field.atlas.id(),
                        fixture.source,
                    ))));
                }
                Stage::RejectedBinding
            }
            Stage::RejectedBinding => {
                commands.insert_resource(Suppressed(None));
                commands.entity(fixture.baked).remove::<IrradianceVolume>();
                // The GPU atlas stays lit. Withdraw the stale owner from PBR
                // immediately, before the replacement has been traced.
                commands.entity(fixture.volume).remove::<IrradianceVolume>();
                Stage::Stale
            }
            Stage::Stale => {
                field.generation += 1;
                field.ready_columns = 0;
                Stage::Empty
            }
            Stage::Empty => {
                // Legacy baked textures ignore alpha, including zero alpha.
                commands
                    .entity(fixture.volume)
                    .remove::<IrradianceVolumeCoverage>();
                Stage::Legacy
            }
            Stage::Legacy => {
                commands
                    .entity(fixture.volume)
                    .insert(IrradianceVolumeCoverage);
                field.generation += 1;
                field.ready_columns = 1;
                Stage::Partial
            }
            Stage::Partial => {
                field.generation += 1;
                field.ready_columns = 2;
                field.emitter_present = false;
                Stage::Replaced
            }
            Stage::Replaced => {
                for mut light in &mut sun {
                    light.illuminance = 0.;
                }
                Stage::DirectOff
            }
            Stage::DirectOff => {
                for mut environment in &mut environments {
                    environment.specular_map = fixture.blue_specular.clone();
                }
                Stage::Specular
            }
            Stage::Specular => {
                exit.write(AppExit::Success);
                return;
            }
        };
        proof.pixels = [None; 2];
        proof.requested = false;
        proof.frames = 0;
        return;
    }
    if proof.requested {
        return;
    }
    let Some(opaque_ms) = diagnostics
        .get(&bevy::diagnostic::DiagnosticPath::const_new(
            "render/main_opaque_pass_3d/elapsed_gpu",
        ))
        .and_then(|d| d.value())
    else {
        return;
    };
    if proof.frames == 0 {
        info!(
            "latest forward opaque GPU witness {:?}: {opaque_ms} ms",
            proof.stage
        );
    }
    #[cfg(feature = "dlaa")]
    if proof.dlaa {
        let Some(ms) = gpu_timing::gpu_pass_ms(&diagnostics, "/dlss_super_resolution/elapsed_gpu")
        else {
            return;
        };
        if proof.frames == 0 {
            info!("native DLAA pass recorded in {:?}: {ms} ms", proof.stage);
        }
    }
    proof.frames += 1;
    if proof.frames < 16 {
        return;
    }
    proof.requested = true;
    if proof.stage == Stage::RetiredOverlap {
        // Apply on the first captured frame with both probe bindings already live.
        commands.insert_resource(RetireOverlap(Some(fixture.empty.clone())));
    }
    if proof.stage == Stage::RejectedBinding {
        // Both screenshot targets copy this frame. The still-lit atlas and its
        // original cluster slot remain present and the other owner is untouched.
        commands.insert_resource(Suppressed(Some((
            fixture.volume,
            field.atlas.id(),
            fixture.source,
        ))));
    }
    for (layer, target) in fixture.targets.iter().enumerate() {
        commands.spawn(Screenshot::image(target.clone())).observe(
            move |mut event: On<ScreenshotCaptured>,
                  mut proof: ResMut<Proof>,
                  mut exit: MessageWriter<AppExit>| {
                let result = (|| -> Result<[[f64; 3]; 2], Box<dyn Error>> {
                    let img = std::mem::take(&mut event.image)
                        .try_into_dynamic()?
                        .to_rgb8();
                    if img.dimensions() != (WIDTH, HEIGHT) {
                        return Err("wrong raster size".into());
                    }
                    img.save(
                        proof
                            .directory
                            .join(format!("{:?}-layer{layer}.png", proof.stage)),
                    )?;
                    Ok([HEIGHT / 2, HEIGHT / 4].map(|y| {
                        let mut means = [0.; 3];
                        for (_, _, pixel) in img.view(WIDTH / 2 - 16, y - 16, 32, 32).pixels() {
                            for (sum, value) in means.iter_mut().zip(pixel.0) {
                                *sum += f64::from(value) / 1024.;
                            }
                        }
                        means
                    }))
                })();
                match result {
                    Ok(means) => proof.pixels[layer] = Some(means),
                    Err(error) => {
                        error!("raster screenshot failed: {error}");
                        exit.write(AppExit::error());
                    }
                }
            },
        );
    }
}

fn srgb_to_linear(code: f64) -> f64 {
    let v = code / 255.;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn valid_pixel(stage: Stage, owner: [f64; 3], other: [f64; 3], full_red: f64) -> bool {
    let [red, green, blue] = owner;
    let direct = if stage == Stage::DirectOff {
        blue < 3.0 && other[2] < 3.0
    } else {
        blue > 12.0 && (blue - other[2]).abs() < 3.0
    };
    let diffuse = match stage {
        Stage::Lit | Stage::OtherOwner | Stage::BeforeRebind => red > 20.0 && green < 3.0,
        Stage::OverlapEmpty => {
            (0.45..0.55).contains(&(srgb_to_linear(red) / full_red)) && green > 10.0
        }
        Stage::RetiredOverlap => {
            (0.97..1.03).contains(&(srgb_to_linear(red) / full_red)) && green < 3.0
        }
        Stage::RejectedBinding => red < 3.0 && green > 20.0,
        Stage::Stale | Stage::Empty => red < 3.0 && (green - other[1]).abs() < 3.0,
        Stage::Partial => {
            // A 32x32 patch centered on x=0 samples both columns equally.
            // The ratio is linear radiance, measured through an sRGB8 target.
            (0.45..0.55).contains(&(srgb_to_linear(red) / full_red))
                && (0.45..0.55).contains(&(srgb_to_linear(green) / srgb_to_linear(other[1])))
        }
        Stage::Legacy | Stage::Replaced | Stage::DirectOff | Stage::Specular => {
            red < 3.0 && green < 3.0
        }
    };
    let neighbor = if matches!(
        stage,
        Stage::BeforeRebind | Stage::OverlapEmpty | Stage::RetiredOverlap | Stage::RejectedBinding
    ) {
        other[0] > 20.0 && other[1] < 3.0
    } else {
        other[0] < 3.0 && other[1] > 20.0
    };
    direct && diffuse && neighbor
}
