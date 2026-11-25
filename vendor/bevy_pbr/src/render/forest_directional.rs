//! Select whole current groups against a real stock directional phase. Both
//! the original phase and the shared replacement model stay ready to encode.

use super::*;
use crate::render::light::{StockShadowQueue, StockShadowQueueResult};
use crate::{
    CoveredShadowCasters, PreparedMaskedShadowDraw, SpecializedShadowMaterialPipelineCache,
    StaticMeshCanonicalRows, StaticMeshStockRoster,
};
use bevy_camera::visibility::RenderLayers;
use bevy_image::Image;
use bevy_mesh::Mesh3d;
use bevy_render::{
    render_phase::BinnedRenderPhaseType,
    render_resource::{Buffer, RenderPipeline},
    sync_world::MainEntityHashSet,
    texture::GpuImage,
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
    pub alpha: ForestDirectionalAlpha,
}

/// Shadow coverage uses the standard stock alpha program and current image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForestDirectionalAlpha {
    Opaque,
    Mask {
        image: AssetId<Image>,
        texture: TextureId,
        cutoff_bits: u32,
    },
}

/// The caller authenticates live placement, source bindings, and model recipe.
/// The render pass revalidates the actual directional phase before omitting it.
pub struct ForestDirectionalOffer {
    pub eye: MainEntity,
    pub sun: MainEntity,
    pub cascade: u32,
    pub clip_from_world: [u32; 16],
    pub primary: ForestDirectionalSelection,
    pub standby: Option<ForestDirectionalSelection>,
}

/// Every material group in a single spatial cut at one physical view.
pub struct ForestDirectionalSelection {
    pub groups: Box<[Arc<ForestDirectionalGroup>]>,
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
        let first = models.first()?;
        if sources.is_empty()
            || models
                .iter()
                .any(|m| m.source.material != first.source.material || m.alpha != first.alpha)
            || sources
                .iter()
                .any(|source| source.source.material != first.source.material)
        {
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
        self.stamped_frame(1)
    }

    pub fn refusal_frame(&self) -> Option<u32> {
        self.stamped_frame(2)
    }

    fn stamped_frame(&self, state: u64) -> Option<u32> {
        let stamp = self.0.load(Ordering::Acquire);
        (stamp & 3 == state).then(|| (stamp >> 2) as u32)
    }

    fn record(&self, frame: u32) {
        self.set(frame, 1);
    }

    pub fn refuse(&self, frame: u32) {
        self.set(frame, 2);
    }

    fn set(&self, frame: u32, state: u64) {
        let _ = self
            .0
            .try_update(Ordering::Release, Ordering::Relaxed, |previous| {
                let elapsed = frame.wrapping_sub((previous >> 2) as u32);
                (previous == 0 || elapsed <= i32::MAX as u32)
                    .then_some((u64::from(frame) << 2) | state)
            });
    }
}

#[cfg(test)]
mod tests {
    use super::ForestDirectionalReceipt;

    #[test]
    fn late_completion_cannot_reactivate_a_refused_cut() {
        let receipt = ForestDirectionalReceipt::default();
        receipt.record(u32::MAX);
        assert_eq!(receipt.frame(), Some(u32::MAX));

        receipt.refuse(0);
        receipt.record(u32::MAX);
        assert_eq!(receipt.refusal_frame(), Some(0));
        assert_eq!(receipt.frame(), None);

        receipt.record(1);
        assert_eq!(receipt.frame(), Some(1));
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
        exact: Option<&CoveredShadowCasters>,
    ) -> Option<PreparedForestDirectional<'w>> {
        if self.offers.is_empty() {
            return None;
        }
        let stamp = ShadowOverlayView::current(world, view)?;
        if world
            .get_resource::<crate::ShadowMaskBypass>()
            .is_some_and(|bypass| bypass.view == Some(stamp.retained))
            || world
                .get_resource::<StaticMeshShadowLods>()
                .is_some_and(|lods| lods.has_receiver_refinement(view, stamp.frame))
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
            masked_groups: 0,
            checks: 0,
            prepare_us: 0,
        };
        let mut candidates = 0;
        for offer in offers {
            let mut qualify = |selection: &'w ForestDirectionalSelection| {
                let count = selection
                    .groups
                    .iter()
                    .map(|g| g.sources.len())
                    .sum::<usize>();
                if self.max_source_draws - prepared.checks < count {
                    return None;
                }
                candidates += 1;
                prepared.checks += count;
                let choice = (|| {
                    let mut draw = PreparedSelection::default();
                    let mut seen = MainEntityHashSet::default();
                    for group in &selection.groups {
                        if group.sources.iter().any(|member| {
                            !seen.insert(member.main) || prepared.covered.contains_key(&member.main)
                        }) {
                            return None;
                        }
                        if let Some(exact) = exact {
                            let covered = group
                                .sources
                                .iter()
                                .filter(|member| exact.get(&member.main) == Some(&member.render))
                                .count();
                            if covered == group.sources.len() {
                                continue;
                            }
                            if covered != 0 {
                                return None;
                            }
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
                                // The static group's own prepared rows supply the physical range.
                                let item = Shadow {
                                    batch_set_key: batch,
                                    bin_key: bin,
                                    representative_entity: (member.render, member.main),
                                    batch_range: 0..1,
                                    extra_index: PhaseItemExtraIndex::None,
                                };
                                Original::resolve(
                                    world,
                                    &prepared.stamp,
                                    &stock,
                                    item,
                                    member.source,
                                )
                            })
                            .collect::<Option<Vec<_>>>()?;
                        for original in &originals {
                            draw.stock_indices =
                                draw.stock_indices.checked_add(original.index_references)?;
                        }
                        for model in &group.models {
                            let proxy = PreparedDraw::new(
                                world,
                                &stock,
                                &prepared.replay,
                                model,
                                &originals,
                            )?;
                            draw.proxy_indices = draw.proxy_indices.checked_add(
                                (proxy.indices.len() as u64)
                                    .checked_mul(proxy.instances.len() as u64)?,
                            )?;
                            draw.draws.push(proxy);
                        }
                        draw.covered.extend(
                            group
                                .sources
                                .iter()
                                .map(|member| (member.main, member.render)),
                        );
                        draw.masked_groups += usize::from(matches!(
                            group.models[0].alpha,
                            ForestDirectionalAlpha::Mask { .. }
                        ));
                    }
                    (draw.draws.len() < draw.covered.len()
                        && draw.proxy_indices < draw.stock_indices)
                        .then_some(draw)
                })();
                if choice.is_none() {
                    selection.receipt.refuse(prepared.stamp.frame);
                }
                choice.map(|choice| (choice, selection.receipt.clone()))
            };
            let Some((choice, receipt)) =
                qualify(&offer.primary).or_else(|| offer.standby.as_ref().and_then(qualify))
            else {
                continue;
            };
            prepared.stock_indices = prepared.stock_indices.checked_add(choice.stock_indices)?;
            prepared.proxy_indices = prepared.proxy_indices.checked_add(choice.proxy_indices)?;
            prepared.draws.extend(choice.draws);
            prepared.covered.extend(choice.covered);
            prepared.receipts.push(receipt);
            prepared.masked_groups += choice.masked_groups;
        }
        prepared.prepare_us = started.elapsed().as_micros() as u64;
        tracing::debug!(frame = prepared.stamp.frame, ?prepared.stamp.retained,
            candidates, checked_stock_draws = prepared.checks,
            admitted = prepared.receipts.len(), prepare_us = prepared.prepare_us,
            "directional forest preparation");
        (!prepared.draws.is_empty()).then_some(prepared)
    }
}

#[derive(Default)]
struct PreparedSelection<'w> {
    covered: MainEntityHashMap<Entity>,
    draws: Vec<PreparedDraw<'w>>,
    stock_indices: u64,
    proxy_indices: u64,
    masked_groups: usize,
}

pub(in crate::render) struct PreparedForestDirectional<'w> {
    replay: RigidShadowReplay<'w>,
    stamp: ShadowOverlayView,
    covered: MainEntityHashMap<Entity>,
    draws: Vec<PreparedDraw<'w>>,
    receipts: Vec<Arc<ForestDirectionalReceipt>>,
    stock_indices: u64,
    proxy_indices: u64,
    masked_groups: usize,
    checks: usize,
    prepare_us: u64,
}

impl PreparedForestDirectional<'_> {
    pub(in crate::render) fn completion(&self) -> impl FnOnce() + Send + 'static {
        let receipts = self.receipts.clone();
        let frame = self.stamp.frame;
        move || {
            for receipt in receipts {
                receipt.record(frame);
            }
        }
    }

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
        pass.begin_fragment_proxy_suffix();
        for draw in &self.draws {
            draw.record(&self.replay, pass);
        }
        if result.is_ok() {
            debug_assert_eq!(omitted, self.covered.len());
        }
        tracing::debug!(
            frame = self.stamp.frame, ?self.stamp.retained, shadow_view = ?self.stamp.view,
            checked_stock_draws = self.checks, omitted_stock_draws = omitted,
            physical_proxy_draws = self.draws.len(),
            omitted_stock_indices = self.stock_indices, proxy_indices = self.proxy_indices,
            masked_groups = self.masked_groups,
            prepare_us = self.prepare_us, encode_us = started.elapsed().as_micros() as u64,
            "current directional forest physical cut"
        );
        result.map(|_| ())
    }
}

struct Original {
    item: Shadow,
    material: AssetId<StandardMaterial>,
    effective_mesh: AssetId<Mesh>,
    index_references: u64,
    mask: Option<PreparedMaskedShadowDraw>,
}

impl Original {
    fn resolve(
        world: &World,
        view: &ShadowOverlayView,
        stock: &ShadowDepthSeedDraws<'_>,
        item: Shadow,
        source: OpaqueShadowSource,
    ) -> Option<Self> {
        let material = stock
            .opaque
            .prepared_materials?
            .get(source.material.untyped())?;
        let (effective_mesh, indices, mask) = match material.properties.alpha_mode {
            AlphaMode::Opaque => {
                let draw = stock.opaque(&item, source)?;
                (draw.effective_mesh, draw.indices.len(), None)
            }
            AlphaMode::Mask(_) => {
                let draw = PreparedMaskedShadowDraw::resolved(
                    world,
                    view,
                    &item,
                    PreparedBinnedItemKind::Unbatchable,
                )?;
                if draw.mesh != source.mesh
                    || draw.material != source.material
                    || draw.instances.len() != source.members as usize
                {
                    return None;
                }
                (draw.effective_mesh, draw.indices.len(), Some(draw))
            }
            _ => return None,
        };
        if !indices.is_multiple_of(3) {
            return None;
        }
        let index_references = (indices as u64).checked_mul(u64::from(source.members))?;
        Some(Self {
            item,
            material: source.material,
            effective_mesh,
            index_references,
            mask,
        })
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
        world: &'w World,
        stock: &ShadowDepthSeedDraws<'w>,
        replay: &RigidShadowReplay<'w>,
        target: &ForestDirectionalModel,
        originals: &[Original],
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
        if !target_material.properties.shadows_enabled {
            return None;
        }
        let alpha = match target.alpha {
            ForestDirectionalAlpha::Opaque
                if target_material.properties.alpha_mode == AlphaMode::Opaque =>
            {
                None
            }
            ForestDirectionalAlpha::Mask {
                image,
                texture,
                cutoff_bits,
            } => {
                let mask = target_material.standard_shadow_mask()?;
                if mask.image != image || mask.cutoff_bits != cutoff_bits {
                    return None;
                }
                let gpu = world.get_resource::<RenderAssets<GpuImage>>()?.get(image)?;
                let (view, sampler) =
                    target_material.standard_base_color_binding(replay.material_allocators)?;
                if gpu.texture.id() != texture
                    || gpu.texture_view.id() != view
                    || gpu.sampler.id() != sampler
                {
                    return None;
                }
                Some((image, view, sampler, cutoff_bits))
            }
            _ => return None,
        };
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
        if count == 0 || !count.is_multiple_of(3) || indices.end > index.range.end {
            return None;
        }
        if originals.iter().any(|source| {
            source.material != target.source.material
                || source.mask.as_ref().map(|mask| {
                    (
                        mask.image,
                        mask.texture_view,
                        mask.sampler,
                        mask.cutoff_bits,
                    )
                }) != alpha
        }) {
            return None;
        }
        for source in originals {
            let item = &source.item;
            let pipeline = item.batch_set_key.pipeline;
            if !crate::render::mesh::compatible_static_layout(
                meshes.get(source.effective_mesh)?,
                render_mesh,
            ) || !uses_cooked_positions(
                pipelines.get_render_pipeline_descriptor(pipeline),
                &render_mesh.layout.0,
            ) {
                continue;
            }
            let material = if item.draw_function() == stock.opaque.stock.depth_only {
                replay.empty_group
            } else {
                if stock.models.bound_material_slot(target.storage)
                    != Some(target_material.binding.slot)
                {
                    continue;
                }
                let material = material_instances.bind_group(
                    item.main_entity(),
                    prepared,
                    replay.material_allocators,
                )?;
                if source
                    .mask
                    .as_ref()
                    .is_some_and(|mask| material.id() != mask.material_binding)
                {
                    continue;
                }
                material
            };
            let vertex_offset = u64::from(vertex.range.start)
                .checked_mul(render_mesh.layout.0.layout().array_stride)?;
            return Some(Self {
                pipeline_id: pipeline,
                pipeline: pipelines.get_render_pipeline(pipeline)?,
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
