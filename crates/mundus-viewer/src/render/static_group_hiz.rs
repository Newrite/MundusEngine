//! Opt-in current-depth rejection for rigid static groups in the forward main pass.
//! All ordinary model and material commands execute before the final indexed draw.
mod gpu;
pub(in crate::render) mod seed;
use super::Surface;
use crate::{geometry::MeshStream, route::TerrainFlightRoute, spawn_capture::SpawnCapture};
use bevy::{
    camera::{MainPassResolutionOverride, primitives::Aabb, visibility::VisibleEntities},
    core_pipeline::{
        core_3d::{AlphaMask3d, Opaque3d},
        prepass::{
            AlphaMask3dPrepass, DeferredPrepass, DepthPrepass, Opaque3dPrepass, node::early_prepass,
        },
        schedule::{Core3d, Core3dSystems},
    },
    mesh::{morph::MorphWeights, skinning::SkinnedMesh},
    pbr::{
        DrawDepthOnlyPrepass, DrawMaterial, DrawMaterialMesh, DrawPrepass,
        DrawStaticIndexedMaterial, MeshPipeline, PrepassPipeline, RenderMaterialInstances,
        StaticIndexedDraw, StaticIndexedDrawSource, StaticIndexedDraws, StaticMeshInstances,
        early_gpu_preprocess,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp, RenderStartup,
        camera::{ExtractedCamera, TemporalJitter},
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_phase::{DrawFunctions, RenderCommandState, ViewBinnedRenderPhases},
        render_resource::{Buffer, CachedRenderPipelineId, PipelineCache},
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::{MainEntity, MainEntityHashMap},
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity, ViewDepthStencilTexture},
    },
    shader::{Shader, ShaderRef},
};
use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

#[derive(Resource, Clone, Copy)]
pub(super) struct Settings(Duration);
struct Candidate {
    entity: MainEntity,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    instances: Range<u32>,
    bounds: [Vec3; 2],
}
#[derive(Resource, Default)]
struct Extracted {
    eye: Option<RetainedViewEntity>,
    groups: Vec<Candidate>,
    cursor: usize,
    spent: Duration,
    frame: u64,
    row: u64,
    sample: bool,
    readback_busy: Arc<AtomicBool>,
}
struct Empty;
impl StaticIndexedDrawSource for Empty {
    fn arguments(&self, _: StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        None
    }
}
struct Entry {
    mesh: AssetId<Mesh>,
    slot: u32,
    expected: [u32; 5],
}
struct Receipt {
    command: [u32; 5],
    phases: AtomicU8,
}
#[derive(Default)]
struct CpuCost {
    active: AtomicU64,
    preparation: AtomicU64,
    expired_dispatch: AtomicU64,
}
struct Armed {
    eye: Entity,
    entries: MainEntityHashMap<Entry>,
    pipelines: HashSet<CachedRenderPipelineId>,
    args: Buffer,
    records: Option<Arc<Vec<Receipt>>>,
    spent: Arc<CpuCost>,
    limit: u64,
    early_limit: u64,
}
impl StaticIndexedDrawSource for Armed {
    fn arguments(&self, draw: StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        if self.eye != draw.view {
            return None;
        }
        // Stop looking up draws when the active allowance expires. On receipt
        // frames, measure the cost of the remaining constant-time fallback.
        let sample = self.records.as_ref().map(|_| Instant::now());
        let phase = phase_index(draw.phase)?;
        let limit = if phase >= 2 {
            self.early_limit
        } else {
            self.limit
        };
        if self.spent.active.load(Relaxed) >= limit {
            if let Some(start) = sample {
                self.spent
                    .expired_dispatch
                    .fetch_add(nanos(start.elapsed()), Relaxed);
            }
            return None;
        }
        let start = sample.unwrap_or_else(Instant::now);
        let entry = self.entries.get(&draw.entity).filter(|entry| {
            entry.mesh == draw.mesh
                && entry.expected == arguments(draw.first_index, draw.index_count, &draw.instances)
                && self.pipelines.contains(&draw.pipeline)
        });
        if let (Some(entry), Some(records)) = (entry, &self.records) {
            records[entry.slot as usize]
                .phases
                .fetch_or(1 << phase, Relaxed);
        }
        self.spent.active.fetch_add(nanos(start.elapsed()), Relaxed);
        entry.map(|e| (&self.args, u64::from(e.slot) * 20))
    }
}
fn phase_index(id: TypeId) -> Option<usize> {
    [
        TypeId::of::<Opaque3d>(),
        TypeId::of::<AlphaMask3d>(),
        TypeId::of::<Opaque3dPrepass>(),
        TypeId::of::<AlphaMask3dPrepass>(),
    ]
    .iter()
    .position(|p| *p == id)
}
fn nanos(d: Duration) -> u64 {
    d.as_nanos().try_into().unwrap_or(u64::MAX)
}
fn arguments(first: u32, count: u32, instances: &Range<u32>) -> [u32; 5] {
    [
        count,
        instances.end - instances.start,
        first,
        0,
        instances.start,
    ]
}
#[derive(Resource)]
struct Kernels(Option<gpu::Device>);
#[derive(Resource)]
struct StandardFragment {
    main: Option<Handle<Shader>>,
    prepass: Option<Handle<Shader>>,
}
pub(crate) fn install(app: &mut App, budget: Duration, terrain_seed: bool) {
    app.insert_resource(Settings(budget));
    let resolve = |shader| match shader {
        ShaderRef::Default => None,
        ShaderRef::Handle(handle) => Some(handle),
        ShaderRef::Path(path) => Some(app.world().resource::<AssetServer>().load(path)),
    };
    let fragment = StandardFragment {
        main: resolve(StandardMaterial::fragment_shader()),
        prepass: resolve(StandardMaterial::prepass_fragment_shader()),
    };
    let terrain_vertex = terrain_seed
        .then(|| {
            resolve(
                <bevy_wilderness::streamed::SurfaceMaterial as Material>::prepass_vertex_shader(),
            )
        })
        .flatten();
    let world = app.sub_app_mut(RenderApp).world_mut();
    macro_rules! install_phase {
        ($phase:ty,$original:ty,$new:ty) => {{
            let command = RenderCommandState::<$phase, $new>::new(world);
            let mut registry = world.resource::<DrawFunctions<$phase>>().write();
            let id = registry.id::<$original>();
            registry.draw_functions[id.0 as usize] = Box::new(command);
        }};
    }
    install_phase!(Opaque3d, DrawMaterial, DrawStaticIndexedMaterial);
    install_phase!(AlphaMask3d, DrawMaterial, DrawStaticIndexedMaterial);
    if terrain_seed {
        install_phase!(Opaque3dPrepass, DrawPrepass, DrawPrepass<DrawMaterialMesh>);
        install_phase!(
            Opaque3dPrepass,
            DrawDepthOnlyPrepass,
            DrawDepthOnlyPrepass<DrawMaterialMesh>
        );
        install_phase!(
            AlphaMask3dPrepass,
            DrawPrepass,
            DrawPrepass<DrawMaterialMesh>
        );
    }
    let render = app.sub_app_mut(RenderApp);
    if terrain_seed {
        seed::install(render, terrain_vertex);
        render.add_systems(
            Core3d,
            (seed::raster, encode)
                .chain()
                .in_set(Core3dSystems::Prepass)
                .after(early_gpu_preprocess)
                .before(early_prepass),
        );
    } else {
        render.add_systems(
            Core3d,
            encode
                .after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
    }
    render
        .insert_resource(fragment)
        .insert_resource(Settings(budget))
        .insert_resource(StaticIndexedDraws::new(Box::new(Empty)))
        .init_resource::<Extracted>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(RenderStartup, |mut c: Commands, dev: Res<RenderDevice>| {
            let limits = dev.limits();
            let ok = dev
                .features()
                .contains(wgpu::Features::INDIRECT_FIRST_INSTANCE)
                && limits.max_compute_invocations_per_workgroup >= 64
                && limits.max_compute_workgroup_size_x >= 64
                && limits.max_compute_workgroup_size_y >= 8
                && limits.max_compute_workgroup_storage_size >= 256
                && limits.max_storage_buffers_per_shader_stage >= 3;
            c.insert_resource(Kernels(ok.then(|| gpu::Device::new(&dev))));
        });
}
type Rigid = (
    With<MeshMaterial3d<StandardMaterial>>,
    Without<MorphWeights>,
    Without<SkinnedMesh>,
);
type RigidData = (
    &'static Mesh3d,
    &'static MeshMaterial3d<StandardMaterial>,
    &'static StaticMeshInstances,
    &'static Aabb,
    &'static GlobalTransform,
);
#[expect(
    clippy::too_many_arguments,
    reason = "Extraction validates independent camera, route and rigid-group owners"
)]
fn extract(
    mut state: ResMut<Extracted>,
    mut draws: ResMut<StaticIndexedDraws>,
    settings: Res<Settings>,
    surface: Extract<Option<Res<Surface>>>,
    terrain_seed: Option<Res<seed::Seed>>,
    views: Extract<Query<&VisibleEntities>>,
    groups: Extract<Query<RigidData, Rigid>>,
    stream: Extract<Res<MeshStream>>,
    route: Extract<Option<Res<TerrainFlightRoute>>>,
    capture: Extract<Option<Res<SpawnCapture>>>,
) {
    let start = Instant::now();
    draws.source = Box::new(Empty);
    state.groups.clear();
    state.eye = surface
        .as_ref()
        .filter(|s| terrain_seed.is_none() || !s.active)
        .map(|s| RetainedViewEntity::new(s.main_camera.into(), None, 0));
    state.frame = stream.frame();
    state.row = route.as_ref().map_or(0, |r| r.recorded_rows());
    state.sample = capture.as_ref().and_then(|c| c.requested_frame()) == Some(state.frame)
        || route.as_ref().is_some_and(|r| {
            state.row != 0
                && (r.first_return_row() == Some(state.row) || state.row.is_multiple_of(8))
        });
    if let Some(visible) = state
        .eye
        .and_then(|eye| views.get(eye.main_entity.id()).ok())
    {
        let ids = visible.get(TypeId::of::<Mesh3d>());
        if !ids.is_empty() {
            let first = state.cursor % ids.len();
            for (n, &id) in ids[first..].iter().chain(&ids[..first]).enumerate() {
                if n.is_multiple_of(32) && start.elapsed() >= settings.0 / 3 {
                    state.cursor = (first + n) % ids.len();
                    break;
                }
                let Ok((mesh, material, poses, bounds, t)) = groups.get(id) else {
                    continue;
                };
                if *t != GlobalTransform::IDENTITY
                    || !bounds.center.is_finite()
                    || !bounds.half_extents.is_finite()
                    || bounds.half_extents.min_element() < 0.
                {
                    continue;
                }
                state.groups.push(Candidate {
                    entity: id.into(),
                    mesh: mesh.id(),
                    material: material.id(),
                    instances: poses.instance_range(),
                    bounds: [bounds.min().into(), bounds.max().into()],
                });
            }
        }
    }
    state.spent = start.elapsed();
}
type ViewData = (
    &'static ExtractedView,
    &'static ExtractedCamera,
    &'static ViewDepthStencilTexture,
    Option<&'static TemporalJitter>,
    Option<&'static MainPassResolutionOverride>,
);
type DirectEye = (
    With<DepthPrepass>,
    With<NoIndirectDrawing>,
    Without<DeferredPrepass>,
);
type EarlyPhases<'w> = (
    Option<Res<'w, seed::Seed>>,
    Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
    Res<'w, ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
    Res<'w, PrepassPipeline>,
);
fn compatible(
    cache: &PipelineCache,
    id: CachedRenderPipelineId,
    vertex: &Handle<Shader>,
    fragment: Option<&Handle<Shader>>,
    allow_depth_only: bool,
) -> bool {
    if cache.get_render_pipeline(id).is_none() {
        return false;
    }
    let p = cache.get_render_pipeline_descriptor(id);
    // An old specialization can survive a material transition in the phase.
    // Only stock rigid vertex/fragment programs have the required depth bounds.
    if p.vertex.shader != *vertex
        || p.vertex.entry_point.is_some()
        || p.primitive.unclipped_depth
        || p.vertex.shader_defs.iter().any(|d| matches!(d,bevy::shader::ShaderDefVal::Bool(n,true) if n=="UNCLIPPED_DEPTH_ORTHO_EMULATION"))
        || match &p.fragment {
            Some(f) => f.shader != *fragment.unwrap_or(vertex) || f.entry_point.is_some(),
            None => !allow_depth_only,
        }
    {
        return false;
    }
    let Some(d) = &p.depth_stencil else {
        return false;
    };
    matches!(
        d.depth_compare,
        Some(
            wgpu::CompareFunction::Greater
                | wgpu::CompareFunction::GreaterEqual
                | wgpu::CompareFunction::Equal
        )
    ) && d.bias.constant == 0
        && d.bias.slope_scale == 0.
        && d.bias.clamp == 0.
        && !d.stencil.is_enabled()
}
#[expect(
    clippy::too_many_arguments,
    reason = "The current camera pass owns its render resources and verified inputs"
)]
fn encode(
    view: ViewQuery<ViewData, DirectEye>,
    state: Res<Extracted>,
    settings: Res<Settings>,
    mut draws: ResMut<StaticIndexedDraws>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    masked: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    cache: Res<PipelineCache>,
    mesh_pipeline: Res<MeshPipeline>,
    standard: Res<StandardFragment>,
    early: EarlyPhases,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<RenderMaterialInstances>,
    allocator: Res<MeshAllocator>,
    mut kernels: ResMut<Kernels>,
    queue: Res<RenderQueue>,
    mut ctx: RenderContext,
) {
    let start = Instant::now();
    let eye = view.entity();
    let (v, camera, depth, jitter, res) = view.into_inner();
    if Some(v.retained_view_entity) != state.eye
        || camera
            .viewport
            .as_ref()
            .is_some_and(|vp| vp.depth != (0.0..1.0))
        || state.groups.is_empty()
    {
        return;
    }
    let size = res.map_or(v.viewport.zw(), |s| s.0);
    let tex = depth.texture();
    if v.viewport.xy() != UVec2::ZERO
        || size != UVec2::new(tex.width(), tex.height())
        || tex.sample_count() != 1
        || tex.format() != wgpu::TextureFormat::Depth32Float
        || !tex.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return;
    }
    let (seed, early_opaque, early_masked, prepass) = early;
    let seed = match seed {
        Some(seed) => {
            let Some(published) = seed.current(state.frame, eye) else {
                return;
            };
            Some(published)
        }
        None if depth.attachment.has_current_depth() => None,
        None => return,
    };
    let texture = match &seed {
        Some(s) => &s.depth,
        None => {
            let Some(texture) = depth.attachment.depth_stencil_views().depth_only_view() else {
                return;
            };
            texture
        }
    };
    let already_spent = state.spent + seed.as_ref().map_or(Duration::ZERO, |s| s.cost);
    let Some(gpu) = &mut kernels.0 else { return };
    let (Some(o), Some(m)) = (
        opaque.get(&v.retained_view_entity),
        masked.get(&v.retained_view_entity),
    ) else {
        return;
    };
    let mut pipelines = HashSet::new();
    for id in o
        .unbatchable_meshes
        .keys()
        .map(|(k, _)| k.pipeline)
        .chain(m.unbatchable_meshes.keys().map(|(k, _)| k.pipeline))
    {
        if start.elapsed() + already_spent >= settings.0 * 2 / 3 {
            return;
        }
        if !pipelines.contains(&id)
            && compatible(
                &cache,
                id,
                &mesh_pipeline.shader,
                standard.main.as_ref(),
                false,
            )
        {
            pipelines.insert(id);
        }
    }
    if seed.is_some() {
        let (Some(o), Some(m)) = (
            early_opaque.get(&v.retained_view_entity),
            early_masked.get(&v.retained_view_entity),
        ) else {
            return;
        };
        for id in o
            .unbatchable_meshes
            .keys()
            .map(|(key, _)| key.pipeline)
            .chain(m.unbatchable_meshes.keys().map(|(key, _)| key.pipeline))
        {
            if start.elapsed() + already_spent >= settings.0 * 2 / 3 {
                return;
            }
            if !pipelines.contains(&id)
                && compatible(
                    &cache,
                    id,
                    &prepass.default_prepass_shader,
                    standard.prepass.as_ref(),
                    true,
                )
            {
                pipelines.insert(id);
            }
        }
    }
    if pipelines.is_empty() {
        return;
    }
    let mut matrix = v.clip_from_view;
    let inverse = v.world_from_view.to_matrix().inverse();
    matrix = if let Some(jitter) = jitter {
        jitter.jitter_projection(&mut matrix, size.as_vec2());
        matrix * inverse
    } else {
        v.clip_from_world.unwrap_or_else(|| matrix * inverse)
    };
    if !matrix.is_finite() {
        return;
    }
    let mut ranges = HashMap::new();
    let mut entries = MainEntityHashMap::default();
    let mut bytes = Vec::new();
    let mut records = state.sample.then(Vec::new);
    for (i, g) in state.groups.iter().enumerate() {
        if i.is_multiple_of(16) && start.elapsed() + already_spent >= settings.0 * 2 / 3 {
            break;
        }
        if materials
            .instances
            .get(&g.entity)
            .is_none_or(|m| m.asset_id != g.material.untyped())
        {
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
        let slot = (bytes.len() / 48) as u32;
        let expected = arguments(first, count, &g.instances);
        for p in g.bounds {
            for value in p.extend(0.).to_array() {
                bytes.extend(value.to_le_bytes());
            }
        }
        for value in [count, first, expected[1], expected[4]] {
            bytes.extend(value.to_le_bytes());
        }
        entries.insert(
            g.entity,
            Entry {
                mesh: g.mesh,
                slot,
                expected,
            },
        );
        if let Some(records) = &mut records {
            records.push(Receipt {
                command: expected,
                phases: AtomicU8::new(0),
            });
        }
    }
    let sample = state.sample && !state.readback_busy.load(Relaxed);
    let Some((args, times)) = gpu.encode(&mut ctx, &queue, texture, matrix, size, &bytes, sample)
    else {
        return;
    };
    let spent = Arc::new(CpuCost::default());
    let records = records.map(Arc::new);
    if let Some(records) = records.clone()
        && !state.readback_busy.swap(true, Relaxed)
    {
        readback(
            &mut ctx,
            &args,
            times.as_ref().map(|b| (b, queue.get_timestamp_period())),
            records,
            state.readback_busy.clone(),
            state.frame,
            state.row,
            spent.clone(),
            seed.clone(),
        );
    }
    let charge = spent.clone();
    let limit = nanos(settings.0);
    let preparation = nanos(start.elapsed() + already_spent);
    draws.source = Box::new(Armed {
        eye,
        entries,
        pipelines,
        args,
        records,
        spent,
        limit,
        early_limit: preparation + limit.saturating_sub(preparation) / 2,
    });
    let preparation = nanos(start.elapsed() + already_spent);
    charge.preparation.store(preparation, Relaxed);
    charge.active.store(preparation, Relaxed);
}
#[expect(
    clippy::too_many_arguments,
    reason = "GPU receipts join one current frame, argument buffer and optional pass timestamps"
)]
fn readback(
    ctx: &mut RenderContext,
    args: &Buffer,
    times: Option<(&Buffer, f32)>,
    records: Arc<Vec<Receipt>>,
    busy: Arc<AtomicBool>,
    frame: u64,
    row: u64,
    spent: Arc<CpuCost>,
    seed: Option<seed::Publication>,
) {
    let length = (records.len() * 20) as u64;
    let read = ctx.render_device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("current static group command receipt"),
        size: length + if times.is_some() { 48 } else { 0 },
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let encoder = ctx.command_encoder();
    encoder.copy_buffer_to_buffer(args, 0, &read, 0, length);
    let period = times.map(|(times, period)| {
        encoder.copy_buffer_to_buffer(times, 0, &read, length, 32);
        if let Some(seed_times) = seed.as_ref().and_then(|s| s.times.as_ref()) {
            encoder.copy_buffer_to_buffer(seed_times, 0, &read, length + 32, 16);
        }
        period
    });
    let result = read.clone();
    encoder.map_buffer_on_submit(&read, wgpu::MapMode::Read, .., move |status| {
        if status.is_ok() && let Ok(data) = result.slice(..).get_mapped_range() {
            let mut totals = Counts::default();
            for (receipt, words) in records.iter().zip(data.as_chunks::<20>().0) {
                let args = std::array::from_fn(|i| u32::from_le_bytes(words[4*i..4*i+4].try_into().unwrap()));
                totals.record(receipt, args);
            }
            let gpu_us=period.map(|period|{
                let ticks=&data[length as usize..];
                let ts:[u64;4]=std::array::from_fn(|i|u64::from_le_bytes(ticks[8*i..8*i+8].try_into().unwrap()));
                [ts[1].saturating_sub(ts[0]),ts[3].saturating_sub(ts[2])].map(|v|v as f64*f64::from(period)/1000.)
            });
            let active=spent.active.load(Relaxed);
            let tail=spent.expired_dispatch.load(Relaxed);
            info!("static group Hi-Z mesh_frame={frame} flight_row={row} candidates={} issued={:?} hidden={:?} removed_triangles={:?} surviving_indirect_triangles={:?} invalid={} cpu_us={} tile_query_gpu_us={gpu_us:?} prepare_us={} expired_dispatch_us={}", records.len(), &totals.issued[..2], &totals.hidden[..2], &totals.triangles[..2], &totals.surviving[..2], totals.invalid, (active+tail)/1000,spent.preparation.load(Relaxed)/1000,tail/1000);
            if let Some(s)=seed {
                let gpu=period.filter(|_|s.times.is_some()).map(|p|{
                    let offset=length as usize+32;
                    let first=u64::from_le_bytes(data[offset..offset+8].try_into().unwrap());
                    let last=u64::from_le_bytes(data[offset+8..offset+16].try_into().unwrap());
                    last.saturating_sub(first) as f64*f64::from(p)/1000.
                });
                info!("terrain seed Hi-Z mesh_frame={frame} flight_row={row} draws={} triangles={} private_texture_bytes={} seed_cpu_us={} seed_gpu_us={gpu:?} early_issued={:?} early_hidden={:?} early_removed_triangles={:?} early_surviving_indirect_triangles={:?}",s.draws,s.triangles,s.bytes,s.cost.as_micros(),&totals.issued[2..],&totals.hidden[2..],&totals.triangles[2..],&totals.surviving[2..]);
            }
            drop(data);
            result.unmap();
        }
        busy.store(false, Relaxed);
    });
}

#[derive(Default)]
struct Counts {
    issued: [u32; 4],
    hidden: [u32; 4],
    triangles: [u64; 4],
    surviving: [u64; 4],
    invalid: u32,
}
impl Counts {
    fn record(&mut self, receipt: &Receipt, args: [u32; 5]) {
        let mut expected = receipt.command;
        if args[1] == 0 {
            expected[1] = 0;
        }
        if args != expected {
            self.invalid += 1;
            return;
        }
        for phase in 0..4 {
            if receipt.phases.load(Relaxed) & (1 << phase) != 0 {
                self.issued[phase] += 1;
                if args[1] == 0 {
                    self.hidden[phase] += 1;
                    self.triangles[phase] +=
                        u64::from(receipt.command[0] / 3) * u64::from(receipt.command[1]);
                } else {
                    self.surviving[phase] += u64::from(args[0] / 3) * u64::from(args[1]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_only_current_issued_zero_instance_arguments_with_exact_geometry() {
        let receipt = Receipt {
            command: arguments(11, 36, &(17..24)),
            phases: AtomicU8::new(2 | 4),
        };
        assert_eq!(receipt.command, [36, 7, 11, 0, 17]);
        let mut stats = Counts::default();
        stats.record(&receipt, [36, 0, 11, 0, 17]);
        stats.record(&receipt, [36, 7, 11, 0, 17]);
        stats.record(&receipt, [36, 0, 11, 0, 16]);
        receipt.phases.store(0, Relaxed);
        stats.record(&receipt, [36, 0, 11, 0, 17]);
        assert_eq!(stats.issued, [0, 2, 2, 0]);
        assert_eq!(stats.hidden, [0, 1, 1, 0]);
        assert_eq!(stats.triangles, [0, 84, 84, 0]);
        assert_eq!(stats.surviving, [0, 84, 84, 0]);
        assert_eq!(stats.invalid, 1);
    }
}
