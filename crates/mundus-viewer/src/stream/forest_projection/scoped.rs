//! Sparse Update projections borrowed from independently submitted live forest roots.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Weak,
};

use mundus_world::PlacementPageId;
use mundus_world::hlod::{HlodLevel, HlodNode};

use crate::forest_view::{frontier::ForestFrontierScope, runtime::PreparedCut};
use crate::stream::forest_source::ForestProjectionRejection;

use super::*;

/// Physical receipt for one complete normal cut. The owner supplies snapshots
/// from its accepted active attachments, after checking its current eye.
pub(crate) struct ScopedForestCut<'a> {
    pub scope: ForestFrontierScope,
    pub packet: &'a StaticMeshPrimaryPacket,
    pub backing: &'a Arc<PreparedCut>,
    /// These slabs prepare ordinary stock while the renderer keeps the cut.
    pub stock_cells: &'a BTreeSet<HlodNode>,
}

/// Common source and room identity for one physical view's replacement set.
pub(crate) struct ScopedForestView<'a> {
    pub pass: ForestProjectionPass,
    pub eye: Entity,
    pub source_eye: Entity,
    pub room: Entity,
    pub space: &'a str,
}

pub(crate) struct ScopedProjectionInputs<'a> {
    pub stream: &'a Stream,
    pub geometry: &'a MeshStream,
    pub textures: &'a TextureStream,
    pub materials: &'a Assets<StandardMaterial>,
    pub slots: &'a ModelSlots,
    pub frame: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct ScopedForestGrant {
    pub max_roots_per_view: usize,
    /// One bound across both physical views, including their shared standby.
    pub standby: ForestStandbyGrant,
}

pub(crate) type ScopedForestSection<'a> = (
    &'a Arc<NodePacket>,
    &'a Arc<ForestSourcePartition>,
    ForestSourceCoverage,
);

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct SectionAddress {
    room: Entity,
    source_eye: Entity,
    slab: HlodNode,
    coverage: ForestSourceCoverage,
}

#[derive(Default)]
pub(crate) struct ScopedForestProjectionCache {
    views: [Option<Arc<ScopedForestProjection>>; 2],
    attempted: BTreeMap<SectionAddress, ScopedStandbyAttempt>,
    partial: BTreeMap<SectionAddress, PartialProjection>,
    requested: [BTreeSet<SectionAddress>; 2],
}

struct PartialProjection {
    proof: Weak<ForestSourcePartition>,
    partition: Result<Arc<ForestSourcePartition>, ForestProjectionRejection>,
}

struct PreparationBudget {
    partial: bool,
    standby: bool,
    available_bytes: Option<u64>,
}

enum ScopedStandbyAttempt {
    Ready(Weak<StandbyAttempt>),
    Rejected(Arc<StandbyAttempt>),
}

impl ScopedStandbyAttempt {
    fn get(&self) -> Option<Arc<StandbyAttempt>> {
        match self {
            Self::Ready(ready) => ready.upgrade(),
            Self::Rejected(rejected) => Some(rejected.clone()),
        }
    }
}

pub(crate) struct ScopedForestProjection {
    roots: BTreeMap<HlodNode, Arc<ProjectedRoot>>,
    pixels: Arc<BTreeMap<usize, u32>>,
}

struct ProjectedRoot {
    scope: ForestFrontierScope,
    packet: StaticMeshPrimaryPacket,
    backing: Weak<PreparedCut>,
    source_eye: Entity,
    space: String,
    sections: BTreeMap<HlodNode, ProjectedSection>,
    stock_cells: BTreeSet<HlodNode>,
    complete: bool,
}

struct ProjectedSection {
    packet: Arc<NodePacket>,
    attempt: Arc<StandbyAttempt>,
}

#[derive(Default)]
struct StandbyUsage {
    sections: HashSet<usize>,
    draws: usize,
}

impl StandbyUsage {
    fn add(&mut self, standby: &Arc<ForestSourceStandby>, limit: ForestStandbyGrant) -> Option<()> {
        let address = Arc::as_ptr(standby) as usize;
        if self.sections.contains(&address) {
            return Some(());
        }
        let draws = self.draws.checked_add(standby.source_draws)?;
        if draws > limit.max_source_draws {
            return None;
        }
        self.sections.insert(address);
        self.draws = draws;
        Some(())
    }

    /// Each slab of a projected root has a distinct standby, which can already
    /// be counted for the other view. Commit only when the whole root fits.
    fn add_distinct<'a>(
        &mut self,
        standbys: impl Iterator<Item = &'a Arc<ForestSourceStandby>> + Clone,
        limit: ForestStandbyGrant,
    ) -> Option<()> {
        let draws = standbys.clone().try_fold(self.draws, |draws, standby| {
            if self.sections.contains(&(Arc::as_ptr(standby) as usize)) {
                Some(draws)
            } else {
                draws.checked_add(standby.source_draws)
            }
        })?;
        if draws > limit.max_source_draws {
            return None;
        }
        self.sections
            .extend(standbys.map(|standby| Arc::as_ptr(standby) as usize));
        self.draws = draws;
        Some(())
    }
}

impl ScopedForestProjectionCache {
    pub(crate) fn current(
        &self,
        pass: ForestProjectionPass,
    ) -> Option<&Arc<ScopedForestProjection>> {
        self.views[pass.index()].as_ref()
    }

    pub(crate) fn clear_view(&mut self, pass: ForestProjectionPass) {
        self.views[pass.index()] = None;
        self.requested[pass.index()].clear();
        self.prune();
    }

    /// Replace one view from its complete list of current submitted roots.
    /// Missing, rejected, or conflicting coverage keeps its original pages.
    /// Roots later in the iterator use the remaining shared residency grant.
    pub(crate) fn replace_view<'a, Sections>(
        &mut self,
        view: ScopedForestView<'_>,
        cuts: impl IntoIterator<Item = (ScopedForestCut<'a>, Sections)>,
        inputs: &ScopedProjectionInputs<'_>,
        grant: ScopedForestGrant,
    ) where
        Sections: IntoIterator<Item = ScopedForestSection<'a>>,
    {
        let index = view.pass.index();
        let candidates: Vec<_> = cuts.into_iter().take(grant.max_roots_per_view).collect();
        // With no competing view and a whole retained projection, the prior
        // grant allocation still fits. Validate the live backing, then keep
        // the existing request roster and texture floors as well as the cut.
        if self.views[1 - index].is_none()
            && self.views[index].as_ref().is_some_and(|previous| {
                // Complete roots nominate all their sections. Requests left by
                // a rejected or subsequently revoked root still need pruning.
                let sections: usize = previous
                    .roots
                    .values()
                    .map(|root| root.sections.len())
                    .sum();
                candidates.len() == previous.roots.len()
                    && sections == self.requested[index].len()
                    && candidates
                        .iter()
                        .zip(previous.roots.values())
                        .all(|((cut, _), root)| {
                            root.complete
                                && root.matches(&view, cut)
                                && root
                                    .sections
                                    .values()
                                    .all(|section| section.attempt.grant == grant.standby)
                                && coverage_frame(cut.packet).is_some_and(|frame| {
                                    cut.packet.is_authoritative_regional()
                                        || recent_submission(inputs.frame, frame)
                                })
                                && root.backing_is_current(
                                    inputs.stream,
                                    inputs.geometry,
                                    |cut| {
                                        cut.proxy_bindings_current(
                                            inputs.geometry,
                                            inputs.textures,
                                            inputs.materials,
                                        )
                                    },
                                    |standby| {
                                        standby.is_current(
                                            inputs.stream,
                                            inputs.geometry,
                                            inputs.textures,
                                            inputs.materials,
                                        )
                                    },
                                )
                        })
            })
        {
            return;
        }
        if self.views[1 - index].is_some() {
            self.revoke_invalid(
                inputs.stream,
                inputs.geometry,
                inputs.textures,
                inputs.materials,
            );
        }
        self.requested[index].clear();
        let mut usage = StandbyUsage::default();
        let other = self.views[1 - index].as_ref();
        if other.is_some_and(|projection| {
            projection.roots.len() > grant.max_roots_per_view
                || projection
                    .standby()
                    .any(|standby| usage.add(standby, grant.standby).is_none())
        }) {
            self.views[1 - index] = None;
            self.requested[1 - index].clear();
            usage = StandbyUsage::default();
        }
        let previous = self.views[index].clone();
        let mut seen = BTreeSet::new();
        let duplicates: BTreeSet<_> = candidates
            .iter()
            .filter_map(|(cut, _)| (!seen.insert(cut.scope.root)).then_some(cut.scope.root))
            .collect();
        let mut roots = BTreeMap::new();
        // A new partial section builds its residual page indices. The
        // remaining sections keep their stock demand until their turn.
        let allow_standby = inputs.stream.allows_new_forest_standby();
        let mut preparation = PreparationBudget {
            partial: allow_standby,
            standby: allow_standby,
            available_bytes: None,
        };
        for (cut, sections) in candidates {
            let root = cut.scope.root;
            if duplicates.contains(&root) {
                continue;
            }
            if let Some(cut) = self.prepare_root(
                &view,
                cut,
                sections,
                previous.as_ref().and_then(|p| p.roots.get(&root)),
                inputs,
                grant.standby,
                &mut usage,
                &mut preparation,
            ) {
                roots.insert(root, cut);
            }
        }
        if !previous.as_ref().is_some_and(|previous| {
            roots.len() == previous.roots.len()
                && roots.iter().all(|(node, root)| {
                    previous
                        .roots
                        .get(node)
                        .is_some_and(|old| Arc::ptr_eq(old, root))
                })
        }) {
            self.views[index] = ScopedForestProjection::new(roots);
        }
        self.prune();
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Root selection shares preparation and standby budgets across candidates"
    )]
    fn prepare_root<'a>(
        &mut self,
        view: &ScopedForestView<'_>,
        cut: ScopedForestCut<'_>,
        sections: impl IntoIterator<Item = ScopedForestSection<'a>>,
        previous: Option<&Arc<ProjectedRoot>>,
        inputs: &ScopedProjectionInputs<'_>,
        grant: ForestStandbyGrant,
        usage: &mut StandbyUsage,
        preparation: &mut PreparationBudget,
    ) -> Option<Arc<ProjectedRoot>> {
        let scope = cut.scope;
        let completed_frame = coverage_frame(cut.packet)?;
        if scope.eye != view.eye
            || scope.tier.room != view.room
            || scope.root.level() != HlodLevel::Cell1024
            || inputs.geometry.forest_geometry_manifest() != Some(scope.tier.geometry_manifest)
            || !valid_room(inputs.stream, view.space, scope, view.source_eye)
            || (!cut.packet.is_authoritative_regional()
                && !recent_submission(inputs.frame, completed_frame))
            || !cut.backing.proxy_bindings_current(
                inputs.geometry,
                inputs.textures,
                inputs.materials,
            )
        {
            return None;
        }
        let previous = previous.filter(|old| old.matches(view, &cut));
        if let Some(previous) = previous.filter(|root| root.complete)
            && previous.sections.values().all(|section| {
                section.attempt.grant == grant
                    && section.backing_is_current(inputs.stream, &previous.space, |standby| {
                        standby.is_current(
                            inputs.stream,
                            inputs.geometry,
                            inputs.textures,
                            inputs.materials,
                        )
                    })
            })
            && usage.add_distinct(previous.standby(), grant).is_some()
        {
            self.requested[view.pass.index()].extend(previous.sections.iter().map(
                |(&slab, section)| SectionAddress {
                    room: view.room,
                    source_eye: view.source_eye,
                    slab,
                    coverage: section.attempt.coverage,
                },
            ));
            return Some(previous.clone());
        }
        let _zone = info_span!("forest.projection.prepare_root").entered();
        // Reject malformed root membership before recording any standby usage.
        let mut sections: Vec<_> = sections.into_iter().collect();
        let mut seen = BTreeSet::new();
        for &(packet, proof, _) in &sections {
            let slab = packet.parent();
            if proof.coverage != ForestSourceCoverage::Parent
                || packet.request() != scope.tier.request
                || slab.level() != HlodLevel::Cell256
                || slab.parent()?.parent()? != scope.root
                || !seen.insert(slab)
            {
                return None;
            }
        }

        sections.retain(|(packet, _, _)| !cut.stock_cells.contains(&packet.parent()));
        let mut retained = BTreeMap::new();
        let sections_len = sections.len();
        for (packet, proof, coverage) in sections {
            let slab = packet.parent();
            let address = SectionAddress {
                room: view.room,
                source_eye: view.source_eye,
                slab,
                coverage,
            };
            self.requested[view.pass.index()].insert(address);
            let partition = match coverage {
                ForestSourceCoverage::Parent => Some(proof.clone()),
                ForestSourceCoverage::Children(_) => {
                    self.partial_projection(address, packet, proof, inputs, preparation)
                }
            };
            let Some(partition) = partition else { continue };
            let Some(source) = partition.current(inputs.stream, packet, view.room, view.space)
            else {
                continue;
            };
            let Some(attempt) = self.section(
                address,
                packet,
                &partition,
                source,
                inputs,
                grant,
                usage,
                &mut preparation.standby,
            ) else {
                continue;
            };
            // An unprojected section keeps all of its ordinary demand. The
            // renderer still owns the complete cut under the same receipt.
            retained.insert(
                slab,
                ProjectedSection {
                    packet: packet.clone(),
                    attempt,
                },
            );
        }
        let complete = retained.len() == sections_len;
        if let Some(previous) = previous
            && previous.complete == complete
            && previous.sections.len() == retained.len()
            && retained.iter().all(|(slab, section)| {
                previous
                    .sections
                    .get(slab)
                    .is_some_and(|old| Arc::ptr_eq(&old.attempt, &section.attempt))
            })
        {
            return Some(previous.clone());
        }
        (!retained.is_empty()).then(|| {
            Arc::new(ProjectedRoot {
                scope,
                packet: cut.packet.clone(),
                backing: Arc::downgrade(cut.backing),
                source_eye: view.source_eye,
                space: view.space.to_owned(),
                sections: retained,
                stock_cells: cut.stock_cells.clone(),
                complete,
            })
        })
    }

    fn partial_projection(
        &mut self,
        address: SectionAddress,
        packet: &Arc<NodePacket>,
        proof: &Arc<ForestSourcePartition>,
        inputs: &ScopedProjectionInputs<'_>,
        preparation: &mut PreparationBudget,
    ) -> Option<Arc<ForestSourcePartition>> {
        if let Some(previous) = self
            .partial
            .get(&address)
            .filter(|state| state.proof.as_ptr() == Arc::as_ptr(proof))
        {
            match &previous.partition {
                Ok(partition) => return Some(partition.clone()),
                Err(ForestProjectionRejection::Invalid) => return None,
                Err(ForestProjectionRejection::Budget(required)) => {
                    if !preparation.partial
                        || *preparation
                            .available_bytes
                            .get_or_insert_with(|| inputs.stream.forest_host_headroom())
                            < *required
                    {
                        return None;
                    }
                }
            }
        }
        if !std::mem::take(&mut preparation.partial) {
            return None;
        }
        // Free the old structural reservation before preparing a new proof.
        self.partial.remove(&address);
        let _zone = info_span!("forest.projection.prepare_partial").entered();
        let partition = proof.project_children(inputs.stream, packet, address.coverage);
        self.partial.insert(
            address,
            PartialProjection {
                proof: Arc::downgrade(proof),
                partition: partition.clone(),
            },
        );
        partition.ok()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Current source and shared fallback draw bound"
    )]
    fn section(
        &mut self,
        address: SectionAddress,
        packet: &NodePacket,
        partition: &Arc<ForestSourcePartition>,
        source: CurrentForestSource<'_>,
        inputs: &ScopedProjectionInputs<'_>,
        grant: ForestStandbyGrant,
        usage: &mut StandbyUsage,
        prepare: &mut bool,
    ) -> Option<Arc<StandbyAttempt>> {
        let cached = self
            .attempted
            .get(&address)
            .and_then(ScopedStandbyAttempt::get)
            .filter(|standby| Arc::ptr_eq(&standby.partition, partition) && standby.grant == grant);
        let is_current = |ready: &ForestSourceStandby| {
            ready.is_current(
                inputs.stream,
                inputs.geometry,
                inputs.textures,
                inputs.materials,
            )
        };
        if let Some(standby) = cached.as_ref()
            && let Some(ready) = standby.reusable.as_ref()
            && source.binding_revisions_match(inputs.stream, address.source_eye, &standby.bindings)
            && is_current(ready)
        {
            usage.add(ready, grant)?;
            return Some(standby.clone());
        }
        if !*prepare
            || usage.draws.checked_add(source.replaced_draw_count()?)? > grant.max_source_draws
        {
            return None;
        }
        let bindings = source.binding_revisions(inputs.stream, address.source_eye)?;
        let assets = asset_stamps(packet, inputs.geometry, inputs.textures, inputs.slots)?;
        let reusable = if let Some(standby) = cached
            && standby.bindings == bindings
            && standby.assets == assets
        {
            // Reject loss without a new generation until the binding or asset
            // which previously allowed preparation has changed.
            standby.reusable.as_ref()?;
            None
        } else {
            *prepare = false;
            let _zone = info_span!("forest.projection.prepare_standby").entered();
            ForestSourceStandby::prepare(
                packet,
                source,
                inputs.stream,
                inputs.geometry,
                inputs.textures,
                inputs.materials,
                inputs.slots,
                grant,
            )
            .filter(is_current)
            .map(Arc::new)
        };
        let attempt = StandbyAttempt {
            partition: partition.clone(),
            eye: address.source_eye,
            room: address.room,
            coverage: address.coverage,
            bindings,
            assets,
            grant,
            reusable,
        };
        if let Some(ready) = &attempt.reusable {
            usage.add(ready, grant)?;
            let attempt = Arc::new(attempt);
            self.attempted.insert(
                address,
                ScopedStandbyAttempt::Ready(Arc::downgrade(&attempt)),
            );
            return Some(attempt);
        } else {
            self.attempted
                .insert(address, ScopedStandbyAttempt::Rejected(Arc::new(attempt)));
        }
        None
    }

    /// Revalidate all roots before handing a changed snapshot to demand.
    /// A shared binding loss removes every affected root in the same operation.
    pub(crate) fn revoke_invalid(
        &mut self,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> [bool; 2] {
        self.revoke_where(|_, root| {
            !root.backing_is_current(
                stream,
                geometry,
                |cut| cut.proxy_bindings_current(geometry, textures, materials),
                |standby| standby.is_current(stream, geometry, textures, materials),
            )
        })
    }

    /// Recheck after mesh polling and after binding shared geometry.
    pub(crate) fn revoke_mesh_backing(
        &mut self,
        stream: &Stream,
        geometry: &MeshStream,
        mut release_main_page: impl FnMut(Entity, PlacementPageId),
    ) -> [bool; 2] {
        self.revoke_where(|pass, root| {
            let revoked = !root.backing_is_current(
                stream,
                geometry,
                |cut| cut.proxy_meshes_current(geometry),
                |standby| standby.meshes_are_current(stream, geometry),
            );
            if revoked && matches!(pass, ForestProjectionPass::Main) {
                for page in root
                    .sections
                    .values()
                    .flat_map(|section| section.attempt.partition.projected_pages())
                {
                    release_main_page(root.scope.tier.room, page);
                }
            }
            revoked
        })
    }

    fn revoke_where(
        &mut self,
        mut revoked: impl FnMut(ForestProjectionPass, &ProjectedRoot) -> bool,
    ) -> [bool; 2] {
        let changed = ForestProjectionPass::ALL.map(|pass| {
            let view = &mut self.views[pass.index()];
            let Some(previous) = view else { return false };
            let invalid: Vec<_> = previous
                .roots
                .iter()
                .filter_map(|(&node, root)| revoked(pass, root).then_some(node))
                .collect();
            if invalid.is_empty() {
                return false;
            }
            let mut valid = previous.roots.clone();
            for node in invalid {
                valid.remove(&node);
            }
            *view = ScopedForestProjection::new(valid);
            true
        });
        if changed.contains(&true) {
            self.prune();
        }
        changed
    }

    fn prune(&mut self) {
        self.partial
            .retain(|key, _| self.requested.iter().any(|scope| scope.contains(key)));
        self.attempted.retain(|key, attempt| match attempt {
            ScopedStandbyAttempt::Ready(attempt) => attempt.strong_count() != 0,
            ScopedStandbyAttempt::Rejected(_) => {
                self.requested.iter().any(|scope| scope.contains(key))
            }
        });
    }
}

impl ScopedForestProjection {
    fn new(roots: BTreeMap<HlodNode, Arc<ProjectedRoot>>) -> Option<Arc<Self>> {
        if roots.is_empty() {
            return None;
        }
        let mut pixels = BTreeMap::<_, u32>::new();
        for standby in roots.values().flat_map(|root| root.standby()) {
            standby.add_texture_floors(&mut pixels);
        }
        Some(Arc::new(Self {
            roots,
            pixels: Arc::new(pixels),
        }))
    }

    pub(in crate::stream) fn page_partition(
        &self,
        id: PlacementPageId,
    ) -> Option<&ForestSourcePartition> {
        let slab = HlodNode::new(HlodLevel::Cell256, id.cell).ok()?;
        let node = slab.parent()?.parent()?;
        Some(
            &self
                .roots
                .get(&node)?
                .sections
                .get(&slab)?
                .attempt
                .partition,
        )
    }

    pub(in crate::stream) fn projected_pages(&self) -> impl Iterator<Item = PlacementPageId> + '_ {
        self.roots
            .values()
            .flat_map(|root| root.sections.values())
            .flat_map(|section| section.attempt.partition.projected_pages())
    }

    pub(in crate::stream) fn projected_changes(
        &self,
        previous: &Self,
        mut add: impl FnMut(PlacementPageId),
    ) {
        if std::ptr::eq(self, previous) {
            return;
        }
        for (cut, other) in [(self, previous), (previous, self)] {
            for (node, root) in &cut.roots {
                let prior = other.roots.get(node);
                if prior.is_some_and(|other| Arc::ptr_eq(root, other)) {
                    continue;
                }
                for (cell, section) in &root.sections {
                    let partition = &section.attempt.partition;
                    let unchanged = prior
                        .and_then(|root| root.sections.get(cell))
                        .is_some_and(|old| Arc::ptr_eq(partition, &old.attempt.partition));
                    if !unchanged {
                        partition.projected_pages().for_each(&mut add);
                    }
                }
            }
        }
    }

    pub(in crate::stream) fn cpu_receipt(&self, id: PlacementPageId) -> Option<receipts::Applied> {
        let slab = HlodNode::new(HlodLevel::Cell256, id.cell).ok()?;
        let root = self.roots.get(&slab.parent()?.parent()?)?;
        let section = root.sections.get(&slab)?;
        Some(receipts::Applied::new(
            root.scope.root,
            root.scope.eye,
            root.packet.generation().get(),
            coverage_frame(&root.packet)?,
            section.attempt.partition.coverage,
        ))
    }

    pub(crate) fn retained_texture_pixels(&self) -> &Arc<BTreeMap<usize, u32>> {
        &self.pixels
    }

    pub(in crate::stream) fn coarse_meshes(&self) -> impl Iterator<Item = usize> + '_ {
        self.standby()
            .flat_map(|standby| standby.meshes.keys().map(|&(slot, _)| slot))
    }

    fn applies(&self, stream: &Stream, space: &str) -> bool {
        self.roots
            .values()
            .all(|root| root.space == space && root.current(stream))
    }

    pub(in crate::stream) fn for_current(
        self: &Arc<Self>,
        stream: &Stream,
        space: &str,
    ) -> Option<Arc<Self>> {
        if self.applies(stream, space) {
            return Some(self.clone());
        }
        Self::new(
            self.roots
                .iter()
                .filter(|(_, root)| root.space == space && root.current(stream))
                .map(|(&node, root)| (node, root.clone()))
                .collect(),
        )
    }

    pub(in crate::stream) fn same_coverage(&self, other: &Self) -> bool {
        // A renewed standby receipt can certify the same immutable page partition.
        if std::ptr::eq(self, other) {
            return true;
        }
        self.roots.len() == other.roots.len()
            && self.roots.iter().all(|(node, root)| {
                other.roots.get(node).is_some_and(|other| {
                    Arc::ptr_eq(root, other)
                        || root.scope == other.scope
                            && root.sections.len() == other.sections.len()
                            && root.sections.iter().all(|(slab, section)| {
                                other.sections.get(slab).is_some_and(|old| {
                                    Arc::ptr_eq(&old.attempt.partition, &section.attempt.partition)
                                })
                            })
                })
            })
    }

    fn standby(&self) -> impl Iterator<Item = &Arc<ForestSourceStandby>> {
        self.roots.values().flat_map(|root| root.standby())
    }
}

impl ProjectedRoot {
    fn matches(&self, view: &ScopedForestView<'_>, cut: &ScopedForestCut<'_>) -> bool {
        self.scope == cut.scope
            && self.scope.eye == view.eye
            && self.scope.tier.room == view.room
            && self.source_eye == view.source_eye
            && self.space == view.space
            && self.packet.generation() == cut.packet.generation()
            && self.backing.as_ptr() == Arc::as_ptr(cut.backing)
            && &self.stock_cells == cut.stock_cells
    }

    fn ownership_is_current(&self, stream: &Stream) -> bool {
        valid_room(stream, &self.space, self.scope, self.source_eye)
            && self.backing.strong_count() != 0
            && coverage_frame(&self.packet).is_some()
    }

    fn current(&self, stream: &Stream) -> bool {
        self.ownership_is_current(stream)
            && self.sections.values().all(|section| {
                section
                    .attempt
                    .partition
                    .is_current(stream, self.scope.tier.request)
            })
    }

    fn backing_is_current(
        &self,
        stream: &Stream,
        geometry: &MeshStream,
        proxy: impl Fn(&PreparedCut) -> bool,
        backing: impl Fn(&ForestSourceStandby) -> bool,
    ) -> bool {
        self.ownership_is_current(stream)
            && geometry.forest_geometry_manifest() == Some(self.scope.tier.geometry_manifest)
            && self.backing.upgrade().is_some_and(|cut| proxy(&cut))
            && self
                .sections
                .values()
                .all(|section| section.backing_is_current(stream, &self.space, &backing))
    }

    fn standby(&self) -> impl Iterator<Item = &Arc<ForestSourceStandby>> + Clone {
        self.sections
            .values()
            .filter_map(|section| section.attempt.reusable.as_ref())
    }
}

impl ProjectedSection {
    fn backing_is_current(
        &self,
        stream: &Stream,
        space: &str,
        backing: impl Fn(&ForestSourceStandby) -> bool,
    ) -> bool {
        let attempt = &self.attempt;
        attempt
            .partition
            .current(stream, &self.packet, attempt.room, space)
            .is_some_and(|source| {
                source.binding_revisions_match(stream, attempt.eye, &attempt.bindings)
            })
            && attempt.reusable.as_deref().is_some_and(backing)
    }
}

fn recent_submission(frame: u32, completed: u32) -> bool {
    // Update can overlap one render invocation. Allow its latest finished
    // receipt, while requiring an earlier application frame.
    matches!(frame.wrapping_sub(completed), 1 | 2)
}

fn coverage_frame(packet: &StaticMeshPrimaryPacket) -> Option<u32> {
    if packet.is_authoritative_regional() {
        packet.coverage_frame()
    } else {
        let (frame, frontier) = packet.completed_frontier()?;
        (frontier == StaticMeshRangeFrontier::Parent).then_some(frame)
    }
}

fn valid_room(
    stream: &Stream,
    space: &str,
    scope: ForestFrontierScope,
    source_eye: Entity,
) -> bool {
    stream
        .selected_placement_source(space)
        .is_some_and(|(_, authority)| authority == scope.tier.authority)
        && stream.ready_forest_room(space, source_eye) == Some(scope.tier.room)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_frame_must_precede_update_with_at_most_one_render_in_flight() {
        assert!(recent_submission(80, 79));
        assert!(recent_submission(80, 78));
        assert!(recent_submission(0, u32::MAX));
        assert!(!recent_submission(80, 77));
        assert!(!recent_submission(80, 80));
        assert!(!recent_submission(80, 81));
    }

    fn standby(
        mesh: Handle<Mesh>,
        texture: Handle<Image>,
        physical: TextureId,
    ) -> Arc<ForestSourceStandby> {
        Arc::new(ForestSourceStandby {
            meshes: BTreeMap::from([(
                (0, 0),
                MeshStandby {
                    handle: mesh,
                    reserved_bytes: 30,
                },
            )]),
            textures: BTreeMap::from([(
                0,
                TextureStandby {
                    handle: texture,
                    physical,
                    mip: 0,
                    pixels: 4,
                },
            )]),
            surface_pixels: BTreeMap::new(),
            materials: BTreeMap::new(),
            retained_bytes: 50,
            source_draws: 2,
        })
    }

    #[test]
    fn views_share_the_exact_section_under_a_single_source_draw_bound() {
        let meshes = Assets::<Mesh>::default();
        let images = Assets::<Image>::default();
        let mesh = meshes.reserve_handle();
        let texture = images.reserve_handle();
        let physical = TextureId::new();
        let one = standby(mesh.clone(), texture.clone(), physical);
        let two = standby(mesh.clone(), texture.clone(), physical);
        let third = standby(mesh, texture, TextureId::new());
        let grant = ForestStandbyGrant {
            max_source_draws: 6,
        };
        let mut usage = StandbyUsage::default();
        assert!(usage.add(&one, grant).is_some());
        assert!(usage.add(&one, grant).is_some());
        assert_eq!(usage.draws, 2);
        assert!(usage.add(&two, grant).is_some());
        assert_eq!(usage.draws, 4);
        assert!(usage.add(&third, grant).is_some());
        assert_eq!(usage.draws, 6);
        let smaller = ForestStandbyGrant {
            max_source_draws: 3,
            ..grant
        };
        let mut usage = StandbyUsage::default();
        assert!(usage.add(&one, smaller).is_some());
        assert!(usage.add(&two, smaller).is_none());
        assert!(usage.add(&two, smaller).is_none());
        assert_eq!(usage.draws, 2);
        assert!(usage.add(&two, grant).is_some());
        assert_eq!(usage.draws, 4);
    }

    #[test]
    fn rejected_complete_root_does_not_spend_any_shared_standby() {
        let meshes = Assets::<Mesh>::default();
        let images = Assets::<Image>::default();
        let mesh = meshes.reserve_handle();
        let texture = images.reserve_handle();
        let one = standby(mesh.clone(), texture.clone(), TextureId::new());
        let two = standby(mesh.clone(), texture.clone(), TextureId::new());
        let three = standby(mesh, texture, TextureId::new());
        let grant = ForestStandbyGrant {
            max_source_draws: 4,
        };
        let mut usage = StandbyUsage::default();
        assert!(usage.add(&one, grant).is_some());
        assert!(
            usage
                .add_distinct([&one, &two, &three].into_iter(), grant)
                .is_none()
        );
        assert_eq!(usage.draws, 2);
        assert!(
            usage
                .add_distinct([&one, &three].into_iter(), grant)
                .is_some()
        );
        assert_eq!(usage.draws, 4);
        assert!(usage.add(&two, grant).is_none());
    }
}
