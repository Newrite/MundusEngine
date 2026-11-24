use std::{
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    asset::{AssetId, Handle},
    mesh::Mesh,
    render::{
        mesh::{
            RenderMesh,
            allocator::{MeshAllocator, MeshBacking},
        },
        render_asset::{ExtractedAssets, RenderAssets},
    },
};

use super::{FrameBudget, Instant, Loaded, MeshStream, RetainedDetail, Tier, shadow::Owner};

const NATIVE_RECLAIM_PROBES_PER_EXTRACT: usize = 8;
type Backing = [Option<MeshBacking>; 4];

#[derive(Default)]
pub(super) struct NativeMeshReclaim {
    cursor: Option<usize>,
    candidate: Option<ReclaimCandidate>,
    retiring: Option<ReclaimRetirement>,
}

#[derive(PartialEq, Eq)]
struct ReclaimCandidate {
    slot: usize,
    generation: u64,
    mesh: AssetId<Mesh>,
    backing: Backing,
}

struct ReclaimRetirement {
    candidate: ReclaimCandidate,
    finished: Arc<AtomicBool>,
}

impl MeshStream {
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
            || self.retained.is_empty()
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
        let ready = |id| {
            !extracted.modified.contains(&id)
                && !extracted.removed.contains(&id)
                && meshes.get(id).is_some()
                && allocator.mesh_vertex_slice(&id).is_some()
                && allocator.mesh_index_slice(&id).is_some()
        };
        let backing = |id| {
            let mut slabs = allocator.exclusive_backing(&id).into_iter();
            std::array::from_fn(|_| slabs.next())
        };
        self.probe_native_retained(ready, backing, |bytes| {
            account.try_project_mesh_reclaim(bytes)
        });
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
                .native_reclaim_candidate(candidate.slot, &ready, &backing)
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
                let old = self.take_retained(candidate.slot);
                self.retire(old, "retire_native_backing");
                self.native_mesh_reclaim.retiring = Some(ReclaimRetirement {
                    candidate,
                    finished: Arc::new(AtomicBool::new(false)),
                });
            }
            return;
        }

        for _ in 0..self.retained.len().min(NATIVE_RECLAIM_PROBES_PER_EXTRACT) {
            let Some((&slot, _)) = self
                .native_mesh_reclaim
                .cursor
                .and_then(|cursor| self.retained.range((Excluded(cursor), Unbounded)).next())
                .or_else(|| self.retained.first_key_value())
            else {
                return;
            };
            self.native_mesh_reclaim.cursor = Some(slot);
            if let Some(candidate) = self.native_reclaim_candidate(slot, &ready, &backing) {
                self.native_mesh_reclaim.candidate = Some(candidate);
                return;
            }
        }
    }

    fn native_reclaim_candidate(
        &self,
        slot: usize,
        ready: &impl Fn(AssetId<Mesh>) -> bool,
        backing: &impl Fn(AssetId<Mesh>) -> Backing,
    ) -> Option<ReclaimCandidate> {
        let entry = &self.retained.get(&slot)?.loaded;
        let r = entry.allocation;
        let id = entry.mesh.id();
        let demand = self.demand.get(&slot)?;
        let active = self.active(slot)?;
        let Handle::Strong(handle) = &entry.mesh else {
            return None;
        };
        if r.owner != Owner::Visible
            || !r.authored_bytes_current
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
        if !coarse.allocation.authored_bytes_current || !ready(coarse.mesh.id()) || !ready(id) {
            return None;
        }
        let backing = backing(id);
        if backing.iter().flatten().all(|slab| slab.bytes == 0) {
            return None;
        }
        Some(ReclaimCandidate {
            slot,
            generation: r.generation,
            mesh: id,
            backing,
        })
    }

    fn take_retained(&mut self, slot: usize) -> Loaded {
        let loaded = self.retained.remove(&slot).expect("retained detail").loaded;
        self.retained_bytes -= loaded.allocation.bytes;
        loaded
    }

    /// Drop the oldest standby handles first. Their bytes remain charged to
    /// the GPU budget until the render mesh and both allocator slices vanish.
    pub(super) fn release_retained_bytes(&mut self, bytes: u64) {
        self.trim_retained(bytes, false);
    }

    fn trim_retained(&mut self, bytes: u64, preserve_shadow: bool) {
        if bytes == 0 {
            return;
        }
        let target = self.retained_bytes.saturating_sub(bytes);
        // Demand may reverse for several slots in the same frame. Their exact
        // warm targets are active work even before reconcile promotes them.
        let mut victims: Vec<_> =
            self.retained
                .iter()
                .filter(|(slot, entry)| {
                    !self.demand.get(slot).is_some_and(|d| {
                        d.spatial && d.level() == entry.loaded.allocation.tier.level
                    })
                })
                .map(|(&slot, entry)| (entry.since, slot))
                .collect();
        victims.sort_unstable();
        for (_, slot) in victims {
            if self.retained_bytes <= target {
                break;
            }
            let old = self.take_retained(slot);
            if preserve_shadow {
                self.demote_or_retire(old, "retire_retained");
            } else {
                self.retire(old, "retire_retained");
            }
        }
    }

    /// Displace the previous *active* detail only after its replacement (or
    /// the pinned coarse) is confirmed. Standby never causes a read or upload.
    pub(super) fn displace_detail(&mut self, previous: Tier) {
        let r = self.live[&previous].allocation;
        let slot = previous.slot;
        if r.bytes > self.retained_budget || !self.demand.get(&slot).is_some_and(|d| d.spatial) {
            let old = self.live.remove(&previous).expect("previous detail");
            self.demote_or_retire(old, "retire");
            return;
        }
        if self.retained.contains_key(&slot) {
            let old = self.take_retained(slot);
            self.demote_or_retire(old, "retire_retained");
        }
        let room = self.retained_budget - r.bytes;
        self.trim_retained(self.retained_bytes.saturating_sub(room), true);
        let old = self.live.remove(&previous).expect("previous detail");
        if self.retained_bytes > room {
            self.demote_or_retire(old, "retire");
            return;
        }
        let id = old.mesh.id();
        self.retained_bytes += r.bytes;
        self.retained.insert(
            slot,
            RetainedDetail {
                loaded: old,
                since: self.frame,
            },
        );
        self.note("retain", previous, Some(r), Some(id), 0, None);
    }

    pub(super) fn publish_confirmed(&mut self, next: Loaded, transfer: Option<&str>) {
        let r = next.allocation;
        let tier = r.tier;
        let id = next.mesh.id();
        let old = self.active(tier.slot).map(|l| l.allocation.tier);
        self.mark_full_detail_change(tier);
        self.live.insert(tier, next);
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
    }

    pub(super) fn reuse_detail(&mut self, slot: usize) {
        let mut next = self.take_retained(slot);
        next.allocation.owner = super::shadow::Owner::Visible;
        self.publish_confirmed(next, Some("reuse"));
        self.held.remove(&slot);
    }

    pub(super) fn reconcile_retained(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        // A room or batch admission change can remove the last spatial draw
        // independently of the slot's requested level.
        let changes: Vec<_> = self
            .retained
            .iter()
            .filter_map(|(&slot, entry)| {
                let allocation = entry.loaded.allocation;
                if allocation.owner == super::shadow::Owner::MainDetail
                    && !allocation.authored_bytes_current
                {
                    return Some((slot, false));
                }
                match self.demand.get(&slot) {
                    Some(d) if d.spatial && d.level() == allocation.tier.level => {
                        Some((slot, true))
                    }
                    Some(d) if d.spatial => None,
                    _ => Some((slot, false)),
                }
            })
            .collect();
        for (slot, reuse) in changes {
            // A prior promotion may displace an older standby to stay under cap.
            if self.retained.contains_key(&slot) {
                if reuse {
                    self.transfer_ready(slot, Self::reuse_detail, budget);
                } else {
                    let old = self.take_retained(slot);
                    if old.allocation.owner != super::shadow::Owner::MainDetail
                        || old.allocation.authored_bytes_current
                    {
                        self.demote_or_retire(old, "retire_retained");
                    } else {
                        self.retire(old, "retire_retained");
                    }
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
        let mut stream = super::super::tests::stream().with_retained_detail_budget(1 << 20);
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
}
