//! A complete opaque forest bucket can reuse one stock shadow item and its pipeline.
//! Only the other source bins are removed. The packet owns immutable draw handles
//! through this frame; the model buffer and mesh allocation belong to normal streaming.
use super::*;
use crate::render::light::{StockShadowQueue, StockShadowQueueResult};
use crate::{CoveredShadowCasters, SpecializedShadowMaterialPipelineCache};
use bevy_camera::visibility::RenderLayers;
use bevy_material::RenderPhaseType;
use bevy_mesh::Mesh3d;
use bevy_render::{
    render_phase::BinnedRenderPhaseType, render_resource::Buffer,
    view::RenderShadowMapVisibleEntities,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

#[path = "forest_shadow_hold.rs"]
mod hold;
pub use hold::{ForestShadowHeld, ForestShadowRestore, ForestShadowStandby};

/// A complete current stock group, including an ordinary singleton when poses is absent.
pub struct ForestShadowMember {
    pub main: MainEntity,
    pub render: Entity,
    pub source: OpaqueShadowSource,
    pub poses: Option<Weak<[Affine3A]>>,
}

/// Authoritative packed membership in one bucket. Across unchanged frames the
/// queue can reuse the same covered map without touching the other stock bins.
pub struct ForestShadowRoster {
    members: Vec<ForestShadowMember>,
    others: Arc<CoveredShadowCasters>,
    visibility_ids: std::sync::OnceLock<Arc<[Entity]>>,
}
impl ForestShadowRoster {
    /// A stock singleton has no static instance storage for independent replay.
    pub fn first_without_static_rows(&self) -> Option<MainEntity> {
        self.members
            .iter()
            .find(|m| m.poses.is_none())
            .map(|m| m.main)
    }

    pub fn new(mut members: Vec<ForestShadowMember>, expected_rows: usize) -> Option<Self> {
        let carrier = members.iter().position(|m| m.poses.is_some())?;
        members.swap(0, carrier);
        let mut all = CoveredShadowCasters::default();
        let mut render_entities = bevy_ecs::entity::EntityHashSet::default();
        let count = members.iter().try_fold(0usize, |n, m| {
            if m.source.members == 0
                || (m.poses.is_none() && m.source.members != 1)
                || !render_entities.insert(m.render)
                || all.insert(m.main, m.render).is_some()
            {
                return None;
            }
            n.checked_add(m.source.members as usize)
        })?;
        if count != expected_rows || all.len() < 2 {
            return None;
        }
        all.remove(&members[0].main)?;
        Some(Self {
            members,
            others: Arc::new(all),
            visibility_ids: Default::default(),
        })
    }

    /// Sorted main-world originals omitted by this packet, excluding its stock carrier.
    pub fn covered_entities(&self) -> Arc<[Entity]> {
        self.visibility_ids
            .get_or_init(|| {
                let mut ids: Vec<_> = self.others.keys().map(|id| id.id()).collect();
                ids.sort_unstable();
                ids.into()
            })
            .clone()
    }
}

struct Draw {
    view: ShadowOverlayView,
    storage: MainEntity,
    target: OpaqueShadowSource,
    carrier: MainEntity,
    cached: CachedRenderPipelineId,
    covered: Arc<CoveredShadowCasters>,
    model: BindGroup,
    vertex: Buffer,
    offset: u64,
    index: Buffer,
    format: IndexFormat,
    indices: Range<u32>,
    ranges: Vec<Range<u32>>,
    issued: AtomicU32,
    completed_pass: AtomicBool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForestShadowWork {
    pub omitted_source_bins: usize,
    pub indexed_draws: u32,
    pub instances: usize,
    pub index_references: u64,
}

/// Approximate mesh geometry has its own receipt and never claims exact static atlas depth.
#[derive(Resource, Default)]
pub struct ForestShadowPacket {
    draw: Option<Arc<Draw>>,
    committed: bool,
    held_inputs: Option<hold::Inputs>,
}

impl ForestShadowPacket {
    pub fn withdraw(&mut self) {
        self.draw = None;
        self.committed = false;
        self.held_inputs = None;
    }

    /// Resolve every source against this cascade's ordinary queue. The caller
    /// has authenticated the shared storage owner and exact whole-source poses.
    pub fn prepare(
        world: &World,
        view: ShadowOverlayView,
        roster: &ForestShadowRoster,
        storage: MainEntity,
        target: OpaqueShadowSource,
        poses: &Weak<[Affine3A]>,
        relative_ranges: &[Range<u32>],
        gate: &mut (&'static str, Option<MainEntity>),
    ) -> Option<Self> {
        if world
            .get_resource::<crate::ShadowMaskBypass>()
            .is_some_and(|b| b.view == Some(view.retained))
            || view.retained.subview_index != 3
            || !world
                .get_resource::<StaticMeshShadowLods>()?
                .primary_current(view.view, view.frame)
        {
            return None;
        }
        let LightEntity::Directional {
            light_entity,
            cascade_index: 3,
        } = world.get::<LightEntity>(view.view)?
        else {
            return None;
        };
        let (_, visible) = world
            .get::<RenderShadowMapVisibleEntities>(*light_entity)?
            .subviews
            .get(&view.retained)?;
        let visible = visible.get::<Mesh3d>()?;
        let layers = world.get::<RenderLayers>(view.view)?;
        let specialized = world
            .get_resource::<SpecializedShadowMaterialPipelineCache>()?
            .get(&view.retained)?;
        let inputs = StockShadowQueue {
            meshes: world.get_resource()?,
            materials: world.get_resource()?,
            material_instances: world.get_resource()?,
            allocator: world.get_resource()?,
            preprocessing: world.get_resource()?,
        };
        *gate = ("current stock pipeline and view uniforms", None);
        let stock = ShadowDepthSeedDraws::new(world, &view)?;
        let models = stock.models;
        *gate = ("current shared forest rows", Some(storage));
        let (model, range) = models.opaque_packet_rows(storage, poses, target)?;
        let ranges = packet_ranges(range, relative_ranges)?;
        *gate = ("current forest indexed geometry", None);
        let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
        let target_geometry = ShadowDrawGeometry::get(target.mesh, meshes, inputs.allocator)?;
        let (mesh, vertex, index) = target_geometry.stock_indexed()?;
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = mesh.buffer_info
        else {
            return None;
        };
        let end = index.range.start.checked_add(count)?;
        if count == 0 || end > index.range.end {
            return None;
        }
        let offset =
            u64::from(vertex.range.start).checked_mul(mesh.layout.0.layout().array_stride)?;
        let pipelines = world.get_resource::<PipelineCache>()?;
        let mut carrier = None;
        for (i, member) in roster.members.iter().enumerate() {
            *gate = (
                "current visible stock entity, mesh and material",
                Some(member.main),
            );
            if !visible.entity_pair_is_visible(member.render, member.main)
                || inputs.meshes.mesh_asset_id(member.main)? != member.source.mesh
                || inputs.material_instances.mesh_material(member.main)?
                    != member.source.material.untyped()
            {
                return None;
            }
            *gate = ("current stock instance owner", Some(member.main));
            if let Some(poses) = &member.poses {
                if models.depth_source_with_poses(member.main, poses)? != member.source {
                    return None;
                }
            } else if models.contains_group(member.main) {
                return None;
            }
            *gate = ("opaque stock material", Some(member.main));
            let material = inputs.materials.get(member.source.material.untyped())?;
            if !material.properties.shadows_enabled
                || !matches!(material.properties.alpha_mode, AlphaMode::Opaque)
                || !matches!(
                    material.properties.render_phase_type,
                    RenderPhaseType::Opaque
                )
            {
                return None;
            }
            let StockShadowQueueResult::Ready(batch, bin, _, kind) =
                inputs.classify(member.main, specialized, layers)
            else {
                return None;
            };
            *gate = (
                "compatible stock depth pipeline and layout",
                Some(member.main),
            );
            let desc = pipelines.get_render_pipeline_descriptor(batch.pipeline);
            pipelines.get_render_pipeline(batch.pipeline)?;
            if !stock_rigid_depth_pipeline(desc, stock.prepass)
                || desc.primitive.cull_mode != Some(Face::Back)
                || !uses_cooked_positions(desc, &mesh.layout.0)
                || !crate::render::mesh::compatible_static_layout(
                    meshes.get(member.source.mesh)?,
                    mesh,
                )
                || (batch.draw_function != stock.opaque.stock.depth_only
                    && batch.draw_function != stock.opaque.stock.material)
            {
                return None;
            }
            if i == 0 {
                *gate = ("unbatchable stock carrier", Some(member.main));
                if !matches!(kind, BinnedRenderPhaseType::UnbatchableMesh) {
                    return None;
                }
                // StandardMaterial registers a prepass fragment shader. Its opaque
                // pipeline can be fragmentless while its stock tuple still binds
                // the material at group 3. The packet replaces only model group 2.
                if batch.draw_function == stock.opaque.stock.material {
                    *gate = (
                        "matching carrier and packet material rows",
                        Some(member.main),
                    );
                    if member.source.material != target.material
                        || models.bound_material_slot(storage) != Some(material.binding.slot)
                        || models.bound_material_slot(member.main) != Some(material.binding.slot)
                    {
                        return None;
                    }
                }
                let cached = batch.pipeline;
                let item = Shadow {
                    batch_set_key: batch,
                    bin_key: bin,
                    representative_entity: (member.render, member.main),
                    batch_range: 0..1,
                    extra_index: PhaseItemExtraIndex::None,
                };
                if let Err(reason) = stock.opaque.resolve_with_depth_pipeline(
                    &item,
                    member.source,
                    true,
                    Some(stock.prepass),
                    true,
                ) {
                    use OpaqueShadowMismatch::*;
                    let label = match reason {
                        QueueItem => "stock carrier queue item",
                        ShadowLod => "stock carrier effective LOD",
                        Preprocessing => "stock carrier preprocessing",
                        ModelRange => "stock carrier model range",
                        Material => "stock carrier material bind group",
                        MeshBuffers => "stock carrier effective indexed geometry",
                        Pipeline => "stock carrier rigid depth pipeline",
                    };
                    *gate = (label, Some(member.main));
                    return None;
                }
                carrier = Some((member.main, cached));
            }
        }
        let (carrier, cached) = carrier?;
        *gate = ("ready", None);
        Some(Self {
            draw: Some(Arc::new(Draw {
                view,
                storage,
                target,
                carrier,
                cached,
                covered: roster.others.clone(),
                model,
                vertex: vertex.buffer.clone(),
                offset,
                index: index.buffer.clone(),
                format: index_format,
                indices: index.range.start..end,
                ranges,
                issued: Default::default(),
                completed_pass: Default::default(),
            })),
            committed: false,
            held_inputs: None,
        })
    }

    pub(crate) fn commit(
        &mut self,
        view: Entity,
        frame: u32,
        available: bool,
    ) -> Option<&Arc<CoveredShadowCasters>> {
        let draw = self.draw.as_ref()?;
        if draw.view.view != view || draw.view.frame != frame {
            return None;
        }
        self.committed = available;
        available.then_some(&draw.covered)
    }

    pub(crate) fn model(&self, view: Entity, main: MainEntity) -> Option<&BindGroup> {
        let draw = self.draw.as_ref()?;
        (self.committed && draw.view.view == view && draw.carrier == main).then_some(&draw.model)
    }

    pub(crate) fn record<'a>(
        &'a self,
        view: Entity,
        item: &Shadow,
        pass: &mut TrackedRenderPass<'a>,
    ) -> bool {
        let Some(draw) = self.draw.as_ref() else {
            return false;
        };
        if !self.committed || view != draw.view.view || item.main_entity() != draw.carrier {
            return false;
        }
        debug_assert_eq!(item.batch_set_key.pipeline, draw.cached);
        pass.set_vertex_buffer(0, draw.vertex.slice(draw.offset..));
        pass.set_index_buffer(draw.index.slice(..), draw.format);
        for instances in &draw.ranges {
            pass.draw_indexed(draw.indices.clone(), 0, instances.clone());
        }
        draw.issued
            .fetch_add(draw.ranges.len() as u32, Ordering::Relaxed);
        true
    }

    pub(in crate::render) fn replaces_stock(&self, view: Entity, frame: u32) -> bool {
        self.committed
            && self
                .draw
                .as_ref()
                .is_some_and(|draw| draw.view.view == view && draw.view.frame == frame)
    }

    pub(in crate::render) fn finish_full_pass(&self, view: Entity, frame: u32) {
        if self.replaces_stock(view, frame) {
            if let Some(draw) = &self.draw {
                draw.completed_pass.store(true, Ordering::Release);
            }
        }
    }

    pub fn carrier(&self) -> Option<(Entity, MainEntity, BufferId, BindGroupId)> {
        let draw = self.draw.as_ref()?;
        self.committed.then_some((
            draw.view.view,
            draw.carrier,
            draw.index.id(),
            draw.model.id(),
        ))
    }

    /// Indexed calls issued by the approximate packet, alongside stock bins omitted.
    pub fn receipt(&self) -> Option<ForestShadowWork> {
        let draw = self.draw.as_ref()?;
        self.committed.then(|| {
            let rows = draw.ranges.iter().map(Range::len).sum::<usize>();
            ForestShadowWork {
                omitted_source_bins: draw.covered.len(),
                indexed_draws: draw.issued.load(Ordering::Relaxed),
                instances: rows,
                index_references: rows as u64 * draw.indices.len() as u64,
            }
        })
    }
}

fn packet_ranges(owner: Range<u32>, relative: &[Range<u32>]) -> Option<Vec<Range<u32>>> {
    let mut next = 0;
    let mut ranges = Vec::new();
    for r in relative {
        if r.start != next || r.end < next {
            return None;
        }
        next = r.end;
        if !r.is_empty() {
            ranges.push(owner.start.checked_add(r.start)?..owner.start.checked_add(r.end)?);
        }
    }
    (next as usize == owner.len() && !ranges.is_empty()).then_some(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_gap_overlap_or_duplicate_in_packet_frontier() {
        assert_eq!(
            packet_ranges(5..10, &[0..2, 2..2, 2..5]),
            Some(vec![5..7, 7..10])
        );
        assert!(packet_ranges(5..10, &[0..2, 3..5]).is_none());
        assert!(packet_ranges(5..10, &[0..2, 1..5]).is_none());
        assert!(packet_ranges(5..10, &[0..4]).is_none());
    }
}
