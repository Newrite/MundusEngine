//! Publish exact cooked group membership once and recheck its live draw identity.

use super::{
    tile_payload::{CasterAlpha, CasterGeometry, PreparedShadowPage},
    tile_upload::CasterArena,
};
use crate::{
    geometry::MeshStream,
    stream::{CookedShadowMember, CookedShadowPages},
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
    collections::BTreeMap,
    mem::size_of,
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
    meshes: BTreeMap<usize, AssetId<Mesh>>,
    completed: BTreeMap<PlacementPageId, Weak<()>>,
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
}

struct PendingPage {
    id: PlacementPageId,
    lease: Weak<()>,
    next_record: Option<usize>,
    groups: BTreeMap<Entity, GroupWork>,
}

struct VerifiedGroup {
    page: Weak<()>,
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
        let mesh = *self.meshes.get(&proof.mesh_slot)?;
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
            if !old.completed.is_empty() || !old.proofs.is_empty() || old.scan.is_some() {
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
        let page_bytes = (size_of::<PlacementPageId>() + size_of::<Weak<()>>()) as u64 * 3;
        let mesh_bytes = (size_of::<usize>() + size_of::<AssetId<Mesh>>()) as u64 * 3;
        let fixed_bytes = page_bytes
            .saturating_mul(arena.pages.len() as u64)
            .saturating_add(mesh_bytes.saturating_mul(arena.meshes.len() as u64));
        let group_bytes =
            (size_of::<Entity>() + size_of::<GroupWork>() + size_of::<VerifiedGroup>()) as u64 * 3;
        let group_limit = memory_budget.saturating_sub(fixed_bytes) / group_bytes;
        if group_limit == 0 {
            return;
        }
        self.active = true;
        self.meshes.clear();
        for &slot in arena.meshes.keys() {
            if started.elapsed() >= time_budget {
                break;
            }
            if let Some(mesh) = geometry.confirmed_full_detail_mesh(slot) {
                self.meshes.insert(slot, mesh);
            }
        }
        let revision = stream.revision();
        if self.scan.is_none() && self.visited_revision == Some(revision) {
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
        });
        scan.frames += 1;
        while started.elapsed() < time_budget {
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
                            let occupied = (self.proofs.len() + page.groups.len()) as u64;
                            page.verify_member(member, packet, groups, occupied < group_limit);
                            page.next_record = Some(offset + 1);
                        } else {
                            page.next_record = None;
                        }
                    } else if let Some((entity, candidate)) = page.groups.pop_first() {
                        if let Some(proof) = candidate.finish(page.lease.clone()) {
                            self.proofs.insert(entity.into(), proof);
                        }
                    } else {
                        self.completed.insert(page.id, page.lease.clone());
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
                    pages = self.completed.len(),
                    lod0_meshes = self.meshes.len(),
                    frames = scan.frames,
                    record_checks = scan.records,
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
                if self
                    .completed
                    .get(&id)
                    .is_none_or(|previous| !previous.ptr_eq(&lease))
                {
                    scan.page = Some(PendingPage {
                        id,
                        lease,
                        next_record: Some(0),
                        groups: BTreeMap::new(),
                    });
                }
            }
        }
        scan.cpu += started.elapsed();
    }
}

impl PendingPage {
    fn verify_member(
        &mut self,
        member: CookedShadowMember<'_>,
        packet: &PreparedShadowPage,
        groups: &Query<&StaticMeshInstances>,
        may_add: bool,
    ) {
        let Some((key, pose)) = packet.caster(member.ordinal) else {
            return;
        };
        let CasterGeometry::Mesh(mesh_slot) = key.geometry else {
            return;
        };
        if member.num_members < 2 || key.alpha != CasterAlpha::Opaque || pose != member.record.pose
        {
            return;
        }
        let Ok(group) = groups.get(member.entity) else {
            return;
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
            _ => return,
        };
        if !candidate.valid {
            return;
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
    }
}

impl GroupWork {
    fn finish(self, page: Weak<()>) -> Option<VerifiedGroup> {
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
