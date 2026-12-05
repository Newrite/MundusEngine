use super::*;
use bevy::tasks::{AsyncComputeTaskPool, IoTaskPool, Task, block_on, poll_once};

pub(super) enum Stage {
    Reading(Task<MeshDecode>),
    Decoded(io::Result<DecodedMesh>, u64),
    Uploading {
        mesh: Handle<Mesh>,
        skin: Option<PreparedSkin>,
        state: UploadState,
    },
}

pub(super) struct MeshDecode {
    result: io::Result<DecodedMesh>,
    payload: u64,
    timing: Option<WorkerTiming>,
}

struct WorkerTiming {
    queued: Instant,
    read_started: Instant,
    read_finished: Option<Instant>,
    decode_started: Option<Instant>,
    decode_finished: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadState {
    Waiting,
    Ready,
    /// The source is gone and the current device owns no allocation for it.
    Unallocated(UploadDiscard),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadDiscard {
    Canceled,
    Rejected,
    DeviceLost,
}

pub(super) struct Job {
    pub(super) allocation: Reservation,
    pub(super) admission_priority: ManagedMeshPriority,
    pub(super) wanted: usize,
    pub(super) stale: bool,
    pub(super) discard_for_backing: bool,
    pub(super) host_retained_bytes: u64,
    pub(super) stage: Stage,
}

// The CPU and renderer stages have independent safety bounds. The renderer
// window holds more than one update's uploads while extraction confirms them.
// Time allowances and shared memory leases control ordinary throughput.
const MAX_STAGE_JOBS: usize = 64;
// Bound the linear decode work that can delay other reads on an I/O worker.
const INLINE_STATIC_MESH_DECODE_BYTES: usize = 64 * 1024;

fn stage_room(count: usize, priority: ManagedMeshPriority) -> usize {
    // Leave space in each stage for newly uncovered main-view geometry.
    let reserved = usize::from(priority == ManagedMeshPriority::Ordinary);
    (MAX_STAGE_JOBS - reserved).saturating_sub(count)
}

impl Stage {
    pub(super) fn asset_id(&self) -> Option<AssetId<Mesh>> {
        match self {
            Self::Uploading { mesh, .. } => Some(mesh.id()),
            Self::Reading(_) | Self::Decoded(..) => None,
        }
    }
}

impl Job {
    fn priority_key(&self) -> (bool, u64) {
        (
            self.admission_priority != ManagedMeshPriority::Coverage,
            self.allocation.generation,
        )
    }
}

impl MeshStream {
    pub(super) fn ordered_jobs(&self) -> impl Iterator<Item = Tier> + use<> {
        self.ordered_jobs_for_apply(None)
    }

    pub(super) fn ordered_jobs_for_apply(
        &self,
        forest_lead: Option<Tier>,
    ) -> impl Iterator<Item = Tier> + use<> {
        let oldest_cold = forest_lead.and_then(|_| {
            self.jobs
                .values()
                .filter(|job| {
                    job.admission_priority == ManagedMeshPriority::Coverage
                        && !self.is_projected_coverage(job)
                        && matches!(job.stage, Stage::Reading(_) | Stage::Decoded(..))
                })
                .min_by_key(|job| job.allocation.generation)
                .map(|job| job.allocation.tier)
        });
        let mut tiers = [Tier { slot: 0, level: 0 }; 2 * MAX_STAGE_JOBS];
        let queued = &mut tiers[..self.jobs.len()];
        queued
            .iter_mut()
            .zip(self.jobs.keys())
            .for_each(|(out, &tier)| *out = tier);
        queued.sort_unstable_by_key(|tier| {
            let job = &self.jobs[tier];
            let apply_order = match forest_lead {
                // Retire acknowledged inputs before filling freed staging slots.
                Some(_) if matches!(job.stage, Stage::Uploading { state, .. } if state != UploadState::Waiting) => 0,
                Some(_) if self.is_projected_coverage(job) => 1,
                Some(_) if Some(*tier) == oldest_cold => 2,
                Some(lead) if *tier == lead => 3,
                Some(_) => 4,
                None => 0,
            };
            (apply_order, job.priority_key())
        });
        tiers.into_iter().take(self.jobs.len())
    }

    fn is_projected_coverage(&self, job: &Job) -> bool {
        job.admission_priority == ManagedMeshPriority::Coverage
            && self
                .demand
                .get(&job.allocation.tier.slot)
                .is_some_and(|demand| demand.main_projected)
    }

    pub(super) fn can_start_mesh(&self, priority: ManagedMeshPriority) -> bool {
        self.mesh_start_room(priority) > 0
    }

    pub(super) fn mesh_start_room(&self, priority: ManagedMeshPriority) -> usize {
        if self
            .backing_recovery
            .is_some_and(|lead| self.jobs.contains_key(&lead))
        {
            return 0;
        }
        let prepared = self
            .jobs
            .values()
            .filter(|job| job.stage.asset_id().is_none())
            .count();
        stage_room(prepared, priority)
    }

    fn can_stage_mesh(&self, priority: ManagedMeshPriority) -> bool {
        let staged = self
            .jobs
            .values()
            .filter(|job| job.stage.asset_id().is_some())
            .count();
        stage_room(staged, priority) > 0
    }

    pub(super) fn has_pending_slot(&self, slot: usize) -> bool {
        self.jobs
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .next()
            .is_some()
    }

    pub(super) fn has_pending_visible_slot(&self, slot: usize) -> bool {
        self.jobs
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .any(|(_, job)| job.allocation.owner == shadow::Owner::Visible)
    }

    fn upload_is_stale(&self, job: &Job) -> bool {
        let r = job.allocation;
        let tier = r.tier;
        // Coarse is required by every consumer, independently of its detail request.
        job.stale
            || self.confirmed(tier).is_some()
            || match r.owner {
                shadow::Owner::Shadow => {
                    self.shadow.wanted.get(&tier.slot) != Some(&tier.level)
                        || self.shadow.loaded.contains_key(&tier.slot)
                }
                shadow::Owner::Forest => {
                    !r.authored_bytes_current || !self.wants_forest_geometry(tier)
                }
                shadow::Owner::MainDetail => {
                    !r.authored_bytes_current || !self.wants_main_detail(tier)
                }
                shadow::Owner::Visible => self.demand.get(&tier.slot).is_none_or(|d| {
                    tier.level != self.coarse(tier.slot) && d.level() != job.wanted
                }),
            }
    }

    pub(super) fn should_cancel_managed_upload(
        &self,
        job: &Job,
        status: Option<ManagedMeshUploadStatus>,
    ) -> bool {
        job.discard_for_backing
            || self.upload_is_stale(job)
            || !job.allocation.authored_bytes_current
            || (matches!(status, Some(ManagedMeshUploadStatus::Deferred { .. }))
                && job.admission_priority == ManagedMeshPriority::Ordinary
                && self.has_uncovered_main_coverage(job.allocation.bytes))
    }

    fn has_uncovered_main_coverage(&self, deferred_bytes: u64) -> bool {
        let Some(account) = &self.memory else {
            return false;
        };
        // Cancellation can return this job's logical charge without releasing
        // existing mesh slices or consuming backing for another view.
        let available = account.coverage_free().saturating_add(deferred_bytes);
        self.main_slots()
            .filter(|&slot| self.active(slot).is_none())
            .any(|slot| {
                let tier = Tier {
                    slot,
                    level: self.coarse(slot),
                };
                if self.jobs.contains_key(&tier)
                    || self.failed_detail.get(&slot) == Some(&tier.level)
                    || !self.device_fits(tier)
                {
                    return false;
                }
                let range = self.mesh_range(tier);
                range.bytes <= available
                    && range.read_bound <= self.budgets.read_bytes
                    && self
                        .staging_cost(tier, &range, self.shadow.certifies_pair(tier))
                        .and_then(StagingCost::host_peak_bytes)
                        .is_some_and(|peak| account.can_request_coverage(range.bytes, peak))
            })
    }

    fn fail_pending_mesh(
        &mut self,
        r: Reservation,
        wanted: usize,
        id: Option<AssetId<Mesh>>,
        payload: u64,
        error: io::Error,
    ) -> io::Result<()> {
        let tier = r.tier;
        let event = match r.owner {
            shadow::Owner::Forest => {
                self.fail_forest_geometry(tier);
                "forest_error"
            }
            shadow::Owner::MainDetail => {
                self.fail_main_detail(tier);
                "main_detail_error"
            }
            _ if r.origin == shadow::Owner::Shadow || r.owner == shadow::Owner::Shadow => {
                self.shadow.failed.insert(tier.slot, tier.level);
                "shadow_error"
            }
            _ if tier.level != self.coarse(tier.slot) => {
                self.failed_detail.insert(tier.slot, wanted);
                "detail_error"
            }
            _ => return Err(error),
        };
        warn!(
            "mesh {} LOD {} unavailable ({event}): {error}",
            self.asset(tier.slot).id,
            tier.level
        );
        self.note(event, tier, Some(r), id, payload, None);
        Ok(())
    }

    pub(super) fn poll_with_budget(
        &mut self,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        mut publication: Option<&mut PublicationBudget>,
        new_coverage_after: Option<u64>,
    ) -> io::Result<()> {
        let forest_lead = if new_coverage_after.is_none() {
            self.forest_lead_for_apply()
        } else {
            None
        };
        for tier in self.ordered_jobs_for_apply(forest_lead) {
            if let Some(generation) = new_coverage_after
                && (self.jobs[&tier].allocation.generation <= generation
                    || self.jobs[&tier].admission_priority != ManagedMeshPriority::Coverage
                    || !matches!(
                        self.jobs[&tier].stage,
                        Stage::Reading(_) | Stage::Decoded(..)
                    ))
            {
                continue;
            }
            self.retarget_optional_read(tier);
            let stale = self.upload_is_stale(&self.jobs[&tier]);
            let job = self.jobs.get_mut(&tier).expect("job still queued");
            job.stale = stale;
            if let Stage::Reading(task) = &mut job.stage
                && let Some(receipt) = block_on(poll_once(task))
            {
                job.stage = Stage::Decoded(receipt.result, receipt.payload);
                let allocation = job.allocation;
                self.note_pipeline("decode_complete", allocation, receipt.timing);
            }
            if matches!(
                self.jobs[&tier].stage,
                Stage::Reading(_)
                    | Stage::Uploading {
                        state: UploadState::Waiting,
                        ..
                    }
            ) {
                continue;
            }
            let job = &self.jobs[&tier];
            if matches!(job.stage, Stage::Decoded(Ok(_), _))
                && !job.stale
                && !job.discard_for_backing
                && !self.can_stage_mesh(job.admission_priority)
            {
                self.ready_deferred = true;
                continue;
            }
            if !budget.has_time()
                || publication
                    .as_deref_mut()
                    .is_some_and(|shared| !shared.admit(Publisher::Mesh))
            {
                self.ready_deferred = true;
                continue;
            }
            let before = budget.spent;
            let result =
                budget.run(|| Some(self.apply_ready_mesh(tier, meshes, inverse_bindposes)));
            if let Some(shared) = publication.as_deref_mut() {
                shared.record(Publisher::Mesh, budget.spent - before);
            }
            if let Some(result) = result {
                result?;
            }
        }
        if self
            .backing_recovery
            .is_some_and(|lead| !self.jobs.contains_key(&lead))
        {
            self.backing_recovery = None;
        }
        Ok(())
    }

    fn apply_ready_mesh(
        &mut self,
        tier: Tier,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
    ) -> io::Result<()> {
        let mut job = self.jobs.remove(&tier).expect("completed mesh job");
        let r = job.allocation;
        match job.stage {
            Stage::Decoded(result, payload) => {
                if job.stale || job.discard_for_backing {
                    drop(result);
                    self.memory_leases.remove(&r.generation);
                    self.note_pipeline("discard_read", r, None);
                    self.note("discard_read", tier, Some(r), None, payload, None);
                    return Ok(());
                }
                let decoded = match result {
                    Ok(mesh) => mesh,
                    Err(error) => {
                        self.memory_leases.remove(&r.generation);
                        return self.fail_pending_mesh(r, job.wanted, None, payload, error);
                    }
                };
                let handle = if r.owner == shadow::Owner::Forest {
                    meshes.add(decoded.mesh)
                } else {
                    self.add_decoded_mesh(meshes, tier, decoded.mesh)
                };
                let id = handle.id();
                if let Some(source) = decoded.compact_source {
                    self.record_compact_shadow_source(id, r, source);
                }
                if r.owner != shadow::Owner::Forest
                    && let Some(sources) = &mut self.planar_sources
                {
                    sources.insert(id);
                }
                if decoded.skin.is_none() && decoded.paired_indices.is_none() {
                    job.host_retained_bytes = 0;
                }
                if let Some((indices, digest)) = decoded.paired_indices {
                    let certificate = PairedIndexCertificate {
                        generation: r.generation,
                        count: u32::try_from(indices.len())
                            .expect("paired index count bounded by the original"),
                        digest: *digest.as_bytes(),
                    };
                    self.shadow.paired_indices.insert(
                        id,
                        PairedIndexSource {
                            certificate,
                            indices: Some(indices),
                        },
                    );
                }
                job.stage = Stage::Uploading {
                    mesh: handle,
                    skin: decoded.skin.map(|(rig, matrices)| PreparedSkin {
                        rig: Arc::new(rig),
                        inverse_bindposes: inverse_bindposes.add(matrices),
                    }),
                    state: UploadState::Waiting,
                };
                self.jobs.insert(tier, job);
                self.note_pipeline("stage_upload", r, None);
                self.note("read", tier, Some(r), Some(id), payload, None);
            }
            Stage::Uploading {
                mesh,
                skin,
                state: UploadState::Unallocated(discard),
            } => {
                let id = mesh.id();
                // The renderer owns no slices on the current device.
                drop(meshes.remove(id));
                if let Some(skin) = skin {
                    drop(inverse_bindposes.remove(skin.inverse_bindposes.id()));
                }
                if let Some(sources) = &mut self.planar_sources {
                    sources.remove(&id);
                }
                self.revoke_paired_indices(id);
                self.revoke_cooked_bounds(id);
                self.memory_leases.remove(&r.generation);
                if discard == UploadDiscard::Rejected && !job.stale {
                    return self.fail_pending_mesh(
                        r,
                        job.wanted,
                        Some(id),
                        0,
                        io::Error::other("mesh allocator rejected upload"),
                    );
                }
                let event = if discard == UploadDiscard::DeviceLost {
                    "upload_device_lost"
                } else {
                    "discard_upload"
                };
                self.note_pipeline(event, r, None);
                self.note(event, tier, Some(r), Some(id), 0, None);
            }
            Stage::Uploading {
                mesh,
                skin,
                state: UploadState::Ready,
            } => {
                let id = mesh.id();
                if self.memory.is_some() {
                    self.confirmed_requests.push(id);
                }
                let next = Loaded {
                    allocation: r,
                    mesh,
                    skin,
                };
                if job.stale {
                    self.note_pipeline("discard_gpu", r, None);
                    self.retire(next, "discard_gpu");
                    return Ok(());
                }
                match r.owner {
                    shadow::Owner::Shadow => self.publish_shadow(next, "shadow_publish"),
                    shadow::Owner::Forest => self.publish_forest_geometry(next),
                    shadow::Owner::MainDetail => {
                        self.publish_main_detail(next, "main_detail_publish")
                    }
                    shadow::Owner::Visible => self.publish_confirmed(next, None),
                }
                self.note_pipeline("publish", r, None);
            }
            _ => unreachable!("only completed stages consume the frame budget"),
        }
        Ok(())
    }

    pub(super) fn observe_pending_meshes(
        &mut self,
        mut gate: Option<&mut ManagedMeshUpload>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        queue: &bevy::render::renderer::RenderQueue,
    ) -> io::Result<()> {
        if let Some(gate) = gate.as_deref_mut() {
            for id in self.confirmed_requests.drain(..) {
                gate.clear_request(id);
            }
        } else {
            self.confirmed_requests.clear();
        }
        let mut confirmed = false;
        let managed = self.memory.is_some();
        for tier in self.ordered_jobs() {
            let job = &self.jobs[&tier];
            let Stage::Uploading { mesh, state, .. } = &job.stage else {
                continue;
            };
            let (id, state) = (mesh.id(), *state);
            if state == UploadState::Ready {
                if let Some(gate) = gate.as_deref_mut()
                    && gate.status(id) == Some(ManagedMeshUploadStatus::DeviceLost)
                {
                    self.set_upload_state(
                        tier,
                        UploadState::Unallocated(UploadDiscard::DeviceLost),
                    );
                    gate.clear_request(id);
                }
                continue;
            }
            if state != UploadState::Waiting {
                continue;
            }
            if let Some(gate) = gate.as_deref_mut().filter(|_| managed) {
                if !self.sync_managed_upload(gate, tier, id) {
                    continue;
                }
            }
            let job = &self.jobs[&tier];
            let r = job.allocation;
            let retained_skin = match &job.stage {
                Stage::Uploading { skin: Some(_), .. } => job.host_retained_bytes,
                _ => 0,
            };
            let (Some(render), Some(vertices), Some(indices)) = (
                meshes.get(id),
                allocator.mesh_vertex_slice(&id),
                allocator.mesh_index_slice(&id),
            ) else {
                continue;
            };
            let asset = self.asset(tier.slot);
            let lod = &asset.lods[tier.level];
            if render.vertex_count != lod.vertices
                || render.layout.0.layout().array_stride != asset.vertex_stride()
                || render.layout.0.contains(Mesh::ATTRIBUTE_TANGENT) != asset.tangents
                || render.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX) != asset.skin.is_some()
                || render.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT) != asset.skin.is_some()
                || !matches!(render.buffer_info, RenderMeshBufferInfo::Indexed { count, index_format: IndexFormat::Uint32 } if count == lod.indices)
                || vertices.range.end - vertices.range.start < lod.vertices
                || indices.range.end - indices.range.start < lod.indices
            {
                if let Some(gate) = gate.as_deref_mut() {
                    gate.clear_request(id);
                }
                self.reject_allocated_mesh(tier)?;
                continue;
            }
            self.set_upload_state(tier, UploadState::Ready);
            confirmed = true;
            let paired_bytes = self
                .shadow
                .paired_indices
                .get(&id)
                .and_then(|source| source.indices.as_deref())
                .map_or(0, |indices| size_of_val(indices) as u64);
            if let Some(lease) = self.memory_leases.get_mut(&r.generation) {
                let (upload, paired) = lease.confirm_upload_with_optional_host(
                    retained_skin + paired_bytes,
                    0,
                    paired_bytes,
                );
                if let Some(upload) = upload {
                    queue.on_submitted_work_done(move || drop(upload));
                }
                if let Some(paired) = paired {
                    self.shadow
                        .paired_host_leases
                        .insert(r.generation, (id, paired));
                }
            }
            self.note_pipeline("gpu_ready", r, None);
            self.note("gpu_ready", tier, Some(r), Some(id), 0, None);
        }
        if !confirmed
            && let Some(gate) = gate
            && self
                .memory
                .as_ref()
                .is_some_and(|account| account.shares_host_backing())
        {
            let cancellations = self.recover_shared_backing(|id| gate.status(id));
            for id in cancellations {
                gate.cancel(id);
            }
        }
        Ok(())
    }

    fn set_upload_state(&mut self, tier: Tier, next: UploadState) {
        let Stage::Uploading { state, .. } =
            &mut self.jobs.get_mut(&tier).expect("queued mesh job").stage
        else {
            unreachable!("mesh reached the render allocator")
        };
        *state = next;
    }

    fn sync_managed_upload(
        &mut self,
        gate: &mut ManagedMeshUpload,
        tier: Tier,
        id: AssetId<Mesh>,
    ) -> bool {
        let job = &self.jobs[&tier];
        gate.request(id, job.admission_priority);
        let discard = match gate.status(id) {
            Some(ManagedMeshUploadStatus::Allocated) => return true,
            Some(ManagedMeshUploadStatus::Canceled) => UploadDiscard::Canceled,
            Some(ManagedMeshUploadStatus::Rejected) => UploadDiscard::Rejected,
            Some(ManagedMeshUploadStatus::DeviceLost) => UploadDiscard::DeviceLost,
            status @ (None | Some(ManagedMeshUploadStatus::Deferred { .. })) => {
                if self.should_cancel_managed_upload(job, status) {
                    gate.cancel(id);
                }
                return false;
            }
        };
        self.set_upload_state(tier, UploadState::Unallocated(discard));
        gate.clear_request(id);
        false
    }

    fn reject_allocated_mesh(&mut self, tier: Tier) -> io::Result<()> {
        let job = self.jobs.remove(&tier).expect("validated mesh job");
        let r = job.allocation;
        if r.owner == shadow::Owner::Forest {
            self.reject_forest_upload(job);
        } else if r.owner == shadow::Owner::MainDetail || r.origin == shadow::Owner::MainDetail {
            self.reject_main_detail_upload(job);
        } else if r.origin == shadow::Owner::Shadow {
            self.reject_shadow_upload(job);
        } else {
            let Stage::Uploading { mesh, skin, .. } = job.stage else {
                unreachable!("observed GPU mesh")
            };
            self.retire(
                Loaded {
                    allocation: r,
                    mesh,
                    skin,
                },
                "reject_gpu",
            );
            return Err(io::Error::other(
                "GPU mesh buffers differ from requested LOD",
            ));
        }
        Ok(())
    }

    fn recover_shared_backing(
        &mut self,
        status_of: impl Fn(AssetId<Mesh>) -> Option<ManagedMeshUploadStatus>,
    ) -> Vec<AssetId<Mesh>> {
        let mut cancellations = Vec::new();
        if self.backing_recovery.is_some() {
            return cancellations;
        }
        // A physical growth denial on UMA may be caused by younger staged
        // payloads. Drain those sources once, only after actual denial. Keep
        // their reservations until the worker or render owner releases them.
        let mut order = self.ordered_jobs();
        let Some(lead) = order.find(|tier| {
            let job = &self.jobs[tier];
            !job.discard_for_backing && !self.upload_is_stale(job)
        }) else {
            return cancellations;
        };
        let lead_job = &self.jobs[&lead];
        let deferred = |job: &Job| {
            let Stage::Uploading {
                mesh,
                state: UploadState::Waiting,
                ..
            } = &job.stage
            else {
                return false;
            };
            let status = status_of(mesh.id());
            matches!(status, Some(ManagedMeshUploadStatus::Deferred { .. }))
                && !self.should_cancel_managed_upload(job, status)
        };
        let blocked = match &lead_job.stage {
            Stage::Uploading { .. } => deferred(lead_job),
            // Younger completions can fill the window while the lead is still
            // reading. A decoded lead then needs space before it can reach
            // the allocator and receive its own admission result.
            Stage::Decoded(Ok(_), _) => {
                !self.can_stage_mesh(lead_job.admission_priority)
                    && self.jobs.values().any(deferred)
            }
            _ => false,
        };
        if !blocked {
            return cancellations;
        }
        // The order is small and owned so we can tag or cancel individual jobs
        // without leasing memory on behalf of GPU allocations already made.
        let mut drained = false;
        for tier in order {
            let job = self.jobs.get_mut(&tier).expect("queued speculative mesh");
            match &job.stage {
                Stage::Reading(_) | Stage::Decoded(..) => {}
                Stage::Uploading {
                    mesh,
                    state: UploadState::Waiting,
                    ..
                } if matches!(
                    status_of(mesh.id()),
                    None | Some(ManagedMeshUploadStatus::Deferred { .. })
                ) =>
                {
                    cancellations.push(mesh.id());
                }
                _ => continue,
            }
            job.discard_for_backing = true;
            let allocation = job.allocation;
            self.note_pipeline("backing_drain", allocation, None);
            drained = true;
        }
        if drained {
            self.backing_recovery = Some(lead);
            let allocation = self.jobs[&lead].allocation;
            self.note_pipeline("backing_recovery", allocation, None);
        }
        cancellations
    }

    pub(super) fn start(
        &mut self,
        tier: Tier,
        wanted: usize,
        owner: shadow::Owner,
        mesh_range: MeshRange,
    ) -> bool {
        let required_pair = owner != shadow::Owner::Forest && self.shadow.certifies_pair(tier);
        let optional_pair =
            owner != shadow::Owner::Forest && self.shadow.offers_optional_c2_pair(tier);
        let bytes = mesh_range.bytes;
        let admission_priority = if owner == shadow::Owner::Visible
            && self.active(tier.slot).is_none()
            && self
                .demand
                .get(&tier.slot)
                .is_some_and(|d| d.main.is_some())
        {
            ManagedMeshPriority::Coverage
        } else {
            ManagedMeshPriority::Ordinary
        };
        if !self.can_start_mesh(admission_priority)
            || self.jobs.contains_key(&tier)
            || self.standby.contains(tier)
        {
            return false;
        }
        let (host_retained_bytes, certify) = if let Some(account) = &self.memory {
            let cold_main = admission_priority == ManagedMeshPriority::Coverage;
            let reserve = |certify, protect_coverage| {
                let cost = self.staging_cost(tier, &mesh_range, certify)?;
                let peak = cost.host_peak_bytes()?;
                let lease = if protect_coverage {
                    account.reserve_coverage_staged(bytes, peak, cost.gpu_upload_bytes)
                } else {
                    account.reserve_staged(bytes, peak, cost.gpu_upload_bytes)
                }?;
                Some((lease, cost.host_retained_bytes, certify))
            };
            // Optional C2 indices use ordinary headroom. Essential coverage
            // can always fall through to the exact source's original grant.
            let decision = optional_pair
                .then(|| reserve(true, false))
                .flatten()
                .or_else(|| reserve(required_pair, cold_main));
            let Some((lease, retained, certify)) = decision else {
                return false;
            };
            self.memory_leases.insert(self.generation + 1, lease);
            (retained, certify)
        } else {
            (0, required_pair || optional_pair)
        };
        if optional_pair && !certify {
            debug!(mesh = %self.index.meshes()[tier.slot].id, level = tier.level,
                "category C2 pair proof skipped under current host grant");
        }
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let forest = (owner == shadow::Owner::Forest).then(|| {
            self.forest
                .as_ref()
                .expect("registered forest tier")
                .catalog
                .clone()
        });
        let delay = self.delay;
        let attest_compact_source = self.compact_shadow_sources.is_some() && forest.is_none();
        let queued = self.trace.as_ref().map(|_| Instant::now());
        let MeshRange {
            range,
            resource_len,
            read_bound,
            ..
        } = mesh_range;
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let asset = forest::registered_asset(&index, forest.as_deref(), tier.slot);
            let mut timing = queued.map(|queued| WorkerTiming {
                queued,
                read_started: Instant::now(),
                read_finished: None,
                decode_started: None,
                decode_finished: None,
            });
            let packed_model = if attest_compact_source
                && asset.key.starts_with(mundus_cook::resources::MESH_PREFIX)
            {
                match vfs.packed_resource_snapshot(&asset.key) {
                    Ok(Some(snapshot)) => Some(snapshot),
                    Ok(None) => {
                        return MeshDecode {
                            result: Err(io::Error::other(
                                "registered mesh requires an immutable packed product",
                            )),
                            payload: 0,
                            timing,
                        };
                    }
                    Err(error) => {
                        return MeshDecode { result: Err(error), payload: 0, timing };
                    }
                }
            } else {
                None
            };
            let read_source = packed_model.as_ref().unwrap_or(&vfs);
            let pinned_catalog = attest_compact_source && read_source.is_packed_snapshot();
            let read = {
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.geometry.read").entered();
                crate::residency::read_range(read_source, &asset.key, range, resource_len, read_bound)
            };
            if let Some(timing) = &mut timing {
                timing.read_finished = Some(Instant::now());
            }
            let read = match read {
                Ok(read) => read,
                Err(error) => {
                    return MeshDecode {
                        result: Err(error),
                        payload: 0,
                        timing,
                    };
                }
            };
            let decode_on_io_worker = read.bytes.len() <= INLINE_STATIC_MESH_DECODE_BYTES
                && asset.skin.is_none()
                && !certify;
            let decode = move || {
                if let Some(timing) = &mut timing {
                    timing.decode_started = Some(Instant::now());
                }
                let result = {
                    #[cfg(feature = "tracy")]
                    let _zone = info_span!("streaming.worker.geometry.decode_mesh").entered();
                    let asset = forest::registered_asset(&index, forest.as_deref(), tier.slot);
                    let mut decoded = decode_mesh(asset, tier, certify, &read.bytes);
                    if optional_pair && certify && let Ok(mesh) = &decoded {
                        debug!(mesh = %asset.id, level = tier.level,
                            paired_indices = mesh.paired_indices.as_ref().map_or(0, |(indices, _)| indices.len()),
                            "category C2 exact pair geometry proof");
                    }
                    if attest_compact_source && asset.skin.is_none()
                        && let Ok(mesh) = &mut decoded
                    {
                        mesh.compact_source = Some(compact_shadow_sources::StockBytes::from_read(
                            pinned_catalog,
                            &read.bytes,
                        ));
                    }
                    decoded
                };
                if let Some(timing) = &mut timing {
                    timing.decode_finished = Some(Instant::now());
                }
                MeshDecode {
                    result,
                    payload: read.payload_bytes_read,
                    timing,
                }
            };
            // Short static decodes can finish without a second queue and wakeup.
            // Longer work yields the I/O worker until the compute task completes.
            if !decode_on_io_worker && let Some(pool) = AsyncComputeTaskPool::try_get() {
                pool.spawn(async move { decode() }).await
            } else {
                decode()
            }
        });
        self.generation += 1;
        let allocation = Reservation {
            tier,
            generation: self.generation,
            bytes,
            origin: owner,
            owner,
            authored_bytes_current: true,
        };
        self.jobs.insert(
            tier,
            Job {
                allocation,
                admission_priority,
                wanted,
                stale: false,
                discard_for_backing: false,
                host_retained_bytes,
                stage: Stage::Reading(task),
            },
        );
        self.note_pipeline("request", allocation, None);
        self.note("request", tier, Some(allocation), None, 0, None);
        true
    }

    fn note_pipeline(&mut self, event: &str, r: Reservation, timing: Option<WorkerTiming>) {
        if self.trace.is_none() {
            return;
        }
        let [
            mut workers,
            mut decoded,
            mut uploading,
            mut confirmed,
            mut coverage,
        ] = [0; 5];
        for job in self.jobs.values() {
            coverage += usize::from(job.admission_priority == ManagedMeshPriority::Coverage);
            match job.stage {
                Stage::Reading(_) => workers += 1,
                Stage::Decoded(..) => decoded += 1,
                Stage::Uploading {
                    state: UploadState::Waiting,
                    ..
                } => uploading += 1,
                Stage::Uploading {
                    state: UploadState::Ready,
                    ..
                } => confirmed += 1,
                Stage::Uploading {
                    state: UploadState::Unallocated(_),
                    ..
                } => {}
            }
        }
        let asset = forest::registered_asset(
            &self.index,
            self.forest.as_ref().map(|forest| forest.catalog.as_ref()),
            r.tier.slot,
        );
        let trace = self.trace.as_mut().expect("mesh trace enabled");
        let elapsed = trace.started.elapsed().as_micros();
        let [queued, read_start, read_end, decode_start, decode_end] = timing
            .map(|worker| {
                [
                    Some(worker.queued),
                    Some(worker.read_started),
                    worker.read_finished,
                    worker.decode_started,
                    worker.decode_finished,
                ]
            })
            .unwrap_or_default()
            .map(|at| {
                at.map(|instant| {
                    instant
                        .saturating_duration_since(trace.started)
                        .as_micros()
                        .to_string()
                })
                .unwrap_or_default()
            });
        if let Err(error) = writeln!(
            trace.pipeline,
            "{},{event},{},{},{},{elapsed},{workers},{decoded},{uploading},{confirmed},{coverage},{queued},{read_start},{read_end},{decode_start},{decode_end}",
            self.frame, asset.id, r.tier.level, r.generation,
        ) {
            self.trace_error = Some(error);
        }
    }
}

fn decode_mesh(
    asset: &MeshAsset,
    tier: Tier,
    certify: bool,
    bytes: &[u8],
) -> io::Result<DecodedMesh> {
    let geometry = asset
        .decode_lod(tier.level, bytes)
        .map_err(io::Error::other)?;
    let indices = certify
        .then(|| paired_cards::indices(&geometry))
        .flatten()
        .map(|indices| {
            let digest = paired_cards::index_digest(&indices);
            (indices, digest)
        });
    let mut mesh = render_mesh(geometry)?;
    mesh.paired_indices = indices;
    Ok(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_renderer_window_leaves_admission_for_cpu_preparation() {
        IoTaskPool::get_or_init(bevy::tasks::TaskPool::default);
        AsyncComputeTaskPool::get_or_init(bevy::tasks::TaskPool::default);
        let mut stream = super::super::tests::stream();
        let mut meshes = Assets::default();
        let limit = MAX_STAGE_JOBS;
        for slot in 0..limit {
            let tier = Tier { slot, level: 2 };
            stream.jobs.insert(
                tier,
                Job {
                    allocation: Reservation {
                        tier,
                        generation: slot as u64 + 1,
                        origin: shadow::Owner::Visible,
                        owner: shadow::Owner::Visible,
                        bytes: 0,
                        authored_bytes_current: true,
                    },
                    admission_priority: ManagedMeshPriority::Coverage,
                    wanted: tier.level,
                    stale: false,
                    discard_for_backing: false,
                    host_retained_bytes: 0,
                    stage: Stage::Uploading {
                        mesh: meshes.add(Mesh::from(Cuboid::default())),
                        skin: None,
                        state: UploadState::Waiting,
                    },
                },
            );
        }
        assert!(!stream.can_stage_mesh(ManagedMeshPriority::Coverage));
        assert!(stream.can_start_mesh(ManagedMeshPriority::Ordinary));

        stream.jobs.remove(&Tier { slot: 0, level: 2 });
        assert!(stream.can_stage_mesh(ManagedMeshPriority::Coverage));
        assert!(!stream.can_stage_mesh(ManagedMeshPriority::Ordinary));
    }

    #[test]
    fn uma_deferral_drains_younger_cpu_sources_and_keeps_allocated_meshes() {
        let mut stream = super::super::tests::stream();
        let mut meshes = Assets::default();
        let mut skins = Assets::default();
        let upload = |mesh| Stage::Uploading {
            mesh,
            skin: None,
            state: UploadState::Waiting,
        };
        let [lead_mesh, deferred_mesh, allocated_mesh] =
            std::array::from_fn(|_| meshes.add(Mesh::from(Cuboid::default())));
        let [lead_id, deferred_id, allocated_id] =
            [lead_mesh.id(), deferred_mesh.id(), allocated_mesh.id()];
        let settings = crate::memory::Settings::default();
        let (_, account) = crate::memory::install(&mut App::new(), settings);
        let free_before = account.host_headroom(0, false);
        stream.memory = Some(account.clone());
        let template = stream.index.meshes[0].clone();
        let [lead, worker, deferred, allocated] = [
            upload(lead_mesh),
            Stage::Decoded(Err(io::Error::other("abandoned")), 0),
            upload(deferred_mesh),
            upload(allocated_mesh),
        ]
        .into_iter()
        .enumerate()
        .map(|(slot, stage)| {
            if slot != 0 {
                super::super::tests::edit_mesh_headers(&mut stream, |meshes| {
                    meshes.push(template.clone());
                });
                stream.demand.insert(slot, stream.demand[&0]);
            }
            let tier = Tier { slot, level: 2 };
            let bytes = stream.mesh_range(tier).bytes;
            let generation = slot as u64 + 1;
            stream.jobs.insert(
                tier,
                Job {
                    allocation: Reservation {
                        tier,
                        generation,
                        origin: shadow::Owner::Visible,
                        owner: shadow::Owner::Visible,
                        bytes,
                        authored_bytes_current: true,
                    },
                    admission_priority: ManagedMeshPriority::Coverage,
                    wanted: tier.level,
                    stale: false,
                    discard_for_backing: false,
                    host_retained_bytes: 0,
                    stage,
                },
            );
            stream
                .memory_leases
                .insert(generation, account.reserve_staged(bytes, 16, 0).unwrap());
            tier
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
        let status_of = |id| {
            if id == allocated_id {
                Some(ManagedMeshUploadStatus::Allocated)
            } else if id == lead_id || id == deferred_id {
                Some(ManagedMeshUploadStatus::Deferred {
                    additional_buffer_bytes: 4096,
                })
            } else {
                None
            }
        };

        assert_eq!(stream.recover_shared_backing(status_of), vec![deferred_id]);
        assert_eq!(stream.backing_recovery, Some(lead));
        assert!(!stream.jobs[&lead].discard_for_backing);
        assert!(stream.jobs[&worker].discard_for_backing);
        assert!(stream.jobs[&deferred].discard_for_backing);
        assert!(!stream.jobs[&allocated].discard_for_backing);
        assert!(!stream.can_start_mesh(ManagedMeshPriority::Coverage));
        assert_eq!(account.host_headroom(0, false), free_before - 64);

        stream.poll(&mut meshes, &mut skins).unwrap();
        assert_eq!(account.host_headroom(0, false), free_before - 48);
        assert!(stream.jobs.contains_key(&deferred));

        stream.set_upload_state(deferred, UploadState::Unallocated(UploadDiscard::Canceled));
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert_eq!(account.host_headroom(0, false), free_before - 32);
        assert!(stream.jobs.contains_key(&allocated));

        stream.set_upload_state(lead, UploadState::Ready);
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert!(stream.active(lead.slot).is_some());
        assert!(stream.backing_recovery.is_none());
    }

    #[test]
    fn uma_deferral_recovers_the_oldest_decoded_mesh_when_uploads_are_full() {
        let mut stream = super::super::tests::stream();
        let mut meshes = Assets::default();
        let mut skins = Assets::default();
        let (_, account) =
            crate::memory::install(&mut App::new(), crate::memory::Settings::default());
        let host_before = account.host_headroom(0, false);
        stream.memory = Some(account.clone());
        let lead = Tier { slot: 0, level: 2 };
        let template = stream.index.meshes[0].clone();
        let demand = stream.demand[&0];
        let mut uploads = Vec::new();
        for slot in 0..=MAX_STAGE_JOBS {
            let tier = Tier { slot, ..lead };
            let stage = if tier == lead {
                Stage::Decoded(
                    Ok(DecodedMesh {
                        mesh: Mesh::from(Cuboid::default()),
                        skin: None,
                        paired_indices: None,
                        compact_source: None,
                    }),
                    0,
                )
            } else {
                super::super::tests::edit_mesh_headers(&mut stream, |meshes| {
                    meshes.push(template.clone());
                });
                stream.demand.insert(slot, demand);
                let mesh = meshes.add(Mesh::from(Cuboid::default()));
                uploads.push((tier, mesh.id()));
                Stage::Uploading {
                    mesh,
                    skin: None,
                    state: UploadState::Waiting,
                }
            };
            let bytes = stream.mesh_range(tier).bytes;
            let generation = slot as u64 + 1;
            stream.jobs.insert(
                tier,
                Job {
                    allocation: Reservation {
                        tier,
                        generation,
                        origin: shadow::Owner::Visible,
                        owner: shadow::Owner::Visible,
                        bytes,
                        authored_bytes_current: true,
                    },
                    admission_priority: ManagedMeshPriority::Coverage,
                    wanted: tier.level,
                    stale: false,
                    discard_for_backing: false,
                    host_retained_bytes: 0,
                    stage,
                },
            );
            stream
                .memory_leases
                .insert(generation, account.reserve_staged(bytes, 16, 0).unwrap());
        }
        let (allocated, allocated_id) = uploads.pop().unwrap();
        let deferred = ManagedMeshUploadStatus::Deferred {
            additional_buffer_bytes: 4096,
        };
        let status_of = |id| {
            if id == allocated_id {
                Some(ManagedMeshUploadStatus::Allocated)
            } else if uploads.iter().any(|&(_, pending)| id == pending) {
                Some(deferred)
            } else {
                None
            }
        };

        stream.poll(&mut meshes, &mut skins).unwrap();
        assert!(matches!(stream.jobs[&lead].stage, Stage::Decoded(Ok(_), _)));
        assert!(!stream.can_stage_mesh(ManagedMeshPriority::Coverage));
        assert_eq!(
            stream.recover_shared_backing(status_of),
            uploads.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
            "deferred younger uploads must release the slots and staging charge",
        );
        assert_eq!(stream.backing_recovery, Some(lead));
        assert!(!stream.jobs[&allocated].discard_for_backing);
        assert_eq!(
            account.host_headroom(0, false),
            host_before - 16 * (MAX_STAGE_JOBS as u64 + 1)
        );

        for (tier, _) in uploads {
            stream.set_upload_state(tier, UploadState::Unallocated(UploadDiscard::Canceled));
        }
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert_eq!(account.host_headroom(0, false), host_before - 32);
        assert!(stream.jobs.contains_key(&allocated));
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert!(matches!(stream.jobs[&lead].stage, Stage::Uploading { .. }));
        stream.set_upload_state(lead, UploadState::Ready);
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert!(stream.active(lead.slot).is_some());
        assert!(stream.backing_recovery.is_none());
        assert!(stream.can_start_mesh(ManagedMeshPriority::Coverage));
    }
}
