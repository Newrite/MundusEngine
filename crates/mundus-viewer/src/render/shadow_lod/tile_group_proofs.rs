//! Publish exact cooked group membership once and recheck its live draw identity.

use super::{
    tile_payload::{CasterAlpha, CasterGeometry, PreparedShadowPage},
    tile_upload::CasterArena,
};
use crate::{
    geometry::MeshStream,
    stream::{CookedShadowLease, CookedShadowMember, CookedShadowPages},
};
use bevy::{
    math::Affine3A,
    pbr::{OpaqueShadowSource, StaticMeshInstanceBuffers, StaticMeshInstances},
    prelude::*,
    render::sync_world::{MainEntity, MainEntityHashMap},
    tasks::AsyncComputeTaskPool,
};
use mundus_world::PlacementPageId;
use std::{
    collections::{BTreeMap, VecDeque},
    mem::size_of,
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct CookedGroupProofs {
    scope: Option<(u64, Entity)>,
    active: bool,
    meshes: MeshReceipts,
    pages: BTreeMap<PlacementPageId, CachedPage>,
    proofs: MainEntityHashMap<VerifiedGroup>,
    scan: Option<Scan>,
    visited_revision: Option<u64>,
    retiring: Option<Arc<AtomicBool>>,
}

struct Scan {
    revision: u64,
    after: Option<PlacementPageId>,
    page: Option<PendingPage>,
    started: Instant,
    frames: usize,
    cpu: Duration,
    records: u64,
    reclaim: Option<PageReclaim>,
    reclaimed: usize,
}

#[derive(Default)]
struct PageReclaim {
    after: Option<PlacementPageId>,
    retired: Option<CachedPage>,
}

struct CachedPage {
    lease: Weak<CookedShadowLease>,
    claims: VecDeque<MainEntity>,
    complete: bool,
}

#[derive(Default)]
struct MeshReceipts {
    current_revision: u64,
    scanned_revision: Option<u64>,
    scan_revision: Option<u64>,
    after: Option<usize>,
    entries: BTreeMap<usize, (AssetId<Mesh>, u64)>,
}

struct PendingPage {
    id: PlacementPageId,
    lease: Weak<CookedShadowLease>,
    next_record: Option<usize>,
    groups: BTreeMap<Entity, GroupWork>,
    capacity_limited: bool,
}

struct VerifiedGroup {
    page: Weak<CookedShadowLease>,
    poses: Weak<[Affine3A]>,
    mesh_slot: usize,
    material: AssetId<StandardMaterial>,
    members: u32,
    _ordered_pose_digest: blake3::Hash,
}

struct GroupWork {
    poses: Weak<[Affine3A]>,
    mesh_slot: usize,
    material: AssetId<StandardMaterial>,
    members: u32,
    confirmed: u32,
    hash: blake3::Hash,
    valid: bool,
}

impl CookedGroupProofs {
    pub fn suspend(&mut self) {
        self.active = false;
    }

    pub fn count(&self) -> usize {
        if self.active { self.proofs.len() } else { 0 }
    }

    pub fn confirmed_meshes(&self) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.meshes
            .entries
            .values()
            .filter_map(|&(mesh, revision)| {
                (self.active && revision == self.meshes.current_revision).then_some(mesh)
            })
    }

    /// Lookup follows the prepared phase item's current physical group. A saved
    /// page recipe does not by itself admit a different model or streamed LOD.
    pub fn claim(
        &self,
        models: &StaticMeshInstanceBuffers,
        entity: MainEntity,
    ) -> Option<OpaqueShadowSource> {
        if !self.active {
            return None;
        }
        let proof = self.proofs.get(&entity)?;
        let mesh = self.meshes.get(proof.mesh_slot)?;
        if proof.page.strong_count() == 0 || !models.matches_cooked_poses(entity, &proof.poses) {
            return None;
        }
        Some(OpaqueShadowSource {
            mesh,
            material: proof.material,
            members: proof.members,
        })
    }

    pub fn publish(
        &mut self,
        scope: (u64, Entity),
        stream: &CookedShadowPages<'_>,
        arena: &CasterArena,
        geometry: &MeshStream,
        groups: &Query<&StaticMeshInstances>,
        memory_budget: u64,
        time_budget: Duration,
    ) {
        let started = Instant::now();
        if let Some(retiring) = &self.retiring {
            if !retiring.load(Ordering::Acquire) {
                return;
            }
            self.retiring = None;
        }
        if self.scope != Some(scope) {
            let old = std::mem::replace(
                self,
                Self {
                    scope: Some(scope),
                    ..default()
                },
            );
            if !old.pages.is_empty() || !old.meshes.entries.is_empty() || old.scan.is_some() {
                let dropped = Arc::new(AtomicBool::new(false));
                self.retiring = Some(dropped.clone());
                AsyncComputeTaskPool::get()
                    .spawn(async move {
                        drop(old);
                        dropped.store(true, Ordering::Release);
                    })
                    .detach();
                return;
            }
        }
        // The packet's spare logical capacity also owns the page and mesh maps.
        let page_bytes = (size_of::<PlacementPageId>() + size_of::<CachedPage>()) as u64 * 3;
        let mesh_bytes = (size_of::<usize>() + size_of::<(AssetId<Mesh>, u64)>()) as u64 * 3;
        let fixed_bytes = page_bytes
            .saturating_mul(arena.pages.len() as u64)
            .saturating_add(mesh_bytes.saturating_mul(arena.meshes.len() as u64));
        let group_bytes = (size_of::<Entity>()
            + size_of::<MainEntity>()
            + size_of::<GroupWork>()
            + size_of::<VerifiedGroup>()) as u64
            * 3;
        let group_limit = memory_budget.saturating_sub(fixed_bytes) / group_bytes;
        if group_limit == 0 {
            return;
        }
        self.active = true;
        let revision = stream.revision();
        let pending_pages = self.scan.is_some() || self.visited_revision != Some(revision);
        let mesh_time = if pending_pages {
            time_budget / 2
        } else {
            time_budget
        };
        self.meshes.publish(geometry, arena, started, mesh_time);
        if !pending_pages {
            return;
        }
        let scan = self.scan.get_or_insert_with(|| Scan {
            revision,
            after: None,
            page: None,
            started,
            frames: 0,
            cpu: Duration::ZERO,
            records: 0,
            reclaim: Some(PageReclaim::default()),
            reclaimed: 0,
        });
        scan.frames += 1;
        while started.elapsed() < time_budget {
            if let Some(reclaim) = &mut scan.reclaim {
                if let Some(removed) = reclaim.step(&mut self.pages, &mut self.proofs) {
                    scan.reclaimed += removed;
                } else {
                    scan.reclaim = None;
                }
                continue;
            }
            if let Some(page) = &mut scan.page {
                let inputs = stream
                    .ready_page(page.id)
                    .zip(arena.payloads.current_payload(page.id))
                    .filter(|(current, _)| page.lease.ptr_eq(&current.lease()));
                let Some((page_read, packet)) = inputs else {
                    scan.page = None;
                    continue;
                };
                while started.elapsed() < time_budget {
                    if let Some(offset) = page.next_record {
                        if let Some(member) = page_read.member(offset) {
                            scan.records += 1;
                            if !self.proofs.contains_key(&MainEntity::from(member.entity)) {
                                let occupied = (self.proofs.len() + page.groups.len()) as u64;
                                let admitted = page.verify_member(
                                    member,
                                    packet,
                                    groups,
                                    occupied < group_limit,
                                );
                                page.capacity_limited |= !admitted;
                            }
                            page.next_record = Some(offset + 1);
                        } else {
                            page.next_record = None;
                        }
                    } else if let Some((entity, candidate)) = page.groups.pop_first() {
                        if let Some(proof) = candidate.finish(page.lease.clone()) {
                            let entity = entity.into();
                            self.proofs.insert(entity, proof);
                            self.pages
                                .get_mut(&page.id)
                                .expect("published page owner")
                                .claims
                                .push_back(entity);
                        }
                    } else {
                        self.pages
                            .get_mut(&page.id)
                            .expect("published page owner")
                            .complete = !page.capacity_limited;
                        scan.page = None;
                        break;
                    }
                }
                continue;
            }
            let Some(id) = stream.next_page(scan.after) else {
                let scan = self.scan.take().expect("active cooked group scan");
                self.visited_revision = Some(scan.revision);
                info!(
                    revision = scan.revision,
                    groups = self.proofs.len(),
                    pages = self.pages.len(),
                    lod0_meshes = self.meshes.entries.len(),
                    frames = scan.frames,
                    record_checks = scan.records,
                    reclaimed_groups = scan.reclaimed,
                    group_limit,
                    charged_bytes = fixed_bytes + group_bytes * self.proofs.len() as u64,
                    cpu_us = (scan.cpu + started.elapsed()).as_micros() as u64,
                    wall_us = scan.started.elapsed().as_micros() as u64,
                    "cooked sun opaque group membership scan complete"
                );
                return;
            };
            scan.after = Some(id);
            if let Some(page) = stream.ready_page(id) {
                let lease = page.lease();
                let owner = self.pages.entry(id).or_insert_with(|| CachedPage {
                    lease: lease.clone(),
                    claims: VecDeque::new(),
                    complete: false,
                });
                // A lease that expired during this scan is reclaimed next time.
                if owner.lease.ptr_eq(&lease) && !owner.complete {
                    scan.page = Some(PendingPage {
                        id,
                        lease,
                        next_record: Some(0),
                        groups: BTreeMap::new(),
                        capacity_limited: false,
                    });
                }
            }
        }
        scan.cpu += started.elapsed();
    }
}

impl PageReclaim {
    /// One page lookup or one claim release, so large withdrawals can resume.
    fn step(
        &mut self,
        pages: &mut BTreeMap<PlacementPageId, CachedPage>,
        proofs: &mut MainEntityHashMap<VerifiedGroup>,
    ) -> Option<usize> {
        if let Some(holding) = &mut self.retired {
            if let Some(entity) = holding.claims.pop_front() {
                let matched = proofs
                    .get(&entity)
                    .is_some_and(|proof| proof.page.ptr_eq(&holding.lease));
                if matched {
                    proofs.remove(&entity);
                }
                return Some(usize::from(matched));
            }
            self.retired = None;
            return Some(0);
        }
        let start = self.after.map_or(Unbounded, Excluded);
        let (&id, page) = pages.range((start, Unbounded)).next()?;
        self.after = Some(id);
        if page.lease.strong_count() == 0 {
            self.retired = pages.remove(&id);
        }
        Some(0)
    }
}

impl MeshReceipts {
    fn get(&self, slot: usize) -> Option<AssetId<Mesh>> {
        let &(mesh, revision) = self.entries.get(&slot)?;
        (revision == self.current_revision).then_some(mesh)
    }

    fn publish(
        &mut self,
        geometry: &MeshStream,
        arena: &CasterArena,
        started: Instant,
        allowance: Duration,
    ) {
        self.current_revision = geometry.full_detail_revision();
        if self.scanned_revision == Some(self.current_revision) {
            return;
        }
        self.scan_revision.get_or_insert(self.current_revision);
        while started.elapsed() < allowance {
            let start = self.after.map_or(Unbounded, Excluded);
            let next = arena
                .meshes
                .range((start, Unbounded))
                .next()
                .map(|(&slot, _)| slot);
            if !self.advance(next, |slot| geometry.confirmed_full_detail_mesh(slot)) {
                break;
            }
        }
    }

    fn advance(
        &mut self,
        next: Option<usize>,
        confirmed: impl FnOnce(usize) -> Option<AssetId<Mesh>>,
    ) -> bool {
        let Some(slot) = next else {
            self.scanned_revision = self.scan_revision.take();
            self.after = None;
            return false;
        };
        self.after = Some(slot);
        if let Some(mesh) = confirmed(slot) {
            self.entries.insert(slot, (mesh, self.current_revision));
        } else {
            self.entries.remove(&slot);
        }
        true
    }
}

impl PendingPage {
    fn verify_member(
        &mut self,
        member: CookedShadowMember<'_>,
        packet: &PreparedShadowPage,
        groups: &Query<&StaticMeshInstances>,
        may_add: bool,
    ) -> bool {
        let Some((key, pose)) = packet.caster(member.ordinal) else {
            return true;
        };
        let CasterGeometry::Mesh(mesh_slot) = key.geometry else {
            return true;
        };
        if member.num_members < 2 || key.alpha != CasterAlpha::Opaque || pose != member.record.pose
        {
            return true;
        }
        let Ok(group) = groups.get(member.entity) else {
            return true;
        };
        let pose_lifetime = group.pose_lifetime();
        let candidate = match self.groups.entry(member.entity) {
            std::collections::btree_map::Entry::Occupied(existing) => existing.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) if may_add => {
                entry.insert(GroupWork {
                    poses: pose_lifetime.clone(),
                    mesh_slot,
                    material: member.material,
                    members: member.num_members,
                    confirmed: 0,
                    hash: blake3::Hash::from_bytes([0; 32]),
                    valid: true,
                })
            }
            _ => return false,
        };
        if !candidate.valid {
            return true;
        }
        let affine = crate::transform(pose).compute_affine();
        candidate.valid = candidate.poses.ptr_eq(&pose_lifetime)
            && candidate.material == member.material
            && candidate.mesh_slot == mesh_slot
            && candidate.members == member.num_members
            && affine.matrix3.determinant() > 0.
            && group.transforms().len() == member.num_members as usize
            && group.transforms().get(candidate.confirmed as usize) == Some(&affine);
        if candidate.valid {
            candidate.confirmed += 1;
            let mut contents = [0; 88];
            contents[..32].copy_from_slice(candidate.hash.as_bytes());
            contents[32..40].copy_from_slice(&(member.ordinal as u64).to_le_bytes());
            for (bytes, value) in contents[40..]
                .chunks_exact_mut(4)
                .zip(affine.to_cols_array())
            {
                bytes.copy_from_slice(&value.to_bits().to_le_bytes());
            }
            candidate.hash = blake3::hash(&contents);
        }
        true
    }
}

impl GroupWork {
    fn finish(self, page: Weak<CookedShadowLease>) -> Option<VerifiedGroup> {
        (self.valid && self.confirmed == self.members).then(|| VerifiedGroup {
            page,
            poses: self.poses,
            mesh_slot: self.mesh_slot,
            material: self.material,
            members: self.members,
            _ordered_pose_digest: self.hash,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_reclaim_releases_a_claim_at_a_time_without_touching_other_entities() {
        let mut world = World::new();
        let [first, second, unrelated] =
            [(); 3].map(|_| MainEntity::from(world.spawn_empty().id()));
        let pose: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY]);
        let mut proofs = MainEntityHashMap::default();
        for entity in [first, second, unrelated] {
            proofs.insert(
                entity,
                VerifiedGroup {
                    page: Weak::new(),
                    poses: Arc::downgrade(&pose),
                    mesh_slot: 0,
                    material: AssetId::default(),
                    members: 1,
                    _ordered_pose_digest: blake3::Hash::from_bytes([0; 32]),
                },
            );
        }
        let id = PlacementPageId {
            cell: [0, 0],
            shard: 0,
        };
        let mut pages = BTreeMap::from([(
            id,
            CachedPage {
                lease: Weak::new(),
                claims: VecDeque::from([first, second]),
                complete: true,
            },
        )]);
        let mut reclaim = PageReclaim::default();
        assert_eq!(reclaim.step(&mut pages, &mut proofs), Some(0));
        assert!(pages.is_empty());
        assert_eq!(proofs.len(), 3);
        assert_eq!(reclaim.step(&mut pages, &mut proofs), Some(1));
        assert_eq!(proofs.len(), 2);
        assert_eq!(reclaim.step(&mut pages, &mut proofs), Some(1));
        assert!(proofs.contains_key(&unrelated));
        assert_eq!(proofs.len(), 1);
        assert_eq!(reclaim.step(&mut pages, &mut proofs), Some(0));
        assert_eq!(reclaim.step(&mut pages, &mut proofs), None);
    }

    #[test]
    fn mesh_refresh_advances_after_revision_changes_and_exposes_only_new_receipts() {
        let mut meshes = MeshReceipts {
            current_revision: 1,
            scan_revision: Some(1),
            ..default()
        };
        let ready = AssetId::default();
        assert!(meshes.advance(Some(2), |_| Some(ready)));
        assert_eq!(meshes.get(2), Some(ready));
        meshes.current_revision = 2;
        assert_eq!(meshes.after, Some(2));
        assert_eq!(meshes.get(2), None);
        assert!(meshes.advance(Some(9), |_| Some(ready)));
        assert_eq!(meshes.get(9), Some(ready));
        assert!(!meshes.advance(None, |_| unreachable!()));
        assert_eq!(meshes.scanned_revision, Some(1));
        assert_eq!(meshes.after, None);
        meshes.scan_revision = Some(2);
        assert!(meshes.advance(Some(2), |_| None));
        assert!(!meshes.entries.contains_key(&2));
    }
}
