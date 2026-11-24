//! Select whole current groups against a real stock directional phase. Both
//! the original phase and the shared replacement model stay ready to encode.

use super::*;
use crate::render::light::{StockShadowQueue, StockShadowQueueResult};
use crate::{
    SpecializedShadowMaterialPipelineCache, StaticMeshCanonicalRows, StaticMeshStockRoster,
};
use bevy_camera::visibility::RenderLayers;
use bevy_mesh::Mesh3d;
use bevy_render::{
    render_phase::BinnedRenderPhaseType,
    render_resource::{Buffer, RenderPipeline},
    sync_world::MainEntityHashSet,
    view::RenderShadowMapVisibleEntities,
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Shared model storage, equivalent to the current ordinary canonical rows.
pub struct ForestDirectionalModel {
    pub storage: MainEntity,
    pub source: OpaqueShadowSource,
    pub poses: Weak<[Affine3A]>,
    pub canonical: StaticMeshCanonicalRows,
}

/// The caller authenticates live placement, source bindings, and model recipe.
/// The render pass revalidates the actual directional phase before omitting it.
pub struct ForestDirectionalOffer {
    pub eye: MainEntity,
    pub sun: MainEntity,
    pub cascade: u32,
    pub clip_from_world: [u32; 16],
    pub group: Arc<ForestDirectionalGroup>,
    pub receipt: Arc<ForestDirectionalReceipt>,
}

pub struct ForestDirectionalGroup {
    sources: Box<[ForestShadowMember]>,
    models: Box<[ForestDirectionalModel]>,
}

impl ForestDirectionalGroup {
    /// Validate placement equivalence once per complete extracted group before
    /// any of its physical views test prepared GPU bindings.
    pub fn new(
        sources: Box<[ForestShadowMember]>,
        roster: &StaticMeshStockRoster,
        models: Box<[ForestDirectionalModel]>,
    ) -> Option<Self> {
        if models.is_empty() || sources.len() <= models.len() {
            return None;
        }
        let ids: MainEntityHashSet = sources.iter().map(|member| member.main).collect();
        (ids.len() == sources.len()
            && roster.permits(&ids)
            && roster.matches_rows(
                models
                    .iter()
                    .map(|model| (model.source.material, &model.canonical)),
            )
            && sources.iter().all(|member| {
                roster.binding(member.main, member.source.material, member.source.members)
            }))
        .then_some(Self { sources, models })
    }
}

#[derive(Default)]
pub struct ForestDirectionalReceipt(AtomicU64);

impl ForestDirectionalReceipt {
    pub fn frame(&self) -> Option<u32> {
        self.0
            .load(Ordering::Acquire)
            .checked_sub(1)?
            .try_into()
            .ok()
    }

    fn record(&self, frame: u32) {
        self.0.store(u64::from(frame) + 1, Ordering::Release);
    }
}

#[derive(Resource, Default)]
pub struct ForestDirectionalCuts {
    max_source_draws: usize,
    offers: Vec<ForestDirectionalOffer>,
}

impl ForestDirectionalCuts {
    pub fn replace(&mut self, max_source_draws: usize, offers: Vec<ForestDirectionalOffer>) {
        self.max_source_draws = max_source_draws;
        self.offers = offers;
    }

    pub(in crate::render) fn prepare<'w>(
        &'w self,
        world: &'w World,
        view: Entity,
        phase: &BinnedRenderPhase<Shadow>,
    ) -> Option<PreparedForestDirectional<'w>> {
        if self.offers.is_empty() {
            return None;
        }
        let stamp = ShadowOverlayView::current(world, view)?;
        if world
            .get_resource::<crate::ShadowMaskBypass>()
            .is_some_and(|bypass| bypass.view == Some(stamp.retained))
        {
            return None;
        }
        let retained = stamp.retained;
        let camera = retained.auxiliary_entity?;
        let clip = stamp.clip_from_world;
        let mut offers = self
            .offers
            .iter()
            .filter(move |offer| {
                offer.eye == camera
                    && offer.sun == retained.main_entity
                    && offer.cascade == retained.subview_index
                    && offer.clip_from_world == clip
            })
            .peekable();
        offers.peek()?;
        let started = Instant::now();
        let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(view)? else {
            return None;
        };
        let (_, visible) = world
            .get::<RenderShadowMapVisibleEntities>(*light_entity)?
            .subviews
            .get(&stamp.retained)?;
        let visible = visible.get::<Mesh3d>()?;
        let layers = world.get::<RenderLayers>(view)?;
        let specialized = world
            .get_resource::<SpecializedShadowMaterialPipelineCache>()?
            .get(&stamp.retained)?;
        let stock = ShadowDepthSeedDraws::new(world, &stamp)?;
        let replay = RigidShadowReplay::new(world, view)?;
        let queue = StockShadowQueue {
            meshes: world.get_resource()?,
            materials: world.get_resource()?,
            material_instances: world.get_resource()?,
            allocator: world.get_resource()?,
            preprocessing: world.get_resource()?,
        };
        let mut prepared = PreparedForestDirectional {
            replay,
            stamp,
            covered: MainEntityHashMap::default(),
            draws: Vec::new(),
            receipts: Vec::new(),
            stock_indices: 0,
            proxy_indices: 0,
            checks: 0,
            prepare_us: 0,
        };
        let mut candidates = 0;
        for offer in offers {
            candidates += 1;
            let group = &*offer.group;
            if self.max_source_draws - prepared.checks < group.sources.len() {
                continue;
            }
            prepared.checks += group.sources.len();
            if group
                .sources
                .iter()
                .any(|member| prepared.covered.contains_key(&member.main))
            {
                continue;
            }
            let originals = group
                .sources
                .iter()
                .map(|member| {
                    let poses = member.poses.as_ref()?;
                    if !visible.entity_pair_is_visible(member.render, member.main)
                        || stock.source(member.main, poses)? != member.source
                    {
                        return None;
                    }
                    let StockShadowQueueResult::Ready(
                        batch,
                        bin,
                        _,
                        BinnedRenderPhaseType::UnbatchableMesh,
                    ) = queue.classify(member.main, specialized, layers)
                    else {
                        return None;
                    };
                    if !phase.has_prepared_direct_unbatchable_pair(
                        batch.clone(),
                        bin.clone(),
                        member.main,
                        member.render,
                    ) {
                        return None;
                    }
                    // The resolved static model buffer owns its actual instance
                    // range. This inspection does not use the sparse-bin ordinal.
                    let item = Shadow {
                        batch_set_key: batch,
                        bin_key: bin,
                        representative_entity: (member.render, member.main),
                        batch_range: 0..1,
                        extra_index: PhaseItemExtraIndex::None,
                    };
                    let physical = stock.opaque(&item, member.source)?;
                    Some((item, physical))
                })
                .collect::<Option<Vec<_>>>();
            let Some(originals) = originals else {
                continue;
            };
            let stock_indices = originals.iter().try_fold(0u64, |total, (_, draw)| {
                total.checked_add(
                    (draw.indices.len() as u64).checked_mul(draw.instances.len() as u64)?,
                )
            });
            let draws = group
                .models
                .iter()
                .map(|model| PreparedDraw::new(&stock, &prepared.replay, model, &originals))
                .collect::<Option<Vec<_>>>();
            let (Some(stock_indices), Some(draws)) = (stock_indices, draws) else {
                continue;
            };
            let Some(proxy_indices) = draws.iter().try_fold(0u64, |total, draw| {
                total.checked_add(
                    (draw.indices.len() as u64).checked_mul(draw.instances.len() as u64)?,
                )
            }) else {
                continue;
            };
            if proxy_indices >= stock_indices {
                continue;
            }
            prepared.stock_indices = prepared.stock_indices.checked_add(stock_indices)?;
            prepared.proxy_indices = prepared.proxy_indices.checked_add(proxy_indices)?;
            prepared.draws.extend(draws);
            prepared
                .covered
                .extend(group.sources.iter().map(|m| (m.main, m.render)));
            prepared.receipts.push(&offer.receipt);
        }
        prepared.prepare_us = started.elapsed().as_micros() as u64;
        tracing::debug!(frame = prepared.stamp.frame, ?prepared.stamp.retained,
            candidates, checked_stock_draws = prepared.checks,
            admitted = prepared.receipts.len(), prepare_us = prepared.prepare_us,
            "directional forest preparation");
        (!prepared.draws.is_empty()).then_some(prepared)
    }
}

pub(in crate::render) struct PreparedForestDirectional<'w> {
    replay: RigidShadowReplay<'w>,
    stamp: ShadowOverlayView,
    covered: MainEntityHashMap<Entity>,
    draws: Vec<PreparedDraw<'w>>,
    receipts: Vec<&'w ForestDirectionalReceipt>,
    stock_indices: u64,
    proxy_indices: u64,
    checks: usize,
    prepare_us: u64,
}

impl PreparedForestDirectional<'_> {
    pub(in crate::render) fn draw_delta(&self) -> usize {
        self.covered.len() - self.draws.len()
    }

    pub(in crate::render) fn render<'w>(
        &'w self,
        pass: &mut TrackedRenderPass<'w>,
        world: &'w World,
        phase: &BinnedRenderPhase<Shadow>,
    ) -> Result<(), DrawError> {
        let started = Instant::now();
        let mut omitted = 0;
        let result = phase.render_filtered(pass, world, self.stamp.view, |item, kind| {
            let covered = kind == PreparedBinnedItemKind::Unbatchable
                && self.covered.get(&item.main_entity()) == Some(&item.entity());
            omitted += usize::from(covered);
            ControlFlow::Continue(!covered)
        });
        for draw in &self.draws {
            draw.record(&self.replay, pass);
        }
        if result.is_ok() {
            debug_assert_eq!(omitted, self.covered.len());
            for receipt in &self.receipts {
                receipt.record(self.stamp.frame);
            }
        }
        tracing::debug!(
            frame = self.stamp.frame, ?self.stamp.retained, shadow_view = ?self.stamp.view,
            checked_stock_draws = self.checks, omitted_stock_draws = omitted,
            physical_proxy_draws = self.draws.len(),
            omitted_stock_indices = self.stock_indices, proxy_indices = self.proxy_indices,
            prepare_us = self.prepare_us, encode_us = started.elapsed().as_micros() as u64,
            "current directional forest physical cut"
        );
        result.map(|_| ())
    }
}

struct PreparedDraw<'w> {
    pipeline_id: CachedRenderPipelineId,
    pipeline: &'w RenderPipeline,
    model: BindGroup,
    material: &'w BindGroup,
    vertex: &'w Buffer,
    vertex_offset: u64,
    index: &'w Buffer,
    index_format: IndexFormat,
    indices: Range<u32>,
    instances: Range<u32>,
}

impl<'w> PreparedDraw<'w> {
    fn new(
        stock: &ShadowDepthSeedDraws<'w>,
        replay: &RigidShadowReplay<'w>,
        target: &ForestDirectionalModel,
        originals: &[(Shadow, OpaqueShadowDraw)],
    ) -> Option<Self> {
        let (model, instances) =
            stock
                .models
                .opaque_packet_rows(target.storage, &target.poses, target.source)?;
        if target.canonical.row_count() != target.source.members || target.source.members == 0 {
            return None;
        }
        let meshes = stock.opaque.meshes?;
        let allocator = stock.opaque.allocator?;
        let pipelines = stock.opaque.pipelines?;
        let material_instances = stock.opaque.materials?;
        let prepared = stock.opaque.prepared_materials?;
        let target_material = prepared.get(target.source.material.untyped())?;
        if !target_material.properties.shadows_enabled
            || target_material.properties.alpha_mode != AlphaMode::Opaque
        {
            return None;
        }
        let mesh = target.source.mesh;
        let geometry = ShadowDrawGeometry::get(mesh, meshes, allocator)?;
        let (render_mesh, vertex, index) = geometry.stock_indexed()?;
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = render_mesh.buffer_info
        else {
            return None;
        };
        let indices = index.range.start..index.range.start.checked_add(count)?;
        if count == 0 || indices.end > index.range.end {
            return None;
        }
        for (item, source) in originals {
            if source.material != target.source.material
                || !crate::render::mesh::compatible_static_layout(
                    meshes.get(source.effective_mesh)?,
                    render_mesh,
                )
                || !uses_cooked_positions(
                    pipelines.get_render_pipeline_descriptor(source.cached_pipeline),
                    &render_mesh.layout.0,
                )
            {
                continue;
            }
            let material = if source.command == stock.opaque.stock.depth_only {
                replay.empty_group
            } else {
                if stock.models.bound_material_slot(target.storage)
                    != Some(target_material.binding.slot)
                {
                    continue;
                }
                material_instances.bind_group(
                    item.main_entity(),
                    prepared,
                    replay.material_allocators,
                )?
            };
            let vertex_offset = u64::from(vertex.range.start)
                .checked_mul(render_mesh.layout.0.layout().array_stride)?;
            return Some(Self {
                pipeline_id: source.cached_pipeline,
                pipeline: pipelines.get_render_pipeline(source.cached_pipeline)?,
                model,
                material,
                vertex: vertex.buffer,
                vertex_offset,
                index: index.buffer,
                index_format,
                indices,
                instances,
            });
        }
        None
    }

    fn record<'a>(&'a self, replay: &RigidShadowReplay<'a>, pass: &mut TrackedRenderPass<'a>) {
        pass.set_item_pipeline(self.pipeline_id, self.pipeline);
        pass.set_bind_group(0, replay.view_group, &replay.view_offsets);
        pass.set_bind_group(1, replay.empty_group, &[]);
        pass.set_bind_group(2, &self.model, &[]);
        pass.set_bind_group(3, self.material, &[]);
        pass.set_vertex_buffer(0, self.vertex.slice(self.vertex_offset..));
        pass.set_index_buffer(self.index.slice(..), self.index_format);
        pass.draw_indexed(self.indices.clone(), 0, self.instances.clone());
    }
}
