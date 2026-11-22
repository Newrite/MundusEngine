//! Admit once before early depth. Both physical draws address that immutable
//! table through the slot attached to their already-resolved resident model.
use super::*;
use bevy::pbr::{StaticDrawSlot, StaticMeshInstanceBuffers};
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::AtomicU32;

struct Slot {
    entity: MainEntity,
    mesh: AssetId<Mesh>,
    command: [u32; 5],
    main_pipeline: CachedRenderPipelineId,
    masked: bool,
}
pub(super) struct Table {
    eye: Entity,
    frame: u64,
    work: gpu::Work,
    slots: Vec<Slot>,
    early_pipelines: HashSet<CachedRenderPipelineId>,
    records: Option<Arc<Vec<Receipt>>>,
    costs: Arc<CpuCost>,
    sample: bool,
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
}
impl Stage {
    pub(super) fn buffer<'a, T>(self, early: &'a T, main: &'a T) -> &'a T {
        match self {
            Self::Early => early,
            Self::Main => main,
        }
    }
    fn index(self) -> usize {
        usize::from(self == Self::Main)
    }
    fn phase(self, masked: bool) -> usize {
        usize::from(masked) + if self == Self::Early { 2 } else { 0 }
    }
}
struct Issued {
    stage: Stage,
    table: Arc<Table>,
    args: Buffer,
    ceiling: u64,
}
fn current_slot(slot: Option<StaticDrawSlot>, frame: u64, len: usize) -> Option<usize> {
    slot.filter(|s| s.frame == frame && (s.index as usize) < len)
        .map(|s| s.index as usize)
}
impl StaticIndexedDrawSource for Issued {
    fn arguments(&self, d: StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        let t = &self.table;
        if t.eye != d.view {
            return None;
        }
        let idx = self.stage.index();
        let receipt_start = t.sample.then(Instant::now);
        if t.sample
            && let Some(phase) = phase_index(d.phase)
        {
            t.costs.record_original(phase, &d);
        }
        let slot = current_slot(d.slot, t.frame, t.slots.len());
        if slot.is_none() || t.costs.active.load(Relaxed) >= self.ceiling {
            if let Some(start) = receipt_start {
                t.failures[idx][if slot.is_none() { 0 } else { 3 }].fetch_add(1, Relaxed);
                t.costs
                    .expired_dispatch
                    .fetch_add(nanos(start.elapsed()), Relaxed);
            }
            return None;
        }
        let i = slot?;
        let start = receipt_start.unwrap_or_else(Instant::now);
        let result = (|| {
            let s = &t.slots[i];
            if s.entity != d.entity
                || s.mesh != d.mesh
                || s.command != arguments(d.first_index, d.index_count, &d.instances)
            {
                return Err(1usize);
            }
            let phase = self.stage.phase(s.masked);
            if phase_index(d.phase) != Some(phase)
                || match self.stage {
                    Stage::Main => s.main_pipeline != d.pipeline,
                    Stage::Early => !t.early_pipelines.contains(&d.pipeline),
                }
            {
                return Err(2);
            }
            if let Some(r) = &t.records {
                r[i].phases.fetch_or(1 << phase, Relaxed);
            }
            Ok((&self.args, i as u64 * 20))
        })();
        if t.sample
            && let Err(failure) = result
        {
            t.failures[idx][failure].fetch_add(1, Relaxed);
        }
        let cost = nanos(start.elapsed());
        t.calls[idx].fetch_add(1, Relaxed);
        t.dispatch_ns[idx].fetch_add(cost, Relaxed);
        t.costs.active.fetch_add(cost, Relaxed);
        result.ok()
    }
}

type MainPhases<'w> = (
    Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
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
    view: ViewQuery<ViewData, DirectEye>,
    state: Res<Extracted>,
    settings: Res<Settings>,
    mut plan: ResMut<Plan>,
    mut models: ResMut<StaticMeshInstanceBuffers>,
    main: MainPhases,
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
    let (v, cam, depth, jitter, res) = view.into_inner();
    if Some(v.retained_view_entity) != state.eye {
        return;
    }
    let prior = plan.table.take();
    // Only CPU cost is carried across frames. A cold table reserves the same
    // order of magnitude as the frozen main-only lookup; subsequent frames
    // reserve measured main dispatch time plus encoder/readback headroom.
    let per_main_ns = prior
        .as_ref()
        .and_then(|t| {
            t.dispatch_ns[1]
                .load(Relaxed)
                .checked_div(u64::from(t.calls[1].load(Relaxed)))
        })
        .unwrap_or(80);
    let reserve =
        |slots: usize| per_main_ns.saturating_mul(slots as u64) * 5 / 4 + nanos(settings.0) / 20;
    drop(prior);
    plan.early_applied = false;
    plan.prepared = Duration::ZERO;
    let size = res.map_or(v.viewport.zw(), |s| s.0);
    let tex = depth.texture();
    if state.groups.is_empty()
        || size.min_element() == 0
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
    let (Some(opaque), Some(masked)) = (
        main.0.get(&v.retained_view_entity),
        main.1.get(&v.retained_view_entity),
    ) else {
        return;
    };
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
    let mut main_pipelines = HashMap::new();
    let mut ranges = HashMap::new();
    let mut slots = Vec::with_capacity(state.groups.len());
    let mut bytes = Vec::with_capacity(state.groups.len() * 48);
    let sample =
        state.sample && !state.readback_busy.load(Relaxed) && !plan.early_busy.load(Relaxed);
    let mut records = sample.then(|| Vec::with_capacity(state.groups.len()));
    let mut identity = DefaultHasher::new();
    for (n, g) in state.groups.iter().enumerate() {
        if n.is_multiple_of(16)
            && (state.spent + start.elapsed() >= settings.0 * 2 / 3
                || nanos(state.spent + start.elapsed()).saturating_add(reserve(slots.len()))
                    >= nanos(settings.0))
        {
            break;
        }
        let key = opaque
            .direct_mesh_key(g.entity)
            .filter(|k| k.bin_key.asset_id == g.mesh.untyped())
            .map(|k| (false, k.batch_set_key.pipeline))
            .or_else(|| {
                masked
                    .direct_mesh_key(g.entity)
                    .filter(|k| k.bin_key.asset_id == g.mesh.untyped())
                    .map(|k| (true, k.batch_set_key.pipeline))
            });
        let Some((is_mask, pipe)) = key else {
            continue;
        };
        if !*main_pipelines.entry(pipe).or_insert_with(|| {
            compatible(
                &cache,
                pipe,
                &pipelines.0.shader,
                pipelines.2.main.as_ref(),
                false,
            )
        }) {
            continue;
        }
        let Some((first, count)) = *ranges.entry(g.mesh).or_insert_with(|| {
            let mesh = meshes.get(g.mesh)?;
            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
                return None;
            };
            if mesh.primitive_topology() != wgpu::PrimitiveTopology::TriangleList
                || mesh.has_morph_targets()
                || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            {
                return None;
            }
            Some((allocator.mesh_index_slice(&g.mesh)?.range.start, count))
        }) else {
            continue;
        };
        let index = slots.len() as u32;
        if !models.assign_draw_slot(
            g.entity,
            g.mesh,
            g.material,
            &g.instances,
            StaticDrawSlot {
                frame: state.frame,
                index,
            },
        ) {
            continue;
        }
        let command = arguments(first, count, &g.instances);
        let row = [
            g.bounds[0].x.to_bits(),
            g.bounds[0].y.to_bits(),
            g.bounds[0].z.to_bits(),
            0,
            g.bounds[1].x.to_bits(),
            g.bounds[1].y.to_bits(),
            g.bounds[1].z.to_bits(),
            0,
            count,
            first,
            command[1],
            command[4],
        ];
        bytes.extend_from_slice(row.map(u32::to_le_bytes).as_flattened());
        slots.push(Slot {
            entity: g.entity,
            mesh: g.mesh,
            command,
            main_pipeline: pipe,
            masked: is_mask,
        });
        if let Some(records) = &mut records {
            identity.write_u64(g.entity.id().to_bits());
            records.push(Receipt {
                command,
                phases: AtomicU8::new(0),
            });
        }
    }
    if sample {
        identity.write(&bytes);
    }
    let fingerprint = identity.finish();
    let Some(work) = gpu.upload(&mut ctx, &queue, matrix, size, &bytes, Some(sample)) else {
        return;
    };
    // Early eligibility is optional. Incomplete/unsupported early phases never
    // remove an already admitted full-depth slot.
    let mut early_pipelines = HashSet::new();
    if let (Some(o), Some(m)) = (
        early.0.get(&v.retained_view_entity),
        early.1.get(&v.retained_view_entity),
    ) {
        for pipe in o
            .unbatchable_meshes
            .keys()
            .map(|(k, _)| k.pipeline)
            .chain(m.unbatchable_meshes.keys().map(|(k, _)| k.pipeline))
        {
            if start.elapsed() + state.spent >= settings.0 * 3 / 4 {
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
        early_pipelines,
        records: records.map(Arc::new),
        costs: costs.clone(),
        sample,
        fingerprint,
        failures: default(),
        dispatch_ns: default(),
        calls: default(),
        limit_ns: nanos(settings.0),
        main_reserve_ns,
    }));
    plan.prepared = state.spent + start.elapsed();
    costs.preparation.store(nanos(plan.prepared), Relaxed);
    costs.active.store(nanos(plan.prepared), Relaxed);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Early stage binds only the freshly published private terrain seed"
)]
pub(super) fn early(
    view: ViewQuery<&ExtractedView, DirectEye>,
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
    if t.early_pipelines.is_empty() {
        return;
    }
    let (args, times) = gpu.classify(&mut ctx, &seed.depth, t.work, Some(Stage::Early), t.sample);
    if let Some(records) = &t.records {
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
            Some((Stage::Early, t.clone(), true)),
        );
    }
    draws.source = Box::new(Issued {
        stage: Stage::Early,
        ceiling: t.limit_ns.saturating_sub(t.main_reserve_ns),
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
        ceiling: t.limit_ns,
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
    fn rotated_or_missing_slots_fail_open() {
        let s = Some(StaticDrawSlot {
            frame: 31,
            index: 12,
        });
        assert_eq!(current_slot(s, 31, 13), Some(12));
        assert_eq!(current_slot(s, 32, 13), None);
        assert_eq!(current_slot(s, 31, 12), None);
        assert_eq!(current_slot(None, 31, 13), None);
    }
    #[test]
    fn argument_owners_are_disjoint_for_both_alpha_modes() {
        for masked in [false, true] {
            assert_ne!(Stage::Early.phase(masked), Stage::Main.phase(masked));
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
