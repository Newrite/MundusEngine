//! Sparse Update projections borrowed from independently submitted live forest roots.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Weak,
};

use mundus_world::hlod::{HlodLevel, HlodNode};

use crate::forest_view::{frontier::ForestFrontierScope, runtime::PreparedCut};
use crate::stream::forest_source::ForestProjectionRejection;

use super::*;

/// Physical receipt for one complete normal cut. The owner supplies snapshots
/// from its accepted active attachments, after checking its current eye.
pub(crate) struct ScopedForestCut<'a> {
    pub scope: ForestFrontierScope,
    pub packet: &'a StaticMeshPrimaryPacket,
    pub completed_frame: u32,
    pub backing: &'a Arc<PreparedCut>,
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
    pub stream: &'a mut Stream,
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
    Denied(Arc<StandbyAttempt>, StandbyCost),
}

impl ScopedStandbyAttempt {
    fn get(&self) -> Option<Arc<StandbyAttempt>> {
        match self {
            Self::Ready(ready) => ready.upgrade(),
            Self::Rejected(rejected) => Some(rejected.clone()),
            Self::Denied(rejected, _) => Some(rejected.clone()),
        }
    }
}

pub(crate) struct ScopedForestProjection {
    roots: BTreeMap<HlodNode, Arc<ProjectedRoot>>,
    pixels: BTreeMap<usize, u32>,
}

struct ProjectedRoot {
    scope: ForestFrontierScope,
    packet: StaticMeshPrimaryPacket,
    completed_frame: u32,
    backing: Weak<PreparedCut>,
    source_eye: Entity,
    space: String,
    sections: BTreeMap<HlodNode, ProjectedSection>,
}

struct ProjectedSection {
    packet: Arc<NodePacket>,
    attempt: Arc<StandbyAttempt>,
}

#[derive(Clone, Default)]
struct StandbyUsage {
    sections: HashSet<usize>,
    meshes: HashSet<AssetId<Mesh>>,
    textures: HashSet<TextureId>,
    draws: usize,
    bytes: u64,
}

/// Retain just the logical reservations after admission fails. The denied
/// section holds no mesh or texture handles and needs no covered-draw replay
/// until this exact cost fits or its source stamps change.
struct StandbyCost {
    draws: usize,
    meshes: HashMap<AssetId<Mesh>, u64>,
    textures: HashMap<TextureId, u64>,
}

impl StandbyCost {
    fn of(standby: &ForestSourceStandby) -> Self {
        let mut result = Self {
            draws: standby.source_draws,
            meshes: HashMap::new(),
            textures: HashMap::new(),
        };
        for mesh in standby.meshes.values() {
            result
                .meshes
                .entry(mesh.handle.id())
                .or_insert(mesh.reserved_bytes);
        }
        for texture in standby.textures.values() {
            result
                .textures
                .entry(texture.physical)
                .or_insert(texture.reserved_bytes);
        }
        result
    }

    fn fits(&self, usage: &StandbyUsage, grant: ForestStandbyGrant) -> bool {
        usage
            .draws
            .checked_add(self.draws)
            .is_some_and(|draws| draws <= grant.max_source_draws)
            && self
                .meshes
                .iter()
                .filter(|(id, _)| !usage.meshes.contains(id))
                .map(|(_, &bytes)| bytes)
                .chain(
                    self.textures
                        .iter()
                        .filter(|(id, _)| !usage.textures.contains(id))
                        .map(|(_, &bytes)| bytes),
                )
                .try_fold(usage.bytes, |current, bytes| {
                    charge(current, bytes, grant.max_retained_bytes)
                })
                .is_some()
    }
}

impl StandbyUsage {
    fn add(&mut self, standby: &Arc<ForestSourceStandby>, limit: ForestStandbyGrant) -> Option<()> {
        if !self.sections.insert(Arc::as_ptr(standby) as usize) {
            return Some(());
        }
        self.draws = self.draws.checked_add(standby.source_draws)?;
        if self.draws > limit.max_source_draws {
            return None;
        }
        for mesh in standby.meshes.values() {
            if self.meshes.insert(mesh.handle.id()) {
                self.bytes = charge(self.bytes, mesh.reserved_bytes, limit.max_retained_bytes)?;
            }
        }
        for texture in standby.textures.values() {
            if self.textures.insert(texture.physical) {
                self.bytes = charge(self.bytes, texture.reserved_bytes, limit.max_retained_bytes)?;
            }
        }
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
        inputs: &mut ScopedProjectionInputs<'_>,
        grant: ScopedForestGrant,
    ) where
        Sections: IntoIterator<Item = ScopedForestSection<'a>>,
    {
        let index = view.pass.index();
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
        let candidates: Vec<_> = cuts.into_iter().take(grant.max_roots_per_view).collect();
        let mut seen = BTreeSet::new();
        let duplicates: BTreeSet<_> = candidates
            .iter()
            .filter_map(|(cut, _)| (!seen.insert(cut.scope.root)).then_some(cut.scope.root))
            .collect();
        let mut roots = BTreeMap::new();
        // A new partial section builds its residual page indices. The
        // remaining sections keep their stock demand until their turn.
        let mut preparation = PreparationBudget {
            partial: true,
            standby: true,
            available_bytes: None,
        };
        for (cut, sections) in candidates {
            let root = cut.scope.root;
            if duplicates.contains(&root) {
                continue;
            }
            let mut reservation = usage.clone();
            if let Some(cut) = self.prepare_root(
                &view,
                cut,
                sections,
                inputs,
                grant.standby,
                &mut reservation,
                &mut preparation,
            ) {
                usage = reservation;
                roots.insert(root, Arc::new(cut));
            }
        }
        self.views[index] = ScopedForestProjection::new(roots);
        self.prune();
    }

    fn prepare_root<'a>(
        &mut self,
        view: &ScopedForestView<'_>,
        cut: ScopedForestCut<'_>,
        sections: impl IntoIterator<Item = ScopedForestSection<'a>>,
        inputs: &mut ScopedProjectionInputs<'_>,
        grant: ForestStandbyGrant,
        reservation: &mut StandbyUsage,
        preparation: &mut PreparationBudget,
    ) -> Option<ProjectedRoot> {
        let scope = cut.scope;
        if scope.eye != view.eye
            || scope.tier.room != view.room
            || scope.root.level() != HlodLevel::Cell1024
            || inputs.geometry.forest_geometry_manifest() != Some(scope.tier.geometry_manifest)
            || !valid_room(inputs.stream, view.space, scope, view.source_eye)
            || !recent_submission(inputs.frame, cut.completed_frame)
            || cut.packet.completed_frontier()
                != Some((cut.completed_frame, StaticMeshRangeFrontier::Parent))
            || !cut.backing.proxy_bindings_current(
                inputs.geometry,
                inputs.textures,
                inputs.materials,
            )
        {
            return None;
        }
        let mut retained = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (packet, proof, coverage) in sections {
            let slab = packet.parent();
            if proof.coverage != ForestSourceCoverage::Parent
                || packet.request() != scope.tier.request
                || slab.level() != HlodLevel::Cell256
                || slab.parent()?.parent()? != scope.root
                || !seen.insert(slab)
            {
                return None;
            }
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
                reservation,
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
        (!retained.is_empty()).then(|| ProjectedRoot {
            scope,
            packet: cut.packet.clone(),
            completed_frame: cut.completed_frame,
            backing: Arc::downgrade(cut.backing),
            source_eye: view.source_eye,
            space: view.space.to_owned(),
            sections: retained,
        })
    }

    fn partial_projection(
        &mut self,
        address: SectionAddress,
        packet: &Arc<NodePacket>,
        proof: &Arc<ForestSourcePartition>,
        inputs: &mut ScopedProjectionInputs<'_>,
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
                            .get_or_insert_with(|| inputs.stream.forest_model_available_bytes())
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
        reason = "Current source and shared standby admission"
    )]
    fn section(
        &mut self,
        address: SectionAddress,
        packet: &NodePacket,
        partition: &Arc<ForestSourcePartition>,
        source: CurrentForestSource<'_>,
        inputs: &ScopedProjectionInputs<'_>,
        grant: ForestStandbyGrant,
        reservation: &mut StandbyUsage,
        prepare: &mut bool,
    ) -> Option<Arc<StandbyAttempt>> {
        let bindings = source.binding_revisions(inputs.stream, address.source_eye)?;
        let assets = asset_stamps(packet, inputs.geometry, inputs.textures, inputs.slots)?;
        let cached = self
            .attempted
            .get(&address)
            .and_then(|entry| Some((entry, entry.get()?)))
            .filter(|(_, standby)| {
                Arc::ptr_eq(&standby.partition, partition)
                    && standby.bindings == bindings
                    && standby.assets == assets
                    && standby.grant == grant
            });
        let is_current = |ready: &ForestSourceStandby| {
            ready.is_current(
                inputs.stream,
                inputs.geometry,
                inputs.textures,
                inputs.materials,
            )
        };
        let reusable = match cached {
            Some((ScopedStandbyAttempt::Ready(_), standby)) => {
                let ready = standby.reusable.as_ref()?;
                if is_current(ready) {
                    let mut next = reservation.clone();
                    if next.add(ready, grant).is_some() {
                        *reservation = next;
                        return Some(standby);
                    }
                    Some(ready.clone())
                } else {
                    None
                }
            }
            Some((ScopedStandbyAttempt::Rejected(_), _)) => return None,
            Some((ScopedStandbyAttempt::Denied(_, cost), _)) if !cost.fits(reservation, grant) => {
                return None;
            }
            _ => {
                if reservation
                    .draws
                    .checked_add(source.replaced_draw_count()?)?
                    > grant.max_source_draws
                    || !std::mem::take(prepare)
                {
                    return None;
                }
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
            }
        };
        let mut attempt = StandbyAttempt {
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
            let mut next = reservation.clone();
            if next.add(ready, grant).is_some() {
                *reservation = next;
                let attempt = Arc::new(attempt);
                self.attempted.insert(
                    address,
                    ScopedStandbyAttempt::Ready(Arc::downgrade(&attempt)),
                );
                return Some(attempt);
            }
            let cost = StandbyCost::of(ready);
            attempt.reusable = None;
            self.attempted.insert(
                address,
                ScopedStandbyAttempt::Denied(Arc::new(attempt), cost),
            );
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
        self.revoke_where(|root| {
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
    ) -> [bool; 2] {
        self.revoke_where(|root| {
            !root.backing_is_current(
                stream,
                geometry,
                |cut| cut.proxy_meshes_current(geometry),
                |standby| standby.meshes_are_current(stream, geometry),
            )
        })
    }

    fn revoke_where(&mut self, revoked: impl Fn(&ProjectedRoot) -> bool) -> [bool; 2] {
        let changed = self.views.each_mut().map(|view| {
            let Some(previous) = view else { return false };
            let invalid: Vec<_> = previous
                .roots
                .iter()
                .filter_map(|(&node, root)| revoked(root).then_some(node))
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
            ScopedStandbyAttempt::Rejected(_) | ScopedStandbyAttempt::Denied(_, _) => {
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
        let mut out = Self {
            roots,
            pixels: BTreeMap::new(),
        };
        let mut pixels = BTreeMap::<_, u32>::new();
        for standby in out.standby() {
            for (&slot, texture) in &standby.textures {
                pixels
                    .entry(slot)
                    .and_modify(|floor| *floor = (*floor).max(texture.pixels))
                    .or_insert(texture.pixels);
            }
        }
        out.pixels = pixels;
        Some(Arc::new(out))
    }

    pub(crate) fn page(&self, id: PlacementPageId, root: Entity) -> Option<&ForestPageResidual> {
        let slab = HlodNode::new(HlodLevel::Cell256, id.cell).ok()?;
        let node = slab.parent()?.parent()?;
        self.roots
            .get(&node)?
            .sections
            .get(&slab)?
            .attempt
            .partition
            .page_at(id, root)
    }

    pub(in crate::stream) fn cpu_receipt(&self, id: PlacementPageId) -> Option<receipts::Applied> {
        let slab = HlodNode::new(HlodLevel::Cell256, id.cell).ok()?;
        let root = self.roots.get(&slab.parent()?.parent()?)?;
        let section = root.sections.get(&slab)?;
        Some(receipts::Applied::new(
            root.scope.root,
            root.scope.eye,
            root.packet.generation().get(),
            root.completed_frame,
            section.attempt.partition.coverage,
        ))
    }

    pub(crate) fn retained_texture_pixels(&self) -> &BTreeMap<usize, u32> {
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
        self.roots.len() == other.roots.len()
            && self.roots.iter().all(|(node, root)| {
                other.roots.get(node).is_some_and(|other| {
                    root.scope == other.scope
                        && root.sections.len() == other.sections.len()
                        && root.sections.iter().all(|(slab, section)| {
                            other
                                .sections
                                .get(slab)
                                .is_some_and(|old| Arc::ptr_eq(&old.attempt, &section.attempt))
                        })
                })
            })
    }

    fn standby(&self) -> impl Iterator<Item = &Arc<ForestSourceStandby>> {
        self.roots.values().flat_map(|root| root.standby())
    }
}

impl ProjectedRoot {
    fn current(&self, stream: &Stream) -> bool {
        valid_room(stream, &self.space, self.scope, self.source_eye)
            && self.backing.strong_count() != 0
            && self
                .packet
                .completed_frontier()
                .is_some_and(|(_, frontier)| frontier == StaticMeshRangeFrontier::Parent)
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
        self.current(stream)
            && geometry.forest_geometry_manifest() == Some(self.scope.tier.geometry_manifest)
            && self.backing.upgrade().is_some_and(|cut| proxy(&cut))
            && self.sections.values().all(|section| {
                let attempt = &section.attempt;
                attempt
                    .partition
                    .current(stream, &section.packet, attempt.room, &self.space)
                    .and_then(|source| source.binding_revisions(stream, attempt.eye))
                    .is_some_and(|bindings| bindings == attempt.bindings)
                    && attempt.reusable.as_deref().is_some_and(&backing)
            })
    }

    fn standby(&self) -> impl Iterator<Item = &Arc<ForestSourceStandby>> {
        self.sections
            .values()
            .filter_map(|section| section.attempt.reusable.as_ref())
    }
}

fn recent_submission(frame: u32, completed: u32) -> bool {
    // Update can overlap one render invocation. Allow its latest finished
    // receipt, while requiring an earlier application frame.
    matches!(frame.wrapping_sub(completed), 1 | 2)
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
                    reserved_bytes: 20,
                },
            )]),
            materials: BTreeMap::new(),
            retained_bytes: 50,
            source_draws: 2,
        })
    }

    #[test]
    fn views_share_exact_section_and_roots_share_physical_byte_reservations() {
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
            max_retained_bytes: 50,
        };
        let mut usage = StandbyUsage::default();
        assert!(usage.add(&one, grant).is_some());
        assert!(usage.add(&one, grant).is_some());
        assert_eq!((usage.draws, usage.bytes), (2, 50));
        assert!(usage.add(&two, grant).is_some());
        assert_eq!((usage.draws, usage.bytes), (4, 50));

        // A failed root works on a tentative reservation, so the remaining
        // current roots keep their complete grant.
        assert!(usage.clone().add(&third, grant).is_none());
        assert_eq!((usage.draws, usage.bytes), (4, 50));
        let cost = StandbyCost::of(&third);
        assert!(!cost.fits(&usage, grant));
        assert!(cost.fits(&StandbyUsage::default(), grant));
        assert!(StandbyCost::of(&two).fits(&usage, grant));
        let smaller = ForestStandbyGrant {
            max_source_draws: 3,
            ..grant
        };
        let mut usage = StandbyUsage::default();
        assert!(usage.add(&one, smaller).is_some());
        assert!(usage.clone().add(&two, smaller).is_none());
        assert_eq!((usage.draws, usage.bytes), (2, 50));
    }
}
