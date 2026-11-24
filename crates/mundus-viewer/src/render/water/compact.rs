//! Main-eye ownership for the compact planar donor. The producer supplies only
//! current cooked geometry. The water shader owns SSR and probe fallback.

use super::{MainEye, ReflectedView, WaterBounds, visible_reflection};
use crate::{
    Pilot,
    config::{CompactPlanarPolicy, ExteriorView},
    memory::{self, BackingKind, Consumer, Memory},
    stream::Stream,
    terrain::{TerrainAppearance, TerrainStream},
};
use bevy::{
    camera::{
        CameraProjection, CameraUpdateSystems, Exposure, Hdr, NormalizedRenderTarget, RenderTarget,
        visibility::RenderLayers,
    },
    diagnostic::FrameCount,
    ecs::entity::ContainsEntity,
    light::GlobalAmbientLight,
    pbr::{
        CompactPlanarGeometry, CompactPlanarHeldReuse, CompactPlanarOptics, CompactPlanarReceiver,
        PreparedCompactPlanarDonor, PublishCompactPlanarDonor, WaterEyeTarget,
    },
    prelude::*,
    render::{
        Render, RenderApp,
        camera::ExtractedCamera,
        extract_component::{ExtractComponent, ExtractComponentPlugin},
        view::ExtractedView,
    },
    transform::TransformSystems,
    window::PrimaryWindow,
};
use mundus_world::PlacementPages;
use std::{num::NonZeroU64, sync::Arc};

use super::cache;
mod uploader;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DonorSun {
    pub entity: Entity,
    pub revision: u64,
    pub direction_to_light: Vec3,
    pub linear_rgb: Vec3,
    pub illuminance: f32,
    pub ambient_rgb: Vec3,
    pub shadows_enabled: bool,
}

#[derive(Clone)]
pub(crate) struct PlacementPageSource(pub Arc<PlacementPages>);

impl PartialEq for PlacementPageSource {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PlacementPageSource {}

#[derive(Clone)]
pub(crate) struct EffectiveAppearance(Arc<TerrainAppearance>);

impl PartialEq for EffectiveAppearance {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(PartialEq, Eq)]
struct RoomOwner {
    room: Entity,
    eye: Entity,
    target: WaterEyeTarget,
    crossing: u32,
    placement_pages: PlacementPageSource,
    placement_revision: u64,
    terrain_revision: u64,
}

#[derive(Default)]
struct Generations {
    room: Option<RoomOwner>,
    sun: Option<DonorSun>,
    source: u64,
    shade: u64,
}

impl Generations {
    fn update(&mut self, room: RoomOwner, sun: DonorSun) -> Option<(NonZeroU64, NonZeroU64)> {
        let source = self
            .source
            .checked_add(u64::from(self.room.as_ref() != Some(&room)))?;
        let shade = self.shade.checked_add(u64::from(self.sun != Some(sun)))?;
        self.room = Some(room);
        self.sun = Some(sun);
        self.source = source;
        self.shade = shade;
        Some((NonZeroU64::new(source)?, NonZeroU64::new(shade)?))
    }

    fn withdraw(&mut self) {
        self.room = None;
        self.sun = None;
    }
}

/// Current world and optical authority for the only compact receiver in this viewer.
#[derive(Component, ExtractComponent, Clone, PartialEq)]
#[extract_app(RenderApp)]
pub(crate) struct Request {
    pub receiver: CompactPlanarReceiver,
    pub space: Arc<str>,
    pub placement_pages: PlacementPageSource,
    pub placement_revision: u64,
    pub terrain_revision: u64,
    pub(crate) appearance: Option<EffectiveAppearance>,
    pub sun: DonorSun,
    pub viewport: UVec4,
    pub optics: CompactPlanarOptics,
}

/// Render-world handoff from the authenticated donor resolver and uploader.
/// The producer must validate its ready geometry and effective material/lighting
/// data against the full current request before attaching this component.
#[derive(Component)]
pub(crate) struct ReadyGeometry {
    pub frame: u32,
    pub request: Request,
    pub geometry: Arc<CompactPlanarGeometry>,
}

#[derive(Resource)]
struct Policy(CompactPlanarPolicy);

pub(super) fn install(app: &mut App, policy: CompactPlanarPolicy) {
    bevy::pbr::install_compact_planar(app);
    let cached = app.world_mut().remove_resource::<cache::CachedDonor>();
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Reflection, BackingKind::Dedicated);
    app.insert_resource(Policy(policy))
        .add_plugins(ExtractComponentPlugin::<Request>::default())
        .add_systems(
            PostUpdate,
            request
                .after(CameraUpdateSystems)
                .after(TransformSystems::Propagate),
        );
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.add_systems(Render, publish_ready.in_set(PublishCompactPlanarDonor));
        if policy.reuse_held_image {
            render.init_resource::<CompactPlanarHeldReuse>();
        }
        if let Some(cached) = cached.filter(|donor| donor.policy == policy.donor_cache) {
            uploader::install(
                render,
                Arc::new(cached),
                memory::dedicated_render_budget(account),
            );
        }
    }
}

fn target_id(target: &NormalizedRenderTarget) -> Option<WaterEyeTarget> {
    match target {
        NormalizedRenderTarget::Image(image) => Some(WaterEyeTarget::Image(image.handle.id())),
        NormalizedRenderTarget::Window(window) => Some(WaterEyeTarget::Window(window.entity())),
        _ => None,
    }
}

fn target_size(viewport: UVec2, policy: CompactPlanarPolicy) -> Option<UVec2> {
    if viewport.min_element() == 0 {
        return None;
    }
    let divisor = policy.resolution_divisor.get();
    let size = UVec2::new(viewport.x.div_ceil(divisor), viewport.y.div_ceil(divisor));
    // The writer uses Rgba16Float radiance and linear depth plus a D32 attachment.
    let bytes = u64::from(size.x)
        .checked_mul(u64::from(size.y))?
        .checked_mul(12)?;
    (bytes <= policy.target_bytes.get()).then_some(size)
}

type MainView = (
    &'static GlobalTransform,
    &'static Projection,
    &'static Camera,
    &'static RenderTarget,
    &'static Msaa,
    &'static Exposure,
    &'static RenderLayers,
    Option<&'static Request>,
    Option<&'static CompactPlanarReceiver>,
);

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn request(
    mut commands: Commands,
    eyes: Query<Entity, With<MainEye>>,
    views: Query<MainView, (With<Camera3d>, With<Hdr>)>,
    windows: Query<Entity, With<PrimaryWindow>>,
    marked: Query<Entity, Or<(With<Request>, With<CompactPlanarReceiver>)>>,
    patches: Query<(&WaterBounds, &RenderLayers, &ChildOf)>,
    lights: Query<(&GlobalTransform, &DirectionalLight, &RenderLayers, &ChildOf)>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    terrain: Res<TerrainStream>,
    ambient: Option<Res<GlobalAmbientLight>>,
    exterior: Res<ExteriorView>,
    policy: Res<Policy>,
    mut generations: Local<Generations>,
) {
    let current = (|| {
        let eye = eyes.single().ok()?;
        let (
            transform,
            projection,
            camera,
            target,
            msaa,
            exposure,
            eye_layers,
            old_request,
            old_receiver,
        ) = views.get(eye).ok()?;
        let Projection::Perspective(projection) = projection else {
            return None;
        };
        if !camera.is_active
            || camera.invert_culling
            || *msaa != Msaa::Off
            || projection.get_clip_from_view() != camera.clip_from_view()
        {
            return None;
        }
        let rect = camera.physical_viewport_rect()?;
        let viewport_size = rect.size();
        let size = target_size(viewport_size, policy.0)?;
        let target = target_id(&target.normalize(windows.single().ok())?)?;
        let pose = transform.compute_transform();
        if !pose.scale.abs_diff_eq(Vec3::ONE, 1e-4) {
            return None;
        }
        let plane_height = exterior.water?.planar_height_meters?;
        let ReflectedView {
            root,
            pose,
            projection,
        } = visible_reflection(
            &stream,
            &pilot.space,
            pose,
            projection,
            plane_height,
            &patches,
        )?;
        let (room, _, terrain_revision) =
            stream.planar_source_room(&pilot.space, eye, &terrain, pose.translation)?;
        let (page_room, pages) = stream.placement_page_source(&pilot.space)?;
        let sun = stream.resident_sun(&pilot.space)?;
        let (sun_pose, light, sun_layers, sun_room) = lights.get(sun.light).ok()?;
        let room_layers = stream.layers(&pilot.space);
        if room != root
            || sun.root != room
            || page_room != room
            || sun_room.parent() != room
            || *sun_layers != room_layers
            || *eye_layers != room_layers.with(0)
        {
            return None;
        }
        let placement_pages = PlacementPageSource(pages.clone());
        let color = light.color.to_linear();
        let ambient_rgb = ambient.as_ref().map_or(Vec3::ZERO, |ambient| {
            let color = ambient.color.to_linear();
            Vec3::new(color.red, color.green, color.blue) * ambient.brightness
        });
        let sun_state = DonorSun {
            entity: sun.light,
            revision: sun.sun_revision,
            direction_to_light: -*sun_pose.forward(),
            linear_rgb: Vec3::new(color.red, color.green, color.blue),
            illuminance: light.illuminance,
            ambient_rgb,
            shadows_enabled: light.shadow_maps_enabled,
        };
        let exposure = exposure.exposure();
        if !exposure.is_finite()
            || exposure <= 0.0
            || !sun_state.direction_to_light.is_finite()
            || !sun_state.linear_rgb.is_finite()
            || sun_state.linear_rgb.min_element() < 0.0
            || !ambient_rgb.is_finite()
            || ambient_rgb.min_element() < 0.0
            || !sun_state.illuminance.is_finite()
            || sun_state.illuminance < 0.0
        {
            return None;
        }
        let owner = RoomOwner {
            room,
            eye,
            target,
            crossing: pilot.crossings,
            placement_pages: placement_pages.clone(),
            placement_revision: sun.placement_revision,
            terrain_revision,
        };
        let (source_generation, shade_generation) = generations.update(owner, sun_state)?;
        let receiver = CompactPlanarReceiver {
            eye,
            eye_target: target,
            room,
            space_revision: source_generation.get(),
            source_generation,
            shade_generation,
            plane_height,
            size,
            target_bytes: policy.0.target_bytes,
        };
        let space = old_request
            .filter(|old| old.space.as_ref() == pilot.space.as_str())
            .map_or_else(|| Arc::from(pilot.space.as_str()), |old| old.space.clone());
        let request = Request {
            receiver,
            space,
            placement_pages,
            placement_revision: sun.placement_revision,
            terrain_revision,
            appearance: terrain
                .compact_appearance(&pilot.space, room)
                .map(|appearance| EffectiveAppearance(appearance.clone())),
            sun: sun_state,
            viewport: UVec4::new(rect.min.x, rect.min.y, viewport_size.x, viewport_size.y),
            optics: CompactPlanarOptics {
                world_from_view: pose,
                clip_from_view: projection.get_clip_from_view(),
                exposure,
            },
        };
        let changed = old_receiver != Some(&receiver) || old_request != Some(&request);
        Some((eye, request, changed))
    })();

    if current.is_none() {
        generations.withdraw();
    }
    for entity in &marked {
        if current.as_ref().is_none_or(|(eye, _, _)| *eye != entity) {
            commands
                .entity(entity)
                .remove::<(Request, CompactPlanarReceiver)>();
        }
    }
    if let Some((eye, request, true)) = current {
        commands.entity(eye).insert((request.receiver, request));
    }
}

type RenderView = (
    &'static Request,
    &'static CompactPlanarReceiver,
    &'static ExtractedView,
    &'static ExtractedCamera,
    &'static Projection,
    &'static Msaa,
);

/// A donor uploader should run before this publisher in PublishCompactPlanarDonor.
pub(crate) fn publish_ready(
    mut commands: Commands,
    frame: Res<FrameCount>,
    ready: Query<(Entity, &ReadyGeometry)>,
    eyes: Query<RenderView>,
) {
    for (entity, product) in &ready {
        let mut entity_commands = commands.entity(entity);
        entity_commands.remove::<ReadyGeometry>();
        let Ok((request, receiver, view, camera, projection, msaa)) = eyes.get(entity) else {
            continue;
        };
        if product.frame != frame.0
            || product.request != *request
            || request.receiver != *receiver
            || product.geometry.draws.is_empty()
            || *msaa != Msaa::Off
            || !camera.hdr
            || view.retained_view_entity.main_entity.id() != receiver.eye
            || view.retained_view_entity.auxiliary_entity.is_some()
            || view.retained_view_entity.subview_index != 0
            || camera.target.as_ref().and_then(target_id) != Some(receiver.eye_target)
            || view.viewport != request.viewport
        {
            continue;
        }
        let Some(optics) =
            CompactPlanarOptics::current(view, camera, projection, receiver.plane_height)
                .filter(|optics| *optics == request.optics)
        else {
            continue;
        };
        entity_commands.insert(PreparedCompactPlanarDonor {
            frame: frame.0,
            receiver: *receiver,
            optics,
            geometry: product.geometry.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExteriorWater;
    use bevy::asset::AssetPlugin;

    #[test]
    fn compact_policy_keeps_reflected_demand_and_obeys_target_cap() {
        let settings: ExteriorWater = serde_json::from_str(
            r#"{"planar_height_meters":0,"compact_planar":{
                "version":1,"resolution_divisor":4,"target_bytes":3715200,
                "donor_cache":{"group":{"cell":[37,19]},"reference_bytes":1,"read_bytes":1,
                    "work_bytes":1,"gpu_bytes":1,"upload_bytes_per_frame":4}
            }}"#,
        )
        .unwrap();
        let policy = settings.compact_planar.unwrap();
        assert_eq!(
            target_size(UVec2::new(3440, 1440), policy),
            Some(UVec2::new(860, 360))
        );
        assert_eq!(target_size(UVec2::new(3441, 1440), policy), None);
        assert_eq!(target_size(UVec2::ZERO, policy), None);
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()));
        crate::memory::install(&mut app, default());
        super::super::install(&mut app, settings);
        assert!(app.world().contains_resource::<Policy>());
        assert!(app.world().contains_resource::<super::super::Mirror>());
    }
}
