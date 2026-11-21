//! Direct, model-only PBR draws for repeated static opaque or alpha-masked meshes.
mod publication;
pub use publication::{
    StaticLodOutcome, StaticLodReceipt, StaticLodTicket, StaticLodUploadBudget,
    StaticMeshLodRequests,
};

use super::*;
use alloc::sync::Weak;
use bevy_camera::visibility::NoAutoAabb;
use bevy_math::Affine3A;
use bevy_render::erased_render_asset::ErasedRenderAssets;
use bevy_render::material_bind_groups::MaterialBindGroupSlot;

/// Immutable transforms in the entity's local coordinates for a direct, storage-backed draw.
///
/// Supply a local-space AABB enclosing every transformed mesh. Use with an opaque
/// or alpha-masked standard material and a rigid mesh without skinning, morph targets,
/// lightmaps or per-instance visibility ranges. Each participating view must use direct drawing.
#[derive(Component)]
#[require(NoAutoAabb, NoAutomaticBatching)]
pub struct StaticMeshInstances {
    poses: Arc<[Affine3A]>,
    page: Option<PageAssignment>,
}

struct PagePlan {
    count: u32,
}

struct PageAssignment {
    plan: Arc<PagePlan>,
    first: u32,
}

impl StaticMeshInstances {
    /// Constructs a nonempty draw with finite, invertible instance transforms.
    pub fn new(poses: Arc<[Affine3A]>) -> Option<Self> {
        if poses.is_empty()
            || u32::try_from(poses.len()).is_err()
            || poses.iter().any(|pose| {
                let d = pose.matrix3.determinant();
                !pose.is_finite() || !d.is_finite() || d == 0.0
            })
        {
            return None;
        }
        Some(Self { poses, page: None })
    }

    /// Ordered local-space transforms represented by this draw.
    pub fn transforms(&self) -> &[Affine3A] {
        &self.poses
    }

    /// Assigns consecutive whole groups to exact-size pages owned by this call.
    /// A group larger than `capacity` remains a standalone draw.
    pub fn assign_pages<'a>(groups: impl IntoIterator<Item = &'a mut Self>, capacity: u32) {
        fn finish(pending: &mut Vec<(&mut StaticMeshInstances, u32)>, count: u32) {
            if pending.is_empty() {
                return;
            }
            let plan = Arc::new(PagePlan { count });
            for (group, first) in pending.drain(..) {
                group.page = Some(PageAssignment {
                    plan: plan.clone(),
                    first,
                });
            }
        }

        let mut pending = Vec::new();
        let mut used = 0u32;
        for group in groups {
            let count = group.poses.len() as u32;
            if count > capacity {
                group.page = None;
                continue;
            }
            if used.checked_add(count).is_none_or(|end| end > capacity) {
                finish(&mut pending, used);
                used = 0;
            }
            pending.push((group, used));
            used += count;
        }
        finish(&mut pending, used);
    }

    /// Absolute instance indices within this draw's model storage binding.
    pub fn instance_range(&self) -> core::ops::Range<u32> {
        let first = self.page.as_ref().map_or(0, |page| page.first);
        first..first + self.poses.len() as u32
    }

    /// Total number of model uniforms owned by the page, including pending groups.
    pub fn page_instance_count(&self) -> u32 {
        self.page
            .as_ref()
            .map_or(self.poses.len() as u32, |page| page.plan.count)
    }

    /// Encoded bytes per element of the standard PBR mesh storage array.
    pub fn instance_stride() -> u64 {
        MeshUniform::min_size().get()
    }

    /// Largest page supported by the device's model storage binding.
    pub fn capacity(device: &RenderDevice) -> u32 {
        let limits = device.limits();
        if GpuArrayBuffer::<MeshUniform>::batch_size(&limits).is_some() {
            return 0;
        }
        let bytes = u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        (bytes / Self::instance_stride()).min(u64::from(u32::MAX)) as u32
    }
}

#[derive(PartialEq)]
struct Source {
    mesh: Option<AssetId<Mesh>>,
    material: Option<AssetId<StandardMaterial>>,
    transform: Affine3A,
    flags: u32,
    tag: Option<u32>,
}

#[derive(Clone, Copy, PartialEq)]
struct Binding {
    first_vertex: u32,
    metadata_index: Option<u32>,
    metadata_buffer: BufferId,
    material_slot: MaterialBindGroupSlot,
}

struct Prepared {
    key: Binding,
    bind_group: Arc<BindGroup>,
}

// Exclusive attribution across invalidations since the last write. The first
// applicable reason in this order wins, including across pending asset frames.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum UploadReason {
    Initial,
    PageRange,
    MeshSource,
    MaterialSource,
    OtherSource,
    Unavailable,
    BindingKey,
}

struct Group {
    poses: Arc<[Affine3A]>,
    source: Source,
    page: PageKey,
    range: core::ops::Range<u32>,
    prepared: Result<Prepared, UploadReason>,
}

impl Group {
    fn invalidate(&mut self, reason: UploadReason) {
        if matches!(&self.prepared, Err(old) if *old <= reason) {
            return;
        }
        self.prepared = Err(reason);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Ord, PartialOrd)]
enum PageKey {
    Room(usize),
    Standalone(MainEntity),
}

struct Page {
    // Keep the plan address unique for as long as it identifies this page.
    _plan: Option<Arc<PagePlan>>,
    count: u32,
    groups: usize,
    buffer: Option<Buffer>,
    bindings: HashMap<BufferId, Weak<BindGroup>>,
}

fn page_binding(
    bindings: &mut HashMap<BufferId, Weak<BindGroup>>,
    storage: &Buffer,
    metadata: &Buffer,
    pipeline: &MeshPipeline,
    device: &RenderDevice,
    cache: &PipelineCache,
) -> Arc<BindGroup> {
    let slot = bindings.entry(metadata.id()).or_default();
    slot.upgrade().unwrap_or_else(|| {
        let group = Arc::new(pipeline.mesh_layouts.model_only(
            device,
            cache,
            &storage.as_entire_binding(),
            metadata,
        ));
        *slot = Arc::downgrade(&group);
        group
    })
}

fn retain_page(pages: &mut HashMap<PageKey, Page>, key: PageKey, instances: &StaticMeshInstances) {
    let page = pages.entry(key).or_insert_with(|| Page {
        _plan: instances.page.as_ref().map(|page| page.plan.clone()),
        count: instances.page_instance_count(),
        groups: 0,
        buffer: None,
        bindings: HashMap::default(),
    });
    page.groups += 1;
}

fn release_page(
    pages: &mut HashMap<PageKey, Page>,
    key: PageKey,
    entity: MainEntity,
    bytes: &mut u64,
) {
    let Entry::Occupied(mut entry) = pages.entry(key) else {
        unreachable!("extracted static group owns a page");
    };
    entry.get_mut().groups -= 1;
    if entry.get().groups == 0 {
        let page = entry.remove();
        if let Some(buffer) = page.buffer {
            *bytes -= buffer.size();
            tracing::debug!(target: "mundus_static_pages", event = "release", page = ?buffer.id(),
                entity = ?entity, entity_bits = entity.id().to_bits(), count = page.count,
                owned_bytes = buffer.size(), total_bytes = *bytes,
                "static model page");
        }
    }
}

/// Current render-world model buffer and binding readiness for opted-in draws.
#[derive(Resource, Default)]
pub struct StaticMeshInstanceBuffers {
    groups: MainEntityHashMap<Group>,
    pages: HashMap<PageKey, Page>,
    bytes: u64,
}

/// Optional render-world measurements for the last static model page prepare.
/// Reason byte counts partition the payload bytes of actual queue writes.
#[derive(Resource, Default, Clone, Copy)]
pub struct StaticMeshUploadStats {
    pub prepare_cpu: Option<core::time::Duration>,
    pub write_calls: u64,
    pub instances: u64,
    pub bytes: u64,
    pub initial_bytes: u64,
    pub page_range_bytes: u64,
    pub mesh_source_bytes: u64,
    pub material_source_bytes: u64,
    pub other_source_bytes: u64,
    pub unavailable_bytes: u64,
    pub binding_key_bytes: u64,
    pub lod_prepare_cpu: core::time::Duration,
    pub lod_overrun: core::time::Duration,
    pub lod_published: u64,
    pub lod_cancelled: u64,
    pub lod_ordinary: u64,
    pub lod_write_calls: u64,
    pub lod_write_bytes: u64,
    pub lod_pending: u64,
    pub lod_oldest_age: core::time::Duration,
}

struct PrepareMeasurement<'a> {
    stats: &'a mut StaticMeshUploadStats,
    started: bevy_platform::time::Instant,
}

impl<'a> PrepareMeasurement<'a> {
    fn begin(stats: &'a mut StaticMeshUploadStats) -> Self {
        *stats = StaticMeshUploadStats::default();
        Self {
            stats,
            started: bevy_platform::time::Instant::now(),
        }
    }

    fn record_member(&mut self, instances: usize, bytes: u64, reason: UploadReason) {
        let stats = &mut *self.stats;
        stats.instances += instances as u64;
        let category = match reason {
            UploadReason::Initial => &mut stats.initial_bytes,
            UploadReason::PageRange => &mut stats.page_range_bytes,
            UploadReason::MeshSource => &mut stats.mesh_source_bytes,
            UploadReason::MaterialSource => &mut stats.material_source_bytes,
            UploadReason::OtherSource => &mut stats.other_source_bytes,
            UploadReason::Unavailable => &mut stats.unavailable_bytes,
            UploadReason::BindingKey => &mut stats.binding_key_bytes,
        };
        *category += bytes;
    }
}

impl Drop for PrepareMeasurement<'_> {
    fn drop(&mut self) {
        self.stats.prepare_cpu = Some(self.started.elapsed() + self.stats.lod_prepare_cpu);
    }
}

impl StaticMeshInstanceBuffers {
    /// Whether a queued entity belongs to the static model path, including pending groups.
    pub fn contains_group(&self, entity: MainEntity) -> bool {
        self.groups.contains_key(&entity)
    }

    /// Returns the number of instances prepared for this entity generation and exact mesh.
    pub fn instance_count(&self, entity: MainEntity, mesh: AssetId<Mesh>) -> Option<u32> {
        let group = self.groups.get(&entity)?;
        (group.prepared.is_ok() && group.source.mesh == Some(mesh))
            .then_some(group.poses.len() as u32)
    }

    /// Bytes of live model storage, including any pending ranges on allocated pages.
    pub fn resident_bytes(&self) -> u64 {
        self.bytes
    }

    pub(super) fn draw<P: PhaseItem>(&self, item: &P, mesh: Option<AssetId<Mesh>>) -> Draw<'_> {
        let Some(group) = self.groups.get(&item.main_entity()) else {
            return Draw::Ordinary;
        };
        if matches!(item.extra_index(), PhaseItemExtraIndex::None)
            && group.source.mesh == mesh
            && let Ok(prepared) = &group.prepared
        {
            return Draw::Ready(&prepared.bind_group, group.range.clone());
        }
        Draw::Pending
    }
}

pub(super) enum Draw<'a> {
    Ordinary,
    Pending,
    Ready(&'a BindGroup, core::ops::Range<u32>),
}

pub(super) fn extract(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    mut removed: Extract<RemovedComponents<StaticMeshInstances>>,
    query: Extract<
        Query<(
            Entity,
            &StaticMeshInstances,
            Option<&Mesh3d>,
            Option<&MeshMaterial3d<StandardMaterial>>,
            Option<&GlobalTransform>,
            Has<NotShadowReceiver>,
            Has<TransmittedShadowReceiver>,
            Option<&MeshTag>,
        )>,
    >,
) {
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        bytes,
    } = &mut *buffers;
    for entity in removed.read() {
        let entity = MainEntity::from(entity);
        if let Some(group) = groups.remove(&entity) {
            let page = group.page;
            drop(group);
            release_page(pages, page, entity, bytes);
        }
    }
    for (entity, instances, mesh, material, transform, no_shadow, transmitted, tag) in &query {
        let entity = MainEntity::from(entity);
        let page = instances
            .page
            .as_ref()
            .map_or(PageKey::Standalone(entity), |page| {
                PageKey::Room(Arc::as_ptr(&page.plan) as usize)
            });
        let range = instances.instance_range();
        let transform = transform.copied().unwrap_or(GlobalTransform::IDENTITY);
        // Frustum culling happens on the representative's union bounds. The
        // direct model uniforms are never inputs to GPU instance culling.
        let flags =
            MeshFlags::from_components(&transform, None, None, false, no_shadow, transmitted);
        let source = Source {
            mesh: mesh.map(|m| m.id()),
            material: material.map(|m| m.id()),
            transform: transform.affine(),
            flags: flags.bits(),
            tag: tag.map(|t| t.value),
        };
        match groups.entry(entity) {
            Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                if group.page != page || group.range != range {
                    group.invalidate(UploadReason::PageRange);
                    release_page(pages, group.page, entity, bytes);
                    retain_page(pages, page, instances);
                    group.page = page;
                    group.range = range;
                }
                if group.source != source || !Arc::ptr_eq(&group.poses, &instances.poses) {
                    group.invalidate(if group.source.mesh != source.mesh {
                        UploadReason::MeshSource
                    } else if group.source.material != source.material {
                        UploadReason::MaterialSource
                    } else {
                        UploadReason::OtherSource
                    });
                    group.source = source;
                    group.poses = instances.poses.clone();
                }
            }
            Entry::Vacant(entry) => {
                retain_page(pages, page, instances);
                entry.insert(Group {
                    source,
                    poses: instances.poses.clone(),
                    page,
                    range,
                    prepared: Err(UploadReason::Initial),
                });
            }
        }
    }
}

pub(super) struct ResolvedBinding {
    key: Binding,
    metadata: Buffer,
}

fn resolve_binding(
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    meshes: &RenderAssets<RenderMesh>,
    materials: &ErasedRenderAssets<PreparedMaterial>,
    allocator: &MeshAllocator,
    fallback: &MeshMetadataFallbackBuffer,
) -> Option<ResolvedBinding> {
    let asset = meshes.get(mesh)?;
    let material = materials.get(material.untyped())?;
    let first_vertex = allocator.mesh_vertex_slice(&mesh)?.range.start;
    if asset.indexed() {
        allocator.mesh_index_slice(&mesh)?;
    }
    let metadata = allocator.mesh_metadata_slice(&mesh);
    let metadata_slab = allocator.mesh_slabs(&mesh)?.metadata_slab_id;
    if metadata_slab.is_some() && metadata.is_none() {
        return None;
    }
    let metadata_buffer = metadata
        .as_ref()
        .map_or(&fallback.buffer, |slice| slice.buffer);
    Some(ResolvedBinding {
        key: Binding {
            first_vertex,
            metadata_index: metadata.map(|s| s.range.start),
            metadata_buffer: metadata_buffer.id(),
            material_slot: material.binding.slot,
        },
        metadata: metadata_buffer.clone(),
    })
}

type BindingCache = HashMap<(AssetId<Mesh>, AssetId<StandardMaterial>), Option<ResolvedBinding>>;

const MAX_UPLOAD_BYTES: u64 = 1024 * 1024;

struct PendingUpload {
    entity: MainEntity,
    page: PageKey,
    range: core::ops::Range<u32>,
    prepared: Prepared,
}

#[derive(Default)]
pub(super) struct UploadScratch {
    pending: Vec<PendingUpload>,
    encoding: UniformEncoding,
}

#[derive(Default)]
struct UniformEncoding {
    uniforms: Vec<MeshUniform>,
    bytes: Vec<u8>,
}

impl UniformEncoding {
    fn begin(&mut self, count: usize) {
        self.uniforms.clear();
        self.uniforms.reserve_exact(count);
    }

    fn append(&mut self, poses: &[Affine3A], source: &Source, binding: Binding) {
        self.uniforms.extend(poses.iter().map(|pose| {
            let world = source.transform * *pose;
            let mut flags = MeshFlags::from_bits_retain(source.flags);
            flags.set(
                MeshFlags::SIGN_DETERMINANT_MODEL_3X3,
                world.matrix3.determinant().is_sign_positive(),
            );
            let transforms = MeshTransforms {
                world_from_local: world.into(),
                previous_world_from_local: world.into(),
                flags: flags.bits(),
            };
            MeshUniform::new(
                &transforms,
                binding.first_vertex,
                binding.material_slot,
                None,
                None,
                None,
                source.tag,
                binding.metadata_index,
            )
        }));
    }

    fn encode(&mut self, count: usize, stride: u64) -> &[u8] {
        assert_eq!(self.uniforms.len(), count);
        let bytes = usize::try_from(count as u64 * stride).expect("static model payload fits host");
        if self.bytes.len() < bytes {
            self.bytes.reserve_exact(bytes - self.bytes.len());
            self.bytes.resize(bytes, 0);
        }
        let encoded = &mut self.bytes[..bytes];
        encase::StorageBuffer::new(&mut *encoded)
            .write(&self.uniforms)
            .expect("encode static mesh uniforms");
        encoded
    }
}

fn extend_upload(
    page: PageKey,
    run: &mut core::ops::Range<u32>,
    next_page: PageKey,
    next: &core::ops::Range<u32>,
    max_instances: u32,
) -> bool {
    if page != next_page || run.end != next.start || next.end - run.start > max_instances {
        return false;
    }
    run.end = next.end;
    true
}

impl UploadScratch {
    fn flush(
        &mut self,
        buffers: &mut StaticMeshInstanceBuffers,
        queue: &RenderQueue,
        stride: u64,
        mut measurement: Option<&mut PrepareMeasurement<'_>>,
    ) {
        let max_instances = (MAX_UPLOAD_BYTES / stride) as u32;
        let Self { pending, encoding } = self;
        let StaticMeshInstanceBuffers {
            groups,
            pages,
            bytes,
        } = buffers;
        pending.sort_unstable_by_key(|upload| (upload.page, upload.range.start));
        let mut remaining = pending.as_slice();
        while let Some((first, rest)) = remaining.split_first() {
            let mut range = first.range.clone();
            let adjacent = rest
                .iter()
                .take_while(|next| {
                    extend_upload(
                        first.page,
                        &mut range,
                        next.page,
                        &next.range,
                        max_instances,
                    )
                })
                .count();
            let (run, tail) = remaining.split_at(adjacent + 1);
            remaining = tail;
            // A legal large single group can exceed the run limit. Release its
            // temporary allocation after this write instead of retaining it in Local.
            let mut oversized = UniformEncoding::default();
            let encoder = if range.len() > max_instances as usize {
                &mut oversized
            } else {
                &mut *encoding
            };
            encoder.begin(range.len());
            for upload in run {
                let group = &groups[&upload.entity];
                encoder.append(&group.poses, &group.source, upload.prepared.key);
            }
            let storage = pages[&first.page]
                .buffer
                .as_ref()
                .expect("ready static page");
            let encoded = encoder.encode(range.len(), stride);
            queue.write_buffer(storage, u64::from(range.start) * stride, encoded);
            if let Some(measurement) = &mut measurement {
                measurement.stats.write_calls += 1;
                measurement.stats.bytes += encoded.len() as u64;
            }
        }
        for upload in pending.drain(..) {
            let group = groups.get_mut(&upload.entity).expect("queued static group");
            let member_bytes = upload.range.len() as u64 * stride;
            if let Some(measurement) = &mut measurement {
                let reason = group
                    .prepared
                    .as_ref()
                    .err()
                    .copied()
                    .unwrap_or(UploadReason::BindingKey);
                measurement.record_member(upload.range.len(), member_bytes, reason);
            }
            if tracing::enabled!(target: "mundus_static_pages", tracing::Level::DEBUG) {
                log_upload(
                    upload.entity,
                    group,
                    &upload.prepared,
                    &pages[&upload.page],
                    stride,
                    *bytes,
                );
            }
            group.prepared = Ok(upload.prepared);
        }
    }
}

fn log_upload(
    entity: MainEntity,
    group: &Group,
    prepared: &Prepared,
    page: &Page,
    stride: u64,
    bytes: u64,
) {
    let storage = page.buffer.as_ref().expect("ready static page");
    let key = prepared.key;
    tracing::debug!(target: "mundus_static_pages", event = "upload", page = ?storage.id(),
        entity = ?entity, entity_bits = entity.id().to_bits(), first = group.range.start,
        count = group.range.len(), page_count = page.count,
        offset_bytes = u64::from(group.range.start) * stride, upload_bytes = group.range.len() as u64 * stride,
        owned_bytes = storage.size(), total_bytes = bytes,
        mesh = ?group.source.mesh.expect("ready static mesh"), metadata = ?key.metadata_buffer, metadata_index = ?key.metadata_index,
        first_vertex = key.first_vertex, material_slot = ?key.material_slot,
        binding = ?prepared.bind_group.id(), "static model page");
}

pub(super) fn prepare(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    mut stats: Option<ResMut<StaticMeshUploadStats>>,
    publication: Option<Res<publication::Publisher>>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocator: Res<MeshAllocator>,
    fallback: Res<MeshMetadataFallbackBuffer>,
    pipeline: Res<MeshPipeline>,
    cache: Res<PipelineCache>,
    mut bindings: Local<BindingCache>,
    mut scratch: Local<UploadScratch>,
) {
    let mut measurement = stats.as_deref_mut().map(PrepareMeasurement::begin);
    if let (Some(m), Some(p)) = (&mut measurement, publication.as_deref()) {
        *m.stats = p.stats;
    }
    if buffers.groups.is_empty() {
        return;
    }
    let capacity = StaticMeshInstances::capacity(&device);
    let stride = StaticMeshInstances::instance_stride();
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        bytes,
    } = &mut *buffers;
    for (&entity, group) in groups.iter_mut() {
        let Some((mesh, material)) = group.source.mesh.zip(group.source.material) else {
            group.invalidate(UploadReason::Unavailable);
            continue;
        };
        // Spatial groups commonly share the same mesh and material. Read slab
        // and asset state once per pair per frame, including pending pairs.
        let binding = bindings.entry((mesh, material)).or_insert_with(|| {
            resolve_binding(mesh, material, &meshes, &materials, &allocator, &fallback)
        });
        let Some(ResolvedBinding { key, metadata }) = binding else {
            group.invalidate(UploadReason::Unavailable);
            continue;
        };
        if group.prepared.as_ref().is_ok_and(|p| p.key == *key) {
            continue;
        }
        let page = pages
            .get_mut(&group.page)
            .expect("extracted static group owns a page");
        if page.count > capacity {
            group.invalidate(UploadReason::Unavailable);
            continue;
        }
        let storage = page.buffer.get_or_insert_with(|| {
            let buffer = device.create_buffer(&BufferDescriptor {
                label: Some("static mesh model page"),
                size: u64::from(page.count) * stride,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            *bytes += buffer.size();
            tracing::debug!(target: "mundus_static_pages", event = "allocate", page = ?buffer.id(),
                entity = ?entity, entity_bits = entity.id().to_bits(), count = page.count,
                owned_bytes = buffer.size(), total_bytes = *bytes,
                "static model page");
            buffer
        });
        let bind_group = page_binding(
            &mut page.bindings,
            storage,
            metadata,
            &pipeline,
            &device,
            &cache,
        );
        scratch.pending.push(PendingUpload {
            entity,
            page: group.page,
            range: group.range.clone(),
            prepared: Prepared {
                key: *key,
                bind_group,
            },
        });
    }

    scratch.flush(&mut buffers, &queue, stride, measurement.as_mut());
    for page in buffers.pages.values_mut() {
        page.bindings
            .retain(|_, binding| binding.strong_count() > 0);
    }
    bindings.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_pages_hold_sparse_ranges_until_the_last_group_and_reload_separately() {
        let groups = || {
            let mut groups = [2, 3, 2].map(|count| {
                StaticMeshInstances::new(vec![Affine3A::IDENTITY; count].into()).unwrap()
            });
            StaticMeshInstances::assign_pages(&mut groups, 5);
            groups
        };
        let [first, second, rollover] = groups();
        assert_eq!(first.instance_range(), 0..2);
        assert_eq!(second.instance_range(), 2..5);
        assert_eq!(rollover.instance_range(), 0..2);
        assert_eq!(second.page_instance_count(), 5);
        assert_eq!(rollover.page_instance_count(), 2);
        let key = |instances: &StaticMeshInstances| {
            PageKey::Room(Arc::as_ptr(&instances.page.as_ref().unwrap().plan) as usize)
        };
        assert_eq!(key(&first), key(&second));
        assert_ne!(key(&rollover), key(&second));

        let [_, reloaded, _] = groups();
        assert_ne!(key(&second), key(&reloaded));
        let mut pages = HashMap::default();
        let mut bytes = 0;
        let entity = MainEntity::from(Entity::PLACEHOLDER);
        retain_page(&mut pages, key(&first), &first);
        retain_page(&mut pages, key(&second), &second);
        retain_page(&mut pages, key(&reloaded), &reloaded);
        release_page(&mut pages, key(&first), entity, &mut bytes);
        assert_eq!(pages[&key(&second)].count, 5);
        assert_eq!(pages[&key(&second)].groups, 1);
        assert_eq!(second.instance_range(), 2..5);
        release_page(&mut pages, key(&second), entity, &mut bytes);
        assert!(!pages.contains_key(&key(&second)));
        assert!(pages.contains_key(&key(&reloaded)));
        assert_eq!(bytes, 0);
    }

    #[test]
    fn static_instance_stride_matches_the_encoded_array_and_rejects_invalid_poses() {
        let transforms = MeshTransforms {
            world_from_local: Affine3::IDENTITY,
            previous_world_from_local: Affine3::IDENTITY,
            flags: 0,
        };
        let uniform = MeshUniform::new(
            &transforms,
            0,
            MaterialBindGroupSlot(0),
            None,
            None,
            None,
            None,
            None,
        );
        let records = vec![uniform; 3];
        let mut encoded = encase::StorageBuffer::new(Vec::<u8>::new());
        encoded.write(&records).unwrap();
        assert_eq!(
            encoded.into_inner().len() as u64,
            3 * StaticMeshInstances::instance_stride()
        );
        assert!(StaticMeshInstances::new(Arc::from([])).is_none());
        assert!(StaticMeshInstances::new(Arc::from([Affine3A::ZERO])).is_none());
        assert!(StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).is_some());
    }

    #[test]
    fn static_upload_runs_require_adjacent_ranges_on_the_same_page_within_the_limit() {
        let page = PageKey::Room(1);
        let mut run = 7..9;
        assert!(!extend_upload(
            page,
            &mut run,
            PageKey::Room(2),
            &(9..10),
            5
        ));
        assert!(!extend_upload(page, &mut run, page, &(10..11), 5));
        assert!(!extend_upload(page, &mut run, page, &(8..9), 5));
        assert_eq!(run, 7..9);
        assert!(extend_upload(page, &mut run, page, &(9..12), 5));
        assert!(!extend_upload(page, &mut run, page, &(12..13), 5));
        assert_eq!(run, 7..12);
        let mut large_single = 20..26;
        assert!(!extend_upload(page, &mut large_single, page, &(26..27), 5));
        assert_eq!(large_single, 20..26);
    }

    #[test]
    fn static_upload_run_matches_independent_mesh_uniform_arrays() {
        let source = Source {
            mesh: None,
            material: None,
            transform: Affine3A::IDENTITY,
            flags: 0,
            tag: None,
        };
        let key = Binding {
            first_vertex: 0,
            metadata_index: None,
            metadata_buffer: BufferId::new(),
            material_slot: MaterialBindGroupSlot(0),
        };
        let moved = Source {
            transform: Affine3A::from_translation(Vec3::Y),
            tag: Some(65),
            ..source
        };
        let other = Binding {
            first_vertex: 217,
            metadata_index: Some(17),
            metadata_buffer: BufferId::new(),
            material_slot: MaterialBindGroupSlot(3),
        };
        let poses = [Affine3A::IDENTITY, Affine3A::from_translation(Vec3::X)];
        let reflected = [Affine3A::from_scale(Vec3::new(-1., 2., 1.))];
        let stride = StaticMeshInstances::instance_stride();
        let mut encoder = UniformEncoding::default();
        encoder.begin(3);
        encoder.append(&poses, &source, key);
        encoder.append(&reflected, &moved, other);

        // Construct the original one-array-per-group payloads independently.
        let mut expected = Vec::new();
        for (poses, source, key) in [(&poses[..], &source, key), (&reflected[..], &moved, other)] {
            let standalone: Vec<_> = poses
                .iter()
                .map(|pose| {
                    let world = source.transform * *pose;
                    let flags = if world.matrix3.determinant() > 0. {
                        MeshFlags::SIGN_DETERMINANT_MODEL_3X3.bits()
                    } else {
                        0
                    };
                    MeshUniform::new(
                        &MeshTransforms {
                            world_from_local: world.into(),
                            previous_world_from_local: world.into(),
                            flags,
                        },
                        key.first_vertex,
                        key.material_slot,
                        None,
                        None,
                        None,
                        source.tag,
                        key.metadata_index,
                    )
                })
                .collect();
            let mut encoded = encase::StorageBuffer::new(Vec::<u8>::new());
            encoded.write(&standalone).unwrap();
            expected.extend(encoded.into_inner());
        }
        assert_eq!(encoder.encode(3, stride), expected);
        // Reuse after a longer run must expose only the new payload.
        encoder.begin(1);
        encoder.append(&reflected, &moved, other);
        assert_eq!(encoder.encode(1, stride), &expected[2 * stride as usize..]);
    }
}
