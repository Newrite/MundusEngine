//! Admit once before early depth. Both physical draws address that immutable
//! table through the slot attached to their already-resolved resident model.
use super::*;
use bevy::pbr::{StaticDescriptorChanges, StaticDrawSlot, StaticMeshInstanceBuffers};
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::AtomicU32;

struct Slot {
    resident: StaticDrawSlot,
    geometry: u32,
    index_end: u32,
    index_buffer: bevy::render::render_resource::BufferId,
    entity: MainEntity,
    mesh: AssetId<Mesh>,
    command: [u32; 5],
    main_pipeline: CachedRenderPipelineId,
    masked: bool,
}
impl Slot {
    fn matches(&self, resident: StaticDrawSlot, draw: &StaticIndexedDraw) -> bool {
        self.resident == resident
            && self.index_buffer == draw.index_buffer
            && self.index_end == draw.index_end
            && self.entity == draw.entity
            && self.mesh == draw.mesh
            && self.command == arguments(draw.first_index, draw.index_count, &draw.instances)
    }

    fn checked_phase(
        &self,
        stage: Stage,
        draw: &StaticIndexedDraw,
        early_pipelines: &HashSet<CachedRenderPipelineId>,
    ) -> Option<usize> {
        let phase = stage.phase(self.masked);
        let pipeline_matches = match stage {
            Stage::Main | Stage::Deferred => self.main_pipeline == draw.pipeline,
            Stage::Early => early_pipelines.contains(&draw.pipeline),
        };
        (pipeline_matches && phase_index(draw.phase) == Some(phase)).then_some(phase)
    }
}
pub(super) struct Table {
    eye: Entity,
    frame: u64,
    work: gpu::Work,
    slots: Vec<Slot>,
    lookup: Vec<u32>,
    per_early_ns: u64,

    early_pipelines: HashSet<CachedRenderPipelineId>,
    records: Option<Arc<Vec<Receipt>>>,
    pub(super) issue: Option<Arc<issue::Sample>>,
    costs: Arc<CpuCost>,
    sample: bool,
    calibrate_dispatch: bool,
    fingerprint: u64,
    failures: [[AtomicU32; 4]; 2],
    dispatch_ns: [AtomicU64; 2],
    calls: [AtomicU32; 2],
    limit_ns: u64,
    main_reserve_ns: u64,
}
#[derive(Resource, Default)]
pub(super) struct Plan {
    table: Option<Arc<Table>>,
    early_busy: Arc<AtomicBool>,
    pub(super) prepared: Duration,
    early_applied: bool,
    measured_ns: [u64; 2],
}
impl Plan {
    pub(super) fn seed_limit(&self) -> Duration {
        self.table.as_ref().map_or(Duration::ZERO, |t| {
            Duration::from_nanos(t.limit_ns.saturating_sub(t.main_reserve_ns))
        })
    }
    pub(super) fn current(&self, frame: u64, eye: Entity) -> bool {
        self.table
            .as_ref()
            .is_some_and(|t| t.frame == frame && t.eye == eye)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Early,
    Main,
    Deferred,
}
impl Stage {
    pub(super) fn buffer<'a, T>(self, early: &'a T, main: &'a T) -> &'a T {
        match self {
            Self::Early => early,
            Self::Main | Self::Deferred => main,
        }
    }
    fn index(self) -> usize {
        usize::from(self != Self::Early)
    }
    fn phase(self, masked: bool) -> usize {
        usize::from(masked)
            + match self {
                Self::Early => 2,
                Self::Main => 0,
                Self::Deferred => 4,
            }
    }
}
struct Issued {
    stage: Stage,
    table: Arc<Table>,
    args: Buffer,
    admitted: usize,
    proof: Option<Arc<seed::TerrainProof>>,
}
fn current_slot(id: Option<StaticDrawSlot>, lookup: &[u32]) -> Option<(StaticDrawSlot, usize)> {
    let id = id?;
    let i = *lookup.get(id.index as usize)?;
    (i != u32::MAX).then_some((id, i as usize))
}
fn fits_index_slice(first: u32, count: u32, end: u32) -> bool {
    count > 0 && first.checked_add(count).is_some_and(|last| last <= end)
}
impl StaticIndexedDrawSource for Issued {
    fn bulk_ready(&self, view: Entity) -> bool {
        self.stage == Stage::Deferred
            && self.table.eye == view
            && self
                .proof
                .as_ref()
                .is_some_and(|proof| proof.remaining() == 0)
    }
    fn arguments(&self, d: StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        self.select::<false>(&d)
    }

    fn try_bulk_arguments(&self, d: &StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        if self.stage != Stage::Deferred || self.proof.is_none() {
            return None;
        }
        self.select::<true>(d)
    }
}

impl Issued {
    fn select<const BULK: bool>(&self, d: &StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        let t = &self.table;
        if t.eye != d.view || self.proof.as_ref().is_some_and(|p| p.remaining() != 0) {
            return None;
        }
        let idx = self.stage.index();
        let dispatch_start = t.calibrate_dispatch.then(Instant::now);
        if !BULK
            && t.sample
            && let Some(phase) = phase_index(d.phase)
        {
            t.costs.record_original(phase, d);
        }
        let slot = current_slot(d.slot, &t.lookup);
        if slot.is_none_or(|(_, i)| i >= self.admitted) {
            if !BULK
                && t.sample
                && let Some(start) = dispatch_start
            {
                t.failures[idx][if slot.is_none() { 0 } else { 3 }].fetch_add(1, Relaxed);
                t.costs
                    .expired_dispatch
                    .fetch_add(nanos(start.elapsed()), Relaxed);
            }
            return None;
        }
        let (resident, i) = slot?;
        let result = (|| {
            let s = &t.slots[i];
            if !s.matches(resident, d) {
                return Err(1usize);
            }
            let phase = s
                .checked_phase(self.stage, d, &t.early_pipelines)
                .ok_or(2usize)?;
            if let Some(r) = &t.records {
                r[i].phases.fetch_or(1 << phase, Relaxed);
            }
            Ok((&self.args, i as u64 * 20))
        })();
        if BULK {
            // A declined attempt runs the whole original tuple at this same ordinal.
            if result.is_err() {
                return None;
            }
            if t.sample {
                t.costs
                    .record_original(self.stage.phase(t.slots[i].masked), d);
            }
        }
        if t.sample
            && let Err(failure) = result
        {
            t.failures[idx][failure].fetch_add(1, Relaxed);
        }
        if let Some(start) = dispatch_start {
            let cost = nanos(start.elapsed());
            t.calls[idx].fetch_add(1, Relaxed);
            t.dispatch_ns[idx].fetch_add(cost, Relaxed);
            t.costs.active.fetch_add(cost, Relaxed);
        }
        result.ok()
    }
}

fn deferred_targets(p: &bevy::render::render_resource::RenderPipelineDescriptor) -> bool {
    let Some(f) = &p.fragment else {
        return false;
    };
    p.multisample.count == 1
        && p.depth_stencil
            .as_ref()
            .is_some_and(|d| d.depth_write_enabled == Some(true))
        && p.vertex
            .shader_defs
            .iter()
            .any(|d| matches!(d,bevy::shader::ShaderDefVal::Bool(n,true) if n=="DEFERRED_PREPASS"))
        && f.targets
            .get(2)
            .and_then(Option::as_ref)
            .is_some_and(|t| t.format == DEFERRED_PREPASS_FORMAT)
        && f.targets
            .get(3)
            .and_then(Option::as_ref)
            .is_some_and(|t| t.format == DEFERRED_LIGHTING_PASS_ID_FORMAT)
}
type MainPhases<'w> = (
    Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
);
type DeferredPhases<'w> = (
    Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
);
type EarlyPhases<'w> = (
    Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
    Res<'w, ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Joins current phase, immutable model, mesh and camera authorities once"
)]
pub(super) fn prepare(
    view: ViewQuery<(ViewData, Has<DeferredPrepass>), DirectDepthEye>,
    state: Res<Extracted>,
    settings: Res<Settings>,
    changes: Res<StaticDescriptorChanges>,
    mut plan: ResMut<Plan>,
    mut models: ResMut<StaticMeshInstanceBuffers>,
    materials: Res<RenderMaterialInstances>,
    (main, deferred_phases): (MainPhases, DeferredPhases),
    early: EarlyPhases,
    cache: Res<PipelineCache>,
    pipelines: (
        Res<MeshPipeline>,
        Res<PrepassPipeline>,
        Res<StandardFragment>,
    ),
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    mut kernels: ResMut<Kernels>,
    queue: Res<RenderQueue>,
    mut ctx: RenderContext,
) {
    let start = Instant::now();
    let eye = view.entity();
    let ((v, cam, depth, jitter, res), deferred) = view.into_inner();
    if deferred != settings.mixed_deferred {
        return;
    }
    if Some(v.retained_view_entity) != state.eye {
        return;
    }
    if let Some(old) = plan.table.take()
        && old.calibrate_dispatch
    {
        for i in 0..2 {
            if let Some(avg) = old.dispatch_ns[i]
                .load(Relaxed)
                .checked_div(u64::from(old.calls[i].load(Relaxed)))
            {
                plan.measured_ns[i] = avg.max(1);
            }
        }
    }
    let prior_cost = state.spent + changes.elapsed;
    let estimate = plan.measured_ns.map(|n| if n == 0 { 80 } else { n });
    let reserve = |n: usize| estimate[1].saturating_mul(n as u64) + nanos(settings.budget) / 24;
    plan.early_applied = false;
    plan.prepared = Duration::ZERO;
    let size = res.map_or(v.viewport.zw(), |s| s.0);
    let tex = depth.texture();
    if size.min_element() == 0
        || v.viewport.xy() != UVec2::ZERO
        || size != UVec2::new(tex.width(), tex.height())
        || tex.sample_count() != 1
        || tex.format() != wgpu::TextureFormat::Depth32Float
        || !tex.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || cam.viewport.as_ref().is_some_and(|p| {
            p.depth != (0.0..1.0)
                || p.physical_position != UVec2::ZERO
                || (res.is_none() && p.physical_size != size)
        })
    {
        return;
    }
    let Some(gpu) = &mut kernels.0 else { return };
    let mut matrix = v.clip_from_view;
    let inverse = v.world_from_view.to_matrix().inverse();
    matrix = if let Some(j) = jitter {
        j.jitter_projection(&mut matrix, size.as_vec2());
        matrix * inverse
    } else {
        v.clip_from_world.unwrap_or_else(|| matrix * inverse)
    };
    if !matrix.is_finite() {
        return;
    }
    let observer_available = !state.readback_busy.load(Relaxed) && !plan.early_busy.load(Relaxed);
    let sample = state.sample && observer_available;
    let calibrate_dispatch = state.calibrate_dispatch && observer_available;
    let mut verified = HashMap::new();
    let mut bins = Vec::new();
    macro_rules! bins {
        ($phases:expr) => {{
            let (Some(opaque), Some(masked)) = (
                $phases.0.get(&v.retained_view_entity),
                $phases.1.get(&v.retained_view_entity),
            ) else {
                return;
            };
            masked
                .unbatchable_meshes
                .iter()
                .map(|((k, b), set)| {
                    (
                        true,
                        k.pipeline,
                        k.slabs,
                        k.material_bind_group_index,
                        b.asset_id,
                        &set.entities,
                    )
                })
                .chain(opaque.unbatchable_meshes.iter().map(|((k, b), set)| {
                    (
                        false,
                        k.pipeline,
                        k.slabs,
                        k.material_bind_group_index,
                        b.asset_id,
                        &set.entities,
                    )
                }))
        }};
    }
    let current: Box<dyn Iterator<Item = _> + '_> = if deferred {
        Box::new(bins!(deferred_phases))
    } else {
        Box::new(bins!(main))
    };
    for (mask, pipe, slabs, material_group, asset, entities) in current {
        if start.elapsed() + prior_cost >= settings.budget / 2 {
            break;
        }
        let Ok(id) = asset.try_typed::<Mesh>() else {
            continue;
        };
        if material_group.is_none() || allocator.mesh_slabs(&id) != Some(slabs) {
            continue;
        }
        if !*verified.entry(pipe).or_insert_with(|| {
            compatible(
                &cache,
                pipe,
                if deferred {
                    &pipelines.1.default_prepass_shader
                } else {
                    &pipelines.0.shader
                },
                if deferred {
                    pipelines.2.deferred.as_ref()
                } else {
                    pipelines.2.main.as_ref()
                },
                false,
            ) && (!deferred || deferred_targets(cache.get_render_pipeline_descriptor(pipe)))
        }) {
            continue;
        }
        let Some(mesh) = meshes.get(id) else {
            continue;
        };
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            continue;
        };
        if mesh.primitive_topology() != wgpu::PrimitiveTopology::TriangleList
            || mesh.has_morph_targets()
            || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
        {
            continue;
        }
        let Some(index) = allocator.mesh_index_slice(&id) else {
            continue;
        };
        if !fits_index_slice(index.range.start, count, index.range.end)
            || allocator.mesh_vertex_slice(&id).is_none()
        {
            continue;
        }
        bins.push((
            mask,
            count,
            pipe,
            id,
            index.range.clone(),
            index.buffer.id(),
            entities,
        ));
    }
    bins.sort_unstable_by_key(|(mask, count, _, _, _, _, entities)| {
        std::cmp::Reverse((*mask, u64::from(*count) * entities.len() as u64))
    });
    let capacity = bins.iter().map(|b| b.6.len()).sum::<usize>();
    let mut slots = Vec::with_capacity(capacity);
    let mut bin_bytes = Vec::with_capacity(bins.len() * 8);
    'admit: for (mask, count, pipe, mesh, range, index_buffer, entities) in bins {
        let bin = (bin_bytes.len() / 8) as u32;
        bin_bytes.extend_from_slice([count, range.start].map(u32::to_le_bytes).as_flattened());
        for (n, &entity) in entities.keys().enumerate() {
            if n.is_multiple_of(32)
                && (start.elapsed() + prior_cost >= settings.budget / 2
                    || nanos(start.elapsed() + prior_cost).saturating_add(reserve(slots.len()))
                        >= nanos(settings.budget) * 4 / 5)
            {
                break 'admit;
            }
            let Some(material) = materials.instances.get(&entity) else {
                continue;
            };
            let Some((resident, instances)) =
                models.prepared_descriptor(entity, mesh, material.asset_id)
            else {
                continue;
            };
            slots.push(Slot {
                resident,
                geometry: bin,
                index_end: range.end,
                index_buffer,
                entity,
                mesh,
                command: arguments(range.start, count, &instances),
                main_pipeline: pipe,
                masked: mask,
            });
        }
    }
    let deadline = start + (settings.budget * 2 / 3).saturating_sub(prior_cost);
    let rows = models.descriptor_rows();
    let Some(upload) = gpu.sync_rows(ctx.render_device(), &queue, rows, deadline) else {
        return;
    };
    let before = slots.len();
    slots.retain(|s| gpu.uploaded(rows, s.resident.index));
    let pending = before - slots.len();
    let mut lookup = vec![u32::MAX; rows.count()];
    let mut bytes = Vec::with_capacity(slots.len() * 8);
    let mut records = sample.then(|| Vec::with_capacity(slots.len()));
    let mut identity = DefaultHasher::new();
    let mut weights = [0u64; 2];
    for (i, s) in slots.iter().enumerate() {
        lookup[s.resident.index as usize] = i as u32;
        bytes.extend_from_slice(
            [s.resident.index, s.geometry]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        if let Some(r) = &mut records {
            identity.write_u64(s.resident.generation);
            identity.write_u64(s.entity.id().to_bits());
            weights[usize::from(s.masked)] += u64::from(s.command[0] / 3) * u64::from(s.command[1]);
            r.push(Receipt {
                command: s.command,
                phases: AtomicU8::new(0),
            });
        }
    }
    if sample {
        identity.write(&bytes);
        identity.write(&bin_bytes);
    }
    let fingerprint = identity.finish();
    let Some(work) = gpu.upload(
        &mut ctx,
        &queue,
        matrix,
        size,
        &bytes,
        Some((sample, &bin_bytes)),
    ) else {
        return;
    };
    if sample || (settings.flight_receipts && upload.bytes != 0) {
        info!(
            "prepared static descriptor mesh_frame={} flight_row={} bounds_changed={} sync_bounds_us={} resident_bytes={} dirty_bytes={} dirty_writes={} upload_us={} dirty_pending={} selector_bytes={} bin_bytes={} admitted_weight={weights:?} prepare_to_project_us={}",
            state.frame,
            state.row,
            changes.changed,
            changes.elapsed.as_micros(),
            upload.resident_bytes,
            upload.bytes,
            upload.calls,
            upload.cpu.as_micros(),
            pending,
            bytes.len(),
            bin_bytes.len(),
            (prior_cost + start.elapsed()).as_micros()
        );
    }
    // Early eligibility is optional. Incomplete/unsupported early phases never
    // remove an already admitted full-depth slot.
    let mut early_pipelines = HashSet::new();
    if !deferred
        && let (Some(o), Some(m)) = (
            early.0.get(&v.retained_view_entity),
            early.1.get(&v.retained_view_entity),
        )
    {
        for pipe in o
            .unbatchable_meshes
            .keys()
            .map(|(k, _)| k.pipeline)
            .chain(m.unbatchable_meshes.keys().map(|(k, _)| k.pipeline))
        {
            if start.elapsed() + prior_cost >= settings.budget * 3 / 4 {
                break;
            }
            if !early_pipelines.contains(&pipe)
                && compatible(
                    &cache,
                    pipe,
                    &pipelines.1.default_prepass_shader,
                    pipelines.2.prepass.as_ref(),
                    true,
                )
            {
                early_pipelines.insert(pipe);
            }
        }
    }
    let costs = Arc::new(CpuCost::default());
    let main_reserve_ns = reserve(slots.len());
    plan.table = Some(Arc::new(Table {
        eye,
        frame: state.frame,
        work,
        slots,
        lookup,
        per_early_ns: estimate[0],
        early_pipelines,
        records: records.map(Arc::new),
        issue: state.issue.clone(),
        costs: costs.clone(),
        sample,
        calibrate_dispatch,
        fingerprint,
        failures: default(),
        dispatch_ns: default(),
        calls: default(),
        limit_ns: nanos(settings.budget),
        main_reserve_ns,
    }));
    plan.prepared = prior_cost + start.elapsed();
    costs.preparation.store(nanos(plan.prepared), Relaxed);
    costs.active.store(nanos(plan.prepared), Relaxed);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Early stage binds only the freshly published private terrain seed"
)]
pub(super) fn early(
    view: ViewQuery<Has<DeferredPrepass>, DirectDepthEye>,
    state: Res<Extracted>,
    mut plan: ResMut<Plan>,
    seed: Res<seed::Seed>,
    kernels: Res<Kernels>,
    mut draws: ResMut<StaticIndexedDraws>,
    queue: Res<RenderQueue>,
    mut ctx: RenderContext,
) {
    let start = Instant::now();
    let eye = view.entity();
    if !plan.current(state.frame, eye) {
        return;
    }
    let Some(t) = plan.table.clone() else {
        return;
    };
    let Some(gpu) = &kernels.0 else {
        return;
    };
    t.costs.active.fetch_add(seed.cpu_ns(), Relaxed);
    let Some(seed) = seed.current(state.frame, eye) else {
        return;
    };
    let deferred = view.into_inner();
    if (deferred && seed.proof.is_none()) || (!deferred && t.early_pipelines.is_empty()) {
        return;
    }
    let stage = if deferred {
        Stage::Deferred
    } else {
        Stage::Early
    };
    let proof = seed.proof.clone();
    let (args, times) = gpu.classify(&mut ctx, &seed.depth, t.work, Some(stage), t.sample);
    if let Some(records) = &t.records {
        if stage == Stage::Deferred
            && let Some(issue) = &t.issue
        {
            issue.link(args.id(), records.clone());
        }
        plan.early_busy.store(true, Relaxed);
        readback(
            &mut ctx,
            &args,
            times.as_ref().map(|b| (b, queue.get_timestamp_period())),
            records.clone(),
            plan.early_busy.clone(),
            state.frame,
            state.row,
            t.costs.clone(),
            Some(seed),
            Some((stage, t.clone(), true)),
        );
    }
    draws.source = Box::new(Issued {
        stage,
        proof,
        admitted: if deferred {
            t.slots.len()
        } else {
            usize::try_from(
                t.limit_ns
                    .saturating_sub(t.main_reserve_ns)
                    .saturating_sub(t.costs.active.load(Relaxed))
                    .saturating_sub(nanos(start.elapsed()))
                    / t.per_early_ns,
            )
            .unwrap_or(usize::MAX)
        },
        table: t.clone(),
        args,
    });
    plan.early_applied = true;
    t.costs.active.fetch_add(nanos(start.elapsed()), Relaxed);
}

pub(super) fn main_depth(
    view: ViewQuery<(&ExtractedView, &ViewDepthStencilTexture), DirectEye>,
    state: Res<Extracted>,
    plan: Res<Plan>,
    kernels: Res<Kernels>,
    mut draws: ResMut<StaticIndexedDraws>,
    queue: Res<RenderQueue>,
    mut ctx: RenderContext,
) {
    let start = Instant::now();
    let eye = view.entity();
    if !plan.current(state.frame, eye) {
        return;
    }
    draws.source = Box::new(Empty);
    let (_, depth) = view.into_inner();
    if !depth.attachment.has_current_depth() {
        return;
    }
    let Some(full) = depth.attachment.depth_stencil_views().depth_only_view() else {
        return;
    };
    let Some(t) = plan.table.clone() else {
        return;
    };
    let Some(gpu) = &kernels.0 else {
        return;
    };
    let (args, times) = gpu.classify(&mut ctx, full, t.work, Some(Stage::Main), t.sample);
    if let Some(records) = &t.records {
        state.readback_busy.store(true, Relaxed);
        readback(
            &mut ctx,
            &args,
            times.as_ref().map(|b| (b, queue.get_timestamp_period())),
            records.clone(),
            state.readback_busy.clone(),
            state.frame,
            state.row,
            t.costs.clone(),
            None,
            Some((Stage::Main, t.clone(), plan.early_applied)),
        );
    }
    draws.source = Box::new(Issued {
        stage: Stage::Main,
        proof: None,
        admitted: t.slots.len(),
        table: t.clone(),
        args,
    });
    t.costs.active.fetch_add(nanos(start.elapsed()), Relaxed);
}

pub(super) type ReadStage = (Stage, Arc<Table>, bool);
pub(super) fn receipt(
    stage: &ReadStage,
    frame: u64,
    row: u64,
    copy_bytes: u64,
    copy_cpu: Duration,
    project_gpu_us: Option<f64>,
) {
    let (s, t, early) = stage;
    let i = s.index();
    let failures = t.failures[i].each_ref().map(|f| f.load(Relaxed));
    info!(
        "two-stage static arguments mesh_frame={frame} flight_row={row} stage={s:?} table_hash={:016x} early_available={early} project_gpu_us={project_gpu_us:?} guard_unstamped_range_pipeline_budget={failures:?} dispatch_cpu_us={} readback_copy_bytes={copy_bytes} readback_encode_us={} main_reserved_us={}",
        t.fingerprint,
        t.dispatch_ns[i].load(Relaxed) / 1000,
        copy_cpu.as_micros(),
        t.main_reserve_ns / 1000
    );
}
pub(super) fn early_read(stage: Option<&ReadStage>) -> bool {
    stage.is_some_and(|s| s.0 == Stage::Early)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resident_generation_and_current_index_allocation_must_match_the_real_draw() {
        use bevy::render::render_resource::BufferId;
        let entity = World::new().spawn_empty().id();
        let resident = StaticDrawSlot {
            generation: 9,
            index: 7,
        };
        let mut draw = StaticIndexedDraw {
            slot: Some(resident),
            view: entity,
            phase: TypeId::of::<AlphaMask3d>(),
            pipeline: CachedRenderPipelineId::new(3),
            entity: entity.into(),
            mesh: AssetId::default(),
            index_buffer: BufferId::new(),
            first_index: 40,
            index_end: 80,
            index_count: 39,
            instances: 7..12,
        };
        let s = Slot {
            resident,
            entity: draw.entity,
            mesh: draw.mesh,
            command: arguments(40, 39, &draw.instances),
            index_end: draw.index_end,
            index_buffer: draw.index_buffer,
            geometry: 0,
            main_pipeline: draw.pipeline,
            masked: true,
        };
        assert!(s.matches(resident, &draw));
        let early = HashSet::default();
        assert_eq!(s.checked_phase(Stage::Deferred, &draw, &early), None);
        draw.phase = TypeId::of::<AlphaMask3dDeferred>();
        assert_eq!(s.checked_phase(Stage::Deferred, &draw, &early), Some(5));
        draw.phase = TypeId::of::<Opaque3dDeferred>();
        assert_eq!(s.checked_phase(Stage::Deferred, &draw, &early), None);
        draw.phase = TypeId::of::<AlphaMask3dDeferred>();
        draw.pipeline = CachedRenderPipelineId::new(4);
        assert_eq!(s.checked_phase(Stage::Deferred, &draw, &early), None);
        assert!(!s.matches(
            StaticDrawSlot {
                generation: 10,
                ..resident
            },
            &draw
        ));
        draw.index_end -= 1;
        assert!(!s.matches(resident, &draw));
        draw.index_end += 1;
        draw.first_index += 1;
        assert!(!s.matches(resident, &draw));
        draw.first_index -= 1;
        draw.index_buffer = BufferId::new();
        assert!(!s.matches(resident, &draw));
    }
    #[test]
    fn rotated_or_missing_slots_fail_open() {
        let s = StaticDrawSlot {
            generation: 31,
            index: 1,
        };
        assert_eq!(current_slot(Some(s), &[u32::MAX, 5]), Some((s, 5)));
        assert_eq!(current_slot(Some(s), &[5]), None);
        assert_eq!(current_slot(Some(s), &[5, u32::MAX]), None);
        assert_eq!(current_slot(None, &[]), None);
        assert!(fits_index_slice(12, 21, 33));
        assert!(!fits_index_slice(12, 22, 33));
        assert!(!fits_index_slice(u32::MAX, 1, u32::MAX));
    }
    #[test]
    fn argument_owners_are_disjoint_for_both_alpha_modes() {
        for masked in [false, true] {
            assert_ne!(Stage::Early.phase(masked), Stage::Main.phase(masked));
            let phase = if masked {
                TypeId::of::<AlphaMask3dDeferred>()
            } else {
                TypeId::of::<Opaque3dDeferred>()
            };
            assert_eq!(Some(Stage::Deferred.phase(masked)), phase_index(phase));
            assert_ne!(Stage::Deferred.phase(masked), Stage::Early.phase(masked));
        }
    }

    #[test]
    fn later_full_depth_write_cannot_overwrite_pending_early_arguments() {
        use std::cell::Cell;
        for seed in [None, Some(0), Some(7)] {
            for full in [0, 7] {
                let early = Cell::new(7);
                let main = Cell::new(7);
                if let Some(count) = seed {
                    Stage::Early.buffer(&early, &main).set(count);
                }
                Stage::Main.buffer(&early, &main).set(full);
                assert_eq!(early.get(), seed.unwrap_or(7));
                assert_eq!(main.get(), full);
            }
        }
    }
}
