use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    asset::{AssetId, Handle},
    mesh::Mesh,
    pbr::PairedIndexSource,
    render::{
        mesh::{
            RenderMesh,
            allocator::{MeshAllocator, MeshBacking},
        },
        render_asset::{ExtractedAssets, RenderAssets},
    },
};

use super::{FrameBudget, Instant, Loaded, MeshStream, RetainedDetail, Tier, shadow::Owner};

pub(crate) const NATIVE_RECLAIM_PROBES_PER_EXTRACT: usize = 8;
const STANDBY_RECLAIM_PROBES_PER_UPDATE: usize = 16;
const RETAINED_RECLAIM_PROBES_PER_UPDATE: usize = 16;
const STANDBY_RESTORES_PER_UPDATE: usize = 32;

pub(crate) type NativeMeshBacking = [Option<MeshBacking>; 4];
type Backing = NativeMeshBacking;

pub(crate) fn native_mesh_ready(
    id: AssetId<Mesh>,
    meshes: &RenderAssets<RenderMesh>,
    allocator: &MeshAllocator,
    extracted: &ExtractedAssets<RenderMesh>,
) -> bool {
    !extracted.modified.contains(&id)
        && !extracted.removed.contains(&id)
        && meshes.get(id).is_some()
        && allocator.mesh_vertex_slice(&id).is_some()
        && allocator.mesh_index_slice(&id).is_some()
}

pub(crate) fn native_mesh_backing(
    id: AssetId<Mesh>,
    allocator: &MeshAllocator,
) -> NativeMeshBacking {
    let mut slabs = allocator.exclusive_backing(&id).into_iter();
    std::array::from_fn(|_| slabs.next())
}

/// Resident authored tiers held without a published draw role. The memory
/// account already owns every allocation here; parking never reserves bytes.
#[derive(Default)]
pub(super) struct DormantMeshes {
    tiers: BTreeMap<Tier, StandbyEntry>,
    meshes: HashMap<AssetId<Mesh>, Tier>,
    eviction_order: BTreeSet<EvictionOrder>,
    reclaim_cursor: Option<EvictionOrder>,
    reclaim_frame: Option<u64>,
    reclaim_probes: usize,
    restore_order: BTreeSet<StandbyDemand>,
    restores: HashMap<usize, StandbyDemand>,
    pub(super) bytes: u64,
}

struct StandbyEntry {
    loaded: Loaded,
    paired: Option<PairedIndexSource>,
    eviction_order: EvictionOrder,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EvictionOrder {
    since: u64,
    read_bytes: u64,
    bytes: Reverse<u64>,
    tier: Tier,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct StandbyDemand {
    covered: bool,
    portal_only: bool,
    tier: Tier,
}

impl DormantMeshes {
    fn set_restore(&mut self, slot: usize, demand: Option<StandbyDemand>) {
        if let Some(old) = self.restores.remove(&slot) {
            self.restore_order.remove(&old);
        }
        if let Some(demand) = demand {
            self.restore_order.insert(demand);
            self.restores.insert(slot, demand);
        }
    }

    pub(super) fn contains(&self, tier: Tier) -> bool {
        self.tiers.contains_key(&tier)
    }

    #[cfg(test)]
    pub(super) fn contains_slot(&self, slot: usize) -> bool {
        self.tiers
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .next()
            .is_some()
    }

    pub(super) fn handle(&self, tier: Tier) -> Option<AssetId<Mesh>> {
        self.tiers.get(&tier).map(|entry| entry.loaded.mesh.id())
    }

    pub(super) fn contains_mesh(&self, mesh: AssetId<Mesh>) -> bool {
        self.meshes.contains_key(&mesh)
    }

    pub(super) fn paired_source_mut(
        &mut self,
        mesh: AssetId<Mesh>,
    ) -> Option<&mut PairedIndexSource> {
        let tier = self.meshes.get(&mesh)?;
        self.tiers.get_mut(tier)?.paired.as_mut()
    }

    fn insert(
        &mut self,
        loaded: Loaded,
        paired: Option<PairedIndexSource>,
        frame: u64,
        read_bytes: u64,
    ) {
        let r = loaded.allocation;
        let eviction_order = EvictionOrder {
            since: frame,
            read_bytes,
            bytes: Reverse(r.bytes),
            tier: r.tier,
        };
        let previous = self.meshes.insert(loaded.mesh.id(), r.tier);
        debug_assert!(previous.is_none());
        self.eviction_order.insert(eviction_order);
        let previous = self.tiers.insert(
            r.tier,
            StandbyEntry {
                loaded,
                paired,
                eviction_order,
            },
        );
        debug_assert!(
            previous.is_none(),
            "one resident allocation per dormant tier"
        );
        self.bytes += r.bytes;
    }

    fn take(&mut self, tier: Tier) -> Option<StandbyEntry> {
        let entry = self.tiers.remove(&tier)?;
        let StandbyEntry {
            loaded,
            eviction_order,
            ..
        } = &entry;
        self.meshes.remove(&loaded.mesh.id());
        self.eviction_order.remove(eviction_order);
        if self
            .restores
            .get(&tier.slot)
            .is_some_and(|entry| entry.tier == tier)
        {
            self.set_restore(tier.slot, None);
        }
        self.bytes -= loaded.allocation.bytes;
        Some(entry)
    }
}

#[derive(Default)]
pub(super) struct NativeMeshReclaim {
    cursor: Option<usize>,
    standby_cursor: Option<EvictionOrder>,
    candidate: Option<ReclaimCandidate>,
    retiring: Option<ReclaimRetirement>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReclaimSource {
    Standby(Tier),
    ViewDetail(usize),
}

#[derive(PartialEq, Eq)]
struct ReclaimCandidate {
    source: ReclaimSource,
    generation: u64,
    mesh: AssetId<Mesh>,
    backing: Backing,
}

struct ReclaimRetirement {
    candidate: ReclaimCandidate,
    finished: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct RetainedReclaim {
    oldest: BTreeSet<(u64, usize)>,
    cursor: Option<(u64, usize)>,
    frame: Option<u64>,
    probes: usize,
}

impl MeshStream {
    /// Keep valid ordinary allocations reusable after a draw loses demand.
    /// A parked tier has no published view role.
    pub(super) fn preserve_standby(&mut self, mut loaded: Loaded, discard: &str) {
        let r = loaded.allocation;
        if self.memory.is_none() || !r.authored_bytes_current {
            self.retire(loaded, discard);
            return;
        }
        self.note_stock_residency_change(r.tier);
        let id = loaded.mesh.id();
        loaded.allocation.owner = Owner::Visible;
        let paired = self.shadow.paired_indices.remove(&id);
        self.standby.insert(
            loaded,
            paired,
            self.frame,
            self.mesh_range(r.tier).read_bound,
        );
        self.refresh_standby_demand(r.tier.slot);
        self.note("standby", r.tier, Some(r), Some(id), 0, None);
    }

    /// Update the exact warm target only when a slot's demand or published
    /// coverage changes. An uncovered slot restores its pinned coarse first.
    pub(super) fn refresh_standby_demand(&mut self, slot: usize) {
        let request = self.demand.get(&slot).and_then(|demand| {
            let active = self.active(slot);
            let level = active.map_or_else(|| self.coarse(slot), |_| demand.level());
            let tier = Tier { slot, level };
            self.standby.contains(tier).then_some(StandbyDemand {
                covered: active.is_some(),
                portal_only: demand.main.is_none(),
                tier,
            })
        });
        self.standby.set_restore(slot, request);
    }

    pub(super) fn restore_standby(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        for _ in 0..STANDBY_RESTORES_PER_UPDATE {
            let Some(&request) = self.standby.restore_order.first() else {
                break;
            };
            let tier = request.tier;
            let done = budget.run(|| {
                let loaded = self.take_standby(tier).expect("indexed warm mesh");
                self.publish_confirmed(loaded, Some("reuse_standby"));
                self.held.remove(&tier.slot);
                Some(())
            });
            if done.is_none() {
                self.ready_deferred = true;
                break;
            }
        }
        self.ready_deferred |= !self.standby.restore_order.is_empty();
    }

    pub(super) fn take_standby(&mut self, tier: Tier) -> Option<Loaded> {
        let StandbyEntry { loaded, paired, .. } = self.standby.take(tier)?;
        if let Some(source) = paired {
            let old = self.shadow.paired_indices.insert(loaded.mesh.id(), source);
            debug_assert!(old.is_none());
        }
        Some(loaded)
    }

    pub(super) fn invalidate_standby_mesh(&mut self, id: AssetId<Mesh>) -> bool {
        let Some(&tier) = self.standby.meshes.get(&id) else {
            return false;
        };
        self.retire_standby(tier, "retire_standby_invalid");
        true
    }

    pub(super) fn invalidate_standby_device(&mut self) {
        while let Some((&tier, _)) = self.standby.tiers.first_key_value() {
            self.retire_standby(tier, "retire_standby_device");
        }
    }

    fn retire_standby(&mut self, tier: Tier, event: &str) {
        let loaded = self.take_standby(tier).expect("dormant mesh tier");
        self.retire(loaded, event);
    }

    fn standby_is_protected(&self, loaded: &Loaded) -> bool {
        let r = loaded.allocation;
        let tier = r.tier;
        self.demand.get(&tier.slot).is_some_and(|d| {
            tier.level == self.coarse(tier.slot)
                || d.main == Some(tier.level)
                || d.portal == Some(tier.level)
        }) || self.shadow.wanted.get(&tier.slot) == Some(&tier.level)
            || self.wants_main_detail(tier)
            || match &loaded.mesh {
                Handle::Strong(handle) => Arc::strong_count(handle) != 1,
                _ => true,
            }
    }

    /// True while this pressure request has released allocations or has more
    /// dormant tiers to inspect. Remember the cursor when pinned owners drain.
    pub(super) fn reclaim_standby(&mut self, mut bytes: u64) -> bool {
        if bytes == 0 || self.standby.bytes == 0 {
            return false;
        }
        if self.standby.reclaim_frame != Some(self.frame) {
            self.standby.reclaim_frame = Some(self.frame);
            self.standby.reclaim_probes = 0;
        }
        let mut retired = false;
        while self.standby.reclaim_probes < STANDBY_RECLAIM_PROBES_PER_UPDATE {
            let next = match self.standby.reclaim_cursor {
                Some(cursor) => self
                    .standby
                    .eviction_order
                    .range((Excluded(cursor), Unbounded))
                    .next(),
                None => self.standby.eviction_order.first(),
            };
            let Some(&order) = next else {
                self.standby.reclaim_cursor = None;
                return retired;
            };
            self.standby.reclaim_cursor = Some(order);
            self.standby.reclaim_probes += 1;
            let loaded = &self.standby.tiers[&order.tier].loaded;
            if self.standby_is_protected(loaded) {
                continue;
            }
            bytes = bytes.saturating_sub(loaded.allocation.bytes);
            self.retire_standby(order.tier, "retire_standby_pressure");
            retired = true;
            if bytes == 0 {
                self.standby.reclaim_cursor = None;
                return true;
            }
        }
        true
    }

    pub(super) fn reclaim_native_retained(
        &mut self,
        texture_standby: bool,
        device_changed: bool,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        extracted: &ExtractedAssets<RenderMesh>,
    ) {
        if device_changed {
            self.native_mesh_reclaim.candidate = None;
        }
        if let Some(retirement) = &mut self.native_mesh_reclaim.retiring {
            if retirement.finished.load(Ordering::Acquire) {
                self.native_mesh_reclaim.retiring = None;
            } else {
                // An intervening replacement or device reset prevents attributing
                // that descriptor's disappearance to this retirement.
                for descriptor in &mut retirement.candidate.backing {
                    if device_changed
                        || descriptor.is_some_and(|backing| {
                            allocator
                                .buffer_for_slab(backing.slab)
                                .is_some_and(|buffer| buffer.id() != backing.buffer)
                        })
                    {
                        *descriptor = None;
                    }
                }
            }
        }
        if texture_standby
            || (self.retained.is_empty() && self.standby.bytes == 0)
            || !self.retired.is_empty()
            || self.native_mesh_reclaim.retiring.is_some()
            || self
                .memory
                .as_ref()
                .is_none_or(|account| account.native_mesh_reclaim_pressure() == 0)
        {
            self.native_mesh_reclaim.candidate = None;
            return;
        }
        let account = self.memory.as_ref().expect("managed mesh reclaim").clone();
        self.probe_native_retained(
            |id| native_mesh_ready(id, meshes, allocator, extracted),
            |id| native_mesh_backing(id, allocator),
            |bytes| account.try_project_mesh_reclaim(bytes),
        );
    }

    /// Optional consumers run after the stock reclamation observer.
    pub(crate) fn native_reclaim_precedes_optional(&self) -> bool {
        !self.retired.is_empty()
            || self.native_mesh_reclaim.candidate.is_some()
            || self.native_mesh_reclaim.retiring.is_some()
    }

    pub(super) fn observe_native_mesh_detachment(
        &self,
        generation: u64,
        mesh: AssetId<Mesh>,
        allocator: &MeshAllocator,
    ) -> Option<Arc<AtomicBool>> {
        let retirement = self.native_mesh_reclaim.retiring.as_ref()?;
        if (retirement.candidate.generation, retirement.candidate.mesh) != (generation, mesh) {
            return None;
        }
        for &backing in retirement.candidate.backing.iter().flatten() {
            if !allocator.has_backing(backing) && allocator.buffer_for_slab(backing.slab).is_none()
            {
                bevy::log::trace!(mesh = ?mesh, generation, slab = ?backing.slab, buffer = ?backing.buffer,
                    bytes = backing.bytes, "retired mesh backing descriptor detached");
            }
        }
        Some(retirement.finished.clone())
    }

    fn probe_native_retained(
        &mut self,
        ready: impl Fn(AssetId<Mesh>) -> bool,
        backing: impl Fn(AssetId<Mesh>) -> Backing,
        project: impl Fn(u64) -> bool,
    ) {
        if let Some(candidate) = self.native_mesh_reclaim.candidate.take()
            && self
                .native_reclaim_candidate(candidate.source, &ready, &backing)
                .as_ref()
                == Some(&candidate)
        {
            let bytes = candidate
                .backing
                .iter()
                .flatten()
                .map(|slab| slab.bytes)
                .sum();
            if project(bytes) {
                match candidate.source {
                    ReclaimSource::Standby(tier) => {
                        self.retire_standby(tier, "retire_native_backing");
                    }
                    ReclaimSource::ViewDetail(slot) => {
                        let old = self.take_retained(slot);
                        self.retire(old, "retire_native_backing");
                    }
                }
                self.native_mesh_reclaim.retiring = Some(ReclaimRetirement {
                    candidate,
                    finished: Arc::new(AtomicBool::new(false)),
                });
            }
            return;
        }

        // Keep some of each extract's bounded probes available for view
        // details even when every dormant mesh shares occupied slabs.
        let standby_probes = if self.retained.is_empty() {
            NATIVE_RECLAIM_PROBES_PER_EXTRACT
        } else {
            NATIVE_RECLAIM_PROBES_PER_EXTRACT / 2
        }
        .min(self.standby.eviction_order.len());
        for _ in 0..standby_probes {
            let Some(&order) = self
                .native_mesh_reclaim
                .standby_cursor
                .and_then(|cursor| {
                    self.standby
                        .eviction_order
                        .range((Excluded(cursor), Unbounded))
                        .next()
                })
                .or_else(|| self.standby.eviction_order.first())
            else {
                break;
            };
            self.native_mesh_reclaim.standby_cursor = Some(order);
            if let Some(candidate) =
                self.native_reclaim_candidate(ReclaimSource::Standby(order.tier), &ready, &backing)
            {
                self.native_mesh_reclaim.candidate = Some(candidate);
                return;
            }
        }

        let detail_probes = NATIVE_RECLAIM_PROBES_PER_EXTRACT - standby_probes;
        for _ in 0..self.retained.len().min(detail_probes) {
            let Some((&slot, _)) = self
                .native_mesh_reclaim
                .cursor
                .and_then(|cursor| self.retained.range((Excluded(cursor), Unbounded)).next())
                .or_else(|| self.retained.first_key_value())
            else {
                return;
            };
            self.native_mesh_reclaim.cursor = Some(slot);
            if let Some(candidate) =
                self.native_reclaim_candidate(ReclaimSource::ViewDetail(slot), &ready, &backing)
            {
                self.native_mesh_reclaim.candidate = Some(candidate);
                return;
            }
        }
    }

    fn native_reclaim_candidate(
        &self,
        source: ReclaimSource,
        ready: &impl Fn(AssetId<Mesh>) -> bool,
        backing: &impl Fn(AssetId<Mesh>) -> Backing,
    ) -> Option<ReclaimCandidate> {
        let entry = match source {
            ReclaimSource::Standby(tier) => {
                let loaded = &self.standby.tiers.get(&tier)?.loaded;
                if self.standby_is_protected(loaded) {
                    return None;
                }
                loaded
            }
            ReclaimSource::ViewDetail(slot) => self.reclaimable_view_detail(slot, ready)?,
        };
        let r = entry.allocation;
        let mesh = entry.mesh.id();
        if !r.authored_bytes_current || !ready(mesh) {
            return None;
        }
        let backing = backing(mesh);
        backing
            .iter()
            .flatten()
            .any(|slab| slab.bytes != 0)
            .then_some(ReclaimCandidate {
                source,
                generation: r.generation,
                mesh,
                backing,
            })
    }

    fn reclaimable_view_detail(
        &self,
        slot: usize,
        ready: &impl Fn(AssetId<Mesh>) -> bool,
    ) -> Option<&Loaded> {
        let entry = &self.retained.get(&slot)?.loaded;
        let r = entry.allocation;
        let id = entry.mesh.id();
        let demand = self.demand.get(&slot)?;
        let active = self.active(slot)?;
        let Handle::Strong(handle) = &entry.mesh else {
            return None;
        };
        if r.owner != Owner::Visible
            || Arc::strong_count(handle) != 1
            || r.tier.level >= active.allocation.tier.level
            || r.tier.level >= demand.level()
            || self.shadow.wanted.get(&slot) == Some(&r.tier.level)
            || self
                .planar_sources
                .as_ref()
                .is_some_and(|sources| sources.contains(&id))
            || self.main_visual_lods(&self.spatial_lods(slot)).is_some()
        {
            return None;
        }
        let coarse = self.live.get(&Tier {
            slot,
            level: self.coarse(slot),
        })?;
        (coarse.allocation.authored_bytes_current && ready(coarse.mesh.id())).then_some(entry)
    }

    pub(super) fn insert_retained(&mut self, loaded: Loaded) {
        let r = loaded.allocation;
        let slot = r.tier.slot;
        self.binding_changes.insert(slot);
        self.retained_bytes += r.bytes;
        let previous = self.retained.insert(
            slot,
            RetainedDetail {
                loaded,
                since: self.frame,
            },
        );
        debug_assert!(previous.is_none());
        self.retained_reclaim.oldest.insert((self.frame, slot));
        self.retained_dirty.insert(slot);
    }

    fn take_retained(&mut self, slot: usize) -> Loaded {
        let RetainedDetail { loaded, since } =
            self.retained.remove(&slot).expect("retained detail");
        self.binding_changes.insert(slot);
        self.retained_bytes -= loaded.allocation.bytes;
        self.retained_reclaim.oldest.remove(&(since, slot));
        self.retained_dirty.remove(&slot);
        loaded
    }

    /// True if we retired a published optional tier or have more to inspect.
    /// Exact visible swaps stay eligible while their transfer budget drains.
    pub(super) fn release_retained_bytes(&mut self, mut bytes: u64) -> bool {
        if bytes == 0 || self.retained.is_empty() {
            return false;
        }
        if self.retained_reclaim.frame != Some(self.frame) {
            self.retained_reclaim.frame = Some(self.frame);
            self.retained_reclaim.probes = 0;
        }
        let mut retired = false;
        while self.retained_reclaim.probes < RETAINED_RECLAIM_PROBES_PER_UPDATE {
            let next = match self.retained_reclaim.cursor {
                Some(cursor) => self
                    .retained_reclaim
                    .oldest
                    .range((Excluded(cursor), Unbounded))
                    .next(),
                None => self.retained_reclaim.oldest.first(),
            };
            let Some(&order @ (_, slot)) = next else {
                self.retained_reclaim.cursor = None;
                return retired;
            };
            self.retained_reclaim.cursor = Some(order);
            self.retained_reclaim.probes += 1;
            let r = self.retained[&slot].loaded.allocation;
            if self
                .demand
                .get(&slot)
                .is_some_and(|d| d.level() == r.tier.level)
            {
                continue;
            }
            let loaded = self.take_retained(slot);
            self.retire(loaded, "retire_retained");
            retired = true;
            bytes = bytes.saturating_sub(r.bytes);
            if bytes == 0 {
                self.retained_reclaim.cursor = None;
                return true;
            }
        }
        true
    }

    /// Displace the previous *active* detail only after its replacement (or
    /// the pinned coarse) is confirmed. Standby never causes a read or upload.
    pub(super) fn displace_detail(&mut self, previous: Tier) {
        let r = self.live[&previous].allocation;
        let slot = previous.slot;
        let old = self.live.remove(&previous).expect("previous detail");
        if !self.demand.get(&slot).is_some_and(|d| d.spatial) {
            self.demote_or_preserve(old, "retire");
            return;
        }
        if self.retained.contains_key(&slot) {
            let displaced = self.take_retained(slot);
            self.demote_or_preserve(displaced, "retire_retained");
        }
        let id = old.mesh.id();
        self.insert_retained(old);
        self.note("retain", previous, Some(r), Some(id), 0, None);
    }

    pub(super) fn publish_confirmed(&mut self, next: Loaded, transfer: Option<&str>) {
        let r = next.allocation;
        let tier = r.tier;
        let id = next.mesh.id();
        let old = self.active(tier.slot).map(|l| l.allocation.tier);
        self.note_stock_residency_change(tier);
        if self
            .live
            .insert(tier, next)
            .is_some_and(|previous| previous.mesh.id() != id)
        {
            self.note_mesh_retirement();
        }
        if let Some(event) = transfer {
            self.note(event, tier, Some(r), Some(id), 0, None);
        }
        if let Some(previous) = old.filter(|t| t.level != self.coarse(t.slot)) {
            self.displace_detail(previous);
        }
        let event = match old {
            None => "bind",
            Some(t) if tier.level < t.level => "upgrade",
            Some(_) => "downgrade",
        };
        self.note_current(tier.slot, event);
        self.refresh_visible_work(tier.slot);
        self.refresh_standby_demand(tier.slot);
    }

    pub(super) fn reuse_detail(&mut self, slot: usize) {
        let mut next = self.take_retained(slot);
        next.allocation.owner = super::shadow::Owner::Visible;
        self.publish_confirmed(next, Some("reuse"));
        self.held.remove(&slot);
    }

    pub(super) fn reconcile_retained(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        let changes = std::mem::take(&mut self.retained_dirty);
        let mut transfers_available = true;
        for slot in changes {
            let r = self.retained[&slot].loaded.allocation;
            if r.owner == Owner::MainDetail && !r.authored_bytes_current {
                let old = self.take_retained(slot);
                self.retire(old, "retire_retained");
                continue;
            }
            let demand = self.demand.get(&slot);
            let has_view_role = demand.is_some_and(|d| {
                d.spatial
                    || (r.owner == Owner::MainDetail
                        && d.main.is_some()
                        && self.forest_distance_bands(slot).is_some())
            });
            if !has_view_role {
                let old = self.take_retained(slot);
                self.demote_or_preserve(old, "retire_retained");
            } else if demand.is_some_and(|d| d.level() == r.tier.level) {
                transfers_available =
                    transfers_available && self.transfer_ready(slot, Self::reuse_detail, budget);
                if !transfers_available {
                    self.retained_dirty.insert(slot);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{asset::Assets, render::render_resource::BufferId};
    use std::cell::Cell;

    fn retained() -> (MeshStream, Assets<Mesh>, [AssetId<Mesh>; 3]) {
        let mut stream = super::super::tests::stream();
        let mut assets = Assets::default();
        stream.demand.get_mut(&0).unwrap().spatial = true;
        let coarse = stream.confirm_test_lod(&mut assets, 0, 2);
        let fine = stream.confirm_test_lod(&mut assets, 0, 0);
        stream.demand.get_mut(&0).unwrap().main = Some(1);
        let middle = stream.confirm_test_lod(&mut assets, 0, 1);
        (stream, assets, [coarse, fine, middle])
    }

    fn quote() -> Backing {
        [
            Some(MeshBacking {
                slab: Default::default(),
                buffer: BufferId::new(),
                bytes: 4096,
            }),
            None,
            None,
            None,
        ]
    }

    fn managed_tiers() -> (
        MeshStream,
        Assets<Mesh>,
        crate::memory::Account,
        [AssetId<Mesh>; 3],
    ) {
        let (_, account) = crate::memory::install(
            &mut bevy::prelude::App::new(),
            crate::memory::Settings::default(),
        );
        let mut stream = super::super::tests::stream().with_memory(account.clone());
        let mut assets = Assets::default();
        let mut ids = [AssetId::default(); 3];
        for level in [2, 0, 1] {
            if level == 1 {
                stream.demand.get_mut(&0).unwrap().main = Some(1);
            }
            ids[level] = stream.confirm_test_lod(&mut assets, 0, level);
            let r = stream.live[&Tier { slot: 0, level }].allocation;
            let mut lease = account.reserve(r.bytes).unwrap();
            lease.confirm();
            stream.memory_leases.insert(r.generation, lease);
        }
        (stream, assets, account, ids)
    }

    fn demand_at(pixels: u32) -> super::super::PlacementDemand {
        let mut demand = super::super::PlacementDemand::default();
        demand.meshes.entry(0).or_default().main = Some(pixels);
        demand
    }

    #[test]
    fn dormant_tiers_keep_exact_handles_through_absent_demand_and_frame_budget() {
        let (mut stream, _assets, account, [fine, middle, coarse]) = managed_tiers();
        stream.planar_sources = Some([fine, middle, coarse].into());
        let free = account.coverage_free();
        let charge = stream.reserved();
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 0 }),
            Some(fine)
        );
        assert_eq!(
            stream.spatial_lods(0).handles(),
            [Some(coarse), Some(middle), None]
        );
        assert!(
            !stream
                .planar_lod_leases(0)
                .iter()
                .flatten()
                .any(|&(_, id)| id == fine)
        );

        stream.update_test_demand(&Default::default());
        assert!(stream.demand_withdrawn("test"));
        assert!(stream.live.is_empty());
        assert!(stream.retired.is_empty());
        assert!(stream.planar_lod_leases(0).iter().all(Option::is_none));
        assert!(stream.rigid_shadow_levels("test").is_none());
        assert_eq!(stream.standby.bytes, charge);
        assert_eq!(account.coverage_free(), free);

        stream.update_test_demand(&demand_at(50));
        let step = std::time::Duration::from_micros(1);
        let mut now = Instant::now();
        let mut budget = FrameBudget::new(step, || {
            now += step;
            now
        });
        stream.restore_standby(&mut budget);
        assert_eq!(stream.selected(0).unwrap().1.id(), coarse);
        assert!(stream.ready_deferred);

        stream.schedule();
        assert_eq!(stream.selected(0).unwrap().1.id(), middle);
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 0 }),
            Some(fine)
        );
        stream.update_test_demand(&demand_at(500));
        stream.schedule();
        assert_eq!(stream.selected(0).unwrap().1.id(), fine);
        assert_eq!(stream.handle("test", 2), Some(coarse));
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 1 }),
            Some(middle)
        );
        assert_eq!(stream.generation, 3);
        assert!(stream.jobs.is_empty() && stream.retired.is_empty());
        assert_eq!(stream.reserved(), charge);
        assert_eq!(account.coverage_free(), free);
    }

    #[test]
    fn standby_pressure_skips_current_targets_and_external_handles_then_retires_with_lease() {
        let (mut stream, _assets, account, [fine, middle, coarse]) = managed_tiers();
        stream.update_test_demand(&Default::default());
        stream.update_test_demand(&demand_at(50));
        let finest = Tier { slot: 0, level: 0 };
        let held_by_view = stream.standby.tiers[&finest].loaded.mesh.clone();
        assert!(!stream.reclaim_standby(1));
        assert!(stream.retired.is_empty());
        drop(held_by_view);
        let free = account.coverage_free();
        assert!(stream.reclaim_standby(1));
        let [(r, id, extracted)] = stream.retired.as_slice() else {
            panic!("expected one GPU-safe retirement");
        };
        assert_eq!((*id, *extracted), (fine, false));
        assert!(stream.memory_leases.contains_key(&r.generation));
        assert_eq!(account.coverage_free(), free);
        assert!(stream.standby.handle(finest).is_none());
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 1 }),
            Some(middle)
        );
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 2 }),
            Some(coarse)
        );
    }

    #[test]
    fn native_standby_quote_is_rechecked_and_authored_edit_revokes_only_its_handle() {
        let (mut stream, _assets, _account, [fine, middle, coarse]) = managed_tiers();
        stream.update_test_demand(&Default::default());
        let quoted = quote();
        let project = |_| panic!("new demand must cancel this retirement quote");
        stream.probe_native_retained(|id| id == fine, |_| quoted, project);
        assert!(stream.native_mesh_reclaim.candidate.is_some());

        stream.update_test_demand(&demand_at(500));
        stream.probe_native_retained(|id| id == fine, |_| quoted, project);
        assert!(stream.native_mesh_reclaim.candidate.is_none());
        assert!(stream.retired.is_empty());

        stream.taint_authored_mesh(fine);
        stream.restore_standby(&mut FrameBudget::new(
            std::time::Duration::MAX,
            Instant::now,
        ));
        assert_eq!(stream.selected(0).unwrap().1.id(), coarse);
        assert!(stream.standby.handle(Tier { slot: 0, level: 0 }).is_none());
        assert_eq!(
            stream.standby.handle(Tier { slot: 0, level: 1 }),
            Some(middle)
        );
        assert_eq!(stream.retired[0].1, fine);
        assert!(
            stream
                .memory_leases
                .contains_key(&stream.retired[0].0.generation)
        );
    }

    #[test]
    fn native_reclaim_requires_stable_exclusive_backing_and_keeps_the_incumbent() {
        let (mut stream, _assets, [_, fine, incumbent]) = retained();
        let quoted = quote();
        let bytes = Cell::new(0);
        let project = |projected| {
            bytes.set(bytes.get() + projected);
            true
        };
        stream.probe_native_retained(|_| true, |_| quoted, project);
        assert_eq!(bytes.get(), 0);
        assert!(stream.retired.is_empty());

        // A pending co-tenant can invalidate every quoted descriptor.
        stream.probe_native_retained(|_| true, |_| [None; 4], project);
        assert_eq!(bytes.get(), 0);
        assert!(stream.retained.contains_key(&0));
        stream.probe_native_retained(|_| true, |_| quoted, project);
        let replacement = quote();
        stream.probe_native_retained(|_| true, |_| replacement, project);
        assert_eq!(bytes.get(), 0);
        let logical = stream.reserved();
        stream.probe_native_retained(|_| true, |_| replacement, project);
        assert_eq!(bytes.get(), 4096);
        assert!(stream.retained.is_empty());
        assert_eq!(stream.retired[0].1, fine);
        assert!(!stream.retired[0].2);
        assert_eq!(stream.reserved(), logical);
        assert_eq!(stream.selected(0).unwrap().1.id(), incumbent);
    }

    #[test]
    fn native_reclaim_skips_active_wanted_or_uncovered_standby_tiers() {
        let (mut stream, _assets, [coarse, _, _]) = retained();
        let quoted = quote();
        let project = |_| panic!("ineligible detail must never project backing credit");
        let active = stream.retained[&0].loaded.mesh.clone();
        stream.probe_native_retained(|_| true, |_| quoted, project);
        assert!(stream.native_mesh_reclaim.candidate.is_none());
        drop(active);
        stream.probe_native_retained(|id| id != coarse, |_| quoted, project);
        assert!(stream.native_mesh_reclaim.candidate.is_none());
        stream.probe_native_retained(|_| true, |_| quoted, project);
        stream.demand.get_mut(&0).unwrap().main = Some(0);
        stream.probe_native_retained(|_| true, |_| quoted, project);
        assert!(stream.native_mesh_reclaim.candidate.is_none());
        assert!(stream.retired.is_empty());
        assert!(stream.retained.contains_key(&0));
    }

    #[test]
    fn retained_pressure_resumes_past_a_frame_of_exact_visible_targets() {
        let (mut stream, mut assets, _) = retained();
        let end = RETAINED_RECLAIM_PROBES_PER_UPDATE;
        let asset = stream.index.meshes[0].clone();
        super::super::tests::edit_mesh_headers(&mut stream, |meshes| {
            *meshes = vec![asset; end + 1];
        });
        for slot in 1..=end {
            stream.demand.insert(
                slot,
                super::super::Demand {
                    main: Some(0),
                    spatial: true,
                    ..Default::default()
                },
            );
            stream.confirm_test_lod(&mut assets, slot, 2);
            stream.confirm_test_lod(&mut assets, slot, 0);
            stream.demand.get_mut(&slot).unwrap().main = Some(1);
            stream.confirm_test_lod(&mut assets, slot, 1);
        }
        for slot in 0..end {
            stream.demand.get_mut(&slot).unwrap().main = Some(0);
        }
        let id = stream.retained[&end].loaded.mesh.id();
        let charge = stream.reserved();
        assert!(stream.release_retained_bytes(1));
        assert!(stream.retired.is_empty());
        assert!(stream.release_retained_bytes(1));
        assert!(stream.retired.is_empty());
        stream.frame += 1;
        assert!(stream.release_retained_bytes(1));
        assert_eq!(stream.retired[0].1, id);
        assert_eq!(stream.retained.len(), end);
        assert_eq!(stream.reserved(), charge);
    }
}
