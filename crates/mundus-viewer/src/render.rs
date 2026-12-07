pub(crate) mod alpha_mask_proof;
#[cfg(feature = "render-debug")]
pub(crate) mod diagnostics;
pub(crate) mod atmosphere_proof;
pub(crate) mod gpu_frame_timing;
pub(crate) mod lighting;
pub(crate) mod local_spot_shadows;
pub(crate) mod scene_probe;
pub(crate) mod shadow_fragment_proof;
pub(crate) mod shadow_lod;
#[cfg(feature = "tracy")]
pub(crate) mod turn_probe;
pub(crate) mod viewport_depth;
pub(crate) mod water;

use bevy::{
    asset::embedded_asset,
    camera::{
        Exposure, Hdr, PhysicalViewport, RenderTarget,
        visibility::{GpuFrustumView, NoFrustumCulling, RenderLayers},
    },
    core_pipeline::prepass::{DeferredPrepass, DepthPrepass},
    light::{Atmosphere, AtmosphereEnvironmentMapLight, atmosphere::ScatteringMedium},
    pbr::{AtmosphereSettings, SkipUnusedSkinnedMeshBindGroups},
    prelude::*,
    render::{
        ExtractSchedule, RenderApp,
        render_resource::{AsBindGroup, Extent3d, TextureDimension, TextureFormat, TextureUsages},
        renderer::{RenderAdapter, RenderDevice},
        view::{DebandDither, NoIndirectDrawing, Tonemapping, window::WindowPresentOverlay},
    },
    shader::ShaderRef,
};
use bevy_egui::{EguiGlobalSettings, PrimaryEguiContext};

pub(crate) mod selection_outline;

use crate::{
    Pilot, SceneIndex,
    config::ExteriorView,
    main_view::MainViewport,
    portal::{self, MAIN_NEAR},
    stream::{self, Stream},
    transform,
};

#[derive(Asset, TypePath, AsBindGroup, Clone)]
pub(crate) struct Aperture {
    #[texture(0)]
    #[sampler(1)]
    image: Handle<Image>,
    #[uniform(2)]
    origin_ready: Vec4,
    #[uniform(3)]
    right_width: Vec4,
    #[uniform(4)]
    up_height: Vec4,
    #[uniform(5)]
    opening: Vec2,
}

impl Material for Aperture {
    fn vertex_shader() -> ShaderRef {
        "embedded://mundus_viewer/aperture.wesl".into()
    }
    fn fragment_shader() -> ShaderRef {
        Self::vertex_shader()
    }
    fn enable_prepass() -> bool {
        false
    }
    fn enable_shadows() -> bool {
        false
    }
}

pub struct PortalRenderer;
impl Plugin for PortalRenderer {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "aperture.wesl");
        app.add_plugins(MaterialPlugin::<Aperture>::default())
            .add_systems(Startup, setup);
        crate::memory::install_mesh_budget(app);
        let render_app = app.sub_app_mut(RenderApp);
        render_app.insert_resource(bevy::pbr::ReuseStandardMaterialSpecializations);
        render_app.insert_resource(SkipUnusedSkinnedMeshBindGroups);
        lighting::configure_screen_space_probes(render_app);
        render_app.add_systems(
            ExtractSchedule,
            (
                stream::gpu_readiness.after(bevy::pbr::extract_skins),
                crate::texture::observe_gpu
                    .after(bevy::render::render_asset::AssetExtractionSystems),
                crate::geometry::observe_gpu
                    .after(bevy::render::render_asset::AssetExtractionSystems),
                crate::terrain::observe_gpu
                    .after(bevy::render::render_asset::AssetExtractionSystems),
            ),
        );
    }

    fn finish(&self, app: &mut App) {
        lighting::initialize_support(app);
        lighting::volumetric_fog::initialize_support(app);
    }
}

#[derive(Component)]
pub struct MainEye;
#[derive(Component)]
pub struct PortalEye;

#[cfg(feature = "dlaa")]
pub fn enable_dlaa(
    mut commands: Commands,
    camera: Single<Entity, With<MainEye>>,
    supported: Option<Res<bevy::anti_alias::dlss::DlssSuperResolutionSupported>>,
    mut exit: MessageWriter<AppExit>,
) {
    if supported.is_none() {
        error!("Native DLAA was requested but NVIDIA NGX Super Resolution is unavailable");
        exit.write(AppExit::error());
        return;
    }
    commands.entity(*camera).insert(crate::dlaa::native::<
        bevy::anti_alias::dlss::DlssSuperResolutionFeature,
    >());
}

#[cfg(feature = "dlaa")]
pub fn reset_dlaa_on_camera_cut(
    pilot: Res<Pilot>,
    route: Option<Res<crate::route::TerrainFlightRoute>>,
    mut previous_crossings: Local<u32>,
    mut previous_rotation: Local<Option<Quat>>,
    mut main_eye: Query<(&Transform, &mut bevy::anti_alias::dlss::Dlss), With<MainEye>>,
) {
    let Ok((eye, mut dlaa)) = main_eye.single_mut() else {
        return;
    };
    let rotation = eye.rotation.normalize();
    // Unit quaternions encode half the turn angle, and q and -q are the same rotation.
    let angular_cut = previous_rotation
        .replace(rotation)
        .is_some_and(|last| last.dot(rotation).abs() <= std::f32::consts::FRAC_1_SQRT_2);
    let crossing = std::mem::replace(&mut *previous_crossings, pilot.crossings) != pilot.crossings;
    if crossing || angular_cut {
        dlaa.reset = true;
        if let Some(route) = route {
            info!(
                "native DLAA history reset flight_row={} crossing={crossing} angular_cut={angular_cut}",
                route.recorded_rows()
            );
        }
    }
}

#[derive(Resource)]
pub struct Surface {
    material: Handle<Aperture>,
    size: UVec2,
    pub entity: Entity,
    pub main_camera: Entity,
    pub portal_camera: Entity,
    pub active: bool,
    pub terrain_eye: Option<(String, Vec3)>,
    pub texture_view: Option<(String, crate::texture::TextureView)>,
}

fn target(size: UVec2) -> Image {
    let mut image = Image::new_uninit(
        Extent3d {
            width: size.x,
            height: size.y,
            ..default()
        },
        TextureDimension::D2,
        TextureFormat::Bgra8UnormSrgb,
        default(),
    );
    image.texture_descriptor.usage =
        TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST | TextureUsages::RENDER_ATTACHMENT;
    image
}

#[expect(
    clippy::too_many_arguments,
    reason = "Startup declares its asset and camera resources"
)]
fn setup(
    mut commands: Commands,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    viewport: MainViewport,
    mut meshes: ResMut<Assets<Mesh>>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<Aperture>>,
    viewport_depth: Option<Res<viewport_depth::ViewportDepth>>,
    placement_picking: Option<Res<viewport_depth::PlacementPicking>>,
    settings: Option<ResMut<EguiGlobalSettings>>,
    exterior: Res<ExteriorView>,
    device: Option<Res<RenderDevice>>,
    adapter: Option<Res<RenderAdapter>>,
    mut scattering: ResMut<Assets<ScatteringMedium>>,
) {
    let Some(size) = viewport.size() else {
        return;
    };
    let size = size.max(UVec2::ONE);
    let output = viewport.target();
    let image = images.add(target(size));
    let material = materials.add(Aperture {
        image: image.clone(),
        origin_ready: Vec4::ZERO,
        right_width: Vec4::X,
        up_height: Vec4::Y,
        opening: Vec2::ZERO,
    });
    let entity = commands
        .spawn((
            Mesh3d(meshes.add(Rectangle::new(2., 2.))),
            MeshMaterial3d(material.clone()),
            RenderLayers::layer(0),
            NoFrustumCulling,
            Visibility::Hidden,
        ))
        .id();
    let color = Color::srgb(0.10, 0.16, 0.23);
    let portal_projection = PerspectiveProjection {
        near: MAIN_NEAR,
        ..default()
    };
    let main_far = exterior.main_far();
    let main_projection = PerspectiveProjection {
        far: main_far,
        ..portal_projection.clone()
    };
    let mut main_camera = Camera3d::default();
    if viewport_depth.is_some() || exterior.water.is_some_and(|w| w.screen_reflections) {
        main_camera.depth_texture_usages = (TextureUsages::from(main_camera.depth_texture_usages)
            | TextureUsages::TEXTURE_BINDING)
            .into();
    }
    let mut main_eye = commands.spawn((
        MainEye,
        bevy::pbr::MainViewMeshLodCamera,
        main_camera,
        output.clone(),
        DepthPrepass,
        Camera {
            viewport: viewport.editor_viewport(),
            clear_color: color.into(),
            ..default()
        },
        Projection::Perspective(main_projection),
        transform(pilot.pose),
        RenderLayers::layer(0),
        Msaa::Off,
        Tonemapping::None,
        DebandDither::Disabled,
        NoIndirectDrawing,
    ));
    if stream.static_mesh_batch_deferred
        && let (Some(device), Some(adapter)) = (device, adapter)
        && bevy::pbr::resident_static_culling_supported(&device, &adapter)
    {
        main_eye.insert(GpuFrustumView);
    }
    if let Some(mut settings) = settings {
        settings.auto_create_primary_context = false;
        if viewport.editor_rect().is_some() {
            main_eye.insert(PhysicalViewport);
            let base_camera = main_eye.id();
            let mut ui = main_eye.commands_mut().spawn((
                Camera2d,
                Camera {
                    order: 1,
                    clear_color: ClearColorConfig::None,
                    ..default()
                },
                output,
                RenderLayers::none(),
                Msaa::Off,
                Tonemapping::None,
                PrimaryEguiContext,
                WindowPresentOverlay(base_camera),
            ));
            if exterior.atmosphere.is_some() {
                // Match MainEye's intermediate format to share its compositing texture.
                ui.insert(Hdr);
            }
        } else {
            main_eye.insert(PrimaryEguiContext);
        }
    }
    if placement_picking.is_some() {
        main_eye.insert(bevy::core_pipeline::prepass::PlacementIdPrepass);
    }
    if let Some(atmosphere) = exterior.atmosphere {
        main_eye.insert((
            Hdr,
            Exposure {
                ev100: atmosphere.exposure_ev100,
            },
            Tonemapping::AcesFitted,
            DebandDither::Enabled,
            AtmosphereSettings {
                aerial_view_lut_max_distance: main_far,
                ..default()
            },
            AtmosphereEnvironmentMapLight::default(),
        ));
        let medium = scattering.add(ScatteringMedium::earth(256, 256));
        main_eye.commands_mut().spawn(Atmosphere::earth(medium));
    }
    let main_camera = main_eye.id();
    let portal_camera = commands
        .spawn((
            PortalEye,
            Camera3d::default(),
            DepthPrepass,
            Camera {
                order: -1,
                is_active: false,
                clear_color: color.into(),
                ..default()
            },
            Projection::Perspective(portal_projection),
            RenderTarget::Image(image.into()),
            RenderLayers::none(),
            Msaa::Off,
            Tonemapping::None,
            DebandDither::Disabled,
            NoIndirectDrawing,
        ))
        .id();
    if stream.static_mesh_batch_deferred {
        // A material handle is shared across views. Both eyes need the
        // deferred phases, including the portal when its RTT is reactivated.
        for camera in [main_camera, portal_camera] {
            commands.entity(camera).insert(DeferredPrepass);
        }
    }
    commands.insert_resource(Surface {
        material,
        size,
        entity,
        main_camera,
        portal_camera,
        active: false,
        terrain_eye: None,
        texture_view: None,
    });
}

/// The portal's retained side is the destination frame's positive Z half-space.
/// For an axial plane Bevy uses its scalar near value. For an oblique plane
/// its reversed-Z projection expects (unit view normal, -normal dot point).
fn clipped_projection(
    eye: Transform,
    destination: Transform,
    aspect: f32,
) -> PerspectiveProjection {
    let normal = destination.rotation * Vec3::Z;
    let normal_view = (eye.rotation.inverse() * normal).normalize();
    let distance = normal
        .dot(destination.translation - eye.translation)
        .max(0.00001);
    let normal_view = if normal_view.distance_squared(Vec3::NEG_Z) < 1e-12 {
        Vec3::NEG_Z
    } else {
        normal_view
    };
    PerspectiveProjection {
        near: distance,
        near_clip_plane: normal_view.extend(-distance),
        aspect_ratio: aspect,
        ..default()
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Bevy uses explicit parameters and disjoint filters for the two camera queries"
)]
pub fn update_views(
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    mut stream: ResMut<Stream>,
    terrain: Res<crate::terrain::TerrainStream>,
    lights: Query<&DirectionalLight>,
    mut commands: Commands,
    viewport: MainViewport,
    mut surface: ResMut<Surface>,
    mut materials: ResMut<Assets<Aperture>>,
    mut images: ResMut<Assets<Image>>,
    mut main: Single<
        (&mut Camera, &mut Transform, &mut RenderLayers),
        (With<MainEye>, Without<PortalEye>),
    >,
    mut rtt: Single<
        (
            &mut Camera,
            &mut Transform,
            &mut Projection,
            &mut RenderLayers,
            &mut RenderTarget,
        ),
        With<PortalEye>,
    >,
    mut visibility: Query<&mut Visibility>,
) {
    let Some(size) = viewport.size() else {
        return;
    };
    let size = size.max(UVec2::ONE);
    let (main_camera, main_transform, main_layers) = &mut *main;
    if let Some(viewport) = viewport.editor_viewport()
        && main_camera.viewport.as_ref().is_none_or(|current| {
            current.physical_position != viewport.physical_position
                || current.physical_size != viewport.physical_size
        })
    {
        main_camera.viewport = Some(viewport);
    }
    main_transform.set_if_neq(transform(pilot.pose));
    main_layers.set_if_neq(
        stream
            .main_display_layers(&pilot.space, &terrain, &mut commands)
            .with(0),
    );
    let aspect = portal::aspect(size);
    let (camera, rtt_transform, projection, rtt_layers, render_target) = &mut *rtt;
    let candidate = portal::candidate(&index, &pilot, aspect, stream.crossing_portal.as_deref());
    stream.prepare_view(
        &pilot.space,
        surface.main_camera,
        true,
        false,
        &lights,
        &mut commands,
    );
    if let Some(c) = candidate.as_ref().filter(|c| c.demand) {
        // A hidden prefetch may park a ready RTT until the opening comes back
        // into view. Its shadow maps must be prepared again on reactivation.
        stream.prepare_view(
            &c.target.space,
            surface.portal_camera,
            false,
            !surface.active && c.visible,
            &lights,
            &mut commands,
        );
    }
    let active = candidate.as_ref().is_some_and(|c| {
        c.demand
            && (c.visible || !stream.ready(&c.target.space))
            && stream.resident_names().any(|s| s == c.target.space)
    });
    if camera.is_active != active {
        camera.is_active = active;
    }
    surface.active = active;
    let show = !stream.aperture_ready || candidate.as_ref().is_some_and(|c| c.visible);
    if let Ok(mut vis) = visibility.get_mut(surface.entity) {
        vis.set_if_neq(if show {
            Visibility::Visible
        } else {
            Visibility::Hidden
        });
    }
    if size != surface.size {
        let image = images.add(target(size));
        **render_target = RenderTarget::Image(image.clone().into());
        if let Some(mut material) = materials.get_mut(&surface.material) {
            material.image = image;
        }
        surface.size = size;
    }
    let mapped = candidate
        .as_ref()
        .filter(|c| c.demand)
        .and_then(|c| Some((c, transform(c.portal.map_pose(&pilot.space, pilot.pose)?))));
    surface.terrain_eye = mapped.map(|(c, eye)| (c.target.space.clone(), eye.translation));
    surface.texture_view = mapped.and_then(|(c, eye)| {
        let main = crate::texture::TextureView::main(transform(pilot.pose), size);
        Some((c.target.space.clone(), main.portal(c, eye)?))
    });
    let Some(c) = candidate.as_ref() else {
        return;
    };
    if active && let Some((_, dest_eye)) = mapped {
        rtt_transform.set_if_neq(dest_eye);
        rtt_layers.set_if_neq(stream.layers(&c.target.space));
        let clipped = if c.visible {
            clipped_projection(dest_eye, transform(c.target.pose), aspect)
        } else {
            PerspectiveProjection {
                aspect_ratio: aspect,
                ..default()
            }
        };
        if !matches!(&**projection,Projection::Perspective(p) if p.near == clipped.near && p.near_clip_plane == clipped.near_clip_plane && p.aspect_ratio == clipped.aspect_ratio)
        {
            **projection = Projection::Perspective(clipped);
        }
    }
    let frame = transform(c.source.pose);
    let origin = frame.translation.extend(
        if active
            && stream.ready(&c.target.space)
            && mapped.is_some_and(|(candidate, eye)| {
                stream.covered_pose(&terrain, &candidate.target.space, crate::pose(eye))
            })
        {
            1.
        } else {
            0.
        },
    );
    let right = (frame.rotation * Vec3::X).extend(c.portal.frame_half_size[0]);
    let up = (frame.rotation * Vec3::Y).extend(c.portal.frame_half_size[1]);
    let opening = Vec2::from_array(c.portal.half_size);
    if let Some(mat) = materials.get(&surface.material)
        && (
            mat.origin_ready,
            mat.right_width,
            mat.up_height,
            mat.opening,
        ) != (origin, right, up, opening)
        && let Some(mut mat) = materials.get_mut(&surface.material)
    {
        mat.origin_ready = origin;
        mat.right_width = right;
        mat.up_height = up;
        mat.opening = opening;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{camera::CameraProjection, ecs::system::RunSystemOnce};

    #[cfg(feature = "dlaa")]
    #[test]
    fn native_dlaa_only_targets_the_main_eye_and_resets_on_portal_crossing() {
        use bevy::anti_alias::dlss::{Dlss, DlssPerfQualityMode, DlssSuperResolutionSupported};
        let mut app = App::new();
        let main = app.world_mut().spawn((Camera3d::default(), MainEye)).id();
        let portal = app.world_mut().spawn((Camera3d::default(), PortalEye)).id();
        app.insert_resource(DlssSuperResolutionSupported)
            .insert_resource(Pilot {
                space: "yard".into(),
                pose: crate::pose(Transform::IDENTITY),
                open: false,
                crossings: 0,
                blocked: 0,
            })
            .add_systems(PostStartup, enable_dlaa)
            .add_systems(PostUpdate, reset_dlaa_on_camera_cut);
        app.update();
        let mut dlss = app.world_mut().get_mut::<Dlss>(main).unwrap();
        assert_eq!(dlss.perf_quality_mode, DlssPerfQualityMode::Dlaa);
        assert!(dlss.reset);
        dlss.reset = false;
        app.update();
        assert!(!app.world().get::<Dlss>(main).unwrap().reset);
        app.world_mut().resource_mut::<Pilot>().crossings = 1;
        app.update();
        assert!(app.world().get::<Dlss>(main).unwrap().reset);
        assert!(app.world().get::<Dlss>(portal).is_none());
    }

    #[cfg(feature = "dlaa")]
    #[test]
    fn native_dlaa_resets_once_on_a_rotation_only_main_eye_cut() {
        use bevy::anti_alias::dlss::Dlss;

        let mut app = App::new();
        let eye = Transform::from_xyz(42., 27., -18.);
        let dlaa: Dlss = crate::dlaa::native();
        let main = app.world_mut().spawn((MainEye, eye, dlaa.clone())).id();
        let portal = app.world_mut().spawn((PortalEye, eye, dlaa)).id();
        app.insert_resource(Pilot {
            space: "yard".into(),
            pose: crate::pose(eye),
            open: false,
            crossings: 0,
            blocked: 0,
        })
        .add_systems(PostUpdate, reset_dlaa_on_camera_cut);

        // Active camera extraction takes the request once per rendered update.
        let take_reset = |app: &mut App, camera| {
            std::mem::take(&mut app.world_mut().get_mut::<Dlss>(camera).unwrap().reset)
        };
        app.update();
        assert!(take_reset(&mut app, main));
        assert!(take_reset(&mut app, portal));

        let smooth = Quat::from_rotation_y(0.1);
        let cut = smooth * Quat::from_rotation_y(179.93_f32.to_radians());
        for (step, rotation, reset) in [
            ("smooth turn", smooth, false),
            ("same orientation", -smooth, false),
            ("held-position cut", cut, true),
            ("following frame", cut, false),
        ] {
            for camera in [main, portal] {
                app.world_mut()
                    .get_mut::<Transform>(camera)
                    .unwrap()
                    .rotation = rotation;
            }
            app.update();
            assert_eq!(take_reset(&mut app, main), reset, "{step}");
            assert!(!take_reset(&mut app, portal), "{step}");
        }
    }

    #[test]
    fn exterior_hdr_and_far_plane_apply_only_to_the_main_eye() {
        let legacy_far = PerspectiveProjection::default().far;
        for scenic in [false, true] {
            let mut world = World::new();
            if scenic {
                world.init_resource::<viewport_depth::ViewportDepth>();
                world.init_resource::<EguiGlobalSettings>();
            }
            world.init_resource::<Assets<Mesh>>();
            world.init_resource::<Assets<Image>>();
            world.init_resource::<Assets<Aperture>>();
            world.init_resource::<Assets<ScatteringMedium>>();
            let mut stream = Stream::new(
                std::sync::Arc::new(mundus_vfs::Vfs::new(vec![])),
                std::time::Duration::ZERO,
            );
            stream.static_mesh_batch_deferred = scenic;
            world.insert_resource(stream);
            world.spawn((Window::default(), bevy::window::PrimaryWindow));
            world.insert_resource(Pilot {
                space: "yard".into(),
                pose: crate::pose(Transform::IDENTITY),
                open: false,
                crossings: 0,
                blocked: 0,
            });
            world.insert_resource(ExteriorView {
                camera_far_meters: scenic.then_some(4500.0),
                atmosphere: scenic.then_some(crate::config::ExteriorAtmosphere {
                    exposure_ev100: 12.5,
                }),
                ..default()
            });
            world.run_system_once(setup).unwrap();
            let surface = world.resource::<Surface>();
            let (main, portal) = (surface.main_camera, surface.portal_camera);
            assert!(world.get::<MainEye>(main).is_some());
            assert!(world.get::<PortalEye>(portal).is_some());
            let far = |entity| {
                let Projection::Perspective(projection) = world.get::<Projection>(entity).unwrap()
                else {
                    panic!("expected perspective camera");
                };
                assert_eq!(projection.near, MAIN_NEAR);
                projection.far
            };
            assert_eq!(far(main), if scenic { 4500.0 } else { legacy_far });
            assert_eq!(far(portal), legacy_far);
            assert_eq!(world.get::<PrimaryEguiContext>(main).is_some(), scenic);
            assert!(world.get::<PrimaryEguiContext>(portal).is_none());
            assert!(world.get::<DepthPrepass>(main).is_some());
            assert!(world.get::<DepthPrepass>(portal).is_some());
            for camera in [main, portal] {
                assert_eq!(world.get::<DeferredPrepass>(camera).is_some(), scenic);
                assert!(
                    world
                        .get::<bevy::core_pipeline::prepass::PlacementIdPrepass>(camera)
                        .is_none()
                );
                assert!(world.get::<NoIndirectDrawing>(camera).is_some());
                assert!(
                    world
                        .get::<bevy::render::occlusion_culling::OcclusionCulling>(camera)
                        .is_none()
                );
            }
            assert_eq!(world.get::<Hdr>(main).is_some(), scenic);
            assert!(world.get::<Hdr>(portal).is_none());
            assert!(world.get::<AtmosphereSettings>(portal).is_none());
            assert!(matches!(
                world.get::<Tonemapping>(portal),
                Some(Tonemapping::None)
            ));
            if scenic {
                assert!(matches!(
                    world.get::<Tonemapping>(main),
                    Some(Tonemapping::AcesFitted)
                ));
                assert_eq!(world.get::<Exposure>(main).unwrap().ev100, 12.5);
                assert_eq!(
                    world
                        .get::<AtmosphereSettings>(main)
                        .unwrap()
                        .aerial_view_lut_max_distance,
                    4500.0
                );
            } else {
                assert!(matches!(
                    world.get::<Tonemapping>(main),
                    Some(Tonemapping::None)
                ));
                assert!(world.get::<AtmosphereSettings>(main).is_none());
            }
            assert_eq!(
                world.query::<&Atmosphere>().iter(&world).count(),
                usize::from(scenic)
            );
        }
    }

    #[test]
    fn portal_target_preserves_the_render_descriptor_without_host_pixels() {
        let size = UVec2::new(23, 11);
        let target = target(size);
        let reference =
            Image::new_target_texture(size.x, size.y, TextureFormat::Bgra8UnormSrgb, None);
        assert_eq!(target.texture_descriptor, reference.texture_descriptor);
        assert_eq!(target.asset_usage, reference.asset_usage);
        assert!(matches!(target.sampler, bevy::image::ImageSampler::Default));
        assert!(target.texture_view_descriptor.is_none());
        assert!(target.data.is_none());
        assert!(!target.copy_on_resize);
    }

    #[test]
    fn near_plane_retains_only_destination_side_at_head_on_and_oblique_angles() {
        let dest = Transform::from_xyz(3., 0., 0.).with_rotation(Quat::from_rotation_y(1.1));
        for distance in [0.001, 0.04, 1.5] {
            for yaw in [0., 0.35, -0.22] {
                let normal = dest.rotation * Vec3::Z;
                let camera = Transform::from_translation(dest.translation - normal * distance)
                    .looking_to(normal, Vec3::Y)
                    .with_rotation(
                        dest.rotation * Quat::from_rotation_y(std::f32::consts::PI + yaw),
                    );
                let matrix = clipped_projection(camera, dest, 1.6).get_clip_from_view()
                    * camera.to_matrix().inverse();
                for (offset, inside) in [(-distance * 0.5, false), (0.05, true)] {
                    let clip = matrix * (dest.translation + normal * offset).extend(1.);
                    assert_eq!(
                        clip.z <= clip.w && clip.z >= 0.,
                        inside,
                        "distance={distance} yaw={yaw} clip={clip:?}"
                    );
                }
            }
        }
    }
}
