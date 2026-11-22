//! Same-submission disjointness of rendered grass for a bounded world-space domain.
use bevy::platform::time::Instant;
use std::time::Duration;

use bevy::app::{App, Plugin};
use bevy::camera::{Camera, Camera3d};
use bevy::ecs::{prelude::*, system::SystemParam, world::WorldId};
use bevy::log::trace;
use bevy::math::{Vec2, Vec3, Vec3Swizzles};
use bevy::platform::collections::HashSet;

mod bounds;
use bevy::render::{
    Extract, ExtractSchedule, RenderApp,
    camera::{ExtractedCamera, TemporalJitter},
    sync_world::RenderEntity,
    view::{ExtractedView, ViewUniformOffset},
};
use bounds::{apart, body_radius, owner_apart, pixel_width};

use super::{
    platform::GrassSupport,
    resources::{ExtractedGrass, GrassShared},
    view::{GrassViewBindGroups, GrassViewBuffers, ViewUniformData},
};
use crate::{
    GrassField, GrassFieldOverrides, GrassGround, GrassStats, NoGrass,
    fields::{FieldTables, TablesDirty},
    ground::MeshGrounds,
};

/// Enables the render-world query. No grass settings or draw phases are changed.
pub struct GrassDisjointnessPlugin {
    /// Wall time available to join main-world owner identities to the render table.
    /// An incomplete join leaves the entire submission unknown.
    pub owner_budget: Duration,
}

#[derive(Resource)]
struct OwnerBudget(Duration);

impl Plugin for GrassDisjointnessPlugin {
    fn build(&self, app: &mut App) {
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .insert_resource(OwnerBudget(self.owner_budget))
                .init_resource::<Submission>()
                .add_systems(ExtractSchedule, begin);
        }
    }
}

/// Order render-graph witnesses after grass generation and before their consumer draw.
#[derive(SystemSet, Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct GrassGeneration;

#[derive(Resource, Default)]
pub(super) struct Submission {
    world: Option<WorldId>,
    sequence: u64,
    owners: Option<u64>,
    inactive_cameras: HashSet<Entity>,
    pub(super) prepared: bool,
    pub(super) all_views_generated: bool,
}

impl Submission {
    fn record_camera(&mut self, camera: &Camera, entity: Entity) {
        if !camera.is_active {
            self.inactive_cameras.insert(entity);
        }
    }

    fn restart(&mut self, world: WorldId) -> bool {
        self.world = Some(world);
        self.owners = None;
        self.inactive_cameras.clear();
        self.prepared = false;
        self.all_views_generated = false;
        let Some(next) = self.sequence.checked_add(1) else {
            return false;
        };
        self.sequence = next;
        true
    }

    fn ready(&self, extracted: u64, uploaded: u64, patch_rows_pending: bool) -> bool {
        self.owners == Some(extracted)
            && extracted == uploaded
            && self.prepared
            && self.all_views_generated
            && !patch_rows_pending
    }

    fn current(&self, proof: &GrassAbsence, min: Vec3, max: Vec3) -> bool {
        self.world == Some(proof.world)
            && self.sequence == proof.submission
            && self.prepared
            && self.all_views_generated
            && self.owners.is_some()
            && proof.min == min
            && proof.max == max
    }
}

fn begin(
    world: WorldId,
    mut frame: ResMut<Submission>,
    tables: Extract<Res<FieldTables>>,
    dirty: Extract<Res<TablesDirty>>,
    stats: Extract<Res<GrassStats>>,
    budget: Res<OwnerBudget>,
    grounds: Extract<Res<MeshGrounds>>,
    cameras: Extract<Query<(&Camera, RenderEntity), With<Camera3d>>>,
    owners: Extract<
        Query<(
            Ref<GrassField>,
            Ref<bevy::transform::components::GlobalTransform>,
            Option<Ref<GrassFieldOverrides>>,
        )>,
    >,
) {
    if !frame.restart(world) {
        return;
    }
    let start = Instant::now();
    if dirty.pending()
        || stats.tables.fields_dropped != 0
        || stats.tables.species_dropped != 0
        || stats.edits.waiting != 0
        || owners.iter().len() != tables.slots.len()
    {
        trace!(
            "grass clearance owner-table dirty={} fields_dropped={} species_dropped={} edits_pending={} owners={} slots={} table={}",
            dirty.pending(),
            stats.tables.fields_dropped,
            stats.tables.species_dropped,
            stats.edits.waiting,
            owners.iter().len(),
            tables.slots.len(),
            tables.version
        );
        return;
    }
    for slot in tables.slots.iter() {
        if start.elapsed() >= budget.0 {
            trace!(
                "grass clearance owner deadline at {:?}, budget={:?}",
                slot.entity, budget.0
            );
            return;
        }
        let Ok((field, transform, overrides)) = owners.get(slot.entity) else {
            trace!("grass clearance missing owner {:?}", slot.entity);
            return;
        };
        let height = match &field.ground {
            GrassGround::Flat => None,
            GrassGround::Heightmap { image, .. } => Some(image.id()),
            GrassGround::Mesh { .. } => {
                let Some(image) = grounds.image(slot.entity) else {
                    trace!(
                        "grass clearance pending ground image owner={:?}",
                        slot.entity
                    );
                    return;
                };
                Some(image.id())
            }
        };
        if height != slot.height_image() {
            trace!(
                "grass clearance owner ground changed owner={:?} current={height:?} table={:?}",
                slot.entity,
                slot.height_image()
            );
            return;
        }
        if field.is_changed()
            || transform.is_changed()
            || overrides.as_ref().is_some_and(|v| v.is_changed())
        {
            trace!(
                "grass clearance changed owner={:?} field={} transform={} overrides={}",
                slot.entity,
                field.is_changed(),
                transform.is_changed(),
                overrides.is_some_and(|v| v.is_changed())
            );
            return;
        }
    }
    for (camera, render_entity) in &cameras {
        if start.elapsed() >= budget.0 {
            trace!("grass clearance deadline while joining camera activation");
            return;
        }
        frame.record_camera(camera, render_entity);
    }
    if start.elapsed() < budget.0 {
        frame.owners = Some(tables.version);
    } else {
        trace!(
            "grass clearance deadline after owner join, budget={:?}",
            budget.0
        );
    }
}

/// Local absence for this exact domain and submission in its originating render world.
#[derive(Debug)]
pub struct GrassAbsence {
    world: WorldId,
    submission: u64,
    min: Vec3,
    max: Vec3,
}

/// The scope is local blade geometry represented in this render submission.
/// The caller supplies an acknowledged world-space terrain cut and its padded
/// dependencies, and rechecks before every trace, publication and use.
/// A missing receipt means unknown. At use, validate both the receipt and terrain owner.
#[derive(SystemParam)]
pub struct GrassDisjointness<'w, 's> {
    frame: Option<Res<'w, Submission>>,
    support: Option<Res<'w, GrassSupport>>,
    extracted: Option<Res<'w, ExtractedGrass>>,
    shared: Option<Res<'w, GrassShared>>,
    views: Query<'w, 's, BladeView, Or<(With<Camera3d>, With<GrassViewBuffers>)>>,
}

type BladeView = (
    Entity,
    Option<&'static GrassViewBuffers>,
    Option<&'static GrassViewBindGroups>,
    Option<&'static ExtractedView>,
    Has<ViewUniformOffset>,
    Has<Camera3d>,
    Has<ExtractedCamera>,
    Has<TemporalJitter>,
    Has<NoGrass>,
);

/// Camera3d's generic extractor also retains it for an inactive camera.
/// camera_driver requires ExtractedCamera, the grass queue requires ExtractedView,
/// and run_generate requires GrassViewBuffers and GrassViewBindGroups. Any
/// remaining part of those render producers keeps this shell uncertified.
fn dormant_shell(
    main_inactive: bool,
    render_camera: bool,
    view: bool,
    uniform: bool,
    buffers: bool,
    groups: bool,
) -> bool {
    main_inactive && !(render_camera || view || uniform || buffers || groups)
}

impl GrassDisjointness<'_, '_> {
    /// Includes all field owners and camera producers, regardless of visibility,
    /// render layers, shadows, portal, perspective/orthographic or mask density.
    /// Cancels the scan at the caller's wall deadline without allocating.
    pub fn certified_disjoint(
        &self,
        min: Vec3,
        max: Vec3,
        deadline: Instant,
    ) -> Option<GrassAbsence> {
        let (Some(frame), Some(support), Some(grass), Some(shared)) =
            (&self.frame, &self.support, &self.extracted, &self.shared)
        else {
            trace!(
                "grass clearance missing resource frame={} support={} extracted={} shared={}",
                self.frame.is_some(),
                self.support.is_some(),
                self.extracted.is_some(),
                self.shared.is_some()
            );
            return None;
        };
        if !min.is_finite()
            || !max.is_finite()
            || !min.cmple(max).all()
            || !support.is_supported()
            || !frame.ready(
                grass.tables.version,
                shared.uploaded_version,
                !grass.mask_patches.is_empty(),
            )
            || shared.chunk_count as usize != grass.tables.chunks.len()
            || Instant::now() >= deadline
        {
            trace!(
                "grass clearance submission={} domain={min:?}..{max:?} support={} owners={:?} extracted={} uploaded={} chunks={}/{} prepared={} all_views_generated={} patch_rows_pending={} expired={}",
                frame.sequence,
                support.is_supported(),
                frame.owners,
                grass.tables.version,
                shared.uploaded_version,
                shared.chunk_count,
                grass.tables.chunks.len(),
                frame.prepared,
                frame.all_views_generated,
                !grass.mask_patches.is_empty(),
                Instant::now() >= deadline
            );
            return None;
        }

        let mut body = 0_f32;
        for field in grass.tables.fields.iter() {
            if Instant::now() >= deadline {
                trace!("grass clearance deadline in field scan");
                return None;
            }
            let Some(radius) = body_radius(
                field.shape,
                field.form,
                field.motion,
                grass.wind.strength,
                grass.wind.flutter,
            ) else {
                trace!(
                    "grass clearance unsupported blade shape={:?} form={:?} motion={:?} wind_strength={} flutter={}",
                    field.shape, field.form, field.motion, grass.wind.strength, grass.wind.flutter
                );
                return None;
            };
            body = body.max(radius);
        }

        let mut any_view = false;
        let mut reach = body;
        for (
            entity,
            buffers,
            groups,
            view,
            has_view_uniform,
            camera,
            render_camera,
            jitter,
            disabled,
        ) in &self.views
        {
            if dormant_shell(
                frame.inactive_cameras.contains(&entity),
                render_camera,
                view.is_some(),
                has_view_uniform,
                buffers.is_some(),
                groups.is_some(),
            ) {
                trace!(
                    "grass clearance dormant render shell entity={entity:?}, inactive in current main extraction and no producer state"
                );
                continue;
            }
            trace!(
                "grass clearance view render_entity={entity:?} retained={:?} camera3d={camera} disabled={disabled} buffers={} groups={} view_uniform={has_view_uniform} jitter={jitter} viewport={:?}",
                view.map(|v| v.retained_view_entity),
                buffers.is_some(),
                groups.is_some(),
                view.map(|v| v.viewport)
            );
            let (Some(buffers), Some(groups), Some(view)) = (buffers, groups, view) else {
                return None;
            };
            if disabled
                || !camera
                || !has_view_uniform
                || groups.draw.is_none()
                || buffers.uniform.buffer().is_none()
                || Instant::now() >= deadline
            {
                trace!(
                    "grass clearance unprepared view {entity:?} draw_group={} grass_uniform={} expired={}",
                    groups.draw.is_some(),
                    buffers.uniform.buffer().is_some(),
                    Instant::now() >= deadline
                );
                return None;
            }
            let data = buffers.uniform.get();
            let Some(pixel_width) = color_width(data, view, jitter) else {
                trace!(
                    "grass clearance invalid pixel bounds view={entity:?} packing={:?} height={} min_px={} projection_x={}",
                    data.instance_origin,
                    data.limits.w,
                    data.min_width_px,
                    view.clip_from_view.x_axis.x
                );
                return None;
            };
            // Use the sum instead of max so one pad covers blade thickness and
            // pixel enlargement simultaneously in the color, prepass and shadow.
            let pad = body + pixel_width;
            reach = reach.max(pad);
            let origin = data.instance_origin.truncate().xz();
            let half = Vec2::splat(data.instance_origin.w);
            // Every u16 root decoded by this producer lies in its own window,
            // including root clamping, quantization and indirect bucket spill.
            if !apart(min.xz(), max.xz(), origin - half, origin + half, pad) {
                trace!(
                    "grass clearance packing overlap view={entity:?} packing={:?} radius={} distance_offset={} pad={pad} pixel_width={pixel_width} body={body} domain={min:?}..{max:?}",
                    data.instance_origin, data.radius, data.distance_offset
                );
                return None;
            }
            any_view = true;
        }
        // Require separation from authored owners as well, even if a view's
        // radius, layer, mask, generation capacity or frustum excludes them.
        for field in grass.tables.fields.iter() {
            if Instant::now() >= deadline {
                trace!("grass clearance deadline in field scan");
                return None;
            }
            if !owner_apart(
                min.xz(),
                max.xz(),
                field.min_corner.truncate().xz(),
                field.axis.truncate().truncate(),
                field.extent.truncate().truncate(),
                reach,
            ) {
                trace!(
                    "grass clearance owner overlaps or unsupported min={:?} axis={:?} extent={:?} reach={reach} domain={min:?}..{max:?}",
                    field.min_corner, field.axis, field.extent
                );
                return None;
            }
        }
        trace!(
            "grass clearance final any_view={any_view} expired={}",
            Instant::now() >= deadline
        );
        (any_view && Instant::now() < deadline).then_some(GrassAbsence {
            world: frame.world?,
            submission: frame.sequence,
            min,
            max,
        })
    }
    /// Check a receipt again in the same render world immediately before use.
    /// For another submission, re-run the bounded query against its live inputs.
    pub fn is_current(&self, proof: &GrassAbsence, min: Vec3, max: Vec3) -> bool {
        self.frame
            .as_ref()
            .is_some_and(|s| s.current(proof, min, max))
    }
}

fn color_width(data: &ViewUniformData, view: &ExtractedView, jitter: bool) -> Option<f32> {
    let proj = view.clip_from_view;
    if !proj.is_finite() {
        return None;
    }
    // Same fourth row and x projection scale as prepare_view_uniforms.
    // Temporal jitter changes just z_axis.x/y, never the fourth row or x_axis.x.
    let projected = proj * view.world_from_view.to_matrix().inverse();
    let clip = if jitter {
        projected
    } else {
        view.clip_from_world.unwrap_or(projected)
    };
    pixel_width(
        data.instance_origin,
        data.limits.w,
        data.min_width_px,
        proj.x_axis.x,
        view.viewport.z,
        clip.row(3),
    )
}
#[cfg(test)]
mod submission_tests {
    use super::*;

    #[test]
    fn inactive_camera_shell_expires_on_activation_and_never_hides_a_partial_producer() {
        let mut world = World::new();
        let eye = world
            .spawn((
                Camera3d::default(),
                Camera {
                    is_active: false,
                    ..Default::default()
                },
            ))
            .id();
        let mut frame = Submission::default();
        assert!(frame.restart(world.id()));
        frame.record_camera(world.get::<Camera>(eye).unwrap(), eye);
        let inactive = frame.inactive_cameras.contains(&eye);
        assert!(dormant_shell(inactive, false, false, false, false, false));
        for i in 0..5 {
            let mut parts = [false; 5];
            parts[i] = true;
            let [camera, view, uniform, buffers, groups] = parts;
            assert!(!dormant_shell(
                inactive, camera, view, uniform, buffers, groups
            ));
        }
        assert!(frame.restart(world.id()));
        world.get_mut::<Camera>(eye).unwrap().is_active = true;
        frame.record_camera(world.get::<Camera>(eye).unwrap(), eye);
        // Even the first extraction of a reactivated view with no prepared
        // bindings must hold the proof.
        assert!(!dormant_shell(
            frame.inactive_cameras.contains(&eye),
            false,
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn map_edits_table_swaps_and_stale_indirect_work_stay_unknown() {
        let world = WorldId::new().unwrap();
        let mut state = Submission::default();
        assert!(state.restart(world));
        // A pending mesh bake or a mismatched/deferred owner leaves owners empty.
        state.prepared = true;
        state.all_views_generated = true;
        assert!(!state.ready(71, 71, false));
        state.owners = Some(71);
        assert!(!state.ready(72, 71, false));
        assert!(!state.ready(71, 70, false));
        assert!(!state.ready(71, 71, true));
        assert!(state.ready(71, 71, false));
        let proof = GrassAbsence {
            world,
            submission: state.sequence,
            min: Vec3::ZERO,
            max: Vec3::ONE,
        };
        assert!(state.current(&proof, Vec3::ZERO, Vec3::ONE));
        assert!(!state.current(&proof, Vec3::ONE, Vec3::ONE));
        assert!(state.restart(world));
        state.owners = Some(71);
        assert!(!state.current(&proof, Vec3::ZERO, Vec3::ONE));
        state.prepared = true;
        assert!(!state.ready(71, 71, false));
        state.all_views_generated = true;
        assert!(state.ready(71, 71, false));
        assert!(!state.current(&proof, Vec3::ZERO, Vec3::ONE));
        let other = GrassAbsence {
            world: WorldId::new().unwrap(),
            submission: state.sequence,
            min: Vec3::ZERO,
            max: Vec3::ONE,
        };
        assert!(!state.current(&other, Vec3::ZERO, Vec3::ONE));
    }
}
