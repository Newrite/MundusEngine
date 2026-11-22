//! Replay ready streamed terrain from the current opaque early phase into private
//! attachments. The unmodified pipeline retains all fragment coverage decisions.
use super::{Extracted, Kernels, Settings};
use bevy::{
    app::SubApp,
    camera::MainPassResolutionOverride,
    core_pipeline::prepass::{
        DeferredPrepass, DepthPrepass, Opaque3dPrepass, OpaqueNoLightmap3dBatchSetKey,
        OpaqueNoLightmap3dBinKey, ViewPrepassTextures,
    },
    ecs::system::{SystemParamItem, lifetimeless::SRes},
    pbr::{DrawMaterialMesh, DrawMesh, DrawPrepass, RenderMaterialInstances},
    prelude::*,
    render::{
        camera::ExtractedCamera,
        mesh::RenderMeshBufferInfo,
        render_phase::{
            AddRenderCommand, DrawFunctions, PhaseItem, PhaseItemExtraIndex, RenderCommand,
            RenderCommandResult, TrackedRenderPass, ViewBinnedRenderPhases,
        },
        render_resource::{Buffer, PipelineCache, RenderPipelineDescriptor, TextureView},
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::{ExtractedView, NoIndirectDrawing, ViewDepthStencilTexture},
    },
};
use bevy_wilderness::streamed::SurfaceMaterial;
use std::{
    any::TypeId,
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Epoch {
    frame: u64,
    eye: Entity,
}
impl Epoch {
    fn accepts(self, frame: u64, eye: Entity, draws: u64) -> bool {
        self == Self { frame, eye } && draws > 0
    }
}
#[derive(Clone)]
pub(super) struct Publication {
    epoch: Epoch,
    pub depth: TextureView,
    pub proof: Option<Arc<TerrainProof>>,
    pub times: Option<Buffer>,
    pub cost: Duration,
    pub draws: u64,
    pub triangles: u64,
    pub bytes: u64,
}
#[derive(Resource, Default)]
pub(in crate::render) struct Seed {
    terrain_vertex: Option<Handle<Shader>>,
    published: Mutex<Option<Publication>>,
    draws: AtomicU64,
    triangles: AtomicU64,
    elapsed_ns: AtomicU64,
    empty_busy: Arc<AtomicBool>,
    confirming: AtomicBool,
}
impl Seed {
    pub(super) fn cpu_ns(&self) -> u64 {
        self.elapsed_ns.load(Relaxed)
    }
    fn confirm(&self, frame: u64, eye: Entity, item: &Opaque3dPrepass, sampled: bool) {
        if !self.confirming.load(Relaxed) {
            return;
        }
        let start = sampled.then(Instant::now);
        if let Ok(publication) = self.published.lock()
            && let Some(p) = publication.as_ref()
            && p.epoch.accepts(frame, eye, p.draws)
            && let Some(proof) = &p.proof
        {
            proof.confirm(item);
            if proof.remaining() == 0 {
                self.confirming.store(false, Relaxed);
            }
            if let Some(start) = start {
                proof
                    .confirm_ns
                    .fetch_add(super::nanos(start.elapsed()), Relaxed);
            }
        }
    }
    pub(super) fn current(&self, frame: u64, eye: Entity) -> Option<Publication> {
        self.published
            .lock()
            .ok()?
            .as_ref()
            .filter(|p| p.epoch.accepts(frame, eye, p.draws))
            .cloned()
    }
}
pub(super) fn install(render: &mut SubApp, terrain_vertex: Option<Handle<Shader>>) {
    render
        .insert_resource(Seed {
            terrain_vertex,
            ..default()
        })
        .add_render_command::<Opaque3dPrepass, DrawPrepass<SeedMesh>>();
}
// Private depth is usable for deferred draws only after the same batches
// physically succeeded in the original early pass. The key includes both
// bindings and geometry. Duplicate batches must be witnessed individually.
#[derive(Clone, Hash, Eq, PartialEq)]
struct TerrainBatch {
    key: OpaqueNoLightmap3dBatchSetKey,
    bin: OpaqueNoLightmap3dBinKey,
    entities: (Entity, MainEntity),
    range: Range<u32>,
    extra: PhaseItemExtraIndex,
}
impl From<&Opaque3dPrepass> for TerrainBatch {
    fn from(item: &Opaque3dPrepass) -> Self {
        Self {
            key: item.batch_set_key.clone(),
            bin: item.bin_key.clone(),
            entities: item.representative_entity,
            range: item.batch_range.clone(),
            extra: item.extra_index.clone(),
        }
    }
}
pub(super) struct TerrainProof {
    pub(super) confirm_ns: AtomicU64,
    batches: Mutex<HashMap<TerrainBatch, u32>>,
    remaining: AtomicU64,
}
impl TerrainProof {
    pub(super) fn remaining(&self) -> u64 {
        self.remaining.load(Relaxed)
    }
    fn confirm(&self, item: &Opaque3dPrepass) {
        if self.remaining() == 0 {
            return;
        }
        if let Ok(mut batches) = self.batches.lock()
            && let Some(n) = batches.get_mut(&TerrainBatch::from(item))
            && *n > 0
        {
            *n -= 1;
            self.remaining.fetch_sub(1, Relaxed);
        }
    }
}
pub(in crate::render) struct ConfirmMesh;
impl RenderCommand<Opaque3dPrepass> for ConfirmMesh {
    type Param = (
        <DrawMaterialMesh as RenderCommand<Opaque3dPrepass>>::Param,
        SRes<Seed>,
        SRes<Extracted>,
    );
    type ViewQuery = <DrawMaterialMesh as RenderCommand<Opaque3dPrepass>>::ViewQuery;
    type ItemQuery = ();
    fn render<'w>(
        item: &Opaque3dPrepass,
        view: (Entity, bool),
        entity: Option<()>,
        (params, seed, state): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let result = <DrawMaterialMesh as RenderCommand<Opaque3dPrepass>>::render(
            item, view, entity, params, pass,
        );
        if matches!(result, RenderCommandResult::Success) {
            seed.confirm(state.frame, view.0, item, state.sample);
        }
        result
    }
}
struct SeedMesh;
impl RenderCommand<Opaque3dPrepass> for SeedMesh {
    type Param = (
        <DrawMesh as RenderCommand<Opaque3dPrepass>>::Param,
        SRes<Seed>,
    );
    type ViewQuery = <DrawMesh as RenderCommand<Opaque3dPrepass>>::ViewQuery;
    type ItemQuery = ();
    fn render<'w>(
        item: &Opaque3dPrepass,
        view: bool,
        entity: Option<()>,
        (params, seed): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        // The original bin, current model and indexed asset must agree. Terrain
        // uses ordinary batch ranges. Never extrapolate a static model range.
        let Some(mesh) = params.1.mesh_asset_id(item.main_entity()) else {
            return RenderCommandResult::Skip;
        };
        let Some(asset) = params.0.get(mesh) else {
            return RenderCommandResult::Skip;
        };
        let RenderMeshBufferInfo::Indexed { count, .. } = asset.buffer_info else {
            return RenderCommandResult::Skip;
        };
        if mesh.untyped() != item.bin_key.asset_id
            || params.7.instance_count(item.main_entity(), mesh).is_some()
            || asset.primitive_topology() != wgpu::PrimitiveTopology::TriangleList
        {
            return RenderCommandResult::Skip;
        }
        let result =
            <DrawMesh as RenderCommand<Opaque3dPrepass>>::render(item, view, entity, params, pass);
        if matches!(result, RenderCommandResult::Success) {
            seed.draws.fetch_add(1, Relaxed);
            seed.triangles.fetch_add(
                u64::from(count / 3) * (item.batch_range.end - item.batch_range.start) as u64,
                Relaxed,
            );
        }
        result
    }
}

#[derive(PartialEq, Eq)]
struct Targets {
    size: UVec2,
    colors: [Option<wgpu::TextureFormat>; 2],
}
pub(super) struct Scratch {
    targets: Targets,
    depth: TextureView,
    colors: [Option<TextureView>; 2],
    bytes: u64,
    clock: Option<(wgpu::QuerySet, Buffer)>,
}
impl Scratch {
    fn new(dev: &RenderDevice, targets: Targets) -> Self {
        let size = wgpu::Extent3d {
            width: targets.size.x,
            height: targets.size.y,
            depth_or_array_layers: 1,
        };
        let texture = |format, usage| {
            dev.create_texture(&wgpu::TextureDescriptor {
                label: Some("private current terrain seed attachment"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
            .create_view(&default())
        };
        let bytes_per_pixel = 4 + targets
            .colors
            .iter()
            .flatten()
            .map(|f| f.block_copy_size(None).unwrap_or(0))
            .sum::<u32>();
        let bytes = u64::from(size.width) * u64::from(size.height) * u64::from(bytes_per_pixel);
        let depth = texture(
            wgpu::TextureFormat::Depth32Float,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let colors = targets
            .colors
            .map(|format| format.map(|f| texture(f, wgpu::TextureUsages::RENDER_ATTACHMENT)));
        let clock = dev
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
            .then(|| {
                (
                    dev.wgpu_device()
                        .create_query_set(&wgpu::QuerySetDescriptor {
                            label: Some("private current terrain seed duration"),
                            ty: wgpu::QueryType::Timestamp,
                            count: 2,
                        }),
                    dev.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("private current terrain seed duration"),
                        size: 16,
                        usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    }),
                )
            });
        Self {
            targets,
            depth,
            colors,
            bytes,
            clock,
        }
    }
}
type Eye = (
    &'static ExtractedView,
    &'static ExtractedCamera,
    &'static ViewDepthStencilTexture,
    &'static ViewPrepassTextures,
    Option<&'static MainPassResolutionOverride>,
    Has<DeferredPrepass>,
);

pub(super) fn raster(
    world: &World,
    view: ViewQuery<Eye, (With<DepthPrepass>, With<NoIndirectDrawing>)>,
    mut ctx: RenderContext,
    mut scratch: Local<Option<Scratch>>,
) {
    let start = Instant::now();
    let state = world.resource::<Extracted>();
    let eye = view.entity();
    let (v, camera, depth, textures, res, deferred) = view.into_inner();
    if world.resource::<Settings>().mixed_deferred != deferred {
        return;
    }
    if Some(v.retained_view_entity) != state.eye {
        return;
    }
    let seed = world.resource::<Seed>();
    let plan = world.resource::<super::staged::Plan>();
    if !plan.current(state.frame, eye) {
        return;
    }
    struct Charge<'a>(&'a AtomicU64, Instant);
    impl Drop for Charge<'_> {
        fn drop(&mut self) {
            self.0.store(super::nanos(self.1.elapsed()), Relaxed);
        }
    }
    let _charge = Charge(&seed.elapsed_ns, start);
    let Ok(mut publication) = seed.published.lock() else {
        return;
    };
    *publication = None;
    seed.confirming.store(false, Relaxed);
    if world.resource::<Kernels>().0.is_none() {
        return;
    }
    let size = res.map_or(v.viewport.zw(), |r| r.0);
    let tex = depth.texture();
    if size.min_element() == 0
        || size != UVec2::new(tex.width(), tex.height())
        || v.viewport.xy() != UVec2::ZERO
        || tex.sample_count() != 1
        || tex.format() != wgpu::TextureFormat::Depth32Float
        || camera.viewport.as_ref().is_some_and(|p| {
            p.depth != (0.0..1.0)
                || p.physical_position != UVec2::ZERO
                || (res.is_none() && p.physical_size != size)
        })
        || textures.deferred.is_some() != deferred
        || textures.deferred_lighting_pass_id.is_some() != deferred
    {
        return;
    }
    let source = [textures.normal.as_ref(), textures.motion_vectors.as_ref()];
    if source.iter().flatten().any(|t| {
        let image = &t.texture.texture;
        t.resolve_target.is_some()
            || image.sample_count() != 1
            || image.width() != size.x
            || image.height() != size.y
    }) {
        return;
    }
    let targets = Targets {
        size,
        colors: source.map(|t| t.map(|t| t.texture.texture.format())),
    };
    if scratch.as_ref().is_none_or(|s| s.targets != targets) {
        *scratch = Some(Scratch::new(ctx.render_device(), targets));
    }
    let Some(s) = scratch.as_ref() else { return };
    let Some(phase) = world
        .resource::<ViewBinnedRenderPhases<Opaque3dPrepass>>()
        .get(&v.retained_view_entity)
    else {
        return;
    };
    let functions = world.resource::<DrawFunctions<Opaque3dPrepass>>();
    let mut functions = functions.write();
    let normal_id = functions.id::<DrawPrepass>();
    let seed_id = functions.id::<DrawPrepass<SeedMesh>>();
    let Some(command) = functions.get_mut(seed_id) else {
        return;
    };
    command.prepare(world);
    let cache = world.resource::<PipelineCache>();
    let materials = world.resource::<RenderMaterialInstances>();
    let mut colors: Vec<_> = s
        .colors
        .iter()
        .map(|t| {
            t.as_ref().map(|v| wgpu::RenderPassColorAttachment {
                view: v,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Discard,
                },
            })
        })
        .collect();
    if colors.iter().all(Option::is_none) {
        colors.clear()
    } else {
        colors.extend([None, None]);
    }
    let clock = s
        .clock
        .as_ref()
        .filter(|_| state.sample && !state.readback_busy.load(Relaxed));
    let mut pass = ctx.begin_tracked_render_pass(wgpu::RenderPassDescriptor {
        label: Some("private current streamed terrain seed"),
        color_attachments: &colors,
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: &s.depth,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(0.),
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: clock.map(|(q, _)| wgpu::RenderPassTimestampWrites {
            query_set: q,
            beginning_of_pass_write_index: Some(0),
            end_of_pass_write_index: Some(1),
        }),
        occlusion_query_set: None,
        multiview_mask: None,
    });
    seed.draws.store(0, Relaxed);
    seed.triangles.store(0, Relaxed);
    let limit = plan.seed_limit();
    let mut batches = HashMap::new();
    let mut error = false;
    let mut visited = 0;
    phase.visit_direct_batches_while(|key, bin, batch| {
        if plan.prepared + start.elapsed() >= limit {
            return false;
        }
        visited += 1;
        if key.draw_function != normal_id
            || key.material_bind_group_index.is_none()
            || batch.instance_range.is_empty()
            || !matches!(
                batch.extra_index,
                PhaseItemExtraIndex::None | PhaseItemExtraIndex::DynamicOffset(_)
            )
            || materials
                .instances
                .get(&batch.representative_entity.1)
                .is_none_or(|m| m.asset_id.type_id() != TypeId::of::<SurfaceMaterial>())
            || cache.get_render_pipeline(key.pipeline).is_none()
        {
            return true;
        }
        let desc = cache.get_render_pipeline_descriptor(key.pipeline);
        // Same cached pipeline, same prepared batch, same ordinary bind tuple.
        // Restrict the source to the streamed (displaced) opaque terrain shader.
        if !streamed_depth(desc, seed.terrain_vertex.as_ref()) {
            return true;
        }
        let item = Opaque3dPrepass {
            batch_set_key: key.clone(),
            bin_key: bin.clone(),
            representative_entity: batch.representative_entity,
            batch_range: batch.instance_range.clone(),
            extra_index: batch.extra_index.clone(),
        };
        let before = seed.draws.load(Relaxed);
        if command.draw(world, &mut pass, eye, &item).is_err() {
            error = true;
        } else if deferred && seed.draws.load(Relaxed) > before {
            *batches.entry(TerrainBatch::from(&item)).or_insert(0) += 1;
        }
        !error
    });
    drop(pass);
    let draws = seed.draws.load(Relaxed);
    if state.sample {
        info!(
            "private current terrain seed mesh_frame={} flight_row={} visited={} draws={} error={} cpu_us={}",
            state.frame,
            state.row,
            visited,
            draws,
            error,
            start.elapsed().as_micros()
        );
    }
    if error || draws == 0 {
        if let Some((q, b)) = clock
            && !seed.empty_busy.swap(true, Relaxed)
        {
            let frame = state.frame;
            let row = state.row;
            let busy = seed.empty_busy.clone();
            let period = world.resource::<RenderQueue>().get_timestamp_period();
            let read = ctx.render_device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("empty terrain seed duration receipt"),
                size: 16,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let encoder = ctx.command_encoder();
            encoder.resolve_query_set(q, 0..2, b, 0);
            encoder.copy_buffer_to_buffer(b, 0, &read, 0, 16);
            let result = read.clone();
            encoder.map_buffer_on_submit(&read,wgpu::MapMode::Read,..,move|status|{
                if status.is_ok() && let Ok(data)=result.slice(..).get_mapped_range(){
                    let first=u64::from_le_bytes(data[..8].try_into().unwrap());
                    let last=u64::from_le_bytes(data[8..].try_into().unwrap());
                    let us=last.saturating_sub(first) as f64*f64::from(period)/1000.;
                    info!("unpublished terrain seed mesh_frame={frame} flight_row={row} draws={draws} error={error} clear_and_draw_gpu_us={us} readback_copy_bytes=16");
                    drop(data);result.unmap();
                }
                busy.store(false,Relaxed);
            });
        }
        return;
    }
    let times = clock.map(|(q, b)| {
        ctx.command_encoder().resolve_query_set(q, 0..2, b, 0);
        b.clone()
    });
    seed.confirming.store(deferred, Relaxed);
    *publication = Some(Publication {
        proof: deferred.then(|| {
            Arc::new(TerrainProof {
                confirm_ns: default(),
                batches: Mutex::new(batches),
                remaining: AtomicU64::new(draws),
            })
        }),
        epoch: Epoch {
            eye,
            frame: state.frame,
        },
        depth: s.depth.clone(),
        times,
        cost: start.elapsed(),
        draws,
        triangles: seed.triangles.load(Relaxed),
        bytes: s.bytes,
    });
}

fn streamed_depth(
    desc: &RenderPipelineDescriptor,
    terrain_vertex: Option<&Handle<Shader>>,
) -> bool {
    let enabled = |name: &str| {
        desc.vertex
            .shader_defs
            .iter()
            .any(|d| matches!(d,bevy::shader::ShaderDefVal::Bool(n,true) if n==name))
    };
    terrain_vertex == Some(&desc.vertex.shader)
        && desc.vertex.entry_point.is_none()
        && enabled("WILDERNESS_STREAMED")
        && enabled("PREPASS_PIPELINE")
        && !enabled("DEFERRED_PREPASS")
        && !enabled("MAY_DISCARD")
        && desc.depth_stencil.as_ref().is_some_and(|d| {
            d.format == wgpu::TextureFormat::Depth32Float
                && d.depth_write_enabled == Some(true)
                && d.depth_compare == Some(wgpu::CompareFunction::GreaterEqual)
                && !d.stencil.is_enabled()
        })
        && desc.multisample.count == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_stale_seed_fails_open_on_a_camera_cut_or_another_eye() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let portal = world.spawn_empty().id();
        let captured = Epoch { frame: 17, eye };
        assert!(captured.accepts(17, eye, 1));
        assert!(!captured.accepts(17, eye, 0));
        assert!(!captured.accepts(18, eye, 1));
        assert!(!captured.accepts(17, portal, 1));
    }

    #[test]
    fn partial_or_different_real_terrain_draws_cannot_unlock_gbuffer() {
        use bevy::render::{render_phase::DrawFunctionId, render_resource::CachedRenderPipelineId};
        let entity = World::new().spawn_empty().id();
        let mut item = Opaque3dPrepass {
            batch_set_key: OpaqueNoLightmap3dBatchSetKey {
                pipeline: CachedRenderPipelineId::new(3),
                draw_function: DrawFunctionId(7),
                material_bind_group_index: Some(11),
                slabs: default(),
            },
            bin_key: OpaqueNoLightmap3dBinKey {
                asset_id: AssetId::<Mesh>::default().untyped(),
            },
            representative_entity: (entity, entity.into()),
            batch_range: 3..7,
            extra_index: PhaseItemExtraIndex::DynamicOffset(12),
        };
        let proof = TerrainProof {
            confirm_ns: default(),
            batches: Mutex::new(HashMap::from([(TerrainBatch::from(&item), 2)])),
            remaining: AtomicU64::new(2),
        };
        item.batch_range.end += 1;
        proof.confirm(&item);
        item.batch_range.end -= 1;
        item.batch_set_key.pipeline = CachedRenderPipelineId::new(4);
        proof.confirm(&item);
        item.batch_set_key.pipeline = CachedRenderPipelineId::new(3);
        item.extra_index = PhaseItemExtraIndex::None;
        proof.confirm(&item);
        item.extra_index = PhaseItemExtraIndex::DynamicOffset(12);
        assert_eq!(proof.remaining(), 2);
        proof.confirm(&item);
        assert_eq!(proof.remaining(), 1);
        proof.confirm(&item);
        proof.confirm(&item);
        assert_eq!(proof.remaining(), 0);
    }

    #[test]
    fn only_the_ready_streamed_opaque_vertex_program_can_seed() {
        let mut p = RenderPipelineDescriptor::default();
        let shader = p.vertex.shader.clone();
        p.vertex.shader_defs = vec!["WILDERNESS_STREAMED".into(), "PREPASS_PIPELINE".into()];
        p.depth_stencil = Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: default(),
            bias: default(),
        });
        assert!(streamed_depth(&p, Some(&shader)));
        assert!(!streamed_depth(&p, None));
        for other_pass in ["DEFERRED_PREPASS", "MAY_DISCARD"] {
            p.vertex.shader_defs.push(other_pass.into());
            assert!(!streamed_depth(&p, Some(&shader)));
            p.vertex.shader_defs.pop();
        }
        p.depth_stencil.as_mut().unwrap().depth_write_enabled = Some(false);
        assert!(!streamed_depth(&p, Some(&shader)));
    }
}
