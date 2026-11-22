//! Same-submission disjointness of rendered grass for a bounded world-space domain.
use bevy::platform::time::Instant;
use std::time::Duration;

use bevy::app::{App, Plugin};
use bevy::camera::Camera3d;
use bevy::ecs::{prelude::*, system::SystemParam, world::WorldId};
use bevy::math::{Vec2, Vec3, Vec3Swizzles};

mod bounds;
use bevy::render::{
    Extract, ExtractSchedule, RenderApp,
    camera::TemporalJitter,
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
    pub(super) prepared: bool,
    pub(super) all_views_generated: bool,
}

impl Submission {
    fn restart(&mut self, world: WorldId) -> bool {
        self.world = Some(world);
        self.owners = None;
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
        return;
    }
    for slot in tables.slots.iter() {
        if start.elapsed() >= budget.0 {
            return;
        }
        let Ok((field, transform, overrides)) = owners.get(slot.entity) else {
            return;
        };
        let height = match &field.ground {
            GrassGround::Flat => None,
            GrassGround::Heightmap { image, .. } => Some(image.id()),
            GrassGround::Mesh { .. } => {
                let Some(image) = grounds.image(slot.entity) else {
                    return;
                };
                Some(image.id())
            }
        };
        if height != slot.height_image() {
            return;
        }
        if field.is_changed() || transform.is_changed() || overrides.is_some_and(|v| v.is_changed())
        {
            return;
        }
    }
    if start.elapsed() < budget.0 {
        frame.owners = Some(tables.version);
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
    Option<&'static GrassViewBuffers>,
    Option<&'static GrassViewBindGroups>,
    Option<&'static ExtractedView>,
    Has<ViewUniformOffset>,
    Has<Camera3d>,
    Has<TemporalJitter>,
    Has<NoGrass>,
);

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
            return None;
        }

        let mut body = 0_f32;
        for field in grass.tables.fields.iter() {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(radius) = body_radius(
                field.shape,
                field.form,
                field.motion,
                grass.wind.strength,
                grass.wind.flutter,
            ) else {
                return None;
            };
            body = body.max(radius);
        }

        let mut any_view = false;
        let mut reach = body;
        for (buffers, groups, view, has_view_uniform, camera, jitter, disabled) in &self.views {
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
                return None;
            }
            let data = buffers.uniform.get();
            let Some(pixel_width) = color_width(data, view, jitter) else {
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
                return None;
            }
            any_view = true;
        }
        // Require separation from authored owners as well, even if a view's
        // radius, layer, mask, generation capacity or frustum excludes them.
        for field in grass.tables.fields.iter() {
            if Instant::now() >= deadline {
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
                return None;
            }
        }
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
