//! Select whole current groups against a real stock directional phase. Both
//! the original phase and the shared replacement model stay ready to encode.

use super::*;
use crate::render::light::{StockShadowQueue, StockShadowQueueResult};
use crate::{
    CoveredShadowCasters, PreparedMaskedShadowDraw, ShadowBinKey,
    SpecializedShadowMaterialPipelineCache, StaticMeshCanonicalRows, StaticMeshStockRoster,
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
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

#[path = "forest_directional_comparison.rs"]
mod comparison;
use comparison::{
    Comparison, CostInputs, CostObservations, CostProbe, CostRoute, DrawCost, LosingCohort,
};

#[path = "forest_directional_queue.rs"]
mod queue;
pub use queue::{
    LateDirectionalShadowRefinement, QueuedDirectionalForest, RegionalCanopyHandoff,
    install_regional_canopy_handoff,
};
pub(crate) use queue::DrawQueuedDirectionalForest;
#[path = "forest_directional_canopy.rs"]
mod canopy;
pub use canopy::{
    ForestCanopyAlpha, ForestCanopyGeometry, ForestCanopyMaskBinding, ForestCanopyRoster, ForestCanopySource,
    ForestDirectionalCanopy, ForestDirectionalCanopyOffer, RegionalCanopyMesh, RegionalCanopyOffer,
    RegionalCanopyReceipt,
};

/// Shared model storage, equivalent to the current ordinary canonical rows.
pub struct ForestDirectionalModel {
    /// Stable authored mesh variant and material content witness for sampled comparisons.
    pub authored_binding: u64,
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
    /// Exclusive end of each spatial cohort in the flattened material list.
    pub cohort_ends: Arc<[usize]>,
    pub receipt: Arc<ForestDirectionalReceipt>,
}

pub struct ForestDirectionalGroup {
    sources: Box<[ForestShadowMember]>,
    models: Box<[ForestDirectionalModel]>,
}

impl ForestDirectionalGroup {
    /// Read the immutable bindings so extraction can revalidate live representatives.
    pub fn sources(&self) -> &[ForestShadowMember] {
        &self.sources
    }

    /// Read the certified model pose and alpha bindings for the same group.
    pub fn models(&self) -> &[ForestDirectionalModel] {
        &self.models
    }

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
pub struct ForestDirectionalReceipt {
    submission: AtomicU64,
    comparison: Mutex<Option<Comparison>>,
}

impl ForestDirectionalReceipt {
    pub fn frame(&self) -> Option<u32> {
        self.stamped_frame(1)
    }

    pub fn refusal_frame(&self) -> Option<u32> {
        self.stamped_frame(2)
    }

    pub fn unprofitable_cohort(&self) -> Option<usize> {
        let stamp = self.submission.load(Ordering::Acquire);
        (stamp & 3 == 3).then(|| (stamp >> 34) as usize)
    }

    fn stamped_frame(&self, state: u64) -> Option<u32> {
        let stamp = self.submission.load(Ordering::Acquire);
        (stamp & 3 == state).then(|| (stamp >> 2) as u32)
    }

    fn record(&self, frame: u32) {
        self.set(frame, 1);
    }

    pub fn refuse(&self, frame: u32) {
        self.set(frame, 2);
    }

    fn decline_unprofitable(&self, frame: u32, cohort: usize) {
        // Low 2 bits are status, then the 32-bit frame, then the cohort.
        // An unrepresentable witness stays a transient refusal.
        if cohort < (1 << 30) {
            self.commit_loss(cohort);
            self.set(frame, ((cohort as u64) << 34) | 3);
        } else {
            self.refuse(frame);
        }
    }

    fn set(&self, frame: u32, state: u64) {
        let _ = self
            .submission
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
    fn profitability_receipt_identifies_one_cohort_across_frame_wrap() {
        let receipt = ForestDirectionalReceipt::default();
        receipt.decline_unprofitable(u32::MAX, 109);
        assert_eq!(receipt.unprofitable_cohort(), Some(109));
        receipt.record(u32::MAX - 1);
        assert_eq!(receipt.unprofitable_cohort(), Some(109));
        receipt.record(0);
        assert_eq!(receipt.frame(), Some(0));
        assert_eq!(receipt.unprofitable_cohort(), None);
    }

    #[test]
    fn each_cohort_replaces_its_first_physical_member_and_preserves_interleaved_stock() {
        use super::{
            ForestDirectionalOrder,
            ForestPlacement::{Omit, Proxy, Stock},
        };
        let phase = [Some(1), None, Some(0), Some(1), None, Some(0)];
        let encode = |order: ForestDirectionalOrder| {
            let mut emitted = [false; 2];
            phase.map(|member| order.placement(member, &mut emitted))
        };
        assert_eq!(
            encode(ForestDirectionalOrder::Anchored),
            [Proxy(1), Stock, Proxy(0), Omit, Stock, Omit]
        );
        assert_eq!(
            encode(ForestDirectionalOrder::Suffix),
            [Omit, Stock, Omit, Omit, Stock, Omit]
        );
    }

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

/// Functional control for comparing two recording orders of the same prepared cut.
#[derive(Resource, Default, Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForestDirectionalOrder {
    Anchored,
    #[default]
    Suffix,
}

#[derive(Debug, Eq, PartialEq)]
enum ForestPlacement {
    Stock,
    Omit,
    Proxy(usize),
}

impl ForestDirectionalOrder {
    fn placement(self, cohort: Option<usize>, emitted: &mut [bool]) -> ForestPlacement {
        match cohort {
            None => ForestPlacement::Stock,
            Some(i) if self == Self::Anchored && !core::mem::replace(&mut emitted[i], true) => {
                ForestPlacement::Proxy(i)
            }
            Some(_) => ForestPlacement::Omit,
        }
    }
}

#[derive(Resource, Default)]
pub struct ForestDirectionalCuts {
    max_source_draws: usize,
    offers: Vec<ForestDirectionalOffer>,
    canopies: Vec<ForestDirectionalCanopyOffer>,
    regional: Vec<RegionalCanopyOffer>,
    retained_losses: bevy_platform::collections::HashMap<
        (RetainedViewEntity, CostRoute),
        smallvec::SmallVec<[Arc<ForestDirectionalReceipt>; 4]>,
    >,
}

impl ForestDirectionalCuts {
    /// Observe the stock price of declined offers without preparing their models.
    pub fn replace_retained_losses(
        &mut self,
        receipts: impl IntoIterator<Item = Arc<ForestDirectionalReceipt>>,
    ) {
        self.retained_losses.clear();
        for receipt in receipts {
            if let Some(scope) = receipt.compared_scope() {
                self.retained_losses.entry(scope).or_default().push(receipt);
            }
        }
    }

    fn observe_retained_losses(
        &self,
        inputs: &CostInputs<'_>,
        retained: RetainedViewEntity,
        eligible: bool,
        exact: Option<&CoveredShadowCasters>,
    ) {
        if let Some(receipts) = self.retained_losses.get(&(retained, inputs.route())) {
            for receipt in receipts {
                receipt.forget_changed_cost(inputs, eligible, exact);
            }
        }
    }

    pub fn replace(&mut self, max_source_draws: usize, offers: Vec<ForestDirectionalOffer>) {
        self.max_source_draws = max_source_draws;
        self.offers = offers;
    }

    pub fn replace_canopies(&mut self, canopies: Vec<ForestDirectionalCanopyOffer>) {
        self.canopies = canopies;
    }

    /// Replace the current frame's independent regional offers.
    pub fn replace_regional(&mut self, offers: Vec<RegionalCanopyOffer>) {
        self.regional = offers;
    }

    fn regional_for(
        &self,
        view: RetainedViewEntity,
        clip_from_world: [u32; 16],
    ) -> impl Iterator<Item = &RegionalCanopyOffer> {
        self.regional.iter().filter(move |offer| {
            view.subview_index == 3
                && Some(offer.eye) == view.auxiliary_entity
                && offer.sun == view.main_entity
                && offer.clip_from_world == clip_from_world
        })
    }

    fn canopies_for(
        &self,
        view: RetainedViewEntity,
        clip_from_world: [u32; 16],
    ) -> impl Iterator<Item = &ForestDirectionalCanopyOffer> {
        self.canopies.iter().filter(move |offer| {
            view.subview_index == 3
                && Some(offer.eye) == view.auxiliary_entity
                && offer.sun == view.main_entity
                && offer.clip_from_world == clip_from_world
        })
    }

    fn offers_for(
        &self,
        view: RetainedViewEntity,
        clip_from_world: [u32; 16],
    ) -> impl Iterator<Item = &ForestDirectionalOffer> {
        self.offers.iter().filter(move |offer| {
            Some(offer.eye) == view.auxiliary_entity
                && offer.sun == view.main_entity
                && offer.cascade == view.subview_index
                && offer.clip_from_world == clip_from_world
        })
    }

    /// The original remains in its stock bin and can still issue its own model
    /// range if the HLOD cut is refused. Neither draw reads a generated row.
    pub(crate) fn mark_model_owned_rows(world: &mut World) {
        if world
            .get_resource::<Self>()
            .is_none_or(|cuts| cuts.offers.is_empty())
        {
            return;
        }
        let mut views = world
            .query_filtered::<Entity, (With<DirectionalShadowLayer>, Without<MotionVectorPrepass>)>(
            );
        world.resource_scope(|world, mut phases: Mut<ViewBinnedRenderPhases<Shadow>>| {
            let Some(commands) = StockCommands::get(world) else {
                return;
            };
            let Some(models) = world.get_resource::<StaticMeshInstanceBuffers>() else {
                return;
            };
            let cuts = world.resource::<Self>();
            for view in views.iter(world) {
                let Some(stamp) = ShadowOverlayView::current(world, view) else {
                    continue;
                };
                if world.get_resource::<QueuedDirectionalForest>()
                    .is_some_and(|plans| plans.committed(view, stamp.frame).is_some()) {
                    continue;
                }
                if world
                    .get_resource::<crate::ShadowMaskBypass>()
                    .is_some_and(|bypass| bypass.view == Some(stamp.retained))
                {
                    continue;
                }
                let Some(phase) = phases.get_mut(&stamp.retained) else {
                    continue;
                };
                let sources = cuts
                    .offers_for(stamp.retained, stamp.clip_from_world)
                    .flat_map(|offer| core::iter::once(&offer.primary).chain(offer.standby.iter()))
                    .flat_map(|selection| selection.groups.iter())
                    .flat_map(|group| group.sources.iter())
                    .take(cuts.max_source_draws);
                for member in sources {
                    let Some(poses) = &member.poses else {
                        continue;
                    };
                    if !models.matches_cooked_poses(member.main, poses)
                        || models.local_group_source(member.main)
                            != Some((member.source.mesh, member.source.material))
                    {
                        continue;
                    }
                    let Some(batch) = phase.queued_batch(member.main).filter(|batch| {
                        batch.draw_function == commands.depth_only
                            || batch.draw_function == commands.material
                    }) else {
                        continue;
                    };
                    let batch = batch.clone();
                    let bin = ShadowBinKey {
                        asset_id: member.source.mesh.untyped(),
                    };
                    phase.mark_model_owned_direct(&batch, &bin, member.main, member.render);
                }
            }
        });
    }

    pub(in crate::render) fn prepare<'w>(
        &'w self,
        world: &'w World,
        view: Entity,
        retained: RetainedViewEntity,
        phase: &BinnedRenderPhase<Shadow>,
        eligible: bool,
        exact: Option<&CoveredShadowCasters>,
    ) -> Option<PreparedForestDirectional<'w>> {
        let offer_possible = eligible && !self.offers.is_empty();
        let watch_losses = self
            .retained_losses
            .contains_key(&(retained, CostRoute::Draw));
        if !offer_possible && !watch_losses {
            return None;
        }
        let stamp = ShadowOverlayView::current(world, view)?;
        let observations = std::cell::RefCell::default();
        let cost_inputs = CostInputs::new(world, &stamp, CostRoute::Draw, &observations);
        if watch_losses && let Some(inputs) = &cost_inputs {
            self.observe_retained_losses(inputs, stamp.retained, eligible, exact);
        }
        if !offer_possible {
            return None;
        }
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
        let mut offers = self.offers_for(retained, stamp.clip_from_world).peekable();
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
        let queue = StockShadowQueue::from_world(world)?;
        let mut prepared = PreparedForestDirectional {
            replay,
            stamp: stamp.clone(),
            covered: MainEntityHashMap::default(),
            cohorts: Vec::new(),
            order: world
                .get_resource::<ForestDirectionalOrder>()
                .copied()
                .unwrap_or_default(),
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
                let complete = exact.is_none_or(|exact| {
                    selection.groups.iter().all(|group| {
                        group
                            .sources
                            .iter()
                            .all(|member| exact.get(&member.main) != Some(&member.render))
                    })
                });
                let retained = cost_inputs
                    .as_ref()
                    .filter(|_| complete)
                    .and_then(|inputs| {
                        selection
                            .receipt
                            .retained_cost(inputs, CostRoute::Draw, selection)
                    });
                if let Some(cohort) = retained.as_ref().and_then(|cached| cached.cohort) {
                    selection.receipt.decline_unprofitable(stamp.frame, cohort);
                    return None;
                }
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
                let mut comparison_changed = false;
                let choice = (|| {
                    let mut draw = PreparedSelection::default();
                    let mut seen = MainEntityHashSet::default();
                    let mut probe = CostProbe::default();
                    let mut losing = LosingCohort::default();
                    let mut boundaries =
                        selection.cohort_ends.iter().copied().enumerate().peekable();
                    let mut before = DrawCost::default();
                    for (part, group) in selection.groups.iter().enumerate() {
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
                                let original = Original::resolve(
                                    world,
                                    &prepared.stamp,
                                    &stock,
                                    item,
                                    member.source,
                                    retained.is_none(),
                                )?;
                                if retained.as_ref().is_some_and(|cached| {
                                    !cached.matches_stock(
                                        member.main,
                                        original.effective_mesh,
                                        original.item.batch_set_key.pipeline,
                                    )
                                }) {
                                    selection.receipt.clear_comparison();
                                    comparison_changed = true;
                                    return None;
                                }
                                if retained.is_none() {
                                    probe.stock(
                                        member.main,
                                        member.source,
                                        original.effective_mesh,
                                        original.item.batch_set_key.pipeline,
                                    );
                                }
                                Some(original)
                            })
                            .collect::<Option<Vec<_>>>()?;
                        let part_indices = if let Some(cached) = &retained {
                            *cached.part_indices.get(part)?
                        } else {
                            let indices = originals.iter().try_fold(0u64, |total, original| {
                                total.checked_add(original.index_references)
                            })?;
                            probe.part_indices.push(indices);
                            indices
                        };
                        draw.stock_indices = draw.stock_indices.checked_add(part_indices)?;
                        let first = prepared.draws.len() + draw.draws.len();
                        for model in &group.models {
                            let proxy = PreparedDraw::new(
                                world,
                                &stock,
                                &prepared.replay,
                                model,
                                &originals,
                            )?;
                            if retained.is_none() {
                                probe.proxy(model.source.mesh);
                                draw.proxy_indices = draw.proxy_indices.checked_add(
                                    (proxy.indices.len() as u64)
                                        .checked_mul(proxy.instances.len() as u64)?,
                                )?;
                            }
                            draw.draws.push(proxy);
                        }
                        let cohort = prepared.cohorts.len() + draw.cohorts.len();
                        draw.cohorts.push(PreparedCohort {
                            draws: first..prepared.draws.len() + draw.draws.len(),
                            stock_draws: originals.len(),
                            stock_indices: part_indices,
                        });
                        draw.covered.extend(
                            group
                                .sources
                                .iter()
                                .map(|member| (member.main, (member.render, cohort))),
                        );
                        draw.masked_groups += usize::from(matches!(
                            group.models[0].alpha,
                            ForestDirectionalAlpha::Mask { .. }
                        ));
                        if let Some((index, _)) = boundaries.next_if(|&(_, end)| end == part + 1) {
                            let total = draw.cost();
                            losing.observe(index, before, total);
                            before = total;
                        }
                    }
                    let (cost, cohort) = if let Some(cached) = retained {
                        draw.proxy_indices = cached.cost.proxy_indices;
                        (cached.cost, cached.cohort)
                    } else {
                        let cost = draw.cost();
                        let cohort = (complete && boundaries.next().is_none())
                            .then(|| losing.for_total(cost))
                            .flatten();
                        if complete && let Some(inputs) = &cost_inputs {
                            selection.receipt.remember_cost(
                                inputs,
                                CostRoute::Draw,
                                selection,
                                probe,
                                cost,
                                cohort,
                            );
                        }
                        comparison::log_cost(&stamp, &selection.receipt, cost, cohort);
                        (cost, cohort)
                    };
                    Some((draw, cost, cohort))
                })();
                match choice {
                    Some((draw, cost, _)) if cost.profitable() => {
                        Some((draw, selection.receipt.clone()))
                    }
                    Some((_, _, Some(cohort))) => {
                        selection.receipt.decline_unprofitable(stamp.frame, cohort);
                        None
                    }
                    None if comparison_changed => None,
                    _ => {
                        selection.receipt.refuse(stamp.frame);
                        None
                    }
                }
            };
            let Some((choice, receipt)) =
                qualify(&offer.primary).or_else(|| offer.standby.as_ref().and_then(qualify))
            else {
                continue;
            };
            prepared.stock_indices = prepared.stock_indices.checked_add(choice.stock_indices)?;
            prepared.proxy_indices = prepared.proxy_indices.checked_add(choice.proxy_indices)?;
            prepared.draws.extend(choice.draws);
            prepared.cohorts.extend(choice.cohorts);
            prepared.covered.extend(choice.covered);
            prepared.receipts.push(receipt);
            prepared.masked_groups += choice.masked_groups;
        }
        prepared.prepare_us = started.elapsed().as_micros() as u64;
        tracing::debug!(frame = prepared.stamp.frame, ?prepared.stamp.retained,
            candidates, checked_stock_draws = prepared.checks,
            admitted = prepared.receipts.len(), prepare_us = prepared.prepare_us,
            model_owned_rows = phase.model_owned_direct_count(),
            "directional forest preparation");
        (!prepared.draws.is_empty()).then_some(prepared)
    }
}

struct PreparedCohort {
    draws: Range<usize>,
    stock_draws: usize,
    stock_indices: u64,
}

#[derive(Default)]
struct PreparedSelection<'w> {
    covered: MainEntityHashMap<(Entity, usize)>,
    cohorts: Vec<PreparedCohort>,
    draws: Vec<PreparedDraw<'w>>,
    stock_indices: u64,
    proxy_indices: u64,
    masked_groups: usize,
}

impl PreparedSelection<'_> {
    fn cost(&self) -> DrawCost {
        DrawCost {
            stock_draws: self.covered.len(),
            proxy_draws: self.draws.len(),
            stock_indices: self.stock_indices,
            proxy_indices: self.proxy_indices,
        }
    }
}

pub(in crate::render) struct PreparedForestDirectional<'w> {
    order: ForestDirectionalOrder,
    replay: RigidShadowReplay<'w>,
    stamp: ShadowOverlayView,
    covered: MainEntityHashMap<(Entity, usize)>,
    cohorts: Vec<PreparedCohort>,
    draws: Vec<PreparedDraw<'w>>,
    receipts: Vec<Arc<ForestDirectionalReceipt>>,
    stock_indices: u64,
    proxy_indices: u64,
    masked_groups: usize,
    checks: usize,
    prepare_us: u64,
}

impl PreparedForestDirectional<'_> {
    /// Same-binary, cross-process witness for paired functional samples. Hash
    /// authored slab identities and row ranges, never process-local GPU handles.
    pub(in crate::render) fn sampled_cut_key(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut cohorts = Vec::with_capacity(self.cohorts.len());
        for cohort in &self.cohorts {
            let mut models = Vec::with_capacity(cohort.draws.len());
            for draw in &self.draws[cohort.draws.clone()] {
                let mut hash = DefaultHasher::new();
                let canonical = &draw.source_model.canonical;
                for run in canonical.runs() {
                    canonical.basis().slabs()[run.slab as usize]
                        .identity
                        .hash(&mut hash);
                    run.rows.hash(&mut hash);
                }
                let cutoff = match draw.source_model.alpha {
                    ForestDirectionalAlpha::Opaque => None,
                    ForestDirectionalAlpha::Mask { cutoff_bits, .. } => Some(cutoff_bits),
                };
                (
                    draw.source_model.authored_binding,
                    cutoff,
                    draw.indices.len(),
                    draw.instances.len(),
                )
                    .hash(&mut hash);
                models.push(hash.finish());
            }
            models.sort_unstable();
            cohorts.push((cohort.stock_draws, cohort.stock_indices, models));
        }
        cohorts.sort_unstable();
        let mut hash = DefaultHasher::new();
        cohorts.hash(&mut hash);
        hash.finish()
    }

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
        let mut emitted = if self.order == ForestDirectionalOrder::Anchored {
            vec![false; self.cohorts.len()]
        } else {
            Vec::new()
        };
        let record = |pass: &mut TrackedRenderPass<'w>, draws: &'w [PreparedDraw<'w>]| {
            // The same tracked pass sees every proxy binding. Following stock
            // commands rebind their own pipeline, groups and buffers normally.
            pass.with_forest_proxy_draws(|pass| {
                for draw in draws {
                    draw.record(&self.replay, pass);
                }
            });
        };
        let result =
            phase.render_with_replacements(pass, world, self.stamp.view, |pass, item, kind| {
                let cohort = (kind == PreparedBinnedItemKind::Unbatchable)
                    .then(|| self.covered.get(&item.main_entity()))
                    .flatten()
                    .and_then(|&(entity, i)| (entity == item.entity()).then_some(i));
                match self.order.placement(cohort, &mut emitted) {
                    ForestPlacement::Stock => return ControlFlow::Continue(true),
                    ForestPlacement::Proxy(i) => {
                        record(pass, &self.draws[self.cohorts[i].draws.clone()])
                    }
                    ForestPlacement::Omit => {}
                }
                omitted += 1;
                ControlFlow::Continue(false)
            });
        if result.is_ok() {
            debug_assert_eq!(omitted, self.covered.len());
            if omitted != self.covered.len() {
                pass.mark_phase_draw_missing();
            }
            if self.order == ForestDirectionalOrder::Suffix {
                record(pass, &self.draws);
            } else {
                debug_assert!(emitted.iter().all(|&seen| seen));
            }
        }
        tracing::debug!(
            frame = self.stamp.frame, ?self.stamp.retained, shadow_view = ?self.stamp.view,
            checked_stock_draws = self.checks, omitted_stock_draws = omitted,
            physical_proxy_draws = self.draws.len(), order = ?self.order,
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
        measure: bool,
    ) -> Option<Self> {
        let material = stock
            .opaque
            .prepared_materials?
            .get(source.material.untyped())?;
        let (effective_mesh, mut indices, mask) = match material.properties.alpha_mode {
            AlphaMode::Opaque => {
                let draw = stock.opaque_for_cost(&item, source)?;
                let generated = measure
                    .then(|| {
                        stock.opaque.compact?.ready_generated_indices(
                            view.view,
                            draw.effective_mesh,
                            stock.opaque.meshes?.get(draw.effective_mesh)?,
                            item.main_entity(),
                            &item.batch_set_key,
                            stock.models,
                            material,
                            stock.opaque.pipelines?,
                            stock.opaque.lods,
                        )
                    })
                    .flatten();
                let indices = generated.map_or(draw.indices.len(), |count| {
                    draw.indices.len().min(count as usize)
                });
                (draw.effective_mesh, indices, None)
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
        if measure
            && mask.is_some()
            && !stock
                .opaque
                .cards
                .is_some_and(|cards| cards.may_own_at_draw(view.retained, source.mesh))
            && let Some((target, local_error, scale)) = stock.opaque.lods.and_then(|lods| {
                lods.resolved_opaque_caster(
                    view.view, item.main_entity(), source.mesh, source.material.untyped(), stock.models,
                )
            })
            && let Some(alternate) = (|| {
                stock.opaque.compact?.ready_opaque_caster_indices(
                    view.view,
                    target,
                    stock.opaque.meshes?.get(target)?,
                    &item.batch_set_key,
                    material,
                    stock.opaque.pipelines?,
                    (local_error, scale),
                )
            })()
        {
            indices = indices.min(alternate as usize);
        }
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
    source_model: &'w ForestDirectionalModel,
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
        target: &'w ForestDirectionalModel,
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
                source_model: target,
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
        #[cfg(feature = "render-debug")]
        if let Some(receipt) = pass.submitted_geometry() {
            let model = self.source_model;
            receipt.draws.push(bevy_render::render_phase::SubmittedMesh {
                entity: model.storage,
                ownership: bevy_render::render_phase::GeometryOwnership::ProxyStorage,
                source: model.source.mesh,
                emitted: model.source.mesh,
                owner: "forest_shadow_cut",
                rows: self.instances.clone(),
                index_count: self.indices.end - self.indices.start,
                vertex_count: 0,
                generation: None,
                lod: None,
                group_bounds: None,
                rigid_bounds_issue: None,
            });
        }
    }
}
