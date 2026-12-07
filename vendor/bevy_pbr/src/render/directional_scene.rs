//! Directional arguments over the static scene's resident model and mesh rows.
//! Membership belongs to the physical shadow phase, after coverage substitution.
use super::*;
use crate::render::mesh::{
    AuthoredOpaqueShadowFamily, CompactShadowDrawKind, DirectionalGeometry, DirectionalIndexStream,
    ShadowLodTargets, StaticGpuSceneBudget, StaticGpuSceneEnabled,
    deferred_static::gpu_scene::buffer,
};
use bevy_ecs::entity::EntityHashMap;
use bevy_platform::collections::HashSet;
use bevy_render::{
    dedicated_memory::DedicatedGpuReservation,
    material_bind_groups::MaterialBindGroupIndex,
    mesh::allocator::MeshSlabId,
    render_asset::ExtractedAssets,
    render_phase::CachedRenderPipelinePhaseItem,
    render_resource::{Buffer, BufferUsages, DrawIndexedIndirectArgs, RenderPipelineId},
    renderer::{RenderAdapterInfo, RenderQueue},
    sync_world::MainEntityHashSet,
};
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Opt-in observation of encoded packed draws on one ordinary directional pass.
#[derive(Resource)]
pub struct DirectionalPackedDrawProbe {
    eye: Entity,
    light: Entity,
    cascade: u32,
    receipt: Mutex<Option<DirectionalPackedDrawReceipt>>,
}

impl DirectionalPackedDrawProbe {
    /// Install before rendering so the argument backing can be read back.
    pub fn new(eye: Entity, light: Entity, cascade: u32) -> Self {
        Self {
            eye,
            light,
            cascade,
            receipt: Mutex::new(None),
        }
    }

    pub fn take(&self) -> Option<DirectionalPackedDrawReceipt> {
        self.receipt.lock().unwrap().take()
    }

    fn matches(&self, world: &World, view: Entity) -> bool {
        world.get::<ExtractedView>(view).is_some_and(|view| {
            let view = view.retained_view_entity;
            view.main_entity.id() == self.light
                && view.auxiliary_entity.map(|eye| eye.id()) == Some(self.eye)
                && view.subview_index == self.cascade
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectionalPackedSubmission {
    Direct,
    Counted,
    DirectSequence,
}

pub struct DirectionalPackedRunReceipt {
    pub submission: DirectionalPackedSubmission,
    /// The five words of each indexed command after coalescing.
    pub commands: Vec<[u32; 5]>,
    pub count_offset: Option<u64>,
}

pub struct DirectionalPackedDrawReceipt {
    pub view: Entity,
    pub frame: u32,
    pub runs: Vec<DirectionalPackedRunReceipt>,
    /// Argument buffer and the length of its initialized packed records in bytes.
    pub arguments: Option<(Buffer, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Streams {
    Mesh {
        vertex: MeshSlabId,
        index: DirectionalIndexStream,
    },
    Compact {
        buffer: BufferId,
        index_offset: u64,
        kind: CompactShadowDrawKind,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RunKey {
    pipeline: CachedRenderPipelineId,
    model: BindGroupId,
    material: Option<u32>,
    streams: Streams,
    index16: bool,
}

struct Run {
    model: BindGroup,
    product: Option<Buffer>,
    members: MainEntityHashMap<RunMember>,
    commands: Vec<DrawIndexedIndirectArgs>,
    instances: u64,
    index_references: u64,
    dirty: bool,
    draws: Draws,
}

#[derive(Clone, Copy, Default)]
enum Draws {
    #[default]
    Direct,
    Counted {
        count_offset: u64,
        count: u32,
    },
}

#[derive(Default)]
struct EncodingSample {
    fallback_runs: u64,
    fallback_draws: u64,
    fallback_indices: u64,
    fallback_encode_ns: u64,
    single_draws: u64,
    counted_calls: u64,
    counted_commands: u64,
    unavailable_runs: u64,
    unavailable_commands: u64,
}

struct RunMember {
    #[cfg(feature = "render-debug")]
    product: (&'static str, Option<usize>),
    args: DrawIndexedIndirectArgs,
    visible: bool,
}

struct Member {
    run: Option<RunKey>,
    batch: crate::ShadowBatchSetKey,
    render: Entity,
    visible: bool,
    source: AssetId<Mesh>,
    target: AssetId<Mesh>,
    demands: SmallVec<[crate::CompactShadowKey; 2]>,
}

impl Member {
    fn mesh_dependencies(&self) -> SmallVec<[AssetId<Mesh>; 4]> {
        let mut meshes = SmallVec::new();
        meshes.push(self.source);
        for mesh in core::iter::once(self.target).chain(self.demands.iter().map(|key| key.mesh)) {
            if !meshes.contains(&mesh) {
                meshes.push(mesh);
            }
        }
        meshes
    }
}

fn delta_keys<'a, K: Copy + Eq + Hash, V: PartialEq>(
    old: &'a HashMap<K, V>,
    new: &'a HashMap<K, V>,
) -> impl Iterator<Item = K> + 'a {
    old.iter()
        .filter_map(|(&key, value)| (new.get(&key) != Some(value)).then_some(key))
        .chain(new.keys().filter(|key| !old.contains_key(*key)).copied())
}

fn map_delta<K: Copy + Eq + Hash, V: PartialEq>(
    old: &HashMap<K, V>,
    new: &HashMap<K, V>,
    out: &mut HashSet<K>,
) {
    out.extend(delta_keys(old, new));
}

struct Arguments {
    buffer: Buffer,
    capacity: u64,
    _charge: DedicatedGpuReservation,
}

#[derive(Default)]
struct View {
    phase: Option<u64>,
    members: MainEntityHashMap<Member>,
    meshes: HashMap<AssetId<Mesh>, MainEntityHashSet>,
    demands: HashMap<crate::CompactShadowKey, usize>,
    runs: BTreeMap<RunKey, Run>,
    fallback: MainEntityHashSet,
    waiting: MainEntityHashSet,
    dirty: MainEntityHashSet,
    dependencies: MainEntityHashSet,
    lods: ShadowLodTargets,
    families: HashMap<AssetId<Mesh>, AuthoredOpaqueShadowFamily>,
    paired_indices: Vec<(AssetId<Mesh>, BufferId)>,
    paired_pipelines: Vec<(CachedRenderPipelineId, RenderPipelineId)>,
    compact_error: Option<(f64, bool)>,
    arguments: Option<Arguments>,
    packed: Vec<u32>,
    valid: bool,
    prepared: bool,
    index_references: u64,
    commands: usize,
}

#[derive(Default, Resource)]
pub(crate) struct DirectionalScene {
    views: EntityHashMap<View>,
    compact_changes: HashSet<AssetId<Mesh>>,
    compact_pipelines: Vec<(CachedRenderPipelineId, RenderPipelineId)>,
}

type ShadowViews = QueryState<
    (Entity, &'static ExtractedView),
    (
        With<NoIndirectDrawing>,
        With<crate::DirectionalShadowLayer>,
        Without<OcclusionCulling>,
    ),
>;

pub(crate) fn prepare(world: &mut World, mut views: Local<Option<ShadowViews>>) {
    let detailed = tracing::enabled!(target: "bevy_pbr::directional_work", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    if !world.contains_resource::<ViewBinnedRenderPhases<Shadow>>() {
        return;
    }
    let mut changes = world.resource_scope(|world, mut state: Mut<DirectionalScene>| {
        if let Some(mut compact) = world.get_resource_mut::<crate::CompactShadowGeometry>() {
            compact.drain_directional_selection_changes(&mut state.compact_changes);
        }
        core::mem::take(&mut state.compact_changes)
    });
    if !world.contains_resource::<StaticGpuSceneEnabled>() {
        changes.clear();
        world.resource_mut::<DirectionalScene>().compact_changes = changes;
        return;
    }
    // The DX12 counted command signature does not supply the base instance
    // used by the shadow vertex shader. These commands already live on the CPU.
    let counted = world.resource::<RenderAdapterInfo>().backend != wgpu_types::Backend::Dx12;
    let views = views.get_or_insert_with(|| world.query_filtered());
    let current: EntityHashMap<_> = views
        .iter(world)
        .map(|(entity, view)| (entity, view.retained_view_entity))
        .collect();
    let Some(budget) = world
        .get_resource::<StaticGpuSceneBudget>()
        .map(|budget| budget.0.clone())
    else {
        return;
    };
    let statistics =
        tracing::enabled!(target: "bevy_pbr::directional_gpu_scene", tracing::Level::DEBUG);
    let started = statistics.then(std::time::Instant::now);
    let mut update_work = std::time::Duration::ZERO;
    let mut pack_work = std::time::Duration::ZERO;
    let mut demand_work = std::time::Duration::ZERO;
    #[cfg(feature = "trace")]
    let _span = tracing::info_span!("prepare directional GPU scene").entered();
    world.resource_scope(|world, mut state: Mut<DirectionalScene>| {
      world.resource_scope(|world, mut phases: Mut<ViewBinnedRenderPhases<Shadow>>| {
        let state = &mut *state;
        let under_pressure = budget.pressure() != 0;
        let cache = world.resource::<PipelineCache>();
        let allocator = world.resource::<MeshAllocator>();
        let compact = world.get_resource::<crate::CompactShadowGeometry>();
        let mut pipelines: Vec<_> = compact.into_iter()
            .flat_map(|compact| compact.ready_directional_pipelines(cache)).collect();
        pipelines.sort_unstable();
        let compact_pipelines_changed = state.compact_pipelines != pipelines;
        state.compact_pipelines = pipelines;
        state.views.retain(|view, _| current.contains_key(view) && !under_pressure);
        for (view, retained) in current {
            let Some(phase) = phases.get_mut(&retained) else {
                state.views.remove(&view);
                continue;
            };
            let Some(draws) = OpaqueDraws::for_stock_phase(world, view) else {
                state.views.remove(&view);
                continue;
            };
            let Some(bindings) = RigidShadowReplay::new(world, view) else {
                state.views.remove(&view);
                continue;
            };
            if !draws.preprocessing_ready || under_pressure
                || (compact.is_some() && draws.compact.is_none())
            {
                state.views.remove(&view);
                continue;
            }
            let scene = state.views.entry(view).or_default();
            let update_started = detailed.map(|_| std::time::Instant::now());
            let changed = scene.update(
                world, phase, &draws, &bindings, allocator,
                &changes, compact_pipelines_changed,
            );
            if let Some(update_started) = update_started {
                update_work += update_started.elapsed();
            }
            if changed || !scene.valid {
                let pack_started = detailed.map(|_| std::time::Instant::now());
                scene.pack(counted);
                scene.valid = scene.upload(world, &budget);
                if let Some(pack_started) = pack_started {
                    pack_work += pack_started.elapsed();
                }
            }
            if let Some(compact) = draws.compact {
                let demand_started = detailed.map(|_| std::time::Instant::now());
                compact.demand_directional(scene.demands.keys().copied());
                if let Some(demand_started) = demand_started {
                    demand_work += demand_started.elapsed();
                }
            }
            scene.prepared = scene.valid;
            if statistics {
                tracing::debug!(target: "bevy_pbr::directional_gpu_scene",
                    frame = world.resource::<FrameCount>().0, ?view, cascade = retained.subview_index,
                    changed, candidates = scene.members.len(), runs = scene.runs.len(),
                    commands = scene.commands, index_references = scene.index_references,
                    fallback = scene.fallback.len(), packed_bytes = scene.packed.len() * 4,
                    backing_bytes = scene.arguments.as_ref().map_or(0, |args| args.capacity),
                    "directional GPU scene commands");
            }
        }
        budget.fence_retired(world.resource::<RenderQueue>());
        changes.clear();
        state.compact_changes = changes;
      });
    });
    if let Some(started) = started {
        tracing::debug!(target: "bevy_pbr::directional_gpu_scene",
            frame = world.resource::<FrameCount>().0,
            prepare_us = started.elapsed().as_micros() as u64,
            "directional GPU scene preparation");
    }
    if let Some(detailed) = detailed {
        tracing::debug!(target: "bevy_pbr::directional_work", frame = world.resource::<FrameCount>().0,
            update_us = update_work.as_micros() as u64, pack_upload_us = pack_work.as_micros() as u64,
            demand_us = demand_work.as_micros() as u64,
            total_us = detailed.elapsed().as_micros() as u64, "prepare directional submissions");
    }
}

impl View {
    fn update(
        &mut self,
        world: &World,
        phase: &mut BinnedRenderPhase<Shadow>,
        draws: &OpaqueDraws<'_>,
        bindings: &RigidShadowReplay<'_>,
        allocator: &MeshAllocator,
        compact_changes: &HashSet<AssetId<Mesh>>,
        compact_pipelines_changed: bool,
    ) -> bool {
        if self.phase != Some(phase.identity()) {
            *self = Self::default();
            self.phase = Some(phase.identity());
            self.dirty.extend(phase.external_entities());
        }
        let view = draws.view;
        let cache = draws.pipelines.unwrap();
        let mut changed_meshes = compact_changes.clone();
        let stock_lods = ShadowLodTargets::default();
        let stock_families = HashMap::default();
        let (lods, families) = draws.lods.map_or((&stock_lods, &stock_families), |lods| {
            lods.directional_selection(view)
        });
        map_delta(&self.lods.meshes, &lods.meshes, &mut changed_meshes);
        map_delta(
            &self.lods.opaque_casters,
            &lods.opaque_casters,
            &mut changed_meshes,
        );
        map_delta(
            &self.lods.generated_error,
            &lods.generated_error,
            &mut changed_meshes,
        );
        self.dependencies
            .extend(delta_keys(&self.lods.groups, &lods.groups));
        if self.lods.opaque_world_error != lods.opaque_world_error {
            changed_meshes.extend(self.families.keys().chain(families.keys()).copied());
        } else {
            map_delta(&self.families, families, &mut changed_meshes);
        }
        if self.lods != *lods {
            self.lods.clone_from(lods);
        }
        if self.families != *families {
            self.families.clone_from(families);
        }

        let (mut indices, mut pipelines) = draws.cards.map_or_else(Default::default, |cards| {
            cards.directional_selection(view, cache)
        });
        indices.sort_unstable();
        pipelines.sort_unstable();
        if self.paired_indices != indices || self.paired_pipelines != pipelines {
            changed_meshes.extend(
                self.paired_indices
                    .iter()
                    .chain(&indices)
                    .map(|&(mesh, _)| mesh),
            );
            self.paired_indices = indices;
            self.paired_pipelines = pipelines;
        }
        if let Some(compact) = draws.compact {
            let error = compact.directional_error(view);
            if self.compact_error != error {
                self.compact_error = error;
                changed_meshes.extend(compact.generated_directional_meshes());
            }
        }
        if compact_pipelines_changed {
            self.dependencies.extend(self.members.keys().copied());
        }
        for mesh in changed_meshes {
            if let Some(members) = self.meshes.get(&mesh) {
                self.dependencies.extend(members.iter().copied());
            }
        }
        self.dirty.extend(phase.drain_external_changes());
        self.dependencies.extend(
            draws
                .models
                .unwrap()
                .rigid_row_changes()
                .iter()
                .copied()
                .filter(|entity| self.members.contains_key(entity)),
        );
        let meshes = draws.meshes.unwrap();
        let extracted = world.resource::<ExtractedAssets<RenderMesh>>();
        for id in meshes
            .changed_ids()
            .chain(extracted.modified.iter().copied())
        {
            if let Some(members) = self.meshes.get(&id) {
                self.dependencies.extend(members.iter().copied());
            }
        }
        self.dependencies.extend(
            self.waiting
                .iter()
                .filter(|&&main| {
                    phase.external_item(main).is_some_and(|item| {
                        cache.get_render_pipeline(item.cached_pipeline()).is_some()
                    })
                })
                .copied(),
        );
        self.dirty.extend(self.dependencies.iter().copied());
        let mut dirty = core::mem::take(&mut self.dirty);
        let mut changed = false;
        for main in dirty.drain() {
            let item = phase.external_item(main);
            if !self.dependencies.contains(&main) {
                match item.as_ref() {
                    None => {
                        changed |= self.set_visible(main, false);
                        continue;
                    }
                    Some(item)
                        if self.members.get(&main).is_some_and(|member| {
                            member.render == item.entity()
                                && member.source.untyped() == item.bin_key.asset_id
                                && member.batch == item.batch_set_key
                        }) =>
                    {
                        changed |= self.set_visible(main, true);
                        continue;
                    }
                    Some(_) => {}
                }
            }
            changed |= self.remove(main);
            let Some(item) = item else {
                continue;
            };
            let Ok(source) = item.bin_key.asset_id.try_typed::<Mesh>() else {
                continue;
            };
            let mut member = Member {
                run: None,
                batch: item.batch_set_key.clone(),
                render: item.entity(),
                visible: true,
                source,
                target: source,
                demands: SmallVec::new(),
            };
            let stock = item.cached_pipeline();
            if let Some(pipeline) = cache.get_render_pipeline(stock) {
                if let Some((command, rows)) =
                    bindings.stock_command_with_demand(draws, &item, pipeline, |key| {
                        member.demands.push(key);
                    })
                {
                    member.target = command.geometry.mesh_id();
                    if let Some(draw) = command.geometry.directional_draw(stock, allocator, rows) {
                        let (streams, product) = match draw.geometry {
                            DirectionalGeometry::Mesh {
                                vertex,
                                index,
                                product,
                            } => (Streams::Mesh { vertex, index }, product),
                            DirectionalGeometry::Compact {
                                buffer,
                                index_offset,
                                kind,
                            } => (
                                Streams::Compact {
                                    buffer: buffer.id(),
                                    index_offset,
                                    kind,
                                },
                                Some(buffer),
                            ),
                        };
                        let key = RunKey {
                            pipeline: draw.pipeline,
                            model: command.model.id(),
                            material: item.batch_set_key.material_bind_group_index,
                            streams,
                            index16: draw.format == IndexFormat::Uint16,
                        };
                        let run = self.runs.entry(key).or_insert_with(|| Run {
                            model: command.model.clone(),
                            product: product.cloned(),
                            members: MainEntityHashMap::default(),
                            commands: Vec::new(),
                            instances: 0,
                            index_references: 0,
                            dirty: false,
                            draws: Draws::Direct,
                        });
                        run.members.insert(
                            main,
                            RunMember {
                                #[cfg(feature = "render-debug")]
                                product: command.geometry.capture_tier(),
                                args: draw.args,
                                visible: true,
                            },
                        );
                        run.dirty = true;
                        member.run = Some(key);
                        changed = true;
                    }
                }
            } else {
                self.waiting.insert(main);
            }
            if member.run.is_none() {
                self.fallback.insert(main);
            }
            for mesh in member.mesh_dependencies() {
                self.meshes.entry(mesh).or_default().insert(main);
            }
            update_demands(&mut self.demands, &member.demands, true);
            self.members.insert(main, member);
        }
        self.dirty = dirty;
        self.dependencies.clear();
        changed
    }

    // A visibility delta can leave a current model and mesh allocation behind.
    // Only dependency changes or pressure revoke those dormant arguments.
    fn set_visible(&mut self, main: MainEntity, visible: bool) -> bool {
        let Some(member) = self.members.get_mut(&main) else {
            return false;
        };
        if member.visible == visible {
            return false;
        }
        member.visible = visible;
        update_demands(&mut self.demands, &member.demands, visible);
        if let Some(key) = member.run {
            let run = self.runs.get_mut(&key).unwrap();
            run.members.get_mut(&main).unwrap().visible = visible;
            run.dirty = true;
            true
        } else {
            if visible {
                self.fallback.insert(main);
            } else {
                self.fallback.remove(&main);
            }
            false
        }
    }

    fn remove(&mut self, main: MainEntity) -> bool {
        let Some(member) = self.members.remove(&main) else {
            return false;
        };
        self.fallback.remove(&main);
        self.waiting.remove(&main);
        let meshes = member.mesh_dependencies();
        if member.visible {
            update_demands(&mut self.demands, &member.demands, false);
        }
        for mesh in meshes {
            let users = self.meshes.get_mut(&mesh).unwrap();
            users.remove(&main);
            if users.is_empty() {
                self.meshes.remove(&mesh);
            }
        }
        if let Some(key) = member.run {
            let run = self.runs.get_mut(&key).unwrap();
            run.members.remove(&main);
            run.dirty |= member.visible;
            if run.members.is_empty() {
                self.runs.remove(&key);
            }
            return member.visible;
        }
        false
    }

    fn pack(&mut self, counted: bool) {
        self.packed.clear();
        self.index_references = 0;
        self.commands = 0;
        for run in self.runs.values_mut() {
            if run.dirty {
                run.commands.clear();
                run.commands.extend(
                    run.members
                        .values()
                        .filter(|member| member.visible)
                        .map(|member| member.args),
                );
                run.commands.sort_unstable_by_key(|draw| {
                    (draw.first_index, draw.base_vertex, draw.first_instance)
                });
                let len = coalesce(&mut run.commands);
                run.commands.truncate(len);
                (run.instances, run.index_references) =
                    run.commands
                        .iter()
                        .fold((0, 0), |(instances, references), draw| {
                            let count = u64::from(draw.instance_count);
                            (
                                instances + count,
                                references + count * u64::from(draw.index_count),
                            )
                        });
                run.dirty = false;
            }
            let args = run.commands.as_slice();
            self.commands += args.len();
            self.index_references += run.index_references;
            run.draws = if counted && args.len() > 1 {
                let count_offset = self.packed.len() as u64 * 4;
                let count = args.len() as u32;
                self.packed.push(count);
                self.packed.extend_from_slice(bytemuck::cast_slice(args));
                Draws::Counted {
                    count_offset,
                    count,
                }
            } else {
                Draws::Direct
            };
        }
    }

    fn upload(
        &mut self,
        world: &World,
        budget: &bevy_render::dedicated_memory::DedicatedGpuBudget,
    ) -> bool {
        if self.packed.is_empty() {
            return true;
        }
        let device = world.resource::<RenderDevice>();
        let bytes = self.packed.len() as u64 * 4;
        if self
            .arguments
            .as_ref()
            .is_none_or(|args| args.capacity < bytes)
        {
            let max = device.limits().max_buffer_size;
            if bytes > max {
                return false;
            }
            let capacity = bytes.next_power_of_two().min(max);
            let Some(mut charge) = budget.reserve(capacity) else {
                return false;
            };
            charge.begin_allocation();
            let mut usage = BufferUsages::INDIRECT | BufferUsages::COPY_DST;
            if world.contains_resource::<DirectionalPackedDrawProbe>() {
                usage |= BufferUsages::COPY_SRC;
            }
            self.arguments = Some(Arguments {
                buffer: buffer(
                    device,
                    "directional scene indirect arguments",
                    capacity,
                    usage,
                ),
                capacity,
                _charge: charge,
            });
            self.arguments.as_mut().unwrap()._charge.confirm();
        }
        let args = self.arguments.as_ref().unwrap();
        world.resource::<RenderQueue>().write_buffer(
            &args.buffer,
            0,
            bytemuck::cast_slice(&self.packed),
        );
        true
    }
}

fn update_demands(
    demands: &mut HashMap<crate::CompactShadowKey, usize>,
    keys: &[crate::CompactShadowKey],
    visible: bool,
) {
    for &key in keys {
        if visible {
            *demands.entry(key).or_default() += 1;
        } else {
            let count = demands.get_mut(&key).unwrap();
            *count -= 1;
            if *count == 0 {
                demands.remove(&key);
            }
        }
    }
}

fn coalesce(args: &mut [DrawIndexedIndirectArgs]) -> usize {
    let mut end = 0;
    for index in 0..args.len() {
        let draw = args[index];
        if end > 0 {
            let earlier = &mut args[end - 1];
            if earlier.first_index == draw.first_index
                && earlier.index_count == draw.index_count
                && earlier.base_vertex == draw.base_vertex
                && earlier.first_instance + earlier.instance_count == draw.first_instance
            {
                earlier.instance_count += draw.instance_count;
                continue;
            }
        }
        args[end] = draw;
        end += 1;
    }
    end
}

impl Run {
    fn buffers<'a>(
        &'a self,
        streams: Streams,
        allocator: &'a MeshAllocator,
    ) -> Option<(&'a Buffer, &'a Buffer, u64)> {
        match streams {
            Streams::Mesh { vertex, index } => {
                let vertex = allocator.buffer_for_slab(vertex)?;
                let index = match index {
                    DirectionalIndexStream::Slab(index) => allocator.buffer_for_slab(index)?,
                    DirectionalIndexStream::Product(_) => self.product.as_ref()?,
                };
                Some((vertex, index, 0))
            }
            Streams::Compact { index_offset, .. } => {
                let buffer = self.product.as_ref()?;
                Some((buffer, buffer, index_offset))
            }
        }
    }
}

pub(super) fn record<'w>(
    world: &'w World,
    view: Entity,
    phase: &BinnedRenderPhase<Shadow>,
    pass: &mut TrackedRenderPass<'w>,
    bindings: &RigidShadowReplay<'w>,
) -> Option<Result<(), DrawError>> {
    let scene = world.get_resource::<DirectionalScene>()?.views.get(&view)?;
    if !scene.prepared {
        return None;
    }
    let standard = bindings
        .material_allocators
        .get(&TypeId::of::<StandardMaterial>())?;
    let cache = world.resource::<PipelineCache>();
    let allocator = world.resource::<MeshAllocator>();
    let mut unavailable = Vec::new();
    let mut compact_draws: [crate::CompactShadowStats; 2] = Default::default();
    let probe = world
        .get_resource::<DirectionalPackedDrawProbe>()
        .filter(|probe| probe.matches(world, view));
    let mut recorded = probe.map(|_| Vec::new());
    let mut encoding_sample = (tracing::enabled!(target: "bevy_pbr::directional_encoding", tracing::Level::DEBUG)
        && world.resource::<FrameCount>().0 % 16 == 0)
        .then(EncodingSample::default);
    for (key, run) in &scene.runs {
        if run.commands.is_empty() {
            continue;
        }
        let material = match key.material {
            Some(id) => standard
                .get(MaterialBindGroupIndex(id))
                .and_then(|slab| slab.bind_group()),
            None => Some(bindings.empty_group),
        };
        let Some(((vertex, index, index_offset), (pipeline, material))) = run
            .buffers(key.streams, allocator)
            .zip(cache.get_render_pipeline(key.pipeline).zip(material))
        else {
            if let Some(sample) = &mut encoding_sample {
                sample.unavailable_runs += 1;
                sample.unavailable_commands += run.commands.len() as u64;
            }
            unavailable.extend(
                run.members
                    .iter()
                    .filter_map(|(&main, member)| member.visible.then_some(main)),
            );
            continue;
        };
        bindings.bind(pass, key.pipeline, pipeline, &run.model, material);
        let vertex = if index_offset == 0 {
            vertex.slice(..)
        } else {
            vertex.slice(..index_offset)
        };
        pass.set_vertex_buffer(0, vertex);
        pass.set_index_buffer(
            index.slice(index_offset..),
            if key.index16 {
                IndexFormat::Uint16
            } else {
                IndexFormat::Uint32
            },
        );
        match run.draws {
            Draws::Direct => {
                let fallback_started = (encoding_sample.is_some() && run.commands.len() > 1)
                    .then(std::time::Instant::now);
                for draw in &run.commands {
                    pass.draw_indexed(
                        draw.first_index..draw.first_index + draw.index_count,
                        draw.base_vertex,
                        draw.first_instance..draw.first_instance + draw.instance_count,
                    );
                }
                if let Some(sample) = &mut encoding_sample {
                    if let Some(started) = fallback_started {
                        sample.fallback_encode_ns += started.elapsed().as_nanos() as u64;
                        sample.fallback_runs += 1;
                        sample.fallback_draws += run.commands.len() as u64;
                        sample.fallback_indices += run.index_references;
                    } else {
                        sample.single_draws += 1;
                    }
                }
            }
            Draws::Counted {
                count_offset,
                count,
            } => {
                let arguments = &scene.arguments.as_ref().unwrap().buffer;
                pass.multi_draw_indexed_indirect_count(
                    arguments,
                    count_offset + 4,
                    arguments,
                    count_offset,
                    count,
                );
                if let Some(sample) = &mut encoding_sample {
                    sample.counted_calls += 1;
                    sample.counted_commands += u64::from(count);
                }
            }
        }
        #[cfg(feature = "render-debug")]
        if let Some(receipt) = pass.submitted_geometry() {
            // The CPU-packed arguments are immutable for this call. Visible
            // members are the exact inputs of pack(), before adjacent spans merge.
            let models = world.resource::<crate::StaticMeshInstanceBuffers>();
            receipt.draws.extend(run.members.iter().filter(|(_, group)| group.visible).map(|(&entity, group)| {
                let member = &scene.members[&entity];
                let (owner, lod) = group.product;
                let rows = group.args.first_instance..group.args.first_instance + group.args.instance_count;
                // The compact reader validated every authored position against
                // the same source envelope used to build the group's cull box.
                let group_bounds = (owner == "compact_authored").then(|| {
                    models.diagnostic_authored_group_bounds(entity, member.source, &run.model, &rows)
                }).flatten();
                bevy_render::render_phase::SubmittedMesh {
                    entity, source: member.source, emitted: member.target, owner,
                    ownership: bevy_render::render_phase::GeometryOwnership::StaticModel,
                    rows,
                    index_count: group.args.index_count, vertex_count: 0, generation: None, lod,
                    group_bounds,
                    rigid_bounds_issue: None,
                }
            }));
            receipt.cpu_packed_commands += run.commands.len() as u64;
        }
        if let Some(recorded) = recorded.as_mut() {
            let (submission, count_offset) = match run.draws {
                Draws::Direct if run.commands.len() == 1 => {
                    (DirectionalPackedSubmission::Direct, None)
                }
                Draws::Direct => (DirectionalPackedSubmission::DirectSequence, None),
                Draws::Counted { count_offset, .. } => {
                    (DirectionalPackedSubmission::Counted, Some(count_offset))
                }
            };
            recorded.push(DirectionalPackedRunReceipt {
                submission,
                count_offset,
                commands: run.commands.iter().map(|draw| [
                    draw.index_count,
                    draw.instance_count,
                    draw.first_index,
                    draw.base_vertex as u32,
                    draw.first_instance,
                ]).collect(),
            });
        }
        if let Streams::Compact { kind, .. } = key.streams {
            let stats = &mut compact_draws[kind.layout as usize];
            let draws = run.commands.len() as u64;
            stats.draws += draws;
            stats.instances += run.instances;
            stats.indices += run.index_references;
            if kind.generated {
                stats.generated_draws += draws;
                stats.generated_indices += run.index_references;
            }
            if kind.opaque_alternate {
                stats.opaque_alternate_draws += draws;
            }
        }
    }
    if let Some((probe, runs)) = probe.zip(recorded) {
        let arguments = scene.arguments.as_ref()
            .filter(|_| !scene.packed.is_empty())
            .map(|args| (args.buffer.clone(), scene.packed.len() as u64 * 4));
        *probe.receipt.lock().unwrap() = Some(DirectionalPackedDrawReceipt {
            view,
            frame: world.resource::<FrameCount>().0,
            runs,
            arguments,
        });
    }
    if let Some(compact) = world.get_resource::<crate::CompactShadowGeometry>() {
        compact.record_directional_draws(view, compact_draws);
    }
    if let Some(sample) = encoding_sample
        && let Some(extracted) = world.get::<ExtractedView>(view)
    {
        let retained = extracted.retained_view_entity;
        tracing::debug!(target: "bevy_pbr::directional_encoding",
            frame = world.resource::<FrameCount>().0, view = ?view,
            eye = ?retained.auxiliary_entity, light = ?retained.main_entity,
            cascade = retained.subview_index,
            fallback_runs = sample.fallback_runs, fallback_draws = sample.fallback_draws,
            fallback_indices = sample.fallback_indices, fallback_encode_ns = sample.fallback_encode_ns,
            single_draws = sample.single_draws,
            counted_calls = sample.counted_calls, counted_commands = sample.counted_commands,
            unavailable_runs = sample.unavailable_runs, unavailable_commands = sample.unavailable_commands,
            "directional GPU scene encoding");
    }
    Some(phase.render_external(
        pass,
        world,
        view,
        scene.fallback.iter().copied().chain(unavailable),
    ))
}
