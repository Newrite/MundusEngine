//! Independently choose whole directional groups from the shared forest bank.

mod capture;
mod settled;
pub(super) mod visibility;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use bevy::{
    camera::visibility::{NoCpuCulling, RenderLayers, VisibilityRange},
    diagnostic::FrameCount,
    light::NotShadowCaster,
    math::Affine3A,
    mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh},
    pbr::{
        ForestDirectionalCuts, ForestDirectionalGroup, ForestDirectionalOffer,
        ForestDirectionalReceipt, ForestDirectionalSelection, ForestShadowMember,
        OpaqueShadowSource, StaticMeshInstances, StaticMeshStockRoster,
    },
    prelude::*,
    render::{Extract, sync_world::RenderEntity},
};
use mundus_world::{
    Bounds,
    hlod::{
        HlodLevel, HlodNode,
        selection::{HlodDistance, HlodDistanceBands},
    },
};

use crate::{
    config::DirectionalForestHlod,
    forest_discovery::dispatch::{
        DirectionalForestPass, DirectionalForestView, DirectionalForestViews, is_in_tier,
    },
    forest_tier_startup::{
        CurrentForestTiers, ForestTierStartup, ForestTierWindow, regional::RegionalCanopies,
    },
    geometry::MeshStream,
    stream::Stream,
    texture::TextureStream,
};

use super::{
    super::{
        frontier::{
            ForestFrontierDecision, ForestFrontierFootprints, ForestFrontierReady,
            ForestPreparation, ForestPreparationIntent,
        },
        upper::models::ModelAllocation,
    },
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, ForestFrontierScope,
    driver::Driver,
    models::Models,
    same_tiers,
    source::{SourceBindings, SourceProofs, SourceRoster, SourceShape},
};

#[derive(Default)]
pub(super) struct Directional {
    cuts: BTreeMap<(DirectionalForestPass, HlodNode), Arc<Cut>>,
    incumbents: BTreeMap<(DirectionalForestPass, HlodNode), Arc<Cut>>,
    groups: BTreeMap<HlodNode, Arc<Group>>,
    unseen: BTreeMap<(DirectionalForestPass, HlodNode), visibility::MissingCaster>,
    refused: BTreeMap<(DirectionalForestPass, HlodNode), Refusal>,
    settled: Option<settled::Selection>,
}

// Give a smaller ready branch time to submit while a render binding is
// unavailable. An exact loss comparison instead lasts with its stock inputs.
const REFUSAL_RETRY_FRAMES: u32 = 8;

enum Refusal {
    Binding(u32),
    Unprofitable(Declined),
}

struct Declined {
    view: DirectionalForestView,
    scope: ForestFrontierScope,
    sources: Arc<[(HlodNode, SourceBindings)]>,
    receipt: Arc<ForestDirectionalReceipt>,
    cohort: usize,
}

impl Declined {
    fn new(
        cut: &Cut,
        cohort: usize,
        view: DirectionalForestView,
        input: &Inputs<'_>,
    ) -> Option<Self> {
        let declined = Self {
            view: cut.nominated_view,
            scope: cut.frontier.scope(),
            sources: cut.sources.clone(),
            receipt: cut.receipt.clone(),
            cohort,
        };
        declined.current(view, input, false).then_some(declined)
    }

    fn current(
        &self,
        view: DirectionalForestView,
        input: &Inputs<'_>,
        same_coverage: bool,
    ) -> bool {
        settled::same_receiver(self.view, view)
            && self.receipt.current_loss() == Some((self.cohort, view.clip_from_world))
            && self.scope.tier == super::tier_scope(input.tiers)
            && self.sources.iter().all(|(node, source)| {
                (same_coverage
                    || !input
                        .regional
                        .is_some_and(|regions| regions.overlaps(view.pass, *node)))
                    && source.current(input.stream, input.tiers)
            })
    }
}

struct Cut {
    frontier: ForestFrontier<Member>,
    groups: Box<[Arc<Group>]>,
    cohort_ends: Arc<[usize]>,
    receipt: Arc<ForestDirectionalReceipt>,
    observed_submission: AtomicBool,
    source_draws: usize,
    nominated_view: DirectionalForestView,
    sources: Arc<[(HlodNode, SourceBindings)]>,
}

enum Member {
    Source,
    Proxy(Arc<Group>),
}

pub(super) struct Group {
    node: HlodNode,
    bounds: Bounds,
    source: SourceRoster,
    materials: Box<[MaterialGroup]>,
}

struct MaterialGroup {
    material: AssetId<StandardMaterial>,
    models: Vec<Arc<ModelAllocation>>,
    stock: StaticMeshStockRoster,
    capture: capture::Capture,
}

#[derive(Clone, Default)]
pub(super) struct Demand {
    pub(super) models: Vec<(ForestPreparationIntent, HlodNode)>,
    pub(super) slabs: BTreeSet<HlodNode>,
    pub(super) lead_nodes: Vec<HlodNode>,
}

#[derive(Clone, Copy)]
pub(super) struct Windows<'a> {
    pub(super) admitted: Option<&'a ForestTierWindow>,
    pub(super) early: Option<&'a ForestTierWindow>,
}

pub(super) struct Inputs<'a> {
    pub(super) tiers: &'a CurrentForestTiers<'a>,
    pub(super) windows: Windows<'a>,
    pub(super) source: &'a SourceProofs,
    pub(super) models: &'a Models,
    pub(super) stream: &'a Stream,
    pub(super) geometry: &'a MeshStream,
    pub(super) regional: Option<&'a RegionalCanopies>,
    pub(super) caster_lists: &'a visibility::CasterLists<'a, 'a>,
}

impl Directional {
    pub(super) fn select<'a>(
        &mut self,
        views: impl IntoIterator<Item = DirectionalForestView>,
        roots: impl Iterator<Item = &'a ForestFrontierFootprints> + Clone,
        bands: HlodDistanceBands,
        frame: u32,
        policy: DirectionalForestHlod,
        input: &Inputs<'_>,
    ) -> Demand {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.forest.directional_selection").entered();
        let views: Vec<_> = views.into_iter().collect();
        let same_coverage = self
            .settled
            .as_ref()
            .is_some_and(|settled| settled.same_coverage(&views, input.regional));
        let previous_refusals = self.refused.len();
        self.refused.retain(|&(pass, node), refusal| {
            let Some(&view) = views.iter().find(|view| view.pass == pass) else {
                return false;
            };
            match refusal {
                Refusal::Binding(at) => frame.wrapping_sub(*at) < REFUSAL_RETRY_FRAMES,
                Refusal::Unprofitable(declined) => {
                    let current = declined.current(view, input, same_coverage);
                    if !current {
                        debug!(target: "mundus_forest_directional_admission", frame, ?pass, ?node,
                            receipt = ?Arc::as_ptr(&declined.receipt), "directional forest comparison invalidated");
                    }
                    current
                }
            }
        });
        let refusals_changed = self.refused.len() != previous_refusals;
        // The engine already determines stock visibility for each cascade.
        // A missing caster witnesses that a whole group cannot replace stock.
        // Observe that one caster until it returns, then recheck the full group.
        let visibility_recovered = views.iter().any(|&view| {
            visibility::CasterList::current(input.caster_lists, view).is_some_and(|list| {
                self.unseen
                    .iter()
                    .any(|(&(pass, _), witness)| pass == view.pass && list.recovered(witness))
            })
        });
        if same_coverage
            && !visibility_recovered
            && !refusals_changed
            && let Some(settled) = &self.settled
            && settled.current(self, roots.clone(), &views, bands, policy, input)
        {
            settled.demand.clone()
        } else {
            self.settled = None;
            self.select_ordinary(&views, roots, bands, frame, policy, input)
        }
    }

    fn select_ordinary<'a>(
        &mut self,
        views: &[DirectionalForestView],
        roots: impl Iterator<Item = &'a ForestFrontierFootprints> + Clone,
        bands: HlodDistanceBands,
        frame: u32,
        policy: DirectionalForestHlod,
        input: &Inputs<'_>,
    ) -> Demand {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.forest.resolve_directional_frontiers").entered();
        let availability = settled::Availability::current(input);
        let mut demand = Demand::default();
        let mut cuts = BTreeMap::new();
        let mut incumbents = BTreeMap::new();
        let mut asked = BTreeSet::new();
        let mut settled = !self.binding_retry_pending() && self.incumbents.is_empty();
        for &view in views {
            let regional = input.regional.filter(|regions| regions.has_cut(view.pass));
            let covered = |node| regional.is_some_and(|regions| regions.covers(view.pass, node));
            let overlaps = |node| regional.is_some_and(|regions| regions.overlaps(view.pass, node));
            let caster_list = visibility::CasterList::current(input.caster_lists, view);
            let started = Instant::now();
            let mut visited = 0;
            let mut offered = 0;
            for footprint in roots.clone() {
                let scope = footprint.scope_for(view.pass.eye);
                if covered(scope.root) || !same_tiers(scope, input.tiers) {
                    continue;
                }
                visited += 1;
                let address = (view.pass, scope.root);
                let last = self.cuts.remove(&address);
                if let Some(last) = &last
                    && last.receipt.frame().is_none()
                {
                    debug!(target: "mundus_forest_directional_admission",
                        frame, ?address, receipt = ?Arc::as_ptr(&last.receipt),
                        loss = ?last.receipt.unprofitable_cohort(), binding = ?last.receipt.refusal_frame(),
                        same_receiver = settled::same_receiver(last.nominated_view, view),
                        "directional forest comparison observed");
                }
                if let Some(last) = &last {
                    last.observe_first_submission(view.pass, scope.root, frame);
                }
                if let Some(last) = &last {
                    if let Some((index, _)) = last.receipt.current_loss() {
                        if let Some(group) = last.groups.get(index)
                            && let Some(declined) = Declined::new(last, index, view, input)
                        {
                            settled = false;
                            self.refused
                                .insert((view.pass, group.node), Refusal::Unprofitable(declined));
                        }
                    } else if last.receipt.refusal_frame().is_some() {
                        settled = false;
                        for group in &last.groups {
                            self.refused
                                .insert((view.pass, group.node), Refusal::Binding(frame));
                        }
                    }
                }
                let old = self.incumbents.remove(&address);
                let applied = last
                    .as_ref()
                    .filter(|cut| cut.receipt.frame().is_some())
                    .cloned()
                    .or(old)
                    .filter(|cut| {
                        same_tiers(cut.frontier.scope(), input.tiers)
                            && cut.groups.iter().all(|group| {
                                !overlaps(group.node)
                                    && view.intersects(group.bounds)
                                    && group.current(input)
                            })
                    });
                let mut remaining = policy.max_source_draws.get() as usize;
                let selection = footprint.select_directional(
                    view.pass.eye,
                    view.position,
                    bands,
                    applied.as_ref().map(|cut| &cut.frontier),
                    |ready| match &*ready.token {
                        Member::Source => true,
                        Member::Proxy(group) => {
                            !overlaps(group.node)
                                && view.intersects(group.bounds)
                                && group.current(input)
                        }
                    },
                    |scope, member| {
                        let token = match member.kind {
                            ForestFrontierKind::Regional => return None,
                            ForestFrontierKind::Source => Member::Source,
                            ForestFrontierKind::Proxy => {
                                let address = (view.pass, member.node);
                                if overlaps(member.node) || self.refused.contains_key(&address) {
                                    return None;
                                }
                                asked.insert(member.node);
                                let group = footprint.bounds(member.node).and_then(|bounds| {
                                    self.group(scope, member.node, bounds, input)
                                });
                                let group = group?;
                                if let Some(list) = &caster_list {
                                    if let Some(missing) =
                                        list.missing(&group, self.unseen.get(&address))
                                    {
                                        self.unseen.insert(address, missing);
                                        return None;
                                    }
                                    self.unseen.remove(&address);
                                }
                                // Leave oversized branches in current stock
                                // while the solver considers smaller groups.
                                remaining = remaining.checked_sub(group.source.covered.len())?;
                                Member::Proxy(group)
                            }
                        };
                        Some(ForestFrontierReady {
                            scope,
                            member,
                            token: Arc::new(token),
                        })
                    },
                    if input.tiers.plans.contains_key(&scope.root) {
                        HlodLevel::Cell1024
                    } else {
                        HlodLevel::Cell512
                    },
                    |bounds| view.intersects(bounds),
                );
                let Ok(selection) = selection else {
                    settled = false;
                    continue;
                };
                for item in selection.demand {
                    if item.preparation != ForestPreparation::Proxy
                        || overlaps(item.node)
                        || matches!(
                            self.refused.get(&(view.pass, item.node)),
                            Some(Refusal::Unprofitable(_))
                        )
                        || item.bounds.is_none_or(|bounds| !view.intersects(bounds))
                    {
                        continue;
                    }
                    demand.models.push((item.intent, item.node));
                    if item.intent == ForestPreparationIntent::Current
                        && let Some(shape) =
                            SourceShape::proxies(scope.root, [item.node], input.tiers)
                    {
                        demand.slabs.extend(shape.requests());
                        if item.node.level() >= HlodLevel::Cell256
                            && input.tiers.plans.contains_key(&item.node)
                            && !self.refused.contains_key(&(view.pass, item.node))
                            && !demand.lead_nodes.contains(&item.node)
                        {
                            demand.lead_nodes.push(item.node);
                        }
                    }
                }
                let cut = match selection.decision {
                    ForestFrontierDecision::Retain => applied.clone(),
                    ForestFrontierDecision::Apply(frontier) => {
                        if last.as_ref().is_some_and(|old| {
                            old.same_groups(&frontier)
                                && (old.receipt.frame().is_some()
                                    || (old.receipt.unprofitable_cohort().is_none()
                                        && settled::same_receiver(old.nominated_view, view)
                                        && old.sources.iter().all(|(_, source)| {
                                            source.current(input.stream, input.tiers)
                                        })))
                        }) {
                            last
                        } else {
                            Cut::new(frontier, view, input).map(|cut| {
                                debug!(target: "mundus_forest_directional_admission", frame,
                                    ?address, receipt = ?Arc::as_ptr(&cut.receipt),
                                    "directional forest nomination");
                                Arc::new(cut)
                            })
                        }
                    }
                    ForestFrontierDecision::Unavailable => None,
                };
                if let Some(cut) = cut {
                    // A new offer must be evaluated again with accepted coverage
                    // before it can seed the settled result's hysteresis.
                    settled &= applied
                        .as_ref()
                        .is_some_and(|prior| Arc::ptr_eq(prior, &cut));
                    offered += cut
                        .groups
                        .iter()
                        .map(|group| group.materials.len())
                        .sum::<usize>();
                    asked.extend(cut.groups.iter().map(|group| group.node));
                    if let Some(prior) = applied.filter(|prior| !Arc::ptr_eq(prior, &cut)) {
                        asked.extend(prior.groups.iter().map(|group| group.node));
                        incumbents.insert(address, prior);
                    }
                    cuts.insert(address, cut);
                }
            }
            // A rolling cook wave owns preparation. Previously submitted
            // groups own their exact rosters and models independently.
            for (&address, cut) in &self.cuts {
                if address.0 != view.pass || covered(address.1) {
                    continue;
                }
                cut.observe_first_submission(view.pass, address.1, frame);
                let live = |cut: &Cut| {
                    cut.receipt.frame().is_some()
                        && same_tiers(cut.frontier.scope(), input.tiers)
                        && cut.groups.iter().all(|group| {
                            !overlaps(group.node)
                                && view.intersects(group.bounds)
                                && group.current(input)
                                && HlodDistance::to_bounds(view.position, group.bounds).is_ok_and(
                                    |distance| {
                                        bands.band(group.node.level()).wants_proxy(distance, true)
                                    },
                                )
                        })
                };
                let retained = if live(cut) {
                    Some(cut)
                } else {
                    self.incumbents.get(&address).filter(|prior| live(prior))
                };
                if let Some(retained) = retained {
                    offered += retained
                        .groups
                        .iter()
                        .map(|group| group.materials.len())
                        .sum::<usize>();
                    asked.extend(retained.groups.iter().map(|group| group.node));
                    cuts.insert(address, retained.clone());
                }
            }
            debug!(?view.pass, roots_visited = visited, groups_offered = offered,
                selection_us = started.elapsed().as_micros() as u64,
                "directional forest selection");
        }
        self.cuts = cuts;
        self.incumbents = incumbents;
        self.groups.retain(|node, _| asked.contains(node));
        self.unseen.retain(|&(pass, node), witness| {
            views.iter().any(|view| view.pass == pass)
                && self
                    .groups
                    .get(&node)
                    .is_some_and(|group| std::ptr::eq(witness.group.as_ptr(), Arc::as_ptr(group)))
        });
        demand.models.sort_unstable();
        demand.models.dedup();
        if settled && !self.binding_retry_pending() && self.incumbents.is_empty() {
            self.settled = settled::Selection::capture(
                self,
                &demand,
                roots,
                views,
                bands,
                policy,
                input,
                availability,
            );
        }
        demand
    }

    fn binding_retry_pending(&self) -> bool {
        self.refused
            .values()
            .any(|refusal| matches!(refusal, Refusal::Binding(_)))
    }

    fn group(
        &mut self,
        scope: ForestFrontierScope,
        node: HlodNode,
        bounds: Bounds,
        input: &Inputs<'_>,
    ) -> Option<Arc<Group>> {
        if let Some(group) = self.groups.get(&node)
            && group.selection_current(input)
        {
            return Some(group.clone());
        }
        self.groups.remove(&node);
        let (basis, models) = input.models.directional_ready(node)?;
        let shape = SourceShape::proxies(scope.root, [node], input.tiers)?;
        let source = input
            .source
            .roster(&shape, basis, input.stream, scope.tier.request)?;
        let mut by_material = BTreeMap::<_, Vec<_>>::new();
        for model in models {
            by_material
                .entry(model.directional_material()?)
                .or_default()
                .push(model);
        }
        let materials: Box<[_]> = by_material
            .into_iter()
            .filter_map(|(material, models)| {
                let stock = source.canonical_stock_where(|id| id == material)?;
                Some(MaterialGroup {
                    material,
                    models,
                    stock,
                    capture: capture::Capture::default(),
                })
            })
            .collect();
        if materials.is_empty()
            || materials
                .iter()
                .map(|part| part.stock.draw_count())
                .sum::<usize>()
                != source.covered.len()
        {
            return None;
        }
        let group = Arc::new(Group {
            node,
            bounds,
            source,
            materials,
        });
        if !group.selection_current(input) {
            return None;
        }
        self.groups.insert(node, group.clone());
        Some(group)
    }

    pub(super) fn retained_nodes(&self) -> impl Iterator<Item = HlodNode> + '_ {
        self.cuts
            .values()
            .chain(self.incumbents.values())
            .flat_map(|cut| cut.groups.iter().map(|group| group.node))
    }

    pub(super) fn applied_roots(&self) -> impl Iterator<Item = HlodNode> + '_ {
        self.cuts
            .iter()
            .chain(&self.incumbents)
            .filter_map(|(&(_, root), cut)| cut.receipt.frame().is_some().then_some(root))
    }

    pub(super) fn offered_groups(&self, tier: HlodNode) -> usize {
        self.cuts
            .values()
            .flat_map(|cut| &cut.groups)
            .filter(|group| is_in_tier(group.node, tier))
            .count()
    }

    pub(super) fn roster_groups<'a>(
        &'a self,
        roots: &'a BTreeSet<HlodNode>,
    ) -> impl Iterator<Item = &'a Arc<Group>> + Clone + 'a {
        self.cuts
            .iter()
            .chain(&self.incumbents)
            .filter(|((_, root), _)| roots.contains(root))
            .flat_map(|(_, cut)| cut.groups.iter())
    }
}

impl Cut {
    fn new(
        frontier: ForestFrontier<Member>,
        nominated_view: DirectionalForestView,
        input: &Inputs<'_>,
    ) -> Option<Self> {
        let groups: Box<[_]> = Self::groups(&frontier).cloned().collect();
        let source_draws = groups.iter().map(|group| group.source.covered.len()).sum();
        let sources = groups
            .iter()
            .map(|group| {
                Some((
                    group.node,
                    group
                        .source
                        .binding_witness(input.stream, input.tiers.request)?,
                ))
            })
            .collect::<Option<Arc<[_]>>>()?;
        let cohort_ends = groups
            .iter()
            .scan(0, |end, group| {
                *end += group.materials.len();
                Some(*end)
            })
            .collect();
        (!groups.is_empty()).then(|| Self {
            frontier,
            groups,
            cohort_ends,
            source_draws,
            receipt: Arc::default(),
            observed_submission: AtomicBool::default(),
            nominated_view,
            sources,
        })
    }

    fn observe_first_submission(
        &self,
        pass: DirectionalForestPass,
        root: HlodNode,
        observed_frame: u32,
    ) {
        if !bevy::log::tracing::enabled!(
            target: "mundus_forest_model_lifecycle",
            bevy::log::Level::DEBUG
        ) {
            return;
        }
        let Some(frame) = self.receipt.frame() else {
            return;
        };
        if self.observed_submission.swap(true, Ordering::Relaxed) {
            return;
        }
        let request = self.frontier.scope().tier.request;
        for group in &self.groups {
            let storage: Vec<_> = group
                .materials
                .iter()
                .flat_map(|part| part.models.iter().map(|model| model.storage().to_bits()))
                .collect();
            debug!(
                target: "mundus_forest_model_lifecycle",
                event = "directional_submitted",
                frame, observed_frame, ?pass, ?root, node = ?group.node,
                source_generation = request.source_generation, sequence = request.sequence,
                ?storage, "forest directional first observed submission"
            );
        }
    }

    fn groups(frontier: &ForestFrontier<Member>) -> impl Iterator<Item = &Arc<Group>> {
        frontier.entries().iter().filter_map(|entry| {
            let ForestFrontierEntry::Drawable(draw) = entry else {
                return None;
            };
            let Member::Proxy(group) = &*draw.token else {
                return None;
            };
            Some(group)
        })
    }

    fn same_groups(&self, next: &ForestFrontier<Member>) -> bool {
        self.frontier.same_members(next)
            && Self::groups(next)
                .zip(&self.groups)
                .all(|(group, old)| Arc::ptr_eq(group, old))
    }
}

impl Group {
    pub(super) fn source(&self) -> &SourceRoster {
        &self.source
    }

    fn current(&self, input: &Inputs<'_>) -> bool {
        input.models.directional_prepared(self.node)
            && self.source_current(input)
            && self
                .models()
                .all(|model| model.mesh_current(input.geometry))
    }

    fn selection_current(&self, input: &Inputs<'_>) -> bool {
        input.models.directional_selection_prepared(self.node)
            && self.source_current(input)
            && self
                .models()
                .all(|model| model.directional_mesh_available(input.geometry))
    }

    fn source_current(&self, input: &Inputs<'_>) -> bool {
        self.source.matches_window(input.tiers)
            && self.source.current(input.stream, input.tiers.request)
    }

    fn models(&self) -> impl Iterator<Item = &ModelAllocation> {
        self.materials
            .iter()
            .flat_map(|material| material.models.iter().map(Arc::as_ref))
    }
}

type Stock<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static RenderEntity>,
        &'static StaticMeshInstances,
        &'static GlobalTransform,
        &'static InheritedVisibility,
        &'static Mesh3d,
        &'static MeshMaterial3d<StandardMaterial>,
        Option<&'static RenderLayers>,
    ),
    (
        Without<NotShadowCaster>,
        Without<NoCpuCulling>,
        Without<VisibilityRange>,
        Without<SkinnedMesh>,
        Without<MeshMorphWeights>,
    ),
>;

#[derive(Default)]
pub(super) struct ExtractionRejections(VecDeque<ExtractionRejection>);

#[derive(PartialEq, Eq)]
struct ExtractionRejection {
    pass: DirectionalForestPass,
    node: HlodNode,
    material: AssetId<StandardMaterial>,
    reason: capture::Rejection,
}

impl ExtractionRejections {
    fn record(&mut self, frame: u32, rejection: ExtractionRejection) {
        if !bevy::log::tracing::enabled!(bevy::log::Level::DEBUG) || self.0.contains(&rejection) {
            return;
        }
        const RECENT_REJECTIONS: usize = 256;
        if self.0.len() == RECENT_REJECTIONS {
            self.0.pop_front();
        }
        debug!(
            frame,
            pass = ?rejection.pass,
            node = ?rejection.node,
            material = ?rejection.material,
            reason = ?rejection.reason,
            "directional forest extraction rejected"
        );
        self.0.push_back(rejection);
    }
}

fn reserve_source_checks(
    checked: &mut BTreeSet<usize>,
    remaining: &mut usize,
    groups: impl Iterator<Item = (usize, usize)> + Clone,
) -> bool {
    let added = groups
        .clone()
        .filter(|(group, _)| !checked.contains(group))
        .map(|(_, draws)| draws)
        .sum::<usize>();
    let Some(remaining_after) = remaining.checked_sub(added) else {
        return false;
    };
    *remaining = remaining_after;
    checked.extend(groups.map(|(group, _)| group));
    true
}

pub(super) fn install_extraction(render: &mut bevy::app::SubApp) {
    render.add_systems(bevy::render::ExtractSchedule, extract);
}

fn extract(
    driver: Extract<Res<Driver>>,
    startup: Extract<Res<ForestTierStartup>>,
    stream: Extract<Res<Stream>>,
    views: Extract<Res<DirectionalForestViews>>,
    frame: Extract<Res<FrameCount>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    stock: Extract<Stock>,
    storage: Extract<capture::Storage>,
    mut cuts: ResMut<ForestDirectionalCuts>,
    mut rejections: Local<ExtractionRejections>,
) {
    let Some(policy) = driver.directional_policy() else {
        return;
    };
    let limit = policy.max_source_draws.get() as usize;
    let mut offers = Vec::new();
    if let Some(scope) = startup.request_scope(&stream) {
        let live = capture::Live {
            stream: &stream,
            request: scope.request,
            stock: &stock,
            storage: &storage,
            geometry: &geometry,
            textures: &textures,
            materials: &materials,
        };
        let mut groups = BTreeMap::new();
        for view in views.current(&scope) {
            let mut remaining = limit;
            let mut checked = BTreeSet::new();
            let mut certified = 0;
            let mut reused = 0;
            let mut capture_selection = |cut: &Cut| {
                // A recalled group can win selection before its active render
                // binding has been observed. Let standby or stock draw while it
                // prepares without charging a source check or refusal.
                if cut
                    .groups
                    .iter()
                    .any(|group| driver.directional_binding_unobserved(group.node))
                {
                    return None;
                }
                if cut
                    .groups
                    .iter()
                    .any(|group| !view.intersects(group.bounds))
                    || !reserve_source_checks(
                        &mut checked,
                        &mut remaining,
                        cut.groups
                            .iter()
                            .map(|group| (Arc::as_ptr(group).addr(), group.source.covered.len())),
                    )
                {
                    return None;
                }
                let parts = cut
                    .groups
                    .iter()
                    .flat_map(|group| group.materials.iter().map(move |part| (group, part)));
                let payloads = parts
                    .map(|(group, part)| {
                        let result = groups
                            .entry(std::ptr::from_ref(part).addr())
                            .or_insert_with(|| {
                                part.capture.resolve(group, part, &live).map(
                                    |(payload, retained)| {
                                        if retained {
                                            reused += 1;
                                        } else {
                                            certified += 1;
                                        }
                                        payload
                                    },
                                )
                            });
                        match result {
                            Ok(payload) => Some(payload.clone()),
                            Err(reason) => {
                                rejections.record(
                                    frame.0,
                                    ExtractionRejection {
                                        pass: view.pass,
                                        node: group.node,
                                        material: part.material,
                                        reason: *reason,
                                    },
                                );
                                None
                            }
                        }
                    })
                    .collect::<Option<Box<[_]>>>();
                let Some(payloads) = payloads else {
                    cut.receipt.refuse(frame.0);
                    return None;
                };
                Some(ForestDirectionalSelection {
                    groups: payloads,
                    cohort_ends: cut.cohort_ends.clone(),
                    receipt: cut.receipt.clone(),
                })
            };
            for (address @ (pass, _), cut) in &driver.directional().cuts {
                if *pass != view.pass {
                    continue;
                }
                let mut standby = driver
                    .directional()
                    .incumbents
                    .get(address)
                    .and_then(|prior| capture_selection(prior));
                let primary = capture_selection(cut).or_else(|| standby.take());
                if let Some(choice) = &primary
                    && choice.receipt.frame().is_none()
                {
                    debug!(target: "mundus_forest_directional_admission",
                        frame = frame.0, ?address, receipt = ?Arc::as_ptr(&choice.receipt),
                        "directional forest application offer");
                }
                let Some(primary) = primary else { continue };
                offers.push(ForestDirectionalOffer {
                    eye: pass.eye.into(),
                    sun: pass.sun.into(),
                    cascade: pass.cascade,
                    clip_from_world: view.clip_from_world,
                    primary,
                    standby,
                });
            }
            debug!(
                ?view.pass, bounded_source_checks = limit - remaining, certified, reused,
                "directional forest extraction"
            );
        }
    }
    cuts.replace(limit, offers);
    cuts.replace_retained_losses(driver.directional().refused.values().filter_map(|refusal| {
        match refusal {
            Refusal::Unprofitable(declined) => Some(declined.receipt.clone()),
            Refusal::Binding(_) => None,
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_charges_an_incumbent_group_once_per_view() {
        let mut checked = BTreeSet::new();
        let mut remaining = 1024;
        assert!(reserve_source_checks(
            &mut checked,
            &mut remaining,
            [(1, 450)].into_iter()
        ));
        assert!(reserve_source_checks(
            &mut checked,
            &mut remaining,
            [(1, 450), (2, 250)].into_iter()
        ));
        assert_eq!(remaining, 324);
        assert!(!reserve_source_checks(
            &mut checked,
            &mut remaining,
            [(3, 325)].into_iter()
        ));
        assert_eq!(checked, BTreeSet::from([1, 2]));
        assert_eq!(remaining, 324);
    }
}
