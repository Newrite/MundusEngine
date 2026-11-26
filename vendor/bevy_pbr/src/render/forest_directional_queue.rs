//! Frame-local ownership of spatial shadow draws. QueueMeshes commits a whole
//! selection or leaves its current visible sources with the ordinary phase.
use super::*;
use bevy_ecs::{
    entity::EntityHashMap,
    system::{SystemParamItem, lifetimeless::SRes},
};
use bevy_render::{
    camera::MipBias,
    render_phase::{InputUniformIndex, RenderCommand, RenderCommandResult},
};
use std::sync::atomic::AtomicBool;

/// A producer will refine primary C3 source groups after queueing.
#[derive(Resource)]
pub struct LateDirectionalShadowRefinement;

struct Draw {
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    model: BindGroup,
    material: BindGroup,
    vertex: Buffer,
    vertex_offset: u64,
    index: Buffer,
    format: IndexFormat,
    indices: Range<u32>,
    instances: Range<u32>,
}

#[derive(Default, Debug)]
struct CanopyAdmission {
    offered: usize,
    admitted: usize,
    white_placeholder_admitted: usize,
    over_budget: usize,
    outside_quality: usize,
    source_or_index_cost: usize,
    waiting_geometry: usize,
    waiting_mask_binding: usize,
    clipped_cohorts: usize,
    conflicting_canopies: usize,
    retained_incumbent: usize,
    displaced_incumbents: usize,
}

struct CanopyDraw {
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    resident: Arc<canopy::Resident>,
}

enum SelectionDraws {
    Forest(Vec<Draw>),
    Canopy(CanopyDraw),
}

struct Selection {
    carrier: (Entity, MainEntity),
    batch: crate::ShadowBatchSetKey,
    bin: ShadowBinKey,
    draws: SelectionDraws,
    stock_indices: u64,
    receipt: Arc<ForestDirectionalReceipt>,
    issued: AtomicBool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ShadowSavings {
    indices: u64,
    // One ordinary command per unbatchable source before optional stock-run merging.
    stock_equivalent_draws: usize,
}

impl ShadowSavings {
    fn improves(self, incumbent: Self) -> bool {
        self.indices > incumbent.indices
            && self.stock_equivalent_draws >= incumbent.stock_equivalent_draws
    }

    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            indices: self.indices.checked_add(other.indices)?,
            stock_equivalent_draws: self
                .stock_equivalent_draws
                .checked_add(other.stock_equivalent_draws)?,
        })
    }
}

#[derive(Default)]
struct IncumbentCuts {
    carriers: MainEntityHashMap<MainEntity>,
    selections: MainEntityHashMap<(Vec<MainEntity>, ShadowSavings)>,
}

impl IncumbentCuts {
    fn record(
        &mut self,
        carrier: MainEntity,
        sources: CoveredShadowCasters,
        savings: ShadowSavings,
    ) {
        let sources: Vec<_> = sources.into_keys().collect();
        self.carriers
            .extend(sources.iter().map(|&source| (source, carrier)));
        self.selections.insert(carrier, (sources, savings));
    }

    /// Each legacy cut has one carrier and receipt. If any exact pair overlaps,
    /// compare against that whole cut, including members that would return to stock.
    fn conflicting(
        &self,
        covered: &CoveredShadowCasters,
        sources: &CoveredShadowCasters,
    ) -> Option<(MainEntityHashSet, ShadowSavings)> {
        let mut carriers = MainEntityHashSet::default();
        let mut savings = ShadowSavings::default();
        for (&main, &render) in sources {
            if let Some(&current) = covered.get(&main) {
                if current != render {
                    return None;
                }
                // A previously selected canopy owns this pair when there is no
                // legacy carrier. It stays selected.
                let &carrier = self.carriers.get(&main)?;
                if carriers.insert(carrier) {
                    savings = savings.checked_add(self.selections.get(&carrier)?.1)?;
                }
            }
        }
        Some((carriers, savings))
    }

    fn remove(&mut self, carrier: MainEntity, covered: &mut CoveredShadowCasters) {
        if let Some((sources, _)) = self.selections.remove(&carrier) {
            for main in sources {
                self.carriers.remove(&main);
                covered.remove(&main);
            }
        }
    }
}

pub(crate) struct View {
    ownership: Ownership,
    view_group: BindGroup,
    view_offset: u32,
    empty_group: BindGroup,
    pub(crate) covered: Arc<CoveredShadowCasters>,
    selections: MainEntityHashMap<Selection>,
}

struct Ownership {
    frame: u32,
    committed: bool,
    refused: Vec<Arc<ForestDirectionalReceipt>>,
}

impl Ownership {
    fn commit(&mut self, frame: u32, available: bool) -> bool {
        self.committed = self.frame == frame && available;
        if self.committed {
            for receipt in &self.refused {
                receipt.refuse(frame);
            }
        }
        self.committed
    }
}

impl View {
    pub(crate) fn queue(&self, phase: &mut BinnedRenderPhase<Shadow>) {
        for selection in self.selections.values() {
            phase.add(
                selection.batch.clone(),
                selection.bin.clone(),
                selection.carrier,
                InputUniformIndex(0),
                BinnedRenderPhaseType::NonMesh,
            );
        }
    }
    pub(crate) fn carriers(&self) -> impl Iterator<Item = MainEntity> + '_ {
        self.selections.keys().copied()
    }
    pub(crate) fn begin_pass(&self) {
        for selection in self.selections.values() {
            selection.issued.store(false, Ordering::Release);
        }
    }
    pub(crate) fn completion(
        &self,
        view: Entity,
        counts: Option<&DrawCommandCensus>,
    ) -> Option<impl FnOnce() + Send + 'static> {
        let receipts: Vec<_> = self
            .selections
            .values()
            .filter(|s| s.issued.load(Ordering::Acquire))
            .map(|s| s.receipt.clone())
            .collect();
        let frame = self.ownership.frame;
        if tracing::enabled!(tracing::Level::DEBUG) {
            let omitted_indices = self
                .selections
                .values()
                .filter(|s| s.issued.load(Ordering::Acquire))
                .map(|s| s.stock_indices)
                .sum::<u64>();
            let (draws, indices) = self
                .selections
                .values()
                .filter(|s| s.issued.load(Ordering::Acquire))
                .map(|selection| match &selection.draws {
                    SelectionDraws::Forest(draws) => (
                        draws.len(),
                        draws
                            .iter()
                            .map(|draw| draw.indices.len() as u64 * draw.instances.len() as u64)
                            .sum::<u64>(),
                    ),
                    SelectionDraws::Canopy(draw) => (1, u64::from(draw.resident.index_count)),
                })
                .fold((0, 0), |(count, indices), (added_count, added_indices)| {
                    (count + added_count, indices + added_indices)
                });
            let canopy_draws = self
                .selections
                .values()
                .filter(|s| {
                    matches!(s.draws, SelectionDraws::Canopy(_)) && s.issued.load(Ordering::Acquire)
                })
                .count();
            tracing::debug!(
                frame,
                ?view,
                queued_sources_excluded = self.covered.len(),
                phase_items_queued = self.selections.len(),
                phase_items_issued = receipts.len(),
                phase_draws = counts.map_or(0, |counts| counts.draws),
                raw_pass_accesses = counts.map_or(0, |counts| counts.raw_accesses),
                omitted_stock_indices = omitted_indices,
                physical_proxy_draws = draws,
                proxy_indices = indices,
                canopy_draws,
                "queued directional forest physical cut"
            );
        }
        (!receipts.is_empty()).then_some(move || {
            for receipt in receipts {
                receipt.record(frame);
            }
        })
    }
}

/// The frame's sealed per-view HLOD draws and the stock entity pairs they own.
#[derive(Resource, Default)]
pub struct QueuedDirectionalForest(EntityHashMap<View>);

impl QueuedDirectionalForest {
    pub(crate) fn committed(&self, view: Entity, frame: u32) -> Option<&View> {
        self.0
            .get(&view)
            .filter(|plan| plan.ownership.frame == frame && plan.ownership.committed)
    }

    pub(crate) fn commit(&mut self, view: Entity, frame: u32, available: bool) -> Option<&View> {
        let plan = self.0.get_mut(&view)?;
        plan.ownership.commit(frame, available).then_some(plan)
    }

    pub(crate) fn prepare(world: &mut World) {
        let mut queued = world.remove_resource::<Self>().unwrap_or_default();
        let mut previous = std::mem::take(&mut queued.0);
        let mut canopy_geometry = world.remove_resource::<ForestCanopyGeometry>();
        let mut views = world.query_filtered::<Entity, (
            With<DirectionalShadowLayer>,
            With<NoIndirectDrawing>,
            Without<TemporalJitter>,
            Without<MotionVectorPrepass>,
            Without<OcclusionCulling>,
        )>();
        let mut retained_eyes =
            world.query_filtered::<&MainEntity, With<crate::PlanarDepthRetention>>();
        let retained_eyes: MainEntityHashSet = retained_eyes.iter(world).copied().collect();
        let cuts = world.resource::<ForestDirectionalCuts>();
        if let Some(geometry) = canopy_geometry.as_mut() {
            geometry.begin(
                world,
                cuts.canopies
                    .iter()
                    .map(ForestDirectionalCanopyOffer::fingerprint),
            );
        }
        if (!cuts.offers.is_empty() || !cuts.canopies.is_empty())
            && world
                .get_resource::<ForestDirectionalOrder>()
                .is_none_or(|order| *order == ForestDirectionalOrder::Suffix)
        {
            for entity in views.iter(world) {
                let Some(stamp) = ShadowOverlayView::current(world, entity) else {
                    continue;
                };
                if stamp
                    .retained
                    .auxiliary_entity
                    .is_some_and(|eye| retained_eyes.contains(&eye))
                    || world
                        .get_resource::<crate::ShadowMaskBypass>()
                        .is_some_and(|b| b.view == Some(stamp.retained))
                    || world
                        .get_resource::<crate::ShadowLayerDrawProbe>()
                        .is_some_and(|p| p.observes(&stamp))
                    || world
                        .get::<MipBias>(entity)
                        .is_some_and(|bias| bias.0 != 0.)
                {
                    continue;
                }
                if let Some(mut view) =
                    Self::prepare_view(world, cuts, &stamp, canopy_geometry.as_mut())
                {
                    if let Some(prior) = previous.remove(&entity)
                        && prior.covered == view.covered
                    {
                        view.covered = prior.covered;
                    }
                    queued.0.insert(entity, view);
                }
            }
        }
        drop(previous);
        if let Some(geometry) = canopy_geometry {
            world.insert_resource(geometry);
        }
        world.insert_resource(queued);
    }

    fn prepare_view(
        world: &World,
        cuts: &ForestDirectionalCuts,
        stamp: &ShadowOverlayView,
        canopy_geometry: Option<&mut ForestCanopyGeometry>,
    ) -> Option<View> {
        let mut offers = cuts
            .offers_for(stamp.retained, stamp.clip_from_world)
            .peekable();
        let mut canopies = cuts
            .canopies_for(stamp.retained, stamp.clip_from_world)
            .peekable();
        if offers.peek().is_none() && canopies.peek().is_none() {
            return None;
        }
        let prepass_bindings = world.get_resource::<PrepassViewBindGroup>()?;
        if prepass_bindings.no_motion_frame != Some(stamp.frame) {
            return None;
        }
        let view_offset = world.get::<ViewUniformOffset>(stamp.view)?.offset;
        let view_group = prepass_bindings.no_motion_vectors.as_ref()?;
        let lods = world.get_resource::<StaticMeshShadowLods>();
        if lods.is_some_and(|lods| lods.primary_current(stamp.view, stamp.frame))
            && world.contains_resource::<LateDirectionalShadowRefinement>()
        {
            return None;
        }
        let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(stamp.view)?
        else {
            return None;
        };
        let (_, visibility) = world
            .get::<RenderShadowMapVisibleEntities>(*light_entity)?
            .subviews
            .get(&stamp.retained)?;
        let visible = visibility.get::<Mesh3d>()?;
        let layers = world.get::<RenderLayers>(stamp.view)?;
        let specialized = world
            .get_resource::<SpecializedShadowMaterialPipelineCache>()?
            .get(&stamp.retained)?;
        let inputs = StockShadowQueue {
            meshes: world.get_resource()?,
            materials: world.get_resource()?,
            material_instances: world.get_resource()?,
            allocator: world.get_resource()?,
            preprocessing: world.get_resource()?,
        };
        let commands = StockCommands::get(world)?;
        let command = world
            .get_resource::<DrawFunctions<Shadow>>()?
            .read()
            .get_id::<DrawQueuedDirectionalForest>()?;
        let meshes: &RenderAssets<RenderMesh> = world.get_resource()?;
        let models: &StaticMeshInstanceBuffers = world.get_resource()?;
        let pipelines: &PipelineCache = world.get_resource()?;
        let paired = world.get_resource::<PairedShadowCards>();
        let compact = world.get_resource::<crate::CompactShadowGeometry>();
        let ready_opaque_indices = |main: MainEntity,
                                    source: OpaqueShadowSource,
                                    batch: &crate::ShadowBatchSetKey,
                                    material: &PreparedMaterial| {
            if paired.is_some_and(|cards| cards.may_own_at_draw(stamp.retained, source.mesh)) {
                return None;
            }
            let target = lods?.opaque_caster(
                stamp.view, main, source.mesh, source.material.untyped(), models,
            )?;
            compact?.ready_opaque_caster_indices(
                target, meshes.get(target)?, batch, material, pipelines,
            )
        };
        let allocators: &MaterialBindGroupAllocators = world.get_resource()?;
        let prepass = world
            .get_resource::<PrepassPipeline>()?
            .default_prepass_shader
            .id();
        let empty = &prepass_bindings.empty_bind_group;
        let mut covered = CoveredShadowCasters::default();
        let mut selections = MainEntityHashMap::default();
        let mut refused = Vec::new();
        let mut remaining = cuts.max_source_draws;
        // Reserve the ordinary choices' usual check grant before trying canopies.
        let offers_canopy = canopies.peek().is_some();
        let projection = offers_canopy
            .then(|| canopy::CanopyProjection::current(world, stamp))
            .flatten();
        let mut incumbents =
            (canopy_geometry.is_some() && projection.is_some()).then(IncumbentCuts::default);
        let fragment_probe = world
            .get_resource::<crate::ShadowFragmentProbe>()
            .is_some_and(|probe| probe.matches(stamp));
        for offer in offers.filter(|_| !fragment_probe) {
            for choice in core::iter::once(&offer.primary).chain(offer.standby.iter()) {
                let checks = choice.groups.iter().map(|g| g.sources.len()).sum::<usize>();
                if checks > remaining {
                    continue;
                }
                remaining -= checks;
                let candidate = (|| {
                    let mut sources = CoveredShadowCasters::default();
                    let mut draws = Vec::new();
                    let mut carrier = None;
                    let mut stock_indices = 0u64;
                    let mut proxy_indices = 0u64;
                    for group in &choice.groups {
                        let first = group.models.first()?;
                        let material = inputs.materials.get(first.source.material.untyped())?;
                        if !material.properties.shadows_enabled {
                            return None;
                        }
                        match first.alpha {
                            ForestDirectionalAlpha::Opaque
                                if material.properties.alpha_mode == AlphaMode::Opaque => {}
                            ForestDirectionalAlpha::Mask {
                                image,
                                texture,
                                cutoff_bits,
                            } => {
                                let mask = material.standard_shadow_mask()?;
                                let gpu =
                                    world.get_resource::<RenderAssets<GpuImage>>()?.get(image)?;
                                if mask.image != image
                                    || mask.cutoff_bits != cutoff_bits
                                    || gpu.texture.id() != texture
                                    || material.standard_base_color_binding(allocators)?
                                        != (gpu.texture_view.id(), gpu.sampler.id())
                                {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                        let mut bindings = Vec::new();
                        for member in &group.sources {
                            if covered.contains_key(&member.main)
                                || sources.insert(member.main, member.render).is_some()
                                || !visible.entity_pair_is_visible(member.render, member.main)
                                || models.direct_shadow_source_with_poses(
                                    member.main,
                                    member.poses.as_ref()?,
                                )? != member.source
                                || inputs.material_instances.mesh_material(member.main)?
                                    != member.source.material.untyped()
                            {
                                return None;
                            }
                            let StockShadowQueueResult::Ready(
                                mut batch,
                                bin,
                                _,
                                BinnedRenderPhaseType::UnbatchableMesh,
                            ) = inputs.classify(member.main, specialized, layers)
                            else {
                                return None;
                            };
                            if bin.asset_id != member.source.mesh.untyped() {
                                return None;
                            }
                            // Only compare against a current asset LOD map. A later per-view selector
                            // retains the ordinary phase until it can publish its choices before Queue.
                            let effective = match lods {
                                Some(lods) => {
                                    let ordinary = lods.queue_candidate(
                                        stamp.view, stamp.frame, member.source.mesh,
                                    )?;
                                    let material = member.source.material.untyped();
                                    if inputs.materials.get(material)?.properties.alpha_mode
                                        == AlphaMode::Opaque
                                    {
                                        lods.opaque_replacement(
                                            stamp.view, member.main, member.source.mesh, material,
                                            models, meshes, inputs.allocator,
                                        ).map_or(ordinary, |geometry| geometry.id)
                                    } else {
                                        ordinary
                                    }
                                }
                                None => member.source.mesh,
                            };
                            let mesh = meshes.get(effective)?;
                            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info
                            else {
                                return None;
                            };
                            let count = match first.alpha {
                                ForestDirectionalAlpha::Opaque => {
                                    if world
                                        .get_resource::<crate::CompactShadowGeometry>()
                                        .is_some_and(|owner| {
                                            owner.reserves_generated_directional(
                                                stamp.view,
                                                effective,
                                                member.main,
                                                batch.pipeline,
                                                models,
                                            )
                                        })
                                    {
                                        return None;
                                    }
                                    count
                                }
                                ForestDirectionalAlpha::Mask { .. } => {
                                    if let Some(cards) = paired.filter(|cards| {
                                        cards.may_own_at_draw(stamp.retained, effective)
                                    }) {
                                        cards.category_c2_stock_index_floor(
                                            stamp.retained,
                                            effective,
                                            count,
                                        )?
                                    } else {
                                        ready_opaque_indices(member.main, member.source, &batch, material)
                                            .map_or(count, |indices| indices.min(count))
                                    }
                                }
                            };
                            stock_indices = stock_indices
                                .checked_add(u64::from(count) * u64::from(member.source.members))?;
                            let desc = pipelines.get_render_pipeline_descriptor(batch.pipeline);
                            let binding = if batch.draw_function == commands.depth_only {
                                empty
                            } else if batch.draw_function == commands.material
                                && models.bound_material_slot(member.main)
                                    == Some(material.binding.slot)
                            {
                                inputs.material_instances.bind_group(
                                    member.main,
                                    inputs.materials,
                                    allocators,
                                )?
                            } else {
                                return None;
                            };
                            match first.alpha {
                                ForestDirectionalAlpha::Opaque
                                    if stock_rigid_depth_pipeline(desc, prepass)
                                        && desc.primitive.cull_mode == Some(Face::Back) => {}
                                ForestDirectionalAlpha::Mask { .. }
                                    if batch.draw_function == commands.material
                                        && batch.material_bind_group_index
                                            == Some(material.binding.group.0)
                                        && (matches!(
                                            allocators.get(&TypeId::of::<StandardMaterial>())?,
                                            MaterialBindGroupAllocator::Bindless(_)
                                        ) == desc
                                            .vertex
                                            .shader_defs
                                            .contains(&"BINDLESS".into()))
                                        && PairedShadowCards::stock_mask_pipeline(desc)
                                        && supported_shadow_raster(desc)
                                        && desc.primitive.cull_mode == Some(Face::Back)
                                        && crate::render::mesh::mask_vertex_offsets(mesh, desc)
                                            .is_some() => {}
                                _ => return None,
                            }
                            let pipeline = pipelines.get_render_pipeline(batch.pipeline)?;
                            if !bindings
                                .iter()
                                .any(|(id, m, _, _)| *id == batch.pipeline && *m == effective)
                            {
                                bindings.push((batch.pipeline, effective, pipeline, binding));
                            }
                            if carrier.is_none() {
                                batch.draw_function = command;
                                carrier = Some(((member.render, member.main), batch, bin));
                            }
                        }
                        for model in &group.models {
                            let (group_binding, instances) = models.opaque_packet_rows(
                                model.storage,
                                &model.poses,
                                model.source,
                            )?;
                            if instances.len() != model.canonical.row_count() as usize
                                || models.bound_material_slot(model.storage)
                                    != Some(material.binding.slot)
                            {
                                return None;
                            }
                            let geom = ShadowDrawGeometry::get(
                                model.source.mesh,
                                meshes,
                                inputs.allocator,
                            )?;
                            let (mesh, vertex, index) = geom.stock_indexed()?;
                            let RenderMeshBufferInfo::Indexed {
                                count,
                                index_format,
                            } = mesh.buffer_info
                            else {
                                return None;
                            };
                            let end = index.range.start.checked_add(count)?;
                            if count == 0
                                || !count.is_multiple_of(3)
                                || end > index.range.end
                                || vertex.range.len() < mesh.vertex_count as usize
                            {
                                return None;
                            }
                            let &(pipeline_id, _, pipeline, binding) =
                                bindings.iter().find(|(id, source, _, _)| {
                                    let desc = pipelines.get_render_pipeline_descriptor(*id);
                                    meshes.get(*source).is_some_and(|source| {
                                        crate::render::mesh::compatible_static_layout(source, mesh)
                                    }) && uses_cooked_positions(desc, &mesh.layout.0)
                                        && (matches!(model.alpha, ForestDirectionalAlpha::Opaque)
                                            || crate::render::mesh::mask_vertex_offsets(mesh, desc)
                                                .is_some())
                                })?;
                            proxy_indices = proxy_indices
                                .checked_add(u64::from(count) * instances.len() as u64)?;
                            draws.push(Draw {
                                pipeline_id,
                                pipeline: pipeline.clone(),
                                model: group_binding,
                                material: binding.clone(),
                                vertex: vertex.buffer.clone(),
                                vertex_offset: u64::from(vertex.range.start)
                                    .checked_mul(mesh.layout.0.layout().array_stride)?,
                                index: index.buffer.clone(),
                                format: index_format,
                                indices: index.range.start..end,
                                instances,
                            });
                        }
                    }
                    let (pair, batch, bin) = carrier?;
                    let savings = ShadowSavings {
                        indices: stock_indices.checked_sub(proxy_indices)?,
                        stock_equivalent_draws: sources.len().checked_sub(draws.len())?,
                    };
                    (savings.stock_equivalent_draws != 0 && savings.indices != 0).then_some((
                        sources,
                        Selection {
                            carrier: pair,
                            batch,
                            bin,
                            draws: SelectionDraws::Forest(draws),
                            stock_indices,
                            receipt: choice.receipt.clone(),
                            issued: AtomicBool::new(false),
                        },
                        savings,
                    ))
                })();
                if let Some((sources, selection, savings)) = candidate {
                    if let Some(incumbents) = &mut incumbents {
                        covered.extend(sources.iter().map(|(&main, &render)| (main, render)));
                        incumbents.record(selection.carrier.1, sources, savings);
                    } else {
                        covered.extend(sources);
                    }
                    selections.insert(selection.carrier.1, selection);
                    break;
                }
                refused.push(choice.receipt.clone());
            }
        }
        let mut canopy_admission = CanopyAdmission::default();
        if let Some(owner) = canopy_geometry
            && let Some(projection) = projection
            && let Some(incumbents) = &mut incumbents
            && let Some((pipeline_id, pipeline)) = owner.pipeline(world)
            && let Some(device) = world.get_resource::<RenderDevice>()
        {
            let mut source_meshes = std::collections::BTreeMap::new();
            for offer in canopies {
                canopy_admission.offered += 1;
                let canopy = &offer.canopy;
                let checks = canopy
                    .sources
                    .iter()
                    .map(|s| s.members.len())
                    .sum::<usize>();
                if !canopy.eligible(projection) {
                    canopy_admission.outside_quality += 1;
                    continue;
                }
                if checks > remaining {
                    canopy_admission.over_budget += 1;
                    continue;
                }
                remaining -= checks;
                let waiting_before =
                    canopy_admission.waiting_geometry + canopy_admission.waiting_mask_binding;
                let prepared = (|| {
                    let mut sources = CoveredShadowCasters::default();
                    let mut carrier = None;
                    let mut stock_indices = 0u64;
                    let mut uses_white_placeholder = false;
                    for source in &canopy.sources {
                        let mut surviving = source
                            .members
                            .iter()
                            .filter(|member| {
                                visible.entity_pair_is_visible(member.render, member.main)
                            })
                            .peekable();
                        if surviving.peek().is_none() {
                            canopy_admission.clipped_cohorts += 1;
                            continue;
                        }
                        if !layers.intersects(&source.layers) {
                            return None;
                        }
                        let (image, texture) = match source.mask_binding {
                            ForestCanopyMaskBinding::Authored { image, texture } => {
                                (image, Some(texture))
                            }
                            ForestCanopyMaskBinding::WhitePlaceholder => {
                                uses_white_placeholder = true;
                                (AssetId::default(), None)
                            }
                            ForestCanopyMaskBinding::Pending => {
                                canopy_admission.waiting_mask_binding += 1;
                                return None;
                            }
                        };
                        let material_id = source.members.first()?.source.material;
                        let material = inputs.materials.get(material_id.untyped())?;
                        let mask = material.standard_shadow_mask()?;
                        let gpu = world.get_resource::<RenderAssets<GpuImage>>()?.get(image)?;
                        if !material.properties.shadows_enabled
                            || mask.image != image
                            || mask.cutoff_bits != source.cutoff_bits
                            || texture.is_some_and(|texture| gpu.texture.id() != texture)
                            || material.standard_base_color_binding(allocators)?
                                != (gpu.texture_view.id(), gpu.sampler.id())
                        {
                            return None;
                        }
                        for member in surviving {
                            if sources.insert(member.main, member.render).is_some()
                                || models.direct_shadow_source_with_poses(
                                    member.main,
                                    member.poses.as_ref()?,
                                )? != member.source
                                || inputs.material_instances.mesh_material(member.main)?
                                    != material_id.untyped()
                            {
                                return None;
                            }
                            let StockShadowQueueResult::Ready(
                                mut batch,
                                bin,
                                _,
                                BinnedRenderPhaseType::UnbatchableMesh,
                            ) = inputs.classify(member.main, specialized, layers)
                            else {
                                return None;
                            };
                            if bin.asset_id != member.source.mesh.untyped()
                                || batch.draw_function != commands.material
                                || batch.material_bind_group_index != Some(material.binding.group.0)
                                || models.bound_material_slot(member.main)
                                    != Some(material.binding.slot)
                            {
                                return None;
                            }
                            let effective = match lods {
                                Some(lods) => lods.queue_candidate(
                                    stamp.view,
                                    stamp.frame,
                                    member.source.mesh,
                                )?,
                                None => member.source.mesh,
                            };
                            if paired.is_some_and(|cards| {
                                cards.may_own_at_draw(stamp.retained, effective)
                            }) {
                                return None;
                            }
                            let count = *source_meshes
                                .entry((effective, batch.pipeline))
                                .or_insert_with(|| {
                                    let mesh = meshes.get(effective)?;
                                    let RenderMeshBufferInfo::Indexed { count, .. } =
                                        mesh.buffer_info
                                    else {
                                        return None;
                                    };
                                    let descriptor =
                                        pipelines.get_render_pipeline_descriptor(batch.pipeline);
                                    (PairedShadowCards::stock_mask_pipeline(descriptor)
                                        && supported_shadow_raster(descriptor)
                                        && descriptor.primitive.cull_mode == Some(Face::Back)
                                        && crate::render::mesh::mask_vertex_offsets(
                                            mesh, descriptor,
                                        )
                                        .is_some()
                                        && pipelines.get_render_pipeline(batch.pipeline).is_some())
                                    .then_some(count)
                                });
                            let count = count?;
                            let count = ready_opaque_indices(member.main, member.source, &batch, material)
                                .map_or(count, |alternate| alternate.min(count));
                            stock_indices = stock_indices
                                .checked_add(u64::from(count) * u64::from(member.source.members))?;
                            if carrier.is_none() {
                                batch.draw_function = command;
                                carrier = Some(((member.render, member.main), batch, bin));
                            }
                        }
                    }
                    let (pair, mut batch, bin) = carrier?;
                    let canopy_savings = ShadowSavings {
                        indices: stock_indices.checked_sub(u64::from(canopy.index_count()))?,
                        stock_equivalent_draws: sources.len().checked_sub(1)?,
                    };
                    let (displaced, incumbent_savings) =
                        incumbents.conflicting(&covered, &sources)?;
                    // The canopy records one proxy command. A displaced legacy
                    // selection always has at least one proxy command of its own.
                    let improves = canopy_savings.improves(incumbent_savings);
                    if !displaced.is_empty() {
                        canopy_admission.conflicting_canopies += 1;
                        canopy_admission.retained_incumbent += usize::from(!improves);
                        tracing::debug!(frame = stamp.frame, view = ?stamp.view,
                            conflicting_selections = displaced.len(), ?canopy_savings, ?incumbent_savings,
                            improves, "directional canopy conflict");
                    }
                    if !improves {
                        return None;
                    }
                    let Some(resident) = owner.resident(device, canopy) else {
                        canopy_admission.waiting_geometry += 1;
                        return None;
                    };
                    batch.pipeline = pipeline_id;
                    batch.material_bind_group_index = None;
                    Some((
                        sources,
                        Selection {
                            carrier: pair,
                            batch,
                            bin,
                            draws: SelectionDraws::Canopy(CanopyDraw {
                                pipeline_id,
                                pipeline: pipeline.clone(),
                                resident,
                            }),
                            stock_indices,
                            receipt: canopy.receipt.clone(),
                            issued: AtomicBool::new(false),
                        },
                        displaced,
                        uses_white_placeholder,
                    ))
                })();
                if let Some((sources, selection, displaced, uses_white_placeholder)) = prepared {
                    canopy_admission.admitted += 1;
                    canopy_admission.white_placeholder_admitted +=
                        usize::from(uses_white_placeholder);
                    canopy_admission.displaced_incumbents += displaced.len();
                    for carrier in displaced {
                        incumbents.remove(carrier, &mut covered);
                        selections.remove(&carrier);
                    }
                    covered.extend(sources);
                    selections.insert(selection.carrier.1, selection);
                } else if waiting_before
                    == canopy_admission.waiting_geometry + canopy_admission.waiting_mask_binding
                {
                    canopy_admission.source_or_index_cost += 1;
                }
            }
        }
        if offers_canopy {
            tracing::debug!(frame = stamp.frame, view = ?stamp.view, ?projection, ?canopy_admission,
                "directional canopy admission");
        }
        (!selections.is_empty()).then(|| View {
            ownership: Ownership {
                frame: stamp.frame,
                committed: false,
                refused,
            },
            view_group: view_group.clone(),
            view_offset,
            empty_group: empty.clone(),
            covered: Arc::new(covered),
            selections,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: u64) -> (MainEntity, Entity) {
        (Entity::from_bits(id).into(), Entity::from_bits(id + 20))
    }

    #[test]
    fn canopy_conflict_keeps_the_incumbent_when_either_cost_regresses() {
        let mut cuts = IncumbentCuts::default();
        let baseline = ShadowSavings {
            indices: 100,
            stock_equivalent_draws: 1,
        };
        let covered: CoveredShadowCasters = [source(1), source(2)].into_iter().collect();
        cuts.record(source(1).0, covered.clone(), baseline);

        let candidate = [source(1), source(3), source(4)].into_iter().collect();
        let (displaced, savings) = cuts.conflicting(&covered, &candidate).unwrap();
        assert_eq!(displaced, [source(1).0].into_iter().collect());
        assert_eq!(savings, baseline);
        for canopy in [
            ShadowSavings {
                indices: 99,
                stock_equivalent_draws: 2,
            },
            ShadowSavings {
                indices: 100,
                stock_equivalent_draws: 1,
            },
            ShadowSavings {
                indices: 101,
                stock_equivalent_draws: 0,
            },
        ] {
            assert!(!canopy.improves(savings));
        }
        assert_eq!(cuts.selections.len(), 1);
        assert_eq!(covered.len(), 2);
    }

    #[test]
    fn profitable_canopy_displaces_only_the_union_of_exact_conflicts() {
        let mut cuts = IncumbentCuts::default();
        let mut covered = CoveredShadowCasters::default();
        for (first, last, indices) in [(1, 2, 100), (3, 4, 80), (5, 6, 90)] {
            let sources: CoveredShadowCasters = [source(first), source(last)].into_iter().collect();
            covered.extend(sources.iter().map(|(&main, &render)| (main, render)));
            cuts.record(
                source(first).0,
                sources,
                ShadowSavings {
                    indices,
                    stock_equivalent_draws: 1,
                },
            );
        }

        let candidate: CoveredShadowCasters =
            [source(1), source(2), source(3)].into_iter().collect();
        let (displaced, savings) = cuts.conflicting(&covered, &candidate).unwrap();
        assert_eq!(displaced, [source(1).0, source(3).0].into_iter().collect());
        assert_eq!(
            savings,
            ShadowSavings {
                indices: 180,
                stock_equivalent_draws: 2
            }
        );
        assert!(
            !ShadowSavings {
                indices: 160,
                stock_equivalent_draws: 2
            }
            .improves(savings)
        );
        assert!(
            ShadowSavings {
                indices: 181,
                stock_equivalent_draws: 2
            }
            .improves(savings)
        );

        let other_render = [(source(1).0, source(8).1)].into_iter().collect();
        assert!(cuts.conflicting(&covered, &other_render).is_none());

        for carrier in displaced {
            cuts.remove(carrier, &mut covered);
        }
        covered.extend(candidate);
        assert_eq!(cuts.selections.len(), 1);
        assert!(!covered.contains_key(&source(4).0)); // The uncovered member draws stock.
        assert_eq!(covered.get(&source(5).0), Some(&source(5).1)); // Disjoint legacy cut.
        assert_eq!(covered.get(&source(3).0), Some(&source(3).1)); // Replaced by canopy.
        let already_owned = [source(3)].into_iter().collect();
        assert!(cuts.conflicting(&covered, &already_owned).is_none());
    }

    #[test]
    fn only_current_hlod_ownership_reports_a_rejected_selection() {
        let receipt = Arc::new(ForestDirectionalReceipt::default());
        let mut owner = Ownership {
            frame: 17,
            committed: false,
            refused: vec![receipt.clone()],
        };
        assert!(!owner.commit(16, true));
        assert!(!owner.commit(17, false));
        assert_eq!(receipt.refusal_frame(), None);
        assert!(owner.commit(17, true));
        assert_eq!(receipt.refusal_frame(), Some(17));
    }
}

/// A regular non-mesh phase item owns its ready view binding and indexed ranges.
pub(crate) struct DrawQueuedDirectionalForest;
impl RenderCommand<Shadow> for DrawQueuedDirectionalForest {
    type Param = (SRes<QueuedDirectionalForest>, SRes<FrameCount>);
    type ViewQuery = Entity;
    type ItemQuery = ();

    fn render<'w>(
        item: &Shadow,
        view: Entity,
        _: Option<()>,
        (plans, frame): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(plan) = plans.into_inner().committed(view, frame.0) else {
            return RenderCommandResult::Skip;
        };
        let Some(selection) = plan
            .selections
            .get(&item.main_entity())
            .filter(|s| s.carrier.0 == item.entity())
        else {
            return RenderCommandResult::Skip;
        };
        pass.with_forest_proxy_draws(|pass| match &selection.draws {
            SelectionDraws::Canopy(draw) => {
                let resident = &draw.resident;
                pass.set_item_pipeline(draw.pipeline_id, &draw.pipeline);
                pass.set_bind_group(0, &plan.view_group, &[plan.view_offset]);
                pass.set_vertex_buffer(0, resident.buffer.slice(..resident.index_offset));
                pass.set_index_buffer(
                    resident.buffer.slice(resident.index_offset..),
                    IndexFormat::Uint32,
                );
                pass.draw_indexed(0..resident.index_count, 0, 0..1);
            }
            SelectionDraws::Forest(draws) => {
                for draw in draws {
                    pass.set_item_pipeline(draw.pipeline_id, &draw.pipeline);
                    pass.set_bind_group(0, &plan.view_group, &[plan.view_offset]);
                    pass.set_bind_group(1, &plan.empty_group, &[]);
                    pass.set_bind_group(2, &draw.model, &[]);
                    pass.set_bind_group(3, &draw.material, &[]);
                    pass.set_vertex_buffer(0, draw.vertex.slice(draw.vertex_offset..));
                    pass.set_index_buffer(draw.index.slice(..), draw.format);
                    pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
                }
            }
        });
        selection.issued.store(true, Ordering::Release);
        RenderCommandResult::Success
    }
}
