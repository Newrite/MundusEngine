//! A direct G-buffer packet can retain its actual device bindings across the
//! main-world visibility check. It never retains the camera's uniform offset.
use super::source_watch::{self, SourceBindings, SourceWatch};
use super::*;
use bevy_app::{App, PostUpdate};
use bevy_asset::{Asset, AssetEvent};
use bevy_camera::visibility::{ListedVisibilityCandidate, ManagedVisibilityCandidate};
use bevy_camera::visibility::{VisibilitySystems, VisibleEntities};
use bevy_ecs::change_detection::Tick;
use bevy_image::Image;
use bevy_render::render_phase::{AddRenderCommand, BinnedRenderPhaseType, DrawFunctions};
use bevy_render::{Render, RenderApp, RenderSystems};
use core::ops::Range;

/// A current main-world request. The caller must reissue it after validating
/// the room, immutable source partition, real textures and selected footprint
/// for the current FrameCount. Source residency stays owned during recovery.
#[derive(Component, Clone)]
pub struct StaticMeshPrimaryIntent {
    packet: StaticMeshPrimaryPacket,
    frame: u32,
    frontier: StaticMeshRangeFrontier,
}

impl StaticMeshPrimaryIntent {
    pub fn new(
        packet: &StaticMeshPrimaryPacket,
        frame: u32,
        frontier: StaticMeshRangeFrontier,
    ) -> Self {
        Self {
            packet: packet.clone(),
            frame,
            frontier,
        }
    }
}

#[derive(PartialEq)]
struct PhysicalInputs {
    main: Entity,
    viewport: UVec2,
    target_size: UVec2,
    camera_recipe: [Option<Tick>; 6],
    assets: [usize; 5],
    source_epoch: u64,
    representatives: Box<[(Entity, Entity, [Option<Tick>; 16], [Option<Tick>; 16])]>,
}

fn tick<T: Component>(e: &EntityRef) -> Option<Tick> {
    e.get_change_ticks::<T>().map(|t| t.changed)
}

fn binding_ticks(e: &EntityRef) -> [Option<Tick>; 16] {
    [
        tick::<Mesh3d>(e),
        tick::<MeshMaterial3d<StandardMaterial>>(e),
        tick::<GlobalTransform>(e),
        tick::<StaticMeshInstances>(e),
        tick::<StaticMeshInstanceRange>(e),
        tick::<Aabb>(e),
        tick::<bevy_camera::visibility::Visibility>(e),
        tick::<NoAutomaticBatching>(e),
        tick::<NoAutoAabb>(e),
        tick::<NotShadowCaster>(e),
        tick::<NotShadowReceiver>(e),
        tick::<TransmittedShadowReceiver>(e),
        tick::<MeshTag>(e),
        tick::<RenderLayers>(e),
        tick::<bevy_camera::visibility::InheritedVisibility>(e),
        tick::<VisibilityRange>(e),
    ]
}

fn event_watermark<A: Asset>(world: &World) -> Option<usize> {
    let msgs = world.get_resource::<Messages<AssetEvent<A>>>()?;
    msgs.oldest_message_count().checked_add(msgs.len())
}

impl PhysicalInputs {
    fn sample(
        world: &World,
        main: Entity,
        packet: &StaticMeshPrimaryPacket,
        source_epoch: u64,
    ) -> Option<Self> {
        let eye = world.get_entity(main).ok()?;
        let camera = eye.get::<Camera>()?;
        if !camera.is_active
            || !eye.contains::<NoIndirectDrawing>()
            || !eye.contains::<DeferredPrepass>()
            || eye.get::<Msaa>() != Some(&Msaa::Off)
            || eye.contains::<NoCpuCulling>()
        {
            return None;
        }
        let selected = eye.get::<VisibleEntities>()?.get(TypeId::of::<Mesh3d>());
        let representatives = packet
            .0
            .aliases
            .iter()
            .map(|id| {
                if selected.binary_search(&id.id()).is_err() {
                    return None;
                }
                let alias = world.get_entity(id.id()).ok()?;
                if !alias.contains::<ManagedVisibilityCandidate>()
                    || !alias.contains::<ListedVisibilityCandidate>()
                {
                    return None;
                }
                let owner_id = alias.get::<StaticMeshInstanceRange>()?.storage_owner();
                let owner = world.get_entity(owner_id).ok()?;
                for entity in [&alias, &owner] {
                    if entity.contains::<SkinnedMesh>()
                        || entity.contains::<Lightmap>()
                        || entity.contains::<VisibilityRange>()
                        || entity.contains::<NoCpuCulling>()
                    {
                        return None;
                    }
                }
                Some((
                    id.id(),
                    owner_id,
                    binding_ticks(&alias),
                    binding_ticks(&owner),
                ))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            main,
            viewport: camera.physical_viewport_size()?,
            target_size: camera.physical_target_size()?,
            camera_recipe: [
                tick::<bevy_camera::RenderTarget>(&eye),
                tick::<Msaa>(&eye),
                tick::<DepthPrepass>(&eye),
                tick::<NormalPrepass>(&eye),
                tick::<MotionVectorPrepass>(&eye),
                tick::<DeferredPrepass>(&eye),
            ],
            assets: [
                event_watermark::<Mesh>(world)?,
                event_watermark::<Image>(world)?,
                event_watermark::<StandardMaterial>(world)?,
                event_watermark::<Shader>(world)?,
                event_watermark::<bevy_render::storage::ShaderBuffer>(world)?,
            ],
            source_epoch,
            representatives,
        })
    }
}

#[derive(Resource, Default)]
struct Trial {
    current: Option<(Entity, StaticMeshPrimaryIntent)>,
    omitted: bool,
}

fn propose(
    frame: Res<FrameCount>,
    mut trial: ResMut<Trial>,
    mut eyes: Query<(
        Entity,
        &Camera,
        Has<NoIndirectDrawing>,
        Option<&StaticMeshPrimaryPacket>,
        Option<&StaticMeshPrimaryIntent>,
        &mut CpuVisibilitySelection,
    )>,
) {
    let previous = trial.current.take();
    trial.omitted = false;
    let single = eyes
        .iter()
        .filter(|(_, camera, direct, packet, _, _)| camera.is_active && *direct && packet.is_some())
        .count()
        == 1;
    for (eye, camera, direct, packet, intent, mut selection) in &mut eyes {
        if let Some((old_eye, old)) = &previous
            && *old_eye == eye
            && selection.same_selection(&old.packet.0.proxy_only)
            && packet.is_none_or(|p| !Arc::ptr_eq(&p.0, &old.packet.0))
        {
            *selection = old.packet.0.overlap.clone();
        }
        let Some(packet) = packet else {
            continue;
        };
        if !selection.same_selection(&packet.0.overlap)
            && !selection.same_selection(&packet.0.proxy_only)
        {
            continue;
        }
        let intent = intent.filter(|i| {
            single
                && direct
                && camera.is_active
                && !packet.0.withdrawn.load(Ordering::Acquire)
                && i.frame == frame.0
                && Arc::ptr_eq(&i.packet.0, &packet.0)
        });
        let desired = if intent.is_some() && packet.0.offer_hint.load(Ordering::Acquire) {
            &packet.0.proxy_only
        } else {
            &packet.0.overlap
        };
        if !selection.same_selection(desired) {
            *selection = desired.clone();
        }
        if let Some(intent) = intent {
            trial.current = Some((eye, intent.clone()));
            trial.omitted = selection.same_selection(&packet.0.proxy_only);
        }
    }
}

fn completed(
    previous: Option<&FrameDraws>,
    offer: &Arc<Published>,
    rows: &StaticMeshInstanceBuffers,
) -> bool {
    let old_frontier = if let Some(active) = previous {
        if !Arc::ptr_eq(&active.proof, offer) {
            return false;
        }
        active.frontier
    } else {
        let Some(old) = rows.primary.selected else {
            return false;
        };
        old
    };
    offer.buckets.iter().all(|b| {
        let receipt = if let Some(f) = previous {
            f.receipt(b.main)
        } else {
            rows.partition_receipt(b.main, offer.eye)
        };
        let mask = match old_frontier {
            StaticMeshRangeFrontier::Parent => 16,
            StaticMeshRangeFrontier::Children => b
                .children
                .iter()
                .enumerate()
                .fold(0, |m, (i, r)| m | (u32::from(!r.is_empty()) << i)),
        };
        let phase = if b.masked { 3 } else { 2 };
        receipt.is_some_and(|r| {
            r.masks[phase] == mask
                && r.draws[phase] == mask.count_ones()
                && r.index_references[phase]
                    == u64::from(b.indices.end - b.indices.start)
                        * u64::from(b.parent.end - b.parent.start)
                && r.model_buffer == b.model_buffer
                && r.model_writes == b.model_writes
        })
    })
}

fn pending(render: &World) -> Option<&'static str> {
    use bevy_render::{
        erased_render_asset, render_asset::PrepareNextFrameAssets, storage::GpuShaderBuffer,
    };
    type StandardMaterials =
        erased_render_asset::PrepareNextFrameAssets<MeshMaterial3d<StandardMaterial>>;
    if !PrepareNextFrameAssets::<RenderMesh>::is_quiescent(render) {
        return Some("mesh GPU retry");
    }
    if !PrepareNextFrameAssets::<GpuImage>::is_quiescent(render) {
        return Some("image GPU retry");
    }
    if !PrepareNextFrameAssets::<GpuShaderBuffer>::is_quiescent(render) {
        return Some("shader buffer GPU retry");
    }
    if !StandardMaterials::is_quiescent(render) {
        return Some("material GPU retry");
    }
    None
}

fn guard(main: &mut World, render: &mut World) {
    let trial = main.resource::<Trial>().current.clone();
    let omitted = main.resource::<Trial>().omitted;
    let roster = source_watch::current(main, trial.as_ref().map(|(_, i)| &i.packet));
    render.resource_scope(|render, mut state: Mut<StaticMeshPrimarySteady>| {
        state.work = StaticMeshPrimaryWork {
            source_binding_checks: main.resource::<SourceWatch>().1,
            ..default()
        };
        let prior = state.active.take();
        let offer = state.offer.take();
        state.sample = None;
        let Some((eye, intent)) = trial else {
            if let Some(p) = offer {
                p.packet.0.offer_hint.store(false, Ordering::Release);
            }
            state.last_reason = "source selected";
            return;
        };
        let packet = &intent.packet;
        let inputs = roster
            .as_ref()
            .and_then(|(epoch, _)| PhysicalInputs::sample(main, eye, packet, *epoch))
            .map(Arc::new);
        let selected = main.get::<CpuVisibilitySelection>(eye);
        let exclusive = selected.is_some_and(|s| s.same_selection(&packet.0.proxy_only));
        let current = main
            .get::<StaticMeshPrimaryPacket>(eye)
            .is_some_and(|p| Arc::ptr_eq(&p.0, &packet.0))
            && selected.is_some_and(|s| exclusive || s.same_selection(&packet.0.overlap))
            && main.get::<StaticMeshPrimaryIntent>(eye).is_some_and(|i| {
                i.frame == intent.frame
                    && i.frontier == intent.frontier
                    && Arc::ptr_eq(&i.packet.0, &packet.0)
            });
        let reason = if !current || packet.0.withdrawn.load(Ordering::Acquire) {
            "changed source request"
        } else if roster.is_none() {
            "unsupported source entities"
        } else if inputs.is_none() {
            "view or aliases not fully covered"
        } else if !exclusive {
            "overlap warmup"
        } else if let Some(pending) = pending(render) {
            pending
        } else if let Some(proof) = &offer {
            if !Arc::ptr_eq(&proof.packet.0, &packet.0) || proof.sample.main != eye {
                "changed packet"
            } else if proof.sample.assets != inputs.as_ref().unwrap().assets {
                let i = proof
                    .sample
                    .assets
                    .iter()
                    .zip(&inputs.as_ref().unwrap().assets)
                    .position(|(old, new)| old != new)
                    .unwrap();
                [
                    "mesh asset events",
                    "image asset events",
                    "material asset events",
                    "shader asset events",
                    "shader buffer asset events",
                ][i]
            } else if proof.sample.as_ref() != inputs.as_ref().unwrap().as_ref() {
                "changed bindings or view layout"
            } else if render
                .get_resource::<MeshAllocator>()
                .and_then(MeshAllocator::content_generation)
                != Some(proof.allocator_generation)
            {
                "mesh allocator changed"
            } else if proof.bindings_current(render).is_none() {
                "current GPU bindings changed"
            } else if !render
                .get_resource::<StaticMeshInstanceBuffers>()
                .is_some_and(|r| completed(prior.as_ref(), proof, r))
            {
                "prior physical output incomplete"
            } else {
                ""
            }
        } else {
            "warming deferred bindings"
        };
        if reason.is_empty() {
            let proof = offer.unwrap();
            let receipts = (0..proof.buckets.len())
                .map(|_| DrawCount::default())
                .collect();
            state.active = Some(FrameDraws {
                proof: proof.clone(),
                frontier: intent.frontier,
                receipts,
            });
            state.offer = Some(proof);
            state.last_reason = "exclusive deferred";
        } else {
            state.last_reason = reason;
            if reason != "overlap warmup" {
                packet.0.offer_hint.store(false, Ordering::Release);
            }
            if main
                .get::<CpuVisibilitySelection>(eye)
                .is_some_and(|s| s.same_selection(&packet.0.proxy_only))
            {
                if let Some(checked) = packet.0.recovery.restore(main, eye) {
                    state.work.recovery_candidates = checked.requested;
                } else {
                    state.work.full_eye_recheck = true;
                    if let Ok(mut e) = main.get_entity_mut(eye) {
                        e.insert(packet.0.overlap.clone());
                    }
                    bevy_camera::visibility::CpuVisibilityRecovery::restore_current(main, eye);
                }
            } else if omitted {
                state.work.full_eye_recheck = true;
                bevy_camera::visibility::CpuVisibilityRecovery::restore_current(main, eye);
            }
        }
        if current && let Some(input) = inputs {
            state.sample = Some((eye, packet.clone(), input, roster.unwrap().1));
        }
    });
}

#[derive(Clone)]
struct Bucket {
    main: MainEntity,
    owner: MainEntity,
    model_generation: Arc<()>,
    mesh_id: AssetId<Mesh>,
    material_id: AssetId<StandardMaterial>,
    render: Entity,
    masked: bool,
    batch: OpaqueNoLightmap3dBatchSetKey,
    bin: OpaqueNoLightmap3dBinKey,
    pipeline: RenderPipeline,
    model: Arc<BindGroup>,
    material: BindGroup,
    vertex: Buffer,
    vertex_offset: u64,
    base_vertex: i32,
    index: Buffer,
    index_format: IndexFormat,
    indices: Range<u32>,
    parent: Range<u32>,
    children: [Range<u32>; 4],
    model_buffer: BufferId,
    model_writes: u64,
    model_bytes_written: u64,
}

impl StaticMeshPacketPhases<'_, '_> {
    fn lease_bucket(
        &self,
        current: &Current,
        rows: &StaticMeshInstanceBuffers,
        id: MainEntity,
    ) -> Option<Bucket> {
        self.prepared_alias(current, rows, id).then_some(())?;
        let c = rows.ranges.get(&id)?.as_ref()?;
        let group = rows.groups.get(&c.owner)?;
        let prepared = group.prepared.as_ref().ok()?;
        let mesh_id = c.source.mesh?;
        let geometry = ShadowDrawGeometry::get(mesh_id, &self.meshes, &self.allocator)?;
        let (mesh, vertex, index) = geometry.stock_indexed()?;
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = mesh.buffer_info
        else {
            return None;
        };
        let end = index.range.start.checked_add(count)?;
        if count == 0 || end > index.range.end {
            return None;
        }
        let (vertex_offset, verts) = super::super::local_vertex_stream(
            vertex.range.clone(),
            mesh.layout.0.layout().array_stride,
        );
        let (material_id, material_group) = (
            c.source.material?.untyped(),
            self.material_instances
                .bind_group(id, &self.materials, &self.bindings)?,
        );
        let material = self.materials.get(material_id)?;
        let (_, cached, draw_function) = *self.specialized.get(&current.view)?.get(&id)?;
        let batch = OpaqueNoLightmap3dBatchSetKey {
            pipeline: cached,
            draw_function,
            material_bind_group_index: Some(material.binding.group.0),
            slabs: self.allocator.mesh_slabs(&mesh_id)?,
        };
        let bin = OpaqueNoLightmap3dBinKey {
            asset_id: mesh_id.untyped(),
        };
        let masked = matches!(
            material.properties.render_phase_type,
            RenderPhaseType::AlphaMask
        );
        let render = if masked {
            self.masked
                .get(&current.view)?
                .non_mesh_items
                .get(&(batch.clone(), bin.clone()))?
                .entities
                .get(&id)?
        } else {
            self.opaque
                .get(&current.view)?
                .non_mesh_items
                .get(&(batch.clone(), bin.clone()))?
                .entities
                .get(&id)?
        };
        let receipt = rows.partition_receipt(id, current.eye)?;
        Some(Bucket {
            main: id,
            owner: c.owner,
            model_generation: rows.depth_generation(c.owner)?,
            mesh_id,
            material_id: c.source.material?,
            render: *render,
            masked,
            batch,
            bin,
            pipeline: self.pipelines.get_render_pipeline(cached)?.clone(),
            model: prepared.bind_group.clone(),
            material: material_group.clone(),
            vertex: vertex.buffer.clone(),
            vertex_offset,
            base_vertex: verts.start.try_into().ok()?,
            index: index.buffer.clone(),
            index_format,
            indices: index.range.start..end,
            parent: c.ready.clone()?,
            children: c.partition_rows()?,
            model_buffer: receipt.model_buffer,
            model_writes: receipt.model_writes,
            model_bytes_written: receipt.model_bytes_written,
        })
    }
}

struct Published {
    packet: StaticMeshPrimaryPacket,
    view: RetainedViewEntity,
    eye: Entity,
    sample: Arc<PhysicalInputs>,
    buckets: Box<[Bucket]>,
    allocator_generation: u64,
}

struct FrameDraws {
    proof: Arc<Published>,
    frontier: StaticMeshRangeFrontier,
    receipts: Box<[DrawCount]>,
}

impl Published {
    fn bindings_current(&self, world: &World) -> Option<()> {
        let rows = world.get_resource::<StaticMeshInstanceBuffers>()?;
        let allocator = world.get_resource::<MeshAllocator>()?;
        let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
        let materials = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?;
        let instances = world.get_resource::<RenderMaterialInstances>()?;
        let bindings = world
            .get_resource::<bevy_render::material_bind_groups::MaterialBindGroupAllocators>()?;
        let pipelines = world.get_resource::<PipelineCache>()?;
        for b in &self.buckets {
            let g = rows.groups.get(&b.owner)?;
            let geometry = ShadowDrawGeometry::get(b.mesh_id, meshes, allocator)?;
            let (_, v, i) = geometry.stock_indexed()?;
            let (offset, _) = super::super::local_vertex_stream(
                v.range.clone(),
                geometry.mesh.layout.0.layout().array_stride,
            );
            if !Arc::ptr_eq(&rows.depth_generation(b.owner)?, &b.model_generation)
                || !Arc::ptr_eq(&g.prepared.as_ref().ok()?.bind_group, &b.model)
                || rows.pages.get(&g.page)?.buffer.as_ref()?.id() != b.model_buffer
                || instances.mesh_material(b.main)? != b.material_id.untyped()
                || instances.bind_group(b.main, materials, bindings)?.id() != b.material.id()
                || pipelines.get_render_pipeline(b.batch.pipeline)?.id() != b.pipeline.id()
                || v.buffer.id() != b.vertex.id()
                || offset != b.vertex_offset
                || i.buffer.id() != b.index.id()
                || i.range.start != b.indices.start
                || b.indices.end > i.range.end
            {
                return None;
            }
        }
        Some(())
    }
}

#[derive(Default)]
struct DrawCount {
    mask: core::sync::atomic::AtomicU32,
    count: core::sync::atomic::AtomicU32,
    indices: AtomicU64,
}

impl FrameDraws {
    fn receipt(&self, id: MainEntity) -> Option<StaticMeshRangeReceipt> {
        let i = self
            .proof
            .buckets
            .binary_search_by_key(&id, |b| b.main)
            .ok()?;
        let b = &self.proof.buckets[i];
        let count = &self.receipts[i];
        let phase = if b.masked { 3 } else { 2 };
        let mut receipt = StaticMeshRangeReceipt {
            draws: [0; 6],
            masks: [0; 6],
            index_references: [0; 6],
            model_buffer: b.model_buffer,
            model_writes: b.model_writes,
            model_bytes_written: b.model_bytes_written,
        };
        receipt.draws[phase] = count.count.load(Ordering::Relaxed);
        receipt.masks[phase] = count.mask.load(Ordering::Relaxed);
        receipt.index_references[phase] = count.indices.load(Ordering::Relaxed);
        Some(receipt)
    }
    fn lookup(&self, eye: Entity, id: MainEntity) -> Option<(&Bucket, &DrawCount)> {
        if self.proof.eye != eye {
            return None;
        }
        let i = self
            .proof
            .buckets
            .binary_search_by_key(&id, |b| b.main)
            .ok()?;
        Some((&self.proof.buckets[i], &self.receipts[i]))
    }
}

/// Optional physical proof, scoped to one camera and one immutable packet.
/// No extra GPU buffers, model uploads, render targets or passes are created.
#[derive(Resource, Default)]
pub struct StaticMeshPrimarySteady {
    work: StaticMeshPrimaryWork,
    sample: Option<(
        Entity,
        StaticMeshPrimaryPacket,
        Arc<PhysicalInputs>,
        SourceBindings,
    )>,
    offer: Option<Arc<Published>>,
    active: Option<FrameDraws>,
    last_reason: &'static str,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct StaticMeshPrimaryWork {
    pub source_binding_checks: usize,
    pub stage_source_inputs: usize,
    pub recovery_candidates: usize,
    pub full_eye_recheck: bool,
}

impl StaticMeshPrimarySteady {
    /// Work performed by the active guard; normal camera stats capture the scheduled cull.
    pub fn work(&self) -> StaticMeshPrimaryWork {
        self.work
    }

    pub fn reason(&self) -> &'static str {
        self.last_reason
    }
    pub fn is_exclusive(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> bool {
        self.active
            .as_ref()
            .is_some_and(|f| f.proof.eye == eye && Arc::ptr_eq(&f.proof.packet.0, &packet.0))
    }
    pub fn receipt(&self, eye: Entity, id: MainEntity) -> Option<StaticMeshRangeReceipt> {
        self.active
            .as_ref()
            .filter(|f| f.proof.eye == eye)?
            .receipt(id)
    }
    /// Stage once during overlap, after a current packet-wide range commit and
    /// current authored image validation. The next extraction checks actual
    /// submitted stock draws for every bucket before this can omit any source.
    pub fn stage(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> bool {
        let Some((main, sampled, input, roster)) = self.sample.as_ref() else {
            return false;
        };
        let Some(current) = rows.primary.current.as_ref() else {
            return false;
        };
        if packet.0.withdrawn.load(Ordering::Acquire)
            || self.active.is_some()
            || rows.primary.selected.is_none()
            || *main != current.view.main_entity.id()
            || !Arc::ptr_eq(&sampled.0, &packet.0)
        {
            return false;
        }
        let sources: Vec<_> = sources
            .into_iter()
            .take(roster.len().saturating_add(1))
            .collect();
        self.work.stage_source_inputs += sources.len();
        if sources.len() != roster.len()
            || sources.iter().any(|&(id, mesh, mat, _)| {
                !roster
                    .get(&id)
                    .is_some_and(|&(m, a)| Some(m) == mesh && a == mat)
            })
            || !phases
                .source_recipes(eye, packet, rows, sources.iter().copied())
                .is_some_and(|r| r.all_deferred())
            || phases.source_ready(eye, packet, rows, sources).is_none()
        {
            return false;
        }
        let Some(allocator_generation) = phases.allocator.content_generation() else {
            return false;
        };
        let Some(buckets) = packet
            .0
            .aliases
            .iter()
            .map(|id| phases.lease_bucket(current, rows, *id))
            .collect::<Option<Box<[_]>>>()
        else {
            return false;
        };
        packet.0.offer_hint.store(true, Ordering::Release);
        self.offer = Some(Arc::new(Published {
            packet: packet.clone(),
            view: current.view,
            eye,
            sample: input.clone(),
            buckets,
            allocator_generation,
        }));
        true
    }
}

struct SetLeasePipeline;
impl<P: PhaseItem> RenderCommand<P> for SetLeasePipeline {
    type Param = SRes<StaticMeshPrimarySteady>;
    type ViewQuery = Entity;
    type ItemQuery = ();
    fn render<'w>(
        item: &P,
        eye: Entity,
        _: Option<()>,
        state: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some((b, _)) = state
            .into_inner()
            .active
            .as_ref()
            .and_then(|a| a.lookup(eye, item.main_entity()))
        else {
            return RenderCommandResult::Skip;
        };
        pass.set_render_pipeline(&b.pipeline);
        RenderCommandResult::Success
    }
}

struct DrawLeaseRows;
impl<P: PhaseItem> RenderCommand<P> for DrawLeaseRows {
    type Param = SRes<StaticMeshPrimarySteady>;
    type ViewQuery = Entity;
    type ItemQuery = ();
    fn render<'w>(
        item: &P,
        eye: Entity,
        _: Option<()>,
        state: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(active) = state.into_inner().active.as_ref() else {
            return RenderCommandResult::Skip;
        };
        let Some((b, c)) = active.lookup(eye, item.main_entity()) else {
            return RenderCommandResult::Skip;
        };
        pass.set_bind_group(2, &*b.model, &[]);
        pass.set_bind_group(3, &b.material, &[]);
        pass.set_vertex_buffer(0, b.vertex.slice(b.vertex_offset..));
        pass.set_index_buffer(b.index.slice(..), b.index_format);
        let mut draw = |bit: u32, r: &Range<u32>| {
            pass.draw_indexed(b.indices.clone(), b.base_vertex, r.clone());
            c.mask.fetch_or(1 << bit, Ordering::Relaxed);
            c.count.fetch_add(1, Ordering::Relaxed);
            c.indices.fetch_add(
                u64::from(b.indices.end - b.indices.start) * u64::from(r.end - r.start),
                Ordering::Relaxed,
            );
        };
        match active.frontier {
            StaticMeshRangeFrontier::Parent => draw(4, &b.parent),
            StaticMeshRangeFrontier::Children => {
                for (i, r) in b.children.iter().enumerate() {
                    if !r.is_empty() {
                        draw(i as u32, r)
                    }
                }
            }
        }
        RenderCommandResult::Success
    }
}

type DrawLease = (
    SetLeasePipeline,
    crate::prepass::SetPrepassViewBindGroup<0>,
    crate::prepass::SetPrepassViewEmptyBindGroup<1>,
    DrawLeaseRows,
);

fn queue_lease(
    state: Res<StaticMeshPrimarySteady>,
    mut opaque: ResMut<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    mut masked: ResMut<ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    opaque_draw: Res<DrawFunctions<Opaque3dDeferred>>,
    masked_draw: Res<DrawFunctions<AlphaMask3dDeferred>>,
) {
    let Some(active) = state.active.as_ref() else {
        return;
    };
    let (Some(opaque), Some(masked)) = (
        opaque.get_mut(&active.proof.view),
        masked.get_mut(&active.proof.view),
    ) else {
        return;
    };
    let od = opaque_draw.read().id::<DrawLease>();
    let md = masked_draw.read().id::<DrawLease>();
    for b in &active.proof.buckets {
        let mut batch = b.batch.clone();
        batch.draw_function = if b.masked { md } else { od };
        let key = (batch.clone(), b.bin.clone());
        let exists = if b.masked {
            masked.non_mesh_items.get(&key)
        } else {
            opaque.non_mesh_items.get(&key)
        }
        .is_some_and(|items| items.entities.get(&b.main) == Some(&b.render));
        if exists {
            continue;
        }
        opaque.remove(b.main);
        masked.remove(b.main);
        let item = (b.render, b.main);
        if b.masked {
            masked.add(
                batch,
                b.bin.clone(),
                item,
                InputUniformIndex(0),
                BinnedRenderPhaseType::NonMesh,
            );
        } else {
            opaque.add(
                batch,
                b.bin.clone(),
                item,
                InputUniformIndex(0),
                BinnedRenderPhaseType::NonMesh,
            );
        }
    }
}

/// Installs the optional primary packet guard only when the backend and
/// handoff are available. The ordinary camera/renderer do not install it.
pub fn install_static_mesh_primary_steady(app: &mut App) -> bool {
    let Some(render) = app.get_sub_app_mut(RenderApp) else {
        return false;
    };
    if render
        .world()
        .contains_resource::<bevy_render::RenderExtractionGuard>()
    {
        return false;
    }
    render
        .insert_resource(bevy_render::RenderExtractionGuard(guard))
        .init_resource::<StaticMeshPrimarySteady>()
        .add_systems(
            bevy_render::RenderStartup,
            |mut state: ResMut<StaticMeshPrimarySteady>| *state = default(),
        )
        .add_render_command::<Opaque3dDeferred, DrawLease>()
        .add_render_command::<AlphaMask3dDeferred, DrawLease>()
        .add_systems(
            Render,
            queue_lease
                .in_set(RenderSystems::QueueMeshes)
                .after(crate::prepass::queue_prepass_material_meshes),
        );
    app.init_resource::<Trial>()
        .init_resource::<SourceWatch>()
        .add_systems(
            PostUpdate,
            propose.before(VisibilitySystems::CheckVisibility),
        );
    true
}
