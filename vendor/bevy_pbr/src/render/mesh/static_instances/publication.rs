//! Time-sliced publication for compatible, already drawn rigid meshes.
//! The main entity owns the old mesh until the render world has queued the
//! new model range and changed the identity consumed by all view phases.
use super::*;
use alloc::collections::{BTreeSet, VecDeque};
use bevy_app::{App, Plugin};
use bevy_asset::Handle;
use bevy_platform::time::Instant;
use bevy_render::{
    ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems, camera::DirtySpecializations,
};
use core::time::Duration;

pub struct StaticLodUploadBudget(pub Duration);

impl Plugin for StaticLodUploadBudget {
    fn build(&self, app: &mut App) {
        app.init_resource::<StaticMeshLodRequests>();
        app.sub_app_mut(RenderApp)
            .insert_resource(Publisher::new(self.0))
            .add_systems(
                ExtractSchedule,
                exchange.before(MeshExtractionSystems).before(extract),
            )
            .add_systems(
                Render,
                publish
                    .in_set(RenderSystems::PrepareMeshes)
                    .after_weak(collect_meshes_for_gpu_building),
            );
    }
}

/// The game keeps this token only while it still wants the queued target.
pub struct StaticLodTicket {
    pub sequence: u64,
    target: Arc<Handle<Mesh>>,
}

impl StaticLodTicket {
    pub fn mesh(&self) -> AssetId<Mesh> {
        self.target.id()
    }
}

struct Request {
    entity: Entity,
    target: Weak<Handle<Mesh>>,
    urgent: bool,
    ticket: u64,
    since: Instant,
}

/// A committed change remains observable even after its request was revoked.
pub struct StaticLodReceipt {
    pub entity: Entity,
    pub sequence: u64,
    pub outcome: StaticLodOutcome,
}

pub enum StaticLodOutcome {
    Published(Handle<Mesh>),
    Ordinary(Handle<Mesh>),
    Cancelled,
}

impl Request {
    fn receipt(&self, outcome: StaticLodOutcome) -> StaticLodReceipt {
        StaticLodReceipt {
            entity: self.entity,
            sequence: self.ticket,
            outcome,
        }
    }
}

#[derive(Resource, Default)]
pub struct StaticMeshLodRequests {
    next: u64,
    requests: [VecDeque<Request>; 2],
    receipts: Vec<StaticLodReceipt>,
}

impl StaticMeshLodRequests {
    pub fn request(
        &mut self,
        entity: Entity,
        target: Handle<Mesh>,
        urgent: bool,
    ) -> StaticLodTicket {
        self.next = self
            .next
            .checked_add(1)
            .expect("static LOD request sequence");
        let target = Arc::new(target);
        self.requests[usize::from(!urgent)].push_back(Request {
            entity,
            target: Arc::downgrade(&target),
            ticket: self.next,
            since: Instant::now(),
            urgent,
        });
        StaticLodTicket {
            sequence: self.next,
            target,
        }
    }

    pub fn receipts(&mut self) -> impl Iterator<Item = StaticLodReceipt> + '_ {
        self.receipts.drain(..)
    }
}

struct Applied {
    entity: Entity,
    from: AssetId<Mesh>,
    target: Handle<Mesh>,
    ticket: u64,
}

#[derive(Default)]
struct Packets {
    queue: VecDeque<VecDeque<Request>>,
    // Waiting targets rotate behind unexamined work. Only packet heads are
    // indexed to retain the exact oldest issue time without scanning the queue.
    heads: BTreeSet<(Instant, u64)>,
}

impl Packets {
    fn push(&mut self, packet: VecDeque<Request>) {
        if let Some(first) = packet.front() {
            self.heads.insert((first.since, first.ticket));
            self.queue.push_back(packet);
        }
    }

    fn front(&self) -> Option<&Request> {
        self.queue.front()?.front()
    }

    fn pop(&mut self) -> Request {
        let packet = self.queue.front_mut().expect("nonempty packet");
        let request = packet.pop_front().expect("nonempty packet");
        self.heads.remove(&(request.since, request.ticket));
        if let Some(first) = packet.front() {
            self.heads.insert((first.since, first.ticket));
        } else {
            self.queue.pop_front();
        }
        request
    }
}

#[derive(Resource)]
pub(in crate::render::mesh) struct Publisher {
    budget: Duration,
    // Only one live target per draw. A priority boost may leave a revoked weak ticket.
    packets: [Packets; 2],
    pending: usize,
    next_after_blocked: Option<usize>,
    applied: Vec<Applied>,
    finished: Vec<StaticLodReceipt>,
    exchange_cpu: Duration,
    pub(super) stats: StaticMeshUploadStats,
}

impl Publisher {
    fn new(budget: Duration) -> Self {
        Self {
            budget,
            packets: default(),
            pending: 0,
            next_after_blocked: None,
            applied: default(),
            finished: default(),
            exchange_cpu: Duration::ZERO,
            stats: default(),
        }
    }

    fn lane(&self) -> Option<usize> {
        let front = |i: usize| self.packets[i].front();
        if let Some(lane) = self.next_after_blocked
            && front(lane).is_some()
        {
            return Some(lane);
        }
        match (front(0), front(1)) {
            (None, None) => None,
            (None, Some(_)) => Some(1),
            (Some(_), None) => Some(0),
            (Some(urgent), Some(ordinary)) => {
                // A retirement may pass recent work; continuous retirements
                // must still let older ordinary replacements drain.
                Some(usize::from(
                    urgent.since.saturating_duration_since(ordinary.since)
                        > Duration::from_millis(250),
                ))
            }
        }
    }

    fn front(&self) -> Option<&Request> {
        self.packets[self.lane()?].front()
    }

    fn pop(&mut self) -> Request {
        let lane = self.lane().expect("nonempty publication queue");
        if self.next_after_blocked == Some(lane) {
            self.next_after_blocked = None;
        }
        let request = self.packets[lane].pop();
        self.pending -= 1;
        request
    }

    fn blocked(&mut self, request: Request, retry: &mut [VecDeque<Request>; 2]) {
        let lane = usize::from(!request.urgent);
        self.next_after_blocked = Some(1 - lane);
        retry[lane].push_back(request);
    }

    fn oldest(&self) -> Duration {
        self.packets
            .iter()
            .filter_map(|packets| packets.heads.first().map(|(since, _)| *since))
            .min()
            .map_or(Duration::ZERO, |since| since.elapsed())
    }

    fn cancel(&mut self, request: Request) {
        self.stats.lod_cancelled += 1;
        self.finished
            .push(request.receipt(StaticLodOutcome::Cancelled));
    }
}

fn install_applied(world: &mut World, ack: Applied) -> StaticLodReceipt {
    let outcome = if world.get::<StaticMeshInstances>(ack.entity).is_some()
        && let Some(mut mesh) = world.get_mut::<Mesh3d>(ack.entity)
        && (mesh.id() == ack.from || mesh.id() == ack.target.id())
    {
        if mesh.id() != ack.target.id() {
            mesh.0 = ack.target.clone();
        }
        StaticLodOutcome::Published(ack.target)
    } else {
        StaticLodOutcome::Cancelled
    };
    StaticLodReceipt {
        entity: ack.entity,
        sequence: ack.ticket,
        outcome,
    }
}

fn may_begin(spent: Duration, budget: Duration, attempted: bool) -> bool {
    !attempted || spent < budget
}

fn exchange(mut main: ResMut<MainWorld>, mut publisher: ResMut<Publisher>) {
    let start = Instant::now();
    let p = &mut *publisher;
    // Complete the previous frame's commits before stock mesh extraction.
    // Requests made by the main update during that render are the next packet.
    main.resource_scope(|world, mut inbox: Mut<StaticMeshLodRequests>| {
        inbox.receipts.append(&mut p.finished);
        inbox
            .receipts
            .extend(p.applied.drain(..).map(|ack| install_applied(world, ack)));
        for (incoming, packets) in inbox.requests.iter_mut().zip(&mut p.packets) {
            if !incoming.is_empty() {
                p.pending += incoming.len();
                packets.push(core::mem::take(incoming));
            }
        }
    });
    p.exchange_cpu = start.elapsed();
}

#[derive(bevy_ecs::system::SystemParam)]
struct AssetsForPublication<'w> {
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    material_instances: Res<'w, RenderMaterialInstances>,
    allocator: Res<'w, MeshAllocator>,
    fallback: Res<'w, MeshMetadataFallbackBuffer>,
    device: Res<'w, RenderDevice>,
    pipeline: Res<'w, MeshPipeline>,
    cache: Res<'w, PipelineCache>,
}

fn compatible(source: &RenderMesh, target: &RenderMesh) -> bool {
    source.indexed()
        && target.indexed()
        && source.layout == target.layout
        && source.key_bits.bits() == target.key_bits.bits()
        && !source.has_morph_targets()
        && !target.has_morph_targets()
        && !source.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
        && !source.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
}

struct Member {
    ack: Applied,
    prepared: Prepared,
    gpu_input: Option<(u32, MeshInputUniform)>,
}

type Inputs = gpu_preprocessing::BatchedInstanceBuffers<MeshUniform, MeshInputUniform>;

fn prepare_member(
    entity: MainEntity,
    target: AssetId<Mesh>,
    target_binding: ResolvedBinding,
    group: &Group,
    page: &mut Page,
    assets: &AssetsForPublication,
    instances: &RenderMeshInstances,
    inputs: Option<&Inputs>,
) -> Option<(Prepared, Option<(u32, MeshInputUniform)>)> {
    let from = group.source.mesh?;
    let material = group.source.material?;
    // Invisible entities have neither a material nor a mesh in Bevy's
    // extracted instance maps. Their static group still owns a ready range.
    let effective = instances.mesh_asset_id(entity);
    let material_instance = assets.material_instances.mesh_material(entity);
    if material_instance.is_some_and(|id| id != material.untyped())
        || (effective.is_some() && material_instance.is_none())
    {
        return None;
    }
    let original = assets.meshes.get(from)?;
    let next = assets.meshes.get(target)?;
    if !compatible(original, next) {
        return None;
    }
    let resolve = |mesh| {
        resolve_binding(
            mesh,
            material,
            &assets.meshes,
            &assets.materials,
            &assets.allocator,
            &assets.fallback,
        )
    };
    if group.prepared.as_ref().ok()?.key != resolve(from)?.key {
        return None;
    }
    if effective.is_some_and(|id| id != from) {
        return None;
    }
    // GPU preprocessing has a separate input record, including in a direct
    // view. Keep it coherent with the shared mesh identity before Queue.
    let gpu_input = if let RenderMeshInstances::GpuBuilding(table) = instances
        && let Some(instance) = table.get(&entity)
    {
        let idx = instance.gpu_specific.current_uniform_index();
        // A live table entry owns its index. remove_mesh_input_uniform removes
        // that entry before freeing the slot. Avoid a linear free-list scan.
        let mut uniform = inputs?.current_input_buffer.get_unchecked(idx);
        MeshInputGeometry::resolve(&assets.allocator, target).apply(&mut uniform);
        Some((idx, uniform))
    } else {
        None
    };
    let bind_group = page_binding(
        &mut page.bindings,
        page.buffer.as_ref()?,
        &target_binding.metadata,
        &assets.pipeline,
        &assets.device,
        &assets.cache,
    );
    Some((
        Prepared {
            key: target_binding.key,
            bind_group,
        },
        gpu_input,
    ))
}

#[derive(Default)]
struct Run {
    members: Vec<Member>,
    encoding: UniformEncoding,
    retry: [VecDeque<Request>; 2],
}

#[expect(
    clippy::too_many_arguments,
    reason = "Publish the mesh identity, model range and preprocessing input together before specialization"
)]
fn publish(
    mut p: ResMut<Publisher>,
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    assets: AssetsForPublication,
    queue: Res<RenderQueue>,
    mut render_instances: ResMut<RenderMeshInstances>,
    mut inputs: Option<ResMut<Inputs>>,
    mut dirty: ResMut<DirtySpecializations>,
    mut run: Local<Run>,
) {
    let start = Instant::now();
    let p = &mut *p;
    p.stats = StaticMeshUploadStats::default();
    let stride = StaticMeshInstances::instance_stride();
    let max_instances = (MAX_UPLOAD_BYTES / stride) as u32;
    let mut attempted = false;
    let remaining = p.budget.saturating_sub(p.exchange_cpu);
    let admitted = |attempted| may_begin(start.elapsed(), remaining, attempted);
    while let Some(first) = p.front() {
        if !admitted(attempted) {
            break;
        }
        let Some(group) = buffers.groups.get(&MainEntity::from(first.entity)) else {
            attempted = true;
            let request = p.pop();
            p.cancel(request);
            continue;
        };
        let page_key = group.page;
        let offset = group.range.start;
        let mut end = offset;
        let run = &mut *run;
        run.encoding.begin(0);
        while let Some(next) = p.front() {
            if !admitted(attempted) {
                break;
            }
            let entity = next.entity.into();
            let Some(group) = buffers.groups.get(&entity) else {
                break;
            };
            if !run.members.is_empty()
                && (group.page != page_key
                    || group.range.start != end
                    || group.range.end - offset > max_instances)
            {
                break;
            }
            let request = p.pop();
            attempted = true;
            let Some(target) = request.target.upgrade() else {
                p.cancel(request);
                break;
            };
            let StaticMeshInstanceBuffers { groups, pages, .. } = &mut *buffers;
            let group = &groups[&entity];
            let Some(from) = group.source.mesh else {
                p.stats.lod_ordinary += 1;
                p.finished
                    .push(request.receipt(StaticLodOutcome::Ordinary((*target).clone())));
                break;
            };
            let ack = Applied {
                from,
                target: (*target).clone(),
                ticket: request.ticket,
                entity: request.entity,
            };
            if from == target.id() {
                p.applied.push(ack);
                break;
            }
            let binding = group.source.material.and_then(|material| {
                resolve_binding(
                    target.id(),
                    material,
                    &assets.meshes,
                    &assets.materials,
                    &assets.allocator,
                    &assets.fallback,
                )
            });
            let Some(binding) = binding else {
                // A transiently unavailable target must never displace a drawable source.
                p.blocked(request, &mut run.retry);
                break;
            };
            let Some((prepared, gpu_input)) = prepare_member(
                entity,
                target.id(),
                binding,
                group,
                pages.get_mut(&group.page).expect("extracted page"),
                &assets,
                &render_instances,
                inputs.as_deref(),
            ) else {
                p.stats.lod_ordinary += 1;
                p.finished
                    .push(request.receipt(StaticLodOutcome::Ordinary((*target).clone())));
                break;
            };
            run.encoding
                .append(&group.poses, &group.source, prepared.key);
            end = group.range.end;
            run.members.push(Member {
                ack,
                prepared,
                gpu_input,
            });
        }
        if run.members.is_empty() {
            continue;
        }
        let count = (end - offset) as usize;
        let encoded = run.encoding.encode(count, stride);
        let storage = buffers.pages[&page_key]
            .buffer
            .as_ref()
            .expect("validated active page");
        queue.write_buffer(storage, u64::from(offset) * stride, encoded);
        p.stats.write_calls += 1;
        p.stats.bytes += encoded.len() as u64;
        p.stats.mesh_source_bytes += encoded.len() as u64;
        p.stats.instances += count as u64;
        for member in run.members.drain(..) {
            let entity = member.ack.entity.into();
            let target = member.ack.target.id();
            let StaticMeshInstanceBuffers {
                groups,
                pages,
                bytes,
            } = &mut *buffers;
            let group = groups.get_mut(&entity).expect("published static group");
            group.source.mesh = Some(target);
            if tracing::enabled!(target: "mundus_static_pages", tracing::Level::DEBUG) {
                log_upload(
                    entity,
                    group,
                    &member.prepared,
                    &pages[&group.page],
                    stride,
                    *bytes,
                );
            }
            group.prepared = Ok(member.prepared);
            match &mut *render_instances {
                RenderMeshInstances::CpuBuilding(table) => {
                    if let Some(instance) = table.get(&entity) {
                        instance.set_mesh_asset_id(target);
                    }
                }
                RenderMeshInstances::GpuBuilding(table) => {
                    if let Some(instance) = table.get(&entity) {
                        let (index, input) = member.gpu_input.expect("validated GPU input");
                        inputs
                            .as_mut()
                            .expect("GPU builder")
                            .current_input_buffer
                            .set(index, input);
                        instance.set_mesh_asset_id(target);
                    }
                }
            }
            dirty.changed_renderables.insert(entity);
            p.stats.lod_published += 1;
            p.applied.push(member.ack);
        }
        if count > max_instances as usize {
            run.encoding = default();
        }
    }
    for (waiting, packets) in run.retry.iter_mut().zip(&mut p.packets) {
        if !waiting.is_empty() {
            p.pending += waiting.len();
            // Never let a temporarily absent target starve a ready one. Sort
            // only the requests actually probed within this frame's allowance.
            waiting.make_contiguous().sort_unstable_by_key(|r| r.ticket);
            packets.push(core::mem::take(waiting));
        }
    }
    let elapsed = start.elapsed() + p.exchange_cpu;
    p.stats.lod_prepare_cpu = elapsed;
    p.stats.lod_overrun = elapsed.saturating_sub(p.budget);
    p.stats.lod_write_calls = p.stats.write_calls;
    p.stats.lod_write_bytes = p.stats.bytes;
    p.stats.lod_pending = p.pending as u64;
    p.stats.lod_oldest_age = p.oldest();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_lod_only_commits_if_the_render_already_acquired_it() {
        let meshes = Assets::<Mesh>::default();
        let source = meshes.reserve_handle();
        let target = meshes.reserve_handle();
        let mut world = World::new();
        let entity = world
            .spawn((
                Mesh3d(source.clone()),
                StaticMeshInstances::new(vec![Affine3A::IDENTITY].into()).unwrap(),
            ))
            .id();
        let mut requests = StaticMeshLodRequests::default();
        let first = requests.request(entity, target.clone(), false);
        let never_started = requests.requests[1].pop_front().unwrap();
        drop(first);
        assert!(never_started.target.upgrade().is_none());
        assert_eq!(world.get::<Mesh3d>(entity).unwrap().id(), source.id());

        let second = requests.request(entity, target.clone(), true);
        let started = requests.requests[0].pop_front().unwrap();
        let acquired = started.target.upgrade().unwrap();
        let sequence = second.sequence;
        drop(second); // A concurrent demand reversal cannot undo an actual queue write.
        let applied = || Applied {
            entity,
            from: source.id(),
            target: (*acquired).clone(),
            ticket: sequence,
        };
        assert!(
            matches!(install_applied(&mut world, applied()).outcome, StaticLodOutcome::Published(h) if h.id() == target.id())
        );
        assert_eq!(world.get::<Mesh3d>(entity).unwrap().id(), target.id());
        world.entity_mut(entity).remove::<StaticMeshInstances>();
        assert!(matches!(
            install_applied(&mut world, applied()).outcome,
            StaticLodOutcome::Cancelled
        ));
        world.despawn(entity);
        assert!(matches!(
            install_applied(&mut world, applied()).outcome,
            StaticLodOutcome::Cancelled
        ));
    }

    #[test]
    fn a_waiting_packet_yields_to_ready_work_and_preserves_its_age() {
        let now = Instant::now();
        let request = |ticket, since| Request {
            ticket,
            since,
            entity: Entity::PLACEHOLDER,
            urgent: false,
            target: Weak::new(),
        };
        let mut packets = Packets::default();
        packets.push(VecDeque::from([request(1, now)]));
        packets.push(VecDeque::from([request(2, now + Duration::from_millis(2))]));
        let waiting = packets.pop();
        packets.push(VecDeque::from([waiting]));
        assert_eq!(packets.heads.first(), Some(&(now, 1)));
        assert_eq!(packets.pop().ticket, 2);
        assert_eq!(packets.pop().ticket, 1);
        assert!(packets.heads.is_empty());
    }

    #[test]
    fn older_unavailable_urgent_cannot_take_every_single_probe_frame() {
        let now = Instant::now();
        let mut p = Publisher::new(Duration::from_micros(1));
        let request = |ticket, since, urgent| Request {
            ticket,
            since,
            urgent,
            entity: Entity::PLACEHOLDER,
            target: Weak::new(),
        };
        p.packets[0].push(VecDeque::from([request(1, now, true)]));
        p.packets[1].push(VecDeque::from([request(
            2,
            now + Duration::from_secs(1),
            false,
        )]));
        p.pending = 2;
        let urgent = p.pop();
        assert_eq!(urgent.ticket, 1);
        let mut retry = Default::default();
        p.blocked(urgent, &mut retry);
        p.pending += retry[0].len();
        p.packets[0].push(core::mem::take(&mut retry[0]));
        // The deadline now admits only the first probe of the next frame.
        assert_eq!(p.pop().ticket, 2);
        assert_eq!(p.pop().ticket, 1);
    }

    #[test]
    fn render_allowance_charges_time_and_permits_one_indivisible_overrun() {
        let budget = Duration::from_micros(1500);
        for micros in [0, 10, 500, 1499] {
            assert!(may_begin(Duration::from_micros(micros), budget, true));
        }
        assert!(!may_begin(budget, budget, true));
        assert!(may_begin(budget * 3, budget, false));
        assert!(!may_begin(budget * 3, budget, true));
    }

    #[test]
    fn changing_geometry_preserves_the_other_gpu_preprocessing_inputs() {
        let mut input = MeshInputUniform {
            tag: 14,
            material_and_lightmap_bind_group_slot: 21,
            previous_input_index: 789,
            timestamp: 6,
            ..Default::default()
        };
        let expected = MeshInputUniform {
            first_vertex_index: 7,
            first_index_index: 9,
            index_count: 78,
            metadata_index: 4,
            ..input
        };
        MeshInputGeometry {
            first_vertex_index: 7,
            first_index_index: 9,
            index_count: 78,
            metadata_index: 4,
        }
        .apply(&mut input);
        assert_eq!(bytemuck::bytes_of(&input), bytemuck::bytes_of(&expected));
    }
}
