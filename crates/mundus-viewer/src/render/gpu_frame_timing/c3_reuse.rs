//! One hypothetical guarded producer for the main exterior C3. The live depth pass
//! remains the oracle. Quiet observed publication epochs cannot certify a silhouette.
use super::{Timing, timeline::Frame};
use crate::{Pilot, render::Surface, stream::Stream};
use bevy::{
    ecs::system::SystemParam,
    light::{
        CascadeShadowConfig, Cascades, DirectionalLightShadowMap, ShadowFilteringMethod,
        cascade::Cascade,
    },
    pbr::{
        ExtractedDirectionalLight, LightEntity, PendingShadowQueues, Shadow, ShadowMaskBypass,
        ShadowView, StaticMeshInstances, StaticMeshShadowLods, StaticMeshUploadStats,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        occlusion_culling::OcclusionCulling,
        render_phase::ViewBinnedRenderPhases,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
    },
};
use std::io::{self, Write};
mod footprint;
pub(super) use footprint::FootprintSample;

// Study setting in units of the fresh map's texels per edge, including depth.
const GUARD: f32 = 32.0;
const MAX_LOD_PAIRS: usize = 128;
pub(super) const HEADER: &str = "flight_row,gate,camera,sun,observed_epoch,anchor_age,stock_matrix_equal,guarded_texel_m,nominal_copy_bytes,fresh_clip_from_world_col_major,anchor_clip_from_world_col_major,mesh_event,material_event,image_event,group_change,group_removal,pose_write,lod_pairs_change";

#[derive(Clone, PartialEq)]
struct Owner {
    view: RetainedViewEntity,
    viewport: UVec2,
    size: u32,
    rotation: Quat,
    projection: Mat4,
    split: [f32; 2],
    filter: ShadowFilteringMethod,
    normal_bias: f32,
    depth_bias: f32,
}

#[derive(Clone)]
struct Geometry {
    owner: Owner,
    corners: [Vec3; 8],
    stock: Mat4,
    producer: Mat4,
    stock_texel: f32,
    texel: f32,
    pixel_guard_m: f32,
    // Margins in NDC. The filter contributes only in XY.
    margin: Vec3,
}

impl Geometry {
    fn from_cascade(owner: Owner, corners: [Vec3; 8], cascade: &Cascade) -> Option<Self> {
        let stock = cascade.clip_from_world;
        let size = owner.size as f32;
        let stock_texel = cascade.texel_size;
        let guard = GUARD * stock_texel;
        let texel = stock_texel * (1. + 2. * GUARD / size);
        let width = size * texel;
        let depth = cascade.clip_from_cascade.z_axis.z.recip();
        let guarded_depth = depth + 2. * guard;
        if size < 1. || stock_texel <= 0. || depth <= 0. || !stock.is_finite() {
            return None;
        }
        let light_from_world = Mat4::from_quat(owner.rotation).transpose();
        let center =
            light_from_world.transform_point3(cascade.world_from_cascade.w_axis.truncate());
        let snapped = (center.truncate() / texel).floor() * texel;
        let scale_xy = stock_texel / texel;
        let scale_z = depth / guarded_depth;
        let offset = (center.truncate() - snapped) * (2. / width);
        let remap = Mat4::from_cols(
            Vec4::X * scale_xy,
            Vec4::Y * scale_xy,
            Vec4::Z * scale_z,
            Vec4::new(offset.x, offset.y, (1. - scale_z) * 0.5, 1.),
        );
        let producer = remap * stock;
        let filter_texels = match owner.filter {
            ShadowFilteringMethod::Hardware2x2 => 1.,
            ShadowFilteringMethod::Gaussian => 3.,
            ShadowFilteringMethod::Temporal => return None,
        };
        let bias_m =
            owner.normal_bias.abs() * std::f32::consts::SQRT_2 * texel + owner.depth_bias.abs();
        // Bevy's temporal jitter is at most half a render pixel on either axis.
        // Reserve a full pixel along both far-plane edges for native-resolution cameras.
        let pixel_guard_m = corners[4].distance(corners[7]) / owner.viewport.x as f32
            + corners[4].distance(corners[5]) / owner.viewport.y as f32;
        let xy = (filter_texels * texel + bias_m + pixel_guard_m) * (2. / width);
        let margin = Vec3::new(xy, xy, (bias_m + pixel_guard_m) / guarded_depth);
        let geometry = Self {
            owner,
            corners,
            stock,
            producer,
            stock_texel,
            texel,
            pixel_guard_m,
            margin,
        };
        (producer.is_finite() && margin.is_finite() && geometry.covers(&geometry))
            .then_some(geometry)
    }

    fn covers(&self, current: &Self) -> bool {
        current.corners.iter().all(|&corner| {
            let p = self.producer.transform_point3(corner);
            p.is_finite()
                && p.x.abs() <= 1. - self.margin.x
                && p.y.abs() <= 1. - self.margin.y
                && (self.margin.z..=1. - self.margin.z).contains(&p.z)
        })
    }
}

#[derive(Resource, Default)]
struct Extracted {
    geometry: Option<Geometry>,
    publication: [bool; 5],
}

#[expect(
    clippy::type_complexity,
    reason = "The query enumerates the components whose changes invalidate caster identity"
)]
#[derive(SystemParam)]
struct Changes<'w, 's> {
    meshes: MessageReader<'w, 's, AssetEvent<Mesh>>,
    materials: MessageReader<'w, 's, AssetEvent<StandardMaterial>>,
    images: MessageReader<'w, 's, AssetEvent<Image>>,
    groups: Query<
        'w,
        's,
        (),
        (
            With<StaticMeshInstances>,
            Or<(
                Changed<StaticMeshInstances>,
                Changed<GlobalTransform>,
                Changed<Mesh3d>,
                Changed<MeshMaterial3d<StandardMaterial>>,
                Changed<InheritedVisibility>,
            )>,
        ),
    >,
    removed: RemovedComponents<'w, 's, StaticMeshInstances>,
}

#[expect(
    clippy::type_complexity,
    reason = "The extracted queries declare the camera and directional light constraints"
)]
fn extract(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    map: Extract<Res<DirectionalLightShadowMap>>,
    cameras: Extract<
        Query<
            (
                &Camera,
                &Projection,
                &GlobalTransform,
                Option<&ShadowFilteringMethod>,
            ),
            (With<NoIndirectDrawing>, Without<OcclusionCulling>),
        >,
    >,
    lights: Extract<
        Query<
            (
                &DirectionalLight,
                &GlobalTransform,
                &CascadeShadowConfig,
                &Cascades,
            ),
            Without<OcclusionCulling>,
        >,
    >,
    mut out: ResMut<Extracted>,
) {
    out.geometry = (|| {
        let camera = surface.as_ref()?.main_camera;
        let sun = stream.exterior_sun(&pilot.space)?;
        let (view, projection, transform, filter) = cameras.get(camera).ok()?;
        let (light, sun_transform, config, cascades) = lights.get(sun).ok()?;
        if !view.is_active
            || view.sub_camera_view.is_some()
            || !matches!(projection, Projection::Perspective(_))
            || !light.shadow_maps_enabled
            || config.bounds.len() != 4
        {
            return None;
        }
        let split = [
            config.bounds[2] * (1. - config.overlap_proportion),
            config.bounds[3],
        ];
        let corners = projection
            .get_frustum_corners(-split[0], -split[1])
            .map(|p| transform.transform_point(Vec3::from(p)));
        // The ordinary viewer and DLAA both render at native resolution. A
        // scaled camera requires its internal pixel footprint for the jitter bound.
        let viewport = view.physical_viewport_size()?;
        if view.computed.target_info.as_ref()?.physical_size != viewport {
            return None;
        }
        let owner = Owner {
            view: RetainedViewEntity::new(sun.into(), Some(camera.into()), 3),
            viewport,
            size: map.size.try_into().ok()?,
            rotation: sun_transform.rotation(),
            projection: projection.get_clip_from_view(),
            split,
            filter: filter.copied().unwrap_or_default(),
            normal_bias: light.shadow_normal_bias,
            depth_bias: light.shadow_depth_bias,
        };
        Geometry::from_cascade(owner, corners, cascades.cascades.get(&camera)?.get(3)?)
    })();
}

fn publication(mut changes: Extract<Changes>, mut out: ResMut<Extracted>) {
    // A streaming asset may affect the retained footprint even when its group is off camera.
    out.publication = [
        !changes.meshes.is_empty(),
        !changes.materials.is_empty(),
        !changes.images.is_empty(),
        !changes.groups.is_empty(),
        !changes.removed.is_empty(),
    ];
    changes.meshes.clear();
    changes.materials.clear();
    changes.images.clear();
    changes.removed.clear();
}

#[derive(Default)]
struct Probe {
    anchor: Option<(Geometry, u64)>,
    previous_stock: Option<Mat4>,
    last_row: Option<u64>,
    epoch: u64,
    lod_pairs: Vec<(AssetId<Mesh>, AssetId<Mesh>)>,
}

pub(super) struct Observation {
    reason: &'static str,
    epoch: u64,
    data: Option<Layer>,
    causes: [bool; 7],
}

struct Layer {
    view: RetainedViewEntity,
    age: u64,
    stock_equal: bool,
    texel: f32,
    copy_bytes: u64,
    stock: Mat4,
    producer: Mat4,
}

impl Probe {
    fn observe(
        &mut self,
        row: u64,
        current: Option<&Geometry>,
        changed: bool,
        ready: bool,
    ) -> Observation {
        let gap = self
            .last_row
            .replace(row)
            .is_some_and(|last| last.checked_add(1) != Some(row));
        if gap {
            self.previous_stock = None;
        }
        if changed {
            self.epoch += 1;
        }
        let (Some(current), true) = (current, ready) else {
            self.anchor = None;
            self.previous_stock = None;
            return Observation {
                reason: if current.is_some() {
                    "phase_unready"
                } else {
                    "outside_scope"
                },
                epoch: self.epoch,
                data: None,
                causes: [false; 7],
            };
        };
        let same = self.previous_stock.replace(current.stock) == Some(current.stock);
        let reason = match &self.anchor {
            None => "cold",
            Some(_) if gap => "row_gap",
            Some((old, _)) if old.owner != current.owner => "owner_or_projection",
            Some(_) if changed => "observed_content",
            Some((old, _)) if !old.covers(current) => "receiver_guard",
            Some(_) => "candidate_content_uncertified",
        };
        if reason != "candidate_content_uncertified" {
            self.anchor = Some((current.clone(), row));
        }
        let (anchor, start) = self.anchor.as_ref().unwrap();
        Observation {
            reason,
            epoch: self.epoch,
            causes: [false; 7],
            data: Some(Layer {
                view: current.owner.view,
                age: row - start,
                stock_equal: same,
                texel: anchor.texel,
                copy_bytes: u64::from(current.owner.size).pow(2) * 4,
                stock: current.stock,
                producer: anchor.producer,
            }),
        }
    }
}

type DirectShadow = (
    With<ShadowView>,
    With<NoIndirectDrawing>,
    Without<OcclusionCulling>,
);
type MeshPair = (AssetId<Mesh>, AssetId<Mesh>);

#[derive(SystemParam)]
struct DepthInputs<'w, 's> {
    views: Query<'w, 's, (Entity, &'static ExtractedView, &'static LightEntity), DirectShadow>,
    lights: Query<'w, 's, &'static ExtractedDirectionalLight>,
    phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    pending: Res<'w, PendingShadowQueues>,
    choices: Option<Res<'w, StaticMeshShadowLods>>,
    bypass: Option<Res<'w, ShadowMaskBypass>>,
}

impl DepthInputs<'_, '_> {
    fn collect(&self, id: RetainedViewEntity, pairs: &mut Vec<MeshPair>) -> bool {
        let Some((
            entity,
            _,
            LightEntity::Directional {
                light_entity,
                cascade_index: 3,
            },
        )) = self
            .views
            .iter()
            .find(|(_, v, _)| v.retained_view_entity == id)
        else {
            return false;
        };
        if let Some(choices) = &self.choices {
            pairs.extend(choices.candidates(entity).take(MAX_LOD_PAIRS + 1));
        }
        pairs.len() <= MAX_LOD_PAIRS
            && self.bypass.as_ref().is_none_or(|b| b.view != Some(id))
            && self
                .lights
                .get(*light_entity)
                .is_ok_and(|l| l.soft_shadow_size.is_none())
            && self.phases.get(&id).is_some()
            && self
                .pending
                .get(&id)
                .is_some_and(|q| q.current_frame.is_empty())
    }
}

fn observe(
    mut timing: ResMut<Timing>,
    extracted: Res<Extracted>,
    uploads: Res<StaticMeshUploadStats>,
    inputs: DepthInputs,
    mut probe: Local<Probe>,
    mut current_pairs: Local<Vec<MeshPair>>,
) {
    let Some(frame) = timing.timeline.frame.as_mut() else {
        probe.anchor = None;
        probe.previous_stock = None;
        return;
    };
    current_pairs.clear();
    let ready = uploads.prepare_cpu.is_some()
        && extracted
            .geometry
            .as_ref()
            .is_some_and(|g| inputs.collect(g.owner.view, &mut current_pairs));
    current_pairs.sort_unstable();
    let lod_changed = *current_pairs != probe.lod_pairs;
    std::mem::swap(&mut *current_pairs, &mut probe.lod_pairs);
    let [mesh, material, image, group, removed] = extracted.publication;
    let causes = [
        mesh,
        material,
        image,
        group,
        removed,
        uploads.write_calls > 0,
        lod_changed,
    ];
    let mut observation = probe.observe(
        frame.row(),
        extracted.geometry.as_ref(),
        causes.contains(&true),
        ready,
    );
    observation.causes = causes;
    frame.c3_reuse = Some(Box::new(observation));
}

pub(crate) fn install_c3_receivers(app: &mut App, cull: bool) {
    let render = app.sub_app_mut(RenderApp);
    render
        .init_resource::<Extracted>()
        .init_resource::<FootprintSample>()
        .add_systems(
            ExtractSchedule,
            (
                extract,
                footprint::sample
                    .after(extract)
                    .after(crate::render::shadow_lod::ExtractShadowCandidates),
            ),
        );
    if cull {
        footprint::install_culling(render);
    }
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .add_systems(ExtractSchedule, publication)
        .add_systems(
            Render,
            observe
                .after(crate::render::shadow_lod::PrepareShadowLods)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

pub(super) fn write(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    let row = frame.row();
    let Some(sample) = &frame.c3_reuse else {
        return writeln!(out, "{row},unobserved,,,,,,,,,,,,,,,,");
    };
    write!(out, "{row},{},", sample.reason)?;
    if let Some(layer) = &sample.data {
        write!(
            out,
            "{},{},{},{},{},{},{}",
            layer.view.auxiliary_entity.unwrap().id().to_bits(),
            layer.view.main_entity.id().to_bits(),
            sample.epoch,
            layer.age,
            layer.stock_equal,
            layer.texel,
            layer.copy_bytes
        )?;
        for matrix in [layer.stock, layer.producer] {
            write!(out, ",")?;
            for (i, value) in matrix.to_cols_array().iter().enumerate() {
                if i > 0 {
                    write!(out, " ")?;
                }
                write!(out, "{value}")?;
            }
        }
    } else {
        write!(out, ",,{},,,,,,", sample.epoch)?;
    }
    for cause in sample.causes {
        write!(out, ",{cause}")?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_degree_mountain_pose_fits_the_actual_bevy_cascade_and_guard() {
        use bevy::{
            camera::CameraProjection,
            ecs::system::RunSystemOnce,
            light::{CascadeShadowConfigBuilder, cascade::build_directional_light_cascades},
        };
        let mut world = World::new();
        let size = 2048;
        world.insert_resource(DirectionalLightShadowMap { size });
        let camera_pose = Transform {
            translation: Vec3::new(5380., 318.3148, 3990.),
            rotation: Quat::from_xyzw(0., -0.9976423, -0.06862872, 0.).normalize(),
            ..default()
        };
        let camera_projection = PerspectiveProjection {
            aspect_ratio: 3440. / 1440.,
            far: 18000.,
            ..default()
        };
        let camera = world
            .spawn((
                Camera::default(),
                Projection::Perspective(camera_projection.clone()),
                GlobalTransform::from(camera_pose),
            ))
            .id();
        let sun_pose =
            Transform::IDENTITY.looking_to(Vec3::new(0.8171234, -0.08715574, 0.5698361), Vec3::Y);
        let mut config = CascadeShadowConfigBuilder {
            num_cascades: 4,
            minimum_distance: 0.,
            first_cascade_far_bound: 40.,
            maximum_distance: 5800.,
            ..default()
        }
        .build();
        config.bounds[3] = 5800.;
        let split = [
            config.bounds[2] * (1. - config.overlap_proportion),
            config.bounds[3],
        ];
        let sun = world
            .spawn((
                DirectionalLight {
                    shadow_maps_enabled: true,
                    ..default()
                },
                GlobalTransform::from(sun_pose),
                config,
            ))
            .id();
        world
            .run_system_once(build_directional_light_cascades)
            .unwrap();
        let cascade = &world.get::<Cascades>(sun).unwrap().cascades[&camera][3];
        let mut owner = sample(0.).owner;
        owner.view = RetainedViewEntity::new(sun.into(), Some(camera.into()), 3);
        owner.rotation = sun_pose.rotation;
        owner.split = split;
        owner.projection = camera_projection.get_clip_from_view();
        let corners = camera_projection
            .get_frustum_corners(-split[0], -split[1])
            .map(|c| camera_pose.transform_point(c.into()));
        let g = Geometry::from_cascade(owner, corners, cascade).unwrap();
        assert_eq!(cascade.texel_size, 12_444.0 / 2048.0);
        let valley = g
            .producer
            .transform_point3(Vec3::new(5380., 93.68132, 5615.));
        assert!(valley.x.abs() < 1. && valley.y.abs() < 1. && (0.0..1.).contains(&valley.z));
        // Grounded fine terrain at the valley and its first intersection along the
        // 5-degree ray. Both must survive, including the off-camera blocker.
        let slabs = footprint::Slabs::new(&g);
        let receiver = Vec3::new(5380., 94.18132, 5615.);
        let towards_sun = sun_pose.rotation * Vec3::Z;
        let hit = receiver + towards_sun * (2571.022 / towards_sun.xz().length());
        for point in [receiver, hit, receiver + 50000. * towards_sun] {
            let bounds = bevy::camera::primitives::Aabb {
                center: point.into(),
                half_extents: Vec3::splat(2.).into(),
            };
            assert!(!slabs.outside(&bounds));
        }
    }

    fn sample(z: f32) -> Geometry {
        let owner = Owner {
            view: RetainedViewEntity::new(
                Entity::PLACEHOLDER.into(),
                Some(Entity::PLACEHOLDER.into()),
                3,
            ),
            viewport: UVec2::new(3440, 1440),
            size: 2048,
            rotation: Quat::IDENTITY,
            projection: Mat4::IDENTITY,
            split: [10., 1024.],
            filter: ShadowFilteringMethod::Gaussian,
            normal_bias: 1.8,
            depth_bias: 0.02,
        };
        let position = Vec3::new(0., 0., z + 512.);
        let projection =
            Mat4::from_scale_rotation_translation(Vec3::splat(1. / 1024.), Quat::IDENTITY, Vec3::Z);
        let cascade = Cascade {
            shared_with: None,
            world_from_cascade: Mat4::from_translation(position),
            clip_from_cascade: projection,
            clip_from_world: projection * Mat4::from_translation(-position),
            texel_size: 1.,
        };
        let corners = std::array::from_fn(|i| {
            Vec3::new(
                if i & 1 == 0 { -1024. } else { 1024. },
                if i & 2 == 0 { -1024. } else { 1024. },
                z + if i & 4 == 0 { -512. } else { 512. },
            )
        });
        Geometry::from_cascade(owner, corners, &cascade).unwrap()
    }

    #[test]
    fn retained_depth_and_filter_guards_cover_both_sides_of_the_receiver_slice() {
        let anchor = sample(0.);
        assert!(anchor.covers(&sample(15.)) && anchor.covers(&sample(-15.)));
        assert!(!anchor.covers(&sample(32.)) && !anchor.covers(&sample(-32.)));
        // The raw guarded box contains this corner, but the Gaussian taps and
        // receiver bias would reach past its right edge.
        let mut border = anchor.clone();
        border.corners[0].x = 1053.;
        assert!(!anchor.covers(&border));
    }

    #[test]
    fn equal_xy_content_changes_owner_changes_and_missing_observations() {
        let mut probe = Probe::default();
        let at = sample(0.);
        let moved = sample(10.);
        assert_eq!(probe.observe(1, Some(&at), false, true).reason, "cold");
        let candidate = probe.observe(2, Some(&moved), false, true);
        assert_eq!(candidate.reason, "candidate_content_uncertified");
        let layer = candidate.data.unwrap();
        assert!(!layer.stock_equal);
        assert_eq!(layer.producer, at.producer);
        assert_eq!(layer.age, 1);
        assert_eq!(
            probe.observe(3, Some(&sample(50.)), false, true).reason,
            "receiver_guard"
        );
        let changed = probe.observe(4, Some(&moved), true, true);
        assert_eq!((changed.reason, changed.epoch), ("observed_content", 1));
        let mut changed_sun = moved.clone();
        changed_sun.owner.rotation = Quat::from_rotation_y(0.001);
        assert_eq!(
            probe.observe(5, Some(&changed_sun), false, true).reason,
            "owner_or_projection"
        );
        assert_eq!(
            probe.observe(7, Some(&changed_sun), false, true).reason,
            "row_gap"
        );
        assert_eq!(
            probe.observe(8, Some(&changed_sun), false, false).reason,
            "phase_unready"
        );
        assert_eq!(
            probe.observe(9, Some(&changed_sun), false, true).reason,
            "cold"
        );
        assert_eq!(probe.observe(10, None, false, true).reason, "outside_scope");
        assert_eq!(probe.observe(11, Some(&moved), false, true).reason, "cold");
    }
}
