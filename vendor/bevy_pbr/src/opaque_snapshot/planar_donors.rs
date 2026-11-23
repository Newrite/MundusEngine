//! Receiver proof for this frame's ordinary forward and deferred planar export.
use super::{PlanarWaterCapture, planar_surface::PreparedSurfaces};
use crate::{
    DrawMaterial, DrawPrepass, MeshInputUniform, MeshMaterial3d, MeshUniform, PlanarDepthRetention,
    RenderMaterialInstances, RenderMeshInstances, SpecializedMaterialPipelineCache,
    SpecializedPrepassMaterialPipelineCache, StandardMaterial, StaticMeshInstances,
    get_mesh_instance_world_from_local,
};
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_camera::{
    Camera,
    primitives::Aabb,
    visibility::{NoAutoAabb, NoCpuCulling, NoFrustumCulling, VisibleEntities},
};
use bevy_core_pipeline::{
    core_3d::{AlphaMask3d, Opaque3d, ProvisionalOpaqueDraws},
    deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
};
use bevy_ecs::{
    entity::{ContainsEntity, EntityHashMap},
    prelude::*,
    system::SystemParam,
};
use bevy_math::Mat4;
use bevy_mesh::{Mesh, Mesh3d, morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy_platform::time::Instant;
use bevy_render::{
    Extract, RenderApp,
    batching::gpu_preprocessing::BatchedInstanceBuffers,
    extract_component::ExtractComponent,
    render_phase::{
        BinnedPhaseItem, BinnedRenderPhase, DrawFunctionId, DrawFunctions, InputUniformIndex,
        ViewBinnedRenderPhases,
    },
    render_resource::CachedRenderPipelineId,
    sync_world::{MainEntity, MainEntityHashSet, RenderEntity},
    view::{ExtractedView, RetainedViewEntity},
};
use bevy_transform::components::GlobalTransform;
use core::{any::TypeId, time::Duration};

/// Time available per mirror to prove that queued stock surface donors cannot
/// sample particular cascades. Incomplete proofs keep the independent shadow path.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarDonorBudget {
    pub max_cpu_us: u32,
    /// Include material-owned bounds of sealed, forward displaced surfaces.
    pub sealed_surfaces: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Coverage {
    Empty,
    Depth { near: f32, far: f32 },
    Unknown,
}

impl Coverage {
    fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (range, Self::Empty) | (Self::Empty, range) => range,
            (Self::Depth { near: a, far: b }, Self::Depth { near: c, far: d }) => Self::Depth {
                near: a.min(c),
                far: b.max(d),
            },
        }
    }
    pub(super) fn clip(self, near: f32, far: f32) -> Option<(f32, f32)> {
        match self {
            Self::Empty => None,
            Self::Unknown => Some((near, far)),
            Self::Depth { near: a, far: b } => {
                let bounds = (near.max(a), far.min(b));
                (bounds.0 <= bounds.1).then_some(bounds)
            }
        }
    }
}

#[derive(Resource, Default)]
pub(super) struct Donors {
    owner: Option<(Entity, u64, Mat4, Mat4)>,
    remaining: Duration,
    ranges: EntityHashMap<Donor>,
    sealed_candidates: EntityHashMap<SurfaceCandidate>,
    census_ranges: EntityHashMap<CensusRange>,
    census_elapsed: Duration,
}

#[derive(Clone, Copy)]
struct Donor {
    render_entity: Option<Entity>,
    mesh: UntypedAssetId,
    material: UntypedAssetId,
    coverage: Coverage,
}

struct CensusRange {
    mesh: UntypedAssetId,
    coverage: Coverage,
}

struct SurfaceCandidate {
    mesh: AssetId<Mesh>,
    model: Mat4,
}

/// Previous membership only prioritizes extraction. Every bound is recomputed,
/// and every mesh in the current queue must independently match.
#[derive(Resource, Default)]
pub(super) struct DonorRequests {
    owner: Option<(Entity, u64)>,
    entities: Vec<Entity>,
}

// Transform the eight corner depths of an oriented AABB via its center and
// support radius. The margin covers f32 world/view cancellation at distant origins.
fn depth_range(projection: Mat4, view_from_world: Mat4, model: Mat4, bounds: &Aabb) -> Coverage {
    if !projection.is_finite()
        || !view_from_world.is_finite()
        || !model.is_finite()
        || !bounds.center.is_finite()
        || !bounds.half_extents.is_finite()
        || bounds.half_extents.min_element() < 0.
    {
        return Coverage::Unknown;
    }
    let model_to_view = view_from_world.as_dmat4() * model.as_dmat4();
    let row = -model_to_view.row(2);
    let center = row.dot(bounds.center.as_dvec3().extend(1.));
    let radius = row.truncate().abs().dot(bounds.half_extents.as_dvec3());
    let world_scale = view_from_world.w_axis.truncate().abs().max_element() as f64
        + model.w_axis.truncate().abs().max_element() as f64;
    let guard = 64. * f32::EPSILON as f64 * (1. + world_scale + center.abs() + radius);
    // Reject only if all eight corners lie strictly beyond one raster halfspace.
    // In particular include the producer's actual oblique near plane.
    let p = projection.as_dmat4();
    let c = p * model_to_view;
    for (plane, normal) in [
        (c.row(3) + c.row(0), p.row(3) + p.row(0)),
        (c.row(3) - c.row(0), p.row(3) - p.row(0)),
        (c.row(3) + c.row(1), p.row(3) + p.row(1)),
        (c.row(3) - c.row(1), p.row(3) - p.row(1)),
        (c.row(3) - c.row(2), p.row(3) - p.row(2)),
        (c.row(2), p.row(2)),
    ] {
        let support = plane.dot(bounds.center.as_dvec3().extend(1.))
            + plane.truncate().abs().dot(bounds.half_extents.as_dvec3());
        let epsilon = guard * (1. + normal.truncate().abs().element_sum())
            + 64.
                * f32::EPSILON as f64
                * (1.
                    + plane.abs().dot(
                        (bounds.center.abs() + bounds.half_extents)
                            .as_dvec3()
                            .extend(1.),
                    ));
        if support < -epsilon {
            return Coverage::Empty;
        }
    }
    let near = (center - radius - guard) as f32;
    let far = (center + radius + guard) as f32;
    if near.is_finite() && far.is_finite() {
        Coverage::Depth { near, far }
    } else {
        Coverage::Unknown
    }
}

pub(super) fn extract(
    mut out: ResMut<Donors>,
    requests: Res<DonorRequests>,
    cameras: Extract<
        Query<(
            Entity,
            &Camera,
            &GlobalTransform,
            &VisibleEntities,
            &PlanarWaterCapture,
            &PlanarDonorBudget,
            Option<&PlanarDepthRetention>,
        )>,
    >,
    authored_bounds: Extract<
        Query<
            (&Aabb, &GlobalTransform, &Mesh3d),
            (
                With<NoAutoAabb>,
                Without<SkinnedMesh>,
                Without<MeshMorphWeights>,
                Without<NoCpuCulling>,
                Without<StaticMeshInstances>,
            ),
        >,
    >,
    meshes: Extract<
        Query<
            (
                Option<&RenderEntity>,
                &Aabb,
                &GlobalTransform,
                &Mesh3d,
                &MeshMaterial3d<StandardMaterial>,
            ),
            (
                Without<NoAutoAabb>,
                Without<SkinnedMesh>,
                Without<MeshMorphWeights>,
                Without<NoCpuCulling>,
                Without<NoFrustumCulling>,
                Without<StaticMeshInstances>,
            ),
        >,
    >,
    #[cfg(feature = "meshlet")] meshlets: Extract<Query<(), With<crate::meshlet::MeshletMesh3d>>>,
) {
    out.ranges.clear();
    out.sealed_candidates.clear();
    out.census_ranges.clear();
    out.census_elapsed = Duration::ZERO;
    out.owner = None;
    let Ok((entity, camera, pose, visible, capture, budget, retention)) = cameras.single() else {
        return;
    };
    // Meshlet shading writes outside the four ordinary mesh queues.
    #[cfg(feature = "meshlet")]
    if !meshlets.is_empty() {
        return;
    }
    let started = Instant::now();
    let limit = Duration::from_micros(budget.max_cpu_us as u64);
    let transform = pose.to_matrix();
    if !super::planar_shadow_bounds::rigid_pose(transform) {
        return;
    }
    let inverse = transform.inverse();
    let projection = camera.clip_from_view();
    out.owner = Some((entity, capture.0.revision, transform, projection));
    let preferred = requests.owner == Some((entity, capture.0.revision));
    let candidates = if preferred {
        requests.entities.as_slice()
    } else {
        visible.get(TypeId::of::<Mesh3d>())
    };
    for &mesh in candidates {
        // Reserve time to verify this frame's actual bins after queue sweep.
        if started.elapsed() >= limit / 2 {
            break;
        }
        if out.ranges.contains_key(&mesh) {
            continue;
        }
        if let Ok((render_entity, bounds, pose, geometry, material)) = meshes.get(mesh) {
            out.ranges.insert(
                mesh,
                Donor {
                    render_entity: render_entity.map(|e| e.id()),
                    mesh: geometry.id().untyped(),
                    material: material.id().untyped(),
                    coverage: depth_range(projection, inverse, pose.to_matrix(), bounds),
                },
            );
        } else if budget.sealed_surfaces
            && let Ok((_, pose, geometry)) = authored_bounds.get(mesh)
        {
            out.sealed_candidates.insert(
                mesh,
                SurfaceCandidate {
                    mesh: geometry.id(),
                    model: pose.to_matrix(),
                },
            );
        }
    }
    out.remaining = limit.saturating_sub(started.elapsed());
    if let Some(budget) = retention.and_then(PlanarDepthRetention::receiver_census_budget) {
        let started = Instant::now();
        // Leave time for the queue and caster scans in the same observation.
        for &entity in candidates {
            if started.elapsed() >= budget / 4 {
                break;
            }
            if let Ok((bounds, pose, geometry)) = authored_bounds.get(entity) {
                out.census_ranges.insert(
                    entity,
                    CensusRange {
                        mesh: geometry.id().untyped(),
                        coverage: depth_range(projection, inverse, pose.to_matrix(), bounds),
                    },
                );
            }
        }
        out.census_elapsed = started.elapsed();
    }
}

#[derive(SystemParam)]
pub(super) struct DonorPhases<'w> {
    donors: Res<'w, Donors>,
    requests: ResMut<'w, DonorRequests>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
    deferred: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked_deferred: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    opaque_draws: Res<'w, DrawFunctions<Opaque3d>>,
    mask_draws: Res<'w, DrawFunctions<AlphaMask3d>>,
    provisional: Option<Res<'w, ProvisionalOpaqueDraws>>,
    deferred_draws: Res<'w, DrawFunctions<Opaque3dDeferred>>,
    masked_deferred_draws: Res<'w, DrawFunctions<AlphaMask3dDeferred>>,
    materials: Res<'w, RenderMaterialInstances>,
    meshes: Res<'w, RenderMeshInstances>,
    batched: Option<Res<'w, BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>>,
    surfaces: PreparedSurfaces<'w>,
    forward_pipelines: Res<'w, SpecializedMaterialPipelineCache>,
    prepass_pipelines: Option<Res<'w, SpecializedPrepassMaterialPipelineCache>>,
}

impl DonorPhases<'_> {
    pub(super) fn coverage(
        &mut self,
        view: RetainedViewEntity,
        revision: u64,
        pose: Mat4,
        projection: Mat4,
        deferred: bool,
        report: &mut super::planar_shadows::PlanarDonorReport,
    ) -> Coverage {
        report.extracted = self.donors.ranges.len() + self.donors.sealed_candidates.len();
        report.status = "owner_or_lens";
        if self.donors.owner != Some((view.main_entity.id(), revision, pose, projection)) {
            return Coverage::Unknown;
        }
        report.status = "queue";
        self.requests.owner = Some((view.main_entity.id(), revision));
        self.requests.entities.clear();
        let started = Instant::now();
        let mut coverage = Coverage::Empty;
        let view_from_world = pose.inverse();
        let forward_pipelines = self.forward_pipelines.get(&view);
        let prepass_pipelines = self.prepass_pipelines.as_ref().and_then(|c| c.get(&view));
        let mut add = |entity: MainEntity,
                       instance: DirectMeshSource,
                       item: ItemKey,
                       expected: Option<DrawFunctionId>,
                       prepass: bool| {
            if started.elapsed() >= self.donors.remaining {
                report.status = "deadline";
                return false;
            }
            report.queued += 1;
            self.requests.entities.push(entity.id());
            let pipeline = if prepass {
                prepass_pipelines
                    .and_then(|p| p.get(&entity))
                    .map(|&(_, id, draw)| (id, draw))
            } else {
                forward_pipelines
                    .and_then(|p| p.get(&entity))
                    .copied()
                    .zip(expected)
            };
            let material = self.materials.instances.get(&entity).map(|m| m.asset_id);
            let standard = self.donors.ranges.get(&entity.id()).copied();
            let candidate = self
                .donors
                .sealed_candidates
                .get(&entity.id())
                .zip(item.surface_group);
            let matched = (|| {
                if standard.is_none() && candidate.is_none() {
                    return Err("missing_bound");
                }
                let live = self
                    .meshes
                    .render_mesh_queue_data(entity)
                    .ok_or("missing_live_mesh")?;
                // Forward draws use the sentinel. Deferred keeps the render-visible pair.
                let queued_entity =
                    standard.and_then(|d| prepass.then_some(d.render_entity).flatten());
                if !instance.stock(live.current_uniform_index, queued_entity) {
                    return Err("instance");
                }
                let donor = if let Some(donor) = standard {
                    if live.mesh_asset_id().untyped() != donor.mesh {
                        return Err("live_mesh");
                    }
                    donor
                } else {
                    let (candidate, group) = candidate.unwrap();
                    if live.mesh_asset_id() != candidate.mesh {
                        return Err("live_mesh");
                    }
                    let transform = get_mesh_instance_world_from_local(
                        entity,
                        live.current_uniform_index,
                        &self.meshes,
                        self.batched.as_deref(),
                    );
                    let batched = self.batched.as_deref();
                    if (matches!(&*self.meshes, RenderMeshInstances::GpuBuilding(_))
                        && batched
                            .and_then(|b| b.current_input_buffer.get(live.current_uniform_index.0))
                            .is_none())
                        || Mat4::from(transform) != candidate.model
                    {
                        return Err("surface_transform");
                    }
                    let material = material.ok_or("material")?;
                    let bounds = self
                        .surfaces
                        .bounds(candidate.mesh, material, item.pipeline, group)
                        .ok_or("unsealed_surface")?;
                    Donor {
                        render_entity: None,
                        mesh: candidate.mesh.untyped(),
                        material,
                        coverage: depth_range(
                            projection,
                            view_from_world,
                            candidate.model,
                            &bounds,
                        ),
                    }
                };
                verified(Some(donor), item, expected, pipeline, material)
            })();
            match matched {
                Ok(range) => {
                    report.bounded += 1;
                    report.sealed_surfaces += usize::from(standard.is_none());
                    coverage = coverage.union(range);
                }
                Err(reason) => {
                    if report.status == "queue" {
                        report.status = reason;
                    }
                    coverage = Coverage::Unknown;
                }
            }
            true
        };
        let key =
            |b: &bevy_core_pipeline::prepass::OpaqueNoLightmap3dBatchSetKey,
             k: &bevy_core_pipeline::prepass::OpaqueNoLightmap3dBinKey| ItemKey {
                draw: b.draw_function,
                pipeline: b.pipeline,
                mesh: k.asset_id,
                surface_group: None,
            };
        let opaque = self.opaque_draws.read().get_id::<DrawMaterial>();
        let mask = self.mask_draws.read().get_id::<DrawMaterial>();
        // Converted forward commands are another encoding of the same stock
        // deferred donors. Missing original donors invalidate the footprint.
        let mut converted_opaque = MainEntityHashSet::default();
        let mut converted_mask = MainEntityHashSet::default();
        if !complete(self.opaque.get(&view), |b, k, e, instance| {
            if self.provisional.as_ref().is_some_and(|ids| b.draw_function == ids.opaque) {
                return converted_opaque.insert(e);
            }
            add(
                e,
                instance,
                ItemKey {
                    draw: b.draw_function,
                    pipeline: b.pipeline,
                    mesh: k.asset_id,
                    surface_group: b.material_bind_group_index,
                },
                opaque,
                false,
            )
        }) || !complete(self.mask.get(&view), |b, k, e, instance| {
            if self.provisional.as_ref().is_some_and(|ids| b.draw_function == ids.alpha_mask) {
                return converted_mask.insert(e);
            }
            add(e, instance, key(b, k), mask, false)
        }) || (deferred && {
            let opaque = self.deferred_draws.read().get_id::<DrawPrepass>();
            let mask = self.masked_deferred_draws.read().get_id::<DrawPrepass>();
            !complete(self.deferred.get(&view), |b, k, e, instance| {
                converted_opaque.remove(&e);
                add(e, instance, key(b, k), opaque, true)
            }) || !complete(self.masked_deferred.get(&view), |b, k, e, instance| {
                converted_mask.remove(&e);
                add(e, instance, key(b, k), mask, true)
            })
        }) || !converted_opaque.is_empty() || !converted_mask.is_empty() {
            return Coverage::Unknown;
        }
        if coverage != Coverage::Unknown {
            report.status = match coverage {
                Coverage::Depth { near, far } => {
                    report.depth = Some((near, far));
                    "bounded"
                }
                _ => "empty",
            };
        }
        coverage
    }
}

#[derive(Clone, Copy)]
struct ItemKey {
    draw: DrawFunctionId,
    pipeline: CachedRenderPipelineId,
    mesh: UntypedAssetId,
    surface_group: Option<u32>,
}

fn verified(
    donor: Option<Donor>,
    item: ItemKey,
    draw: Option<DrawFunctionId>,
    pipeline: Option<(CachedRenderPipelineId, DrawFunctionId)>,
    material: Option<UntypedAssetId>,
) -> Result<Coverage, &'static str> {
    let donor = donor.ok_or("missing_bound")?;
    if Some(item.draw) != draw {
        return Err("draw_function");
    }
    if Some((item.pipeline, item.draw)) != pipeline {
        return Err("view_pipeline");
    }
    if donor.mesh != item.mesh {
        return Err("bin_mesh");
    }
    if Some(donor.material) != material {
        return Err("material");
    }
    if donor.coverage == Coverage::Unknown {
        return Err("nonfinite_bound");
    }
    Ok(donor.coverage)
}

/// Identifies the instance inputs used by a queued direct mesh draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectMeshSource {
    Batched(InputUniformIndex),
    Unbatchable(Entity),
}

impl DirectMeshSource {
    fn stock(self, uniform: InputUniformIndex, queued_entity: Option<Entity>) -> bool {
        match self {
            Self::Batched(index) => index == uniform,
            Self::Unbatchable(render_entity) => {
                render_entity == queued_entity.unwrap_or(Entity::PLACEHOLDER)
            }
        }
    }
}

fn complete<I: BinnedPhaseItem>(
    phase: Option<&BinnedRenderPhase<I>>,
    mut add: impl FnMut(&I::BatchSetKey, &I::BinKey, MainEntity, DirectMeshSource) -> bool,
) -> bool {
    let Some(phase) = phase else {
        return false;
    };
    if !phase.multidrawable_meshes.is_empty() || !phase.non_mesh_items.is_empty() {
        return false;
    }
    phase.batchable_meshes.iter().all(|((batch, key), bin)| {
        bin.entities()
            .iter()
            .all(|(&entity, &index)| add(batch, key, entity, DirectMeshSource::Batched(index)))
    }) && phase.unbatchable_meshes.iter().all(|((batch, key), bin)| {
        bin.entities
            .iter()
            .all(|(&main, &entity)| add(batch, key, main, DirectMeshSource::Unbatchable(entity)))
    })
}

/// Material classes and provisional authored bounds for the current mirror queue.
/// None of this observation participates in the shadow decision.
pub(crate) struct ReceiverCensus {
    pub complete: bool,
    pub standard: usize,
    pub selected: usize,
    pub other: usize,
    pub missing: usize,
    pub advisory_authored_bounds: Coverage,
    pub advisory_bounded: usize,
    pub extraction_elapsed: Duration,
}

pub(crate) fn observe_receiver_queue(
    world: &World,
    camera: Entity,
    view: &ExtractedView,
    revision: u64,
    selected: TypeId,
    before_deadline: impl Fn(Duration) -> bool,
) -> ReceiverCensus {
    let materials = world.resource::<RenderMaterialInstances>();
    let meshes = world.resource::<RenderMeshInstances>();
    let donors = world.resource::<Donors>();
    let ranges = (donors.owner
        == Some((
            view.retained_view_entity.main_entity.id(),
            revision,
            view.world_from_view.to_matrix(),
            view.clip_from_view,
        )))
    .then_some(&donors.census_ranges);
    let mut result = ReceiverCensus {
        complete: false,
        standard: 0,
        selected: 0,
        other: 0,
        missing: 0,
        advisory_authored_bounds: Coverage::Empty,
        advisory_bounded: 0,
        extraction_elapsed: donors.census_elapsed,
    };
    let mut visit = |entity| {
        if !before_deadline(donors.census_elapsed) {
            return false;
        }
        match materials.mesh_material(entity).map(|asset| asset.type_id()) {
            Some(material) if material == TypeId::of::<StandardMaterial>() => result.standard += 1,
            Some(material) if material == selected => {
                result.selected += 1;
                let coverage = ranges
                    .and_then(|ranges| ranges.get(&entity.id()))
                    .filter(|bounds| {
                        meshes
                            .render_mesh_queue_data(entity)
                            .is_some_and(|mesh| bounds.mesh == mesh.mesh_asset_id().untyped())
                    })
                    .map_or(Coverage::Unknown, |bounds| bounds.coverage);
                result.advisory_bounded += usize::from(coverage != Coverage::Unknown);
                result.advisory_authored_bounds = result.advisory_authored_bounds.union(coverage);
            }
            Some(_) => result.other += 1,
            None => result.missing += 1,
        }
        true
    };
    fn count<I: BinnedPhaseItem>(
        world: &World,
        view: RetainedViewEntity,
        visit: &mut impl FnMut(&I::BatchSetKey, MainEntity) -> bool,
    ) -> bool {
        let phase = world
            .get_resource::<ViewBinnedRenderPhases<I>>()
            .and_then(|phases| phases.get(&view));
        complete(phase, |batch, _, entity, _| visit(batch, entity))
    }
    let deferred = world
        .get::<bevy_core_pipeline::prepass::DeferredPrepass>(camera)
        .is_some();
    let view = view.retained_view_entity;
    let provisional = world.get_resource::<ProvisionalOpaqueDraws>();
    let complete = count::<Opaque3d>(world, view, &mut |batch, entity| {
        provisional.is_some_and(|ids| batch.draw_function == ids.opaque) || visit(entity)
    }) && count::<AlphaMask3d>(world, view, &mut |batch, entity| {
        provisional.is_some_and(|ids| batch.draw_function == ids.alpha_mask) || visit(entity)
    }) && (!deferred
        || (count::<Opaque3dDeferred>(world, view, &mut |_, entity| visit(entity))
            && count::<AlphaMask3dDeferred>(world, view, &mut |_, entity| visit(entity))));
    result.complete = complete;
    if !complete || result.selected == 0 {
        result.advisory_authored_bounds = Coverage::Unknown;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::{Quat, Vec3, Vec4};

    #[test]
    fn custom_draw_pipeline_mesh_or_material_is_never_a_bounded_donor() {
        use bevy_asset::AssetId;
        let a = AssetId::<bevy_mesh::Mesh>::default().untyped();
        let b = AssetId::<StandardMaterial>::default().untyped();
        let draw = DrawFunctionId(1);
        let pipeline = CachedRenderPipelineId::new(3);
        let coverage = Coverage::Depth { near: 3., far: 4. };
        let donor = Some(Donor {
            render_entity: None,
            mesh: a,
            material: b,
            coverage,
        });
        let item = ItemKey {
            draw,
            pipeline,
            mesh: a,
            surface_group: None,
        };
        let check = |item, expected, source, material| {
            verified(donor, item, expected, source, material).unwrap_or(Coverage::Unknown)
        };
        assert_eq!(
            check(item, Some(draw), Some((pipeline, draw)), Some(b)),
            coverage
        );
        assert_eq!(
            check(
                ItemKey {
                    draw: DrawFunctionId(2),
                    ..item
                },
                Some(draw),
                Some((pipeline, draw)),
                Some(b)
            ),
            Coverage::Unknown
        );
        assert_eq!(
            check(
                ItemKey {
                    pipeline: CachedRenderPipelineId::INVALID,
                    ..item
                },
                Some(draw),
                Some((pipeline, draw)),
                Some(b)
            ),
            Coverage::Unknown
        );
        assert_eq!(
            check(
                ItemKey { mesh: b, ..item },
                Some(draw),
                Some((pipeline, draw)),
                Some(b)
            ),
            Coverage::Unknown
        );
        assert_eq!(
            check(item, Some(draw), Some((pipeline, draw)), Some(a)),
            Coverage::Unknown
        );
        assert_eq!(check(item, None, None, Some(b)), Coverage::Unknown);
    }

    #[test]
    fn stock_draws_use_main_identity_without_a_synchronized_mesh_entity() {
        let mut world = World::new();
        let index = InputUniformIndex(7);
        assert!(DirectMeshSource::Batched(index).stock(index, None));
        assert!(!DirectMeshSource::Batched(InputUniformIndex(6)).stock(index, None));
        assert!(DirectMeshSource::Unbatchable(Entity::PLACEHOLDER).stock(index, None));
        let synced = world.spawn_empty().id();
        assert!(DirectMeshSource::Unbatchable(synced).stock(index, Some(synced)));
        assert!(!DirectMeshSource::Unbatchable(world.spawn_empty().id()).stock(index, None));
    }

    #[test]
    fn actual_opaque_bins_preserve_instances_and_reject_other_draw_modes() {
        use bevy_asset::AssetId;
        use bevy_core_pipeline::core_3d::{Opaque3dBatchSetKey, Opaque3dBinKey};
        use bevy_render::{
            batching::gpu_preprocessing::GpuPreprocessingMode, render_phase::BinnedRenderPhaseType,
        };
        let owner = RetainedViewEntity::new(Entity::PLACEHOLDER.into(), None, 0);
        let mut world = World::new();
        let render_entity = world.spawn_empty().id();
        let main = MainEntity::from(world.spawn_empty().id());
        let batch = Opaque3dBatchSetKey {
            pipeline: CachedRenderPipelineId::new(4),
            draw_function: DrawFunctionId(6),
            material_bind_group_index: None,
            slabs: Default::default(),
            lightmap_slab: None,
        };
        let bin = Opaque3dBinKey {
            asset_id: AssetId::<bevy_mesh::Mesh>::default().untyped(),
        };
        let index = InputUniformIndex(71);
        for (kind, expected) in [
            (
                BinnedRenderPhaseType::BatchableMesh,
                Some(DirectMeshSource::Batched(index)),
            ),
            (
                BinnedRenderPhaseType::UnbatchableMesh,
                Some(DirectMeshSource::Unbatchable(render_entity)),
            ),
            (BinnedRenderPhaseType::NonMesh, None),
            (BinnedRenderPhaseType::MultidrawableMesh, None),
        ] {
            let mut phases = ViewBinnedRenderPhases::<Opaque3d>::default();
            phases.prepare_for_new_frame(owner, GpuPreprocessingMode::Culling);
            phases.get_mut(&owner).unwrap().add(
                batch.clone(),
                bin.clone(),
                (render_entity, main),
                index,
                kind,
            );
            let mut seen = None;
            let complete = complete(phases.get(&owner), |b, k, entity, source| {
                assert!(b == &batch && k == &bin && entity == main);
                seen = Some(source);
                true
            });
            assert_eq!(complete, expected.is_some());
            assert_eq!(seen, expected);
        }
    }

    #[test]
    fn a_missing_phase_or_unknown_member_prevents_empty_coverage() {
        use bevy_render::batching::gpu_preprocessing::GpuPreprocessingMode;
        let owner = RetainedViewEntity::new(Entity::PLACEHOLDER.into(), None, 0);
        let mut phases = ViewBinnedRenderPhases::<Opaque3d>::default();
        assert!(!complete(phases.get(&owner), |_, _, _, _| panic!()));
        phases.prepare_for_new_frame(owner, GpuPreprocessingMode::PreprocessingOnly);
        assert!(complete(phases.get(&owner), |_, _, _, _| panic!()));
        let known = Coverage::Depth { near: 5., far: 9. };
        assert_eq!(Coverage::Empty.union(known), known);
        assert_eq!(Coverage::Unknown.union(known), Coverage::Unknown);
        assert_eq!(
            known.union(Coverage::Unknown).clip(30., 40.),
            Some((30., 40.))
        );
    }

    fn lens() -> Mat4 {
        // Infinite reverse-Z perspective with the near clip replaced by y >= 1.
        Mat4::from_cols(
            Vec4::X,
            Vec4::new(0., 1., -1., 0.),
            Vec4::new(0., 0., -1., -1.),
            Vec4::new(0., 0., 1., 0.),
        )
    }
    #[test]
    fn only_a_box_wholly_outside_a_clip_halfspace_is_empty() {
        let box_ = Aabb::from_min_max(-Vec3::ONE, Vec3::ONE);
        let range = |pos| depth_range(lens(), Mat4::IDENTITY, Mat4::from_translation(pos), &box_);
        assert_eq!(range(Vec3::new(0., -0.1, -10.)), Coverage::Empty);
        assert_eq!(range(Vec3::new(30., 2., -10.)), Coverage::Empty);
        let tangent = range(Vec3::new(0., 0., -10.));
        assert!(tangent.clip(0., 5.).is_none());
        assert!(tangent.clip(9., 11.).is_some());
        assert!(Coverage::Unknown.clip(500., 600.).is_some());
    }
    #[test]
    fn translated_nonuniform_donor_keeps_all_corner_depths_with_margin() {
        let box_ = Aabb::from_min_max(-Vec3::ONE, Vec3::ONE);
        let eye = Vec3::new(98000., 250., -66000.);
        let view = Mat4::from_translation(-eye);
        let model = Mat4::from_scale_rotation_translation(
            Vec3::new(2., 3., 4.),
            Quat::from_rotation_y(0.8),
            eye + Vec3::new(0., 6., -20.),
        );
        let Coverage::Depth { near, far } = depth_range(lens(), view, model, &box_) else {
            panic!()
        };
        for x in [-1., 1.] {
            for y in [-1., 1.] {
                for z in [-1., 1.] {
                    let depth = -(view * model).transform_point3(Vec3::new(x, y, z)).z;
                    assert!(near < depth && depth < far);
                }
            }
        }
        assert!(Coverage::Depth { near, far }.clip(50., 100.).is_none());
    }
}
