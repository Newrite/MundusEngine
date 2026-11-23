//! Same-submission disjointness of rendered grass for a bounded world-space domain.
use bevy::platform::time::Instant;
use std::time::Duration;

use bevy::app::{App, Plugin};
use bevy::camera::{Camera, Camera3d};
use bevy::ecs::{prelude::*, system::SystemParam, world::WorldId};
use bevy::log::trace;
use bevy::math::{Vec2, Vec3, Vec3Swizzles};
use bevy::platform::collections::HashSet;
use bevy::{asset::Assets, image::Image, mesh::Mesh};

mod bounds;
#[cfg(test)]
mod owner_tests;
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
    fields::{self, FieldTables, OwnerRevision, OwnerSnapshot, TablesDirty},
    ground::MeshGrounds,
};

/// Enables the render-world query. No grass settings or draw phases are changed.
pub struct GrassDisjointnessPlugin {
    /// Wall time available to join main-world owner identities to the render table.
    /// An incomplete join leaves the entire submission unknown.
    pub owner_budget: Duration,
    /// Compare live components with the revisions read by the field-table producer.
    pub owner_snapshot: bool,
}

#[derive(Resource)]
struct OwnerJoin {
    budget: Duration,
    snapshot: bool,
}

/// The first failed condition on the submission's existing absence-proof path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GrassWitnessReason {
    /// One or more resources needed to inspect this render world are absent.
    MissingResources,
    /// The query bounds are non-finite or reversed.
    InvalidDomain,
    /// The render device does not support the grass pipeline.
    UnsupportedRenderer,
    /// A CPU field-table rebuild is pending.
    OwnerTableDirty,
    /// The producer omitted fields during table construction.
    DroppedFields,
    /// The producer omitted species during table construction.
    DroppedSpecies,
    /// A terrain or mask edit awaits processing.
    PendingEdits,
    /// The number of field entities differs from the number of owner slots.
    OwnerCountMismatch,
    /// The slot's main-world entity is absent.
    MissingOwner(Entity),
    /// This field's mesh-ground image is unavailable.
    PendingGround(Entity),
    /// A backing style, density mask or height image is no longer loaded.
    PendingOwnerAsset(Entity),
    /// The live ground image differs from the slot's ground image.
    ChangedGround(Entity),
    /// A component of the slot's main-world owner changed in this extraction.
    ChangedOwner {
        /// Main-world field entity.
        owner: Entity,
        /// GrassField changed.
        field: bool,
        /// GlobalTransform changed.
        transform: bool,
        /// GrassFieldOverrides changed.
        overrides: bool,
    },
    /// The joined owner table differs from the extracted table, or no join completed.
    OwnerVersionMismatch,
    /// The renderer has not uploaded the extracted table version.
    UploadVersionMismatch,
    /// Producer preparation did not finish this submission.
    UnpreparedSubmission,
    /// Generation did not finish for all views.
    GenerationIncomplete,
    /// The extracted mask has rows pending upload.
    PendingMaskPatch,
    /// The uploaded and extracted chunk counts disagree.
    ChunkCountMismatch,
    /// The wall deadline expired at the named stage and optional entity.
    Deadline(&'static str, Option<Entity>),
    /// No supported radius bound exists for this packed field row.
    UnsupportedStyle(usize),
    /// An expected view lacks an eligible complete producer.
    UnpreparedView(Entity),
    /// The view cannot bound its blade expansion in screen pixels.
    UnsupportedProjection(Entity),
    /// The padded root-packing window cannot be separated from the domain.
    PackingEnvelope {
        /// Render-world producer entity.
        view: Entity,
        /// Center of the decoded XZ root window.
        origin: Vec2,
        /// Half extent of the window in world meters.
        half: Vec2,
        /// Blade body and pixel expansion in world meters.
        pad: f32,
    },
    /// The padded authored field cannot be separated from the domain.
    OwnerEnvelope {
        /// Row in the extracted field table.
        field: usize,
        /// Field corner in world XZ coordinates.
        origin: Vec2,
        /// Field orientation in the XZ plane.
        axis: Vec2,
        /// Length along each local axis in meters.
        extent: Vec2,
        /// Maximum producer reach in meters.
        pad: f32,
    },
    /// The submission supplied no eligible camera producer.
    NoProducer,
    /// The checked domain or submission is no longer current.
    StaleSubmission,
}

/// Captured scalar identifiers only. No GPU resource is kept alive for reporting.
#[derive(Debug)]
pub struct GrassWitnessFailure {
    /// First failed proof condition.
    pub reason: GrassWitnessReason,
    /// Grass render-world submission sequence.
    pub submission: Option<u64>,
    /// Main-world table version seen during extraction.
    pub main_table: Option<u64>,
    /// Version for which the owner join completed.
    pub joined: Option<u64>,
    /// Extracted field-table version.
    pub extracted: Option<u64>,
    /// Uploaded field-table version.
    pub uploaded: Option<u64>,
    /// Grass resources prepared for this submission.
    pub prepared: bool,
    /// Blade generation ran for all participating views.
    pub all_views_generated: bool,
}

impl Plugin for GrassDisjointnessPlugin {
    fn build(&self, app: &mut App) {
        if self.owner_snapshot {
            fields::enable_owner_snapshot(app);
        }
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .insert_resource(OwnerJoin {
                    budget: self.owner_budget,
                    snapshot: self.owner_snapshot,
                })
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
    main_table: Option<u64>,
    owner_failure: Option<GrassWitnessReason>,
    inactive_cameras: HashSet<Entity>,
    no_grass_cameras: HashSet<Entity>,
    pub(super) prepared: bool,
    pub(super) all_views_generated: bool,
}

impl Submission {
    fn record_camera(&mut self, camera: &Camera, entity: Entity, no_grass: bool) {
        if !camera.is_active {
            self.inactive_cameras.insert(entity);
        }
        if no_grass {
            self.no_grass_cameras.insert(entity);
        }
    }

    fn camera_without_grass(
        &self,
        entity: Entity,
        extracted_no_grass: bool,
        has_buffers: bool,
        has_groups: bool,
    ) -> bool {
        extracted_no_grass && !has_buffers && !has_groups && self.no_grass_cameras.contains(&entity)
    }

    fn restart(&mut self, world: WorldId) -> bool {
        self.world = Some(world);
        self.owners = None;
        self.main_table = None;
        self.owner_failure = None;
        self.inactive_cameras.clear();
        self.no_grass_cameras.clear();
        self.prepared = false;
        self.all_views_generated = false;
        let Some(next) = self.sequence.checked_add(1) else {
            return false;
        };
        self.sequence = next;
        true
    }

    fn ready(
        &self,
        extracted: u64,
        uploaded: u64,
        patch_rows_pending: bool,
    ) -> Result<(), GrassWitnessReason> {
        use GrassWitnessReason as R;
        if self.owners != Some(extracted) {
            return Err(self.owner_failure.unwrap_or(R::OwnerVersionMismatch));
        }
        if extracted != uploaded {
            return Err(R::UploadVersionMismatch);
        }
        if !self.prepared {
            return Err(R::UnpreparedSubmission);
        }
        if !self.all_views_generated {
            return Err(R::GenerationIncomplete);
        }
        if patch_rows_pending {
            return Err(R::PendingMaskPatch);
        }
        Ok(())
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
    snapshot: Extract<Option<Res<OwnerSnapshot>>>,
    dirty: Extract<Res<TablesDirty>>,
    stats: Extract<Res<GrassStats>>,
    join: Res<OwnerJoin>,
    grounds: Extract<Res<MeshGrounds>>,
    assets: Extract<(
        Res<Assets<crate::GrassStyle>>,
        Res<Assets<Image>>,
        Res<Assets<Mesh>>,
    )>,
    cameras: Extract<Query<(&Camera, RenderEntity, Has<NoGrass>), With<Camera3d>>>,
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
    use GrassWitnessReason as R;
    frame.main_table = Some(tables.version);
    let rejected = if dirty.pending() {
        Some(R::OwnerTableDirty)
    } else if stats.tables.fields_dropped != 0 {
        Some(R::DroppedFields)
    } else if stats.tables.species_dropped != 0 {
        Some(R::DroppedSpecies)
    } else if stats.edits.waiting != 0 {
        Some(R::PendingEdits)
    } else if owners.iter().len() != tables.slots.len() {
        Some(R::OwnerCountMismatch)
    } else if join.snapshot && !snapshot.as_ref().is_some_and(|s| s.matches_table(&tables)) {
        Some(R::OwnerVersionMismatch)
    } else {
        None
    };
    if rejected.is_some() {
        frame.owner_failure = rejected;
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
    for (index, slot) in tables.slots.iter().enumerate() {
        if start.elapsed() >= join.budget {
            frame.owner_failure = Some(R::Deadline("owner_join", Some(slot.entity)));
            trace!(
                "grass clearance owner deadline at {:?}, budget={:?}",
                slot.entity, join.budget
            );
            return;
        }
        let Ok((field, transform, overrides)) = owners.get(slot.entity) else {
            frame.owner_failure = Some(R::MissingOwner(slot.entity));
            trace!("grass clearance missing owner {:?}", slot.entity);
            return;
        };
        let height = match &field.ground {
            GrassGround::Flat => None,
            GrassGround::Heightmap { image, .. } => Some(image.id()),
            GrassGround::Mesh { mesh, cell_size } => {
                let image = if join.snapshot {
                    assets
                        .2
                        .contains(mesh.id())
                        .then(|| {
                            grounds.current_image(slot.entity, mesh.id(), field.size, *cell_size)
                        })
                        .flatten()
                } else {
                    grounds.image(slot.entity)
                };
                let Some(image) = image else {
                    frame.owner_failure = Some(R::PendingGround(slot.entity));
                    trace!(
                        "grass clearance pending ground image owner={:?}",
                        slot.entity
                    );
                    return;
                };
                Some(image.id())
            }
        };
        if join.snapshot
            && (!assets.0.contains(field.style.id())
                || field
                    .density_map
                    .as_ref()
                    .is_some_and(|mask| !assets.1.contains(mask.id()))
                || height.is_some_and(|id| !assets.1.contains(id)))
        {
            frame.owner_failure = Some(R::PendingOwnerAsset(slot.entity));
            return;
        }
        if height != slot.height_image() {
            frame.owner_failure = Some(R::ChangedGround(slot.entity));
            trace!(
                "grass clearance owner ground changed owner={:?} current={height:?} table={:?}",
                slot.entity,
                slot.height_image()
            );
            return;
        }
        let (field_changed, transform_changed, overrides_changed) = if join.snapshot {
            let Some(revision) = snapshot.as_ref().and_then(|s| s.at(index, slot.entity)) else {
                frame.owner_failure = Some(R::OwnerVersionMismatch);
                return;
            };
            revision.changes(OwnerRevision::read(&field, &transform, overrides.as_ref()))
        } else {
            (
                field.is_changed(),
                transform.is_changed(),
                overrides.as_ref().is_some_and(|v| v.is_changed()),
            )
        };
        if field_changed || transform_changed || overrides_changed {
            frame.owner_failure = Some(R::ChangedOwner {
                owner: slot.entity,
                field: field_changed,
                transform: transform_changed,
                overrides: overrides_changed,
            });
            trace!(
                "grass clearance changed owner={:?} field={} transform={} overrides={}",
                slot.entity, field_changed, transform_changed, overrides_changed
            );
            return;
        }
    }
    for (camera, render_entity, no_grass) in &cameras {
        if start.elapsed() >= join.budget {
            frame.owner_failure = Some(R::Deadline("camera_join", Some(render_entity)));
            trace!("grass clearance deadline while joining camera activation");
            return;
        }
        frame.record_camera(camera, render_entity, no_grass);
    }
    if start.elapsed() < join.budget {
        frame.owners = Some(tables.version);
    } else {
        frame.owner_failure = Some(R::Deadline("finish_join", None));
        trace!(
            "grass clearance deadline after owner join, budget={:?}",
            join.budget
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
        self.prove(min, max, deadline).ok()
    }

    /// Check the same proof and its submission at the point of use; report the
    /// first reason when the consumer has to revoke a previously valid result.
    pub fn current_disjoint(
        &self,
        min: Vec3,
        max: Vec3,
        deadline: Instant,
    ) -> Result<(), GrassWitnessReason> {
        self.prove(min, max, deadline).and_then(|proof| {
            self.is_current(&proof, min, max)
                .then_some(())
                .ok_or(GrassWitnessReason::StaleSubmission)
        })
    }

    /// Describe a failed check from this same immutable system parameter.
    pub fn failure(&self, reason: GrassWitnessReason) -> GrassWitnessFailure {
        let frame = self.frame.as_deref();
        GrassWitnessFailure {
            reason,
            submission: frame.map(|f| f.sequence),
            main_table: frame.and_then(|f| f.main_table),
            joined: frame.and_then(|f| f.owners),
            extracted: self.extracted.as_ref().map(|g| g.tables.version),
            uploaded: self.shared.as_ref().map(|g| g.uploaded_version),
            prepared: frame.is_some_and(|f| f.prepared),
            all_views_generated: frame.is_some_and(|f| f.all_views_generated),
        }
    }

    fn prove(
        &self,
        min: Vec3,
        max: Vec3,
        deadline: Instant,
    ) -> Result<GrassAbsence, GrassWitnessReason> {
        use GrassWitnessReason as R;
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
            return Err(R::MissingResources);
        };
        let ready = if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            Err(R::InvalidDomain)
        } else if !support.is_supported() {
            Err(R::UnsupportedRenderer)
        } else {
            frame
                .ready(
                    grass.tables.version,
                    shared.uploaded_version,
                    !grass.mask_patches.is_empty(),
                )
                .and_then(|()| {
                    if shared.chunk_count as usize != grass.tables.chunks.len() {
                        Err(R::ChunkCountMismatch)
                    } else {
                        within_deadline(deadline, "start_scan", None)
                    }
                })
        };
        if let Err(reason) = ready {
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
            return Err(reason);
        }

        let mut body = 0_f32;
        for (index, field) in grass.tables.fields.iter().enumerate() {
            if let Err(reason) = within_deadline(deadline, "style_scan", None) {
                trace!("grass clearance deadline in field scan");
                return Err(reason);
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
                return Err(R::UnsupportedStyle(index));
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
            // Preparation and queueing exclude NoGrass. A surviving buffer or
            // bind group still needs inspection, even if the camera just opted out.
            if frame.camera_without_grass(entity, disabled, buffers.is_some(), groups.is_some()) {
                continue;
            }
            let (Some(buffers), Some(groups), Some(view)) = (buffers, groups, view) else {
                return Err(R::UnpreparedView(entity));
            };
            if disabled
                || !camera
                || !has_view_uniform
                || groups.draw.is_none()
                || buffers.uniform.buffer().is_none()
            {
                trace!(
                    "grass clearance unprepared view {entity:?} draw_group={} grass_uniform={} expired={}",
                    groups.draw.is_some(),
                    buffers.uniform.buffer().is_some(),
                    Instant::now() >= deadline
                );
                return Err(R::UnpreparedView(entity));
            }
            within_deadline(deadline, "view_scan", Some(entity))?;
            let data = buffers.uniform.get();
            let Some(pixel_width) = color_width(data, view, jitter) else {
                trace!(
                    "grass clearance invalid pixel bounds view={entity:?} packing={:?} height={} min_px={} projection_x={}",
                    data.instance_origin,
                    data.limits.w,
                    data.min_width_px,
                    view.clip_from_view.x_axis.x
                );
                return Err(R::UnsupportedProjection(entity));
            };
            // Use the sum instead of max so one pad covers blade thickness and
            // pixel enlargement simultaneously in the color, prepass and shadow.
            let pad = body + pixel_width;
            reach = reach.max(pad);
            let origin = data.instance_origin.truncate().xz();
            let half = Vec2::splat(data.instance_origin.w);
            // Every u16 root decoded by this producer lies in its own window,
            // including root clamping, quantization and indirect bucket spill.
            if let Err(reason) = disjoint_packing(min.xz(), max.xz(), origin, half, pad, entity) {
                trace!(
                    "grass clearance packing overlap view={entity:?} packing={:?} radius={} distance_offset={} pad={pad} pixel_width={pixel_width} body={body} domain={min:?}..{max:?}",
                    data.instance_origin, data.radius, data.distance_offset
                );
                return Err(reason);
            }
            any_view = true;
        }
        // Require separation from authored owners as well, even if a view's
        // radius, layer, mask, generation capacity or frustum excludes them.
        for (index, field) in grass.tables.fields.iter().enumerate() {
            if let Err(reason) = within_deadline(deadline, "field_scan", None) {
                trace!("grass clearance deadline in field scan");
                return Err(reason);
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
                return Err(R::OwnerEnvelope {
                    field: index,
                    origin: field.min_corner.truncate().xz(),
                    axis: field.axis.truncate().truncate(),
                    extent: field.extent.truncate().truncate(),
                    pad: reach,
                });
            }
        }
        trace!(
            "grass clearance final any_view={any_view} expired={}",
            Instant::now() >= deadline
        );
        if !any_view {
            return Err(R::NoProducer);
        }
        within_deadline(deadline, "finish_scan", None)?;
        Ok(GrassAbsence {
            world: frame.world.ok_or(R::StaleSubmission)?,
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

fn within_deadline(
    deadline: Instant,
    stage: &'static str,
    entity: Option<Entity>,
) -> Result<(), GrassWitnessReason> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(GrassWitnessReason::Deadline(stage, entity))
    }
}

fn disjoint_packing(
    min: Vec2,
    max: Vec2,
    origin: Vec2,
    half: Vec2,
    pad: f32,
    view: Entity,
) -> Result<(), GrassWitnessReason> {
    if apart(min, max, origin - half, origin + half, pad) {
        Ok(())
    } else {
        Err(GrassWitnessReason::PackingEnvelope {
            view,
            origin,
            half,
            pad,
        })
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
    fn deadline_and_overlapping_packing_window_have_distinct_first_causes() {
        let view = World::new().spawn_empty().id();
        let check = |deadline, origin| {
            within_deadline(deadline, "view_scan", Some(view))?;
            disjoint_packing(Vec2::ZERO, Vec2::ONE, origin, Vec2::ONE, 0.1, view)
        };
        let overlap = Vec2::ONE;
        assert_eq!(
            check(Instant::now(), overlap),
            Err(GrassWitnessReason::Deadline("view_scan", Some(view)))
        );
        let live = Instant::now() + Duration::from_secs(60);
        assert!(
            matches!(check(live, overlap), Err(GrassWitnessReason::PackingEnvelope { view: v, .. }) if v == view)
        );
        assert!(check(live, Vec2::splat(10.)).is_ok());
    }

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
        frame.record_camera(world.get::<Camera>(eye).unwrap(), eye, false);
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
        frame.record_camera(world.get::<Camera>(eye).unwrap(), eye, false);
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
    fn disabled_camera_requires_current_opt_out_and_no_grass_producer_state() {
        let mut world = World::new();
        let mirror = world.spawn((Camera3d::default(), NoGrass)).id();
        let eye = world.spawn(Camera3d::default()).id();
        let mut frame = Submission::default();
        assert!(frame.restart(world.id()));
        frame.record_camera(
            world.get::<Camera>(mirror).unwrap(),
            mirror,
            world.get::<NoGrass>(mirror).is_some(),
        );
        frame.record_camera(world.get::<Camera>(eye).unwrap(), eye, false);
        assert!(world.get::<Camera>(mirror).unwrap().is_active);
        assert!(frame.camera_without_grass(mirror, true, false, false));
        assert!(!frame.camera_without_grass(mirror, false, false, false));
        assert!(!frame.camera_without_grass(mirror, true, true, false));
        assert!(!frame.camera_without_grass(mirror, true, false, true));
        assert!(!frame.camera_without_grass(mirror, true, true, true));
        assert!(!frame.camera_without_grass(eye, true, false, false));

        assert!(frame.restart(world.id()));
        // A stale render marker alone cannot stand in for the current receipt.
        assert!(!frame.camera_without_grass(mirror, true, false, false));
        world.entity_mut(mirror).remove::<NoGrass>();
        frame.record_camera(
            world.get::<Camera>(mirror).unwrap(),
            mirror,
            world.get::<NoGrass>(mirror).is_some(),
        );
        assert!(!frame.camera_without_grass(mirror, true, false, false));
    }

    #[test]
    fn map_edits_table_swaps_and_stale_indirect_work_stay_unknown() {
        let world = WorldId::new().unwrap();
        let mut state = Submission::default();
        assert!(state.restart(world));
        // A pending mesh bake or a mismatched/deferred owner leaves owners empty.
        state.prepared = true;
        state.all_views_generated = true;
        state.owner_failure = Some(GrassWitnessReason::OwnerTableDirty);
        assert_eq!(
            state.ready(71, 71, false),
            Err(GrassWitnessReason::OwnerTableDirty)
        );
        // A dirty join returns from begin. A successful join can only belong
        // to the next extraction, which resets the recorded owner failure.
        assert!(state.restart(world));
        state.prepared = true;
        state.all_views_generated = true;
        state.owners = Some(71);
        assert_eq!(
            state.ready(72, 71, false),
            Err(GrassWitnessReason::OwnerVersionMismatch)
        );
        assert_eq!(
            state.ready(71, 70, false),
            Err(GrassWitnessReason::UploadVersionMismatch)
        );
        assert_eq!(
            state.ready(71, 71, true),
            Err(GrassWitnessReason::PendingMaskPatch)
        );
        assert!(state.ready(71, 71, false).is_ok());
        let proof = GrassAbsence {
            world,
            submission: state.sequence,
            min: Vec3::ZERO,
            max: Vec3::ONE,
        };
        assert!(state.current(&proof, Vec3::ZERO, Vec3::ONE));
        assert!(!state.current(&proof, Vec3::ONE, Vec3::ONE));
        assert!(state.restart(world));
        assert_eq!(state.owner_failure, None);
        assert_eq!(
            state.ready(71, 71, false),
            Err(GrassWitnessReason::OwnerVersionMismatch)
        );
        state.owners = Some(71);
        assert!(!state.current(&proof, Vec3::ZERO, Vec3::ONE));
        state.prepared = true;
        assert_eq!(
            state.ready(71, 71, false),
            Err(GrassWitnessReason::GenerationIncomplete)
        );
        state.all_views_generated = true;
        assert!(state.ready(71, 71, false).is_ok());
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
