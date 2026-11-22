//! Direct, model-only PBR draws for repeated static opaque or alpha-masked meshes.
//!
//! Each page holds the standard model rows. Direct draws bind the selected mesh
//! at the vertex stream origin, so switching resident geometry can reuse the
//! same rows. The selected assets must resolve on every frame. A change to the
//! material slot or metadata index rewrites the rows. Changing only the
//! metadata buffer needs a new bind group.
use super::*;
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

#[derive(Clone, Copy)]
struct Source {
    mesh: Option<AssetId<Mesh>>,
    material: Option<AssetId<StandardMaterial>>,
    model: ModelProperties,
}

impl Source {
    fn matches_assets(&self, mesh: AssetId<Mesh>, material: bevy_asset::UntypedAssetId) -> bool {
        self.mesh == Some(mesh) && self.material.is_some_and(|m| m.untyped() == material)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ModelProperties {
    transform: Affine3A,
    flags: u32,
    tag: Option<u32>,
}

/// Fields from the selected assets that are actually encoded in each row.
/// The direct static vertex stream starts at the selected mesh's first vertex.
#[derive(Clone, Copy, PartialEq)]
struct RowBinding {
    metadata_index: u32,
    material_slot: MaterialBindGroupSlot,
}

#[derive(Clone, Copy, PartialEq)]
struct Binding {
    rows: RowBinding,
    metadata_buffer: BufferId,
}

struct Prepared {
    key: Binding,
    bind_group: Arc<BindGroup>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrepareAction {
    Ready,
    Rebind,
    Upload,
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
    draw_slot: Option<StaticDrawSlot>,
    descriptor_index: Option<u32>,
    bounds: Option<[[u32; 3]; 2]>,
    poses: Arc<[Affine3A]>,
    source: Source,
    page: PageKey,
    range: core::ops::Range<u32>,
    // Survives a mesh/material readiness gap while this exact range is owned.
    resident_rows: Option<RowBinding>,
    prepared: Result<Prepared, UploadReason>,
}

impl Group {
    fn prepare_action(&self, key: Binding) -> PrepareAction {
        if self.prepared.as_ref().is_ok_and(|p| p.key == key) {
            PrepareAction::Ready
        } else if self.resident_rows == Some(key.rows) {
            PrepareAction::Rebind
        } else {
            PrepareAction::Upload
        }
    }

    fn invalidate(&mut self, reason: UploadReason) {
        self.draw_slot = None;
        if matches!(&self.prepared, Err(old) if *old <= reason) {
            return;
        }
        self.prepared = Err(reason);
    }

    fn update_source(&mut self, source: Source, poses: &Arc<[Affine3A]>) {
        let pose_changed = self.source.model != source.model || !Arc::ptr_eq(&self.poses, poses);
        if pose_changed {
            self.resident_rows = None;
        }
        if self.source.mesh != source.mesh {
            self.invalidate(UploadReason::MeshSource);
        } else if self.source.material != source.material {
            self.invalidate(UploadReason::MaterialSource);
        } else if pose_changed {
            self.invalidate(UploadReason::OtherSource);
        } else {
            return;
        }
        self.source = source;
        self.poses = poses.clone();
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
    // Own these through prepare: even if every member changes LOD together,
    // the same metadata slab can immediately reuse its existing bind group.
    bindings: HashMap<BufferId, Arc<BindGroup>>,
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
    descriptors: StaticDescriptorRows,
}

/// Dirty page versions for resident geometry bounds. A reused slot gets a new
/// generation even when its bytes match and need no transfer.
#[derive(Default)]
pub struct StaticDescriptorRows {
    rows: Vec<[u32; 8]>,
    pages: Vec<u64>,
    free: Vec<u32>,
    generation: u64,
}
impl StaticDescriptorRows {
    pub const PAGE: usize = 64;
    pub fn pages(&self) -> &[u64] {
        &self.pages
    }
    pub fn count(&self) -> usize {
        self.rows.len()
    }
    pub fn page_bytes(&self, range: core::ops::Range<usize>) -> &[u8] {
        bytemuck::cast_slice(
            &self.rows[range.start * Self::PAGE..(range.end * Self::PAGE).min(self.rows.len())],
        )
    }
    fn publish(&mut self, index: &mut Option<u32>, row: [u32; 8]) -> StaticDrawSlot {
        let i = *index.get_or_insert_with(|| {
            self.free.pop().unwrap_or_else(|| {
                let i = u32::try_from(self.rows.len()).expect("GPU descriptor index");
                self.rows.push([0; 8]);
                self.pages.resize(self.rows.len().div_ceil(Self::PAGE), 0);
                i
            })
        });
        self.generation = self
            .generation
            .checked_add(1)
            .expect("descriptor generation exhausted");
        if self.rows[i as usize] != row {
            self.rows[i as usize] = row;
            self.pages[i as usize / Self::PAGE] = self.generation;
        }
        StaticDrawSlot {
            generation: self.generation,
            index: i,
        }
    }
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;
    #[test]
    fn released_slots_reject_previous_generations_and_only_changed_bytes_dirty_a_page() {
        let mut rows = StaticDescriptorRows::default();
        let mut owner = None;
        let old = rows.publish(&mut owner, [3; 8]);
        let revision = rows.pages()[0];
        let lod = rows.publish(&mut owner, [3; 8]);
        assert_eq!(old.index, lod.index);
        assert_ne!(old.generation, lod.generation);
        assert_eq!(rows.pages()[0], revision);
        rows.free.push(owner.take().unwrap());
        let reused = rows.publish(&mut owner, [4; 8]);
        assert_eq!(reused.index, old.index);
        assert_ne!(reused.generation, lod.generation);
        assert_ne!(rows.pages()[0], revision);
    }
}

/// Time in opt-in lifetime notifications, including changes that invalidate a descriptor.
#[derive(Resource, Default)]
pub struct StaticDescriptorChanges {
    pub elapsed: core::time::Duration,
    pub changed: usize,
}

pub fn install_static_descriptor_extraction(render: &mut SubApp) {
    render
        .init_resource::<StaticDescriptorChanges>()
        .add_systems(ExtractSchedule, extract_bounds.after(extract));
}
type BoundsData = (
    &'static Aabb,
    &'static GlobalTransform,
    Has<SkinnedMesh>,
    Has<bevy_mesh::morph::MorphWeights>,
);
type BoundsChanges = (
    With<StaticMeshInstances>,
    Or<(
        Changed<Aabb>,
        Changed<GlobalTransform>,
        Added<StaticMeshInstances>,
        Added<SkinnedMesh>,
        Added<bevy_mesh::morph::MorphWeights>,
    )>,
);
fn extract_bounds(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    mut costs: ResMut<StaticDescriptorChanges>,
    changes: Extract<Query<(Entity, BoundsData), BoundsChanges>>,
    current: Extract<Query<BoundsData, With<StaticMeshInstances>>>,
    mut removed: Extract<(
        RemovedComponents<Aabb>,
        RemovedComponents<GlobalTransform>,
        RemovedComponents<SkinnedMesh>,
        RemovedComponents<bevy_mesh::morph::MorphWeights>,
    )>,
) {
    let start = bevy_platform::time::Instant::now();
    let mut n = 0;
    let mut update = |id: Entity, data: Option<(&Aabb, &GlobalTransform, bool, bool)>| {
        let Some(group) = buffers.groups.get_mut(&MainEntity::from(id)) else {
            return;
        };
        let value = data.and_then(|(b, t, skin, morph)| {
            if skin
                || morph
                || *t != GlobalTransform::IDENTITY
                || !b.center.is_finite()
                || !b.half_extents.is_finite()
                || b.half_extents.min_element() < 0.
            {
                return None;
            }
            Some([
                b.min().to_array().map(f32::to_bits),
                b.max().to_array().map(f32::to_bits),
            ])
        });
        if group.bounds != value {
            group.bounds = value;
            group.draw_slot = None;
            n += 1;
        }
    };
    for (id, data) in &changes {
        update(id, Some(data));
    }
    let removed = &mut *removed;
    for id in removed
        .0
        .read()
        .chain(removed.1.read())
        .chain(removed.2.read())
        .chain(removed.3.read())
    {
        update(id, current.get(id).ok());
    }
    costs.changed = n;
    costs.elapsed = start.elapsed();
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
        self.stats.prepare_cpu = Some(self.started.elapsed());
    }
}

impl StaticMeshInstanceBuffers {
    pub fn descriptor_rows(&self) -> &StaticDescriptorRows {
        &self.descriptors
    }

    /// Physical model binding and descriptor from one still-ready group in this render world.
    pub(super) fn deferred_model(
        &self,
        entity: MainEntity,
        mesh: AssetId<Mesh>,
        material: bevy_asset::UntypedAssetId,
        slot: MaterialBindGroupSlot,
    ) -> Option<(&BindGroup, core::ops::Range<u32>, StaticDrawSlot)> {
        let group = self.groups.get(&entity)?;
        let prepared = group.prepared.as_ref().ok()?;
        (group.source.matches_assets(mesh, material) && prepared.key.rows.material_slot == slot)
            .then_some((&*prepared.bind_group, group.range.clone(), group.draw_slot?))
    }

    /// Only publishes a slot for a ready model with current rigid world bounds.
    pub fn prepared_descriptor(
        &mut self,
        entity: MainEntity,
        mesh: AssetId<Mesh>,
        current_material: bevy_asset::UntypedAssetId,
    ) -> Option<(StaticDrawSlot, core::ops::Range<u32>)> {
        let group = self.groups.get_mut(&entity)?;
        if group.prepared.is_err() || !group.source.matches_assets(mesh, current_material) {
            return None;
        }
        if let Some(slot) = group.draw_slot {
            return Some((slot, group.range.clone()));
        }
        let [a, b] = group.bounds?;
        let row = [
            a[0],
            a[1],
            a[2],
            group.range.start,
            b[0],
            b[1],
            b[2],
            group.range.end - group.range.start,
        ];
        let slot = self.descriptors.publish(&mut group.descriptor_index, row);
        group.draw_slot = Some(slot);
        Some((slot, group.range.clone()))
    }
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

    pub(crate) fn draw<P: PhaseItem>(&self, item: &P, mesh: Option<AssetId<Mesh>>) -> Draw<'_> {
        let Some(group) = self.groups.get(&item.main_entity()) else {
            return Draw::Ordinary;
        };
        if matches!(item.extra_index(), PhaseItemExtraIndex::None)
            && group.source.mesh == mesh
            && let Ok(prepared) = &group.prepared
        {
            return Draw::Ready(&prepared.bind_group, group.range.clone(), group.draw_slot);
        }
        Draw::Pending
    }
}

pub(crate) enum Draw<'a> {
    Ordinary,
    Pending,
    Ready(&'a BindGroup, core::ops::Range<u32>, Option<StaticDrawSlot>),
}

/// Bind the selected mesh at the vertex stream origin. Both indexed base_vertex
/// and non-indexed first_vertex now agree with the zero in every static row.
pub(super) fn local_vertex_stream(
    vertices: core::ops::Range<u32>,
    stride: u64,
) -> (u64, core::ops::Range<u32>) {
    (
        u64::from(vertices.start) * stride,
        0..vertices.end - vertices.start,
    )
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
        descriptors,
    } = &mut *buffers;
    for entity in removed.read() {
        let entity = MainEntity::from(entity);
        if let Some(group) = groups.remove(&entity) {
            if let Some(index) = group.descriptor_index {
                descriptors.free.push(index);
            }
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
            model: ModelProperties {
                transform: transform.affine(),
                flags: flags.bits(),
                tag: tag.map(|t| t.value),
            },
        };
        match groups.entry(entity) {
            Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                if group.page != page || group.range != range {
                    group.resident_rows = None;
                    group.invalidate(UploadReason::PageRange);
                    release_page(pages, group.page, entity, bytes);
                    retain_page(pages, page, instances);
                    group.page = page;
                    group.range = range;
                }
                group.update_source(source, &instances.poses);
            }
            Entry::Vacant(entry) => {
                retain_page(pages, page, instances);
                entry.insert(Group {
                    draw_slot: None,
                    descriptor_index: None,
                    bounds: None,
                    source,
                    poses: instances.poses.clone(),
                    page,
                    range,
                    resident_rows: None,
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

type BindingCache = HashMap<(AssetId<Mesh>, AssetId<StandardMaterial>), Option<ResolvedBinding>>;

fn needs_vertex_decode_metadata(compression: MeshAttributeCompressionFlags) -> bool {
    compression.intersects(
        MeshAttributeCompressionFlags::COMPRESS_POSITION
            | MeshAttributeCompressionFlags::COMPRESS_UV0
            | MeshAttributeCompressionFlags::COMPRESS_UV1,
    )
}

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

    fn append(&mut self, poses: &[Affine3A], model: &ModelProperties, binding: RowBinding) {
        self.uniforms.extend(poses.iter().map(|pose| {
            let world = model.transform * *pose;
            let mut flags = MeshFlags::from_bits_retain(model.flags);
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
                0,
                binding.material_slot,
                None,
                None,
                None,
                model.tag,
                Some(binding.metadata_index),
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
            ..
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
                encoder.append(&group.poses, &group.source.model, upload.prepared.key.rows);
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
                let page = &pages[&upload.page];
                let storage = page.buffer.as_ref().expect("ready static page");
                let key = upload.prepared.key;
                tracing::debug!(target: "mundus_static_pages", event = "upload", page = ?storage.id(),
                    entity = ?upload.entity, entity_bits = upload.entity.id().to_bits(), first = upload.range.start,
                    count = upload.range.len(), page_count = page.count,
                    offset_bytes = u64::from(upload.range.start) * stride, upload_bytes = member_bytes, owned_bytes = storage.size(), total_bytes = *bytes,
                    mesh = ?group.source.mesh.expect("ready static mesh"), metadata = ?key.metadata_buffer, metadata_index = key.rows.metadata_index,
                    first_vertex = 0u32, material_slot = ?key.rows.material_slot,
                    binding = ?upload.prepared.bind_group.id(), "static model page");
            }
            group.resident_rows = Some(upload.prepared.key.rows);
            group.prepared = Ok(upload.prepared);
        }
    }
}

pub(super) fn prepare(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    mut stats: Option<ResMut<StaticMeshUploadStats>>,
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
    if buffers.groups.is_empty() {
        return;
    }
    let capacity = StaticMeshInstances::capacity(&device);
    let stride = StaticMeshInstances::instance_stride();
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        bytes,
        ..
    } = &mut *buffers;
    for (&entity, group) in groups.iter_mut() {
        let Some((mesh, material)) = group.source.mesh.zip(group.source.material) else {
            group.invalidate(UploadReason::Unavailable);
            continue;
        };
        // Spatial groups commonly share the same mesh and material. Read slab
        // and asset state once per pair per frame, including pending pairs.
        let binding = bindings.entry((mesh, material)).or_insert_with(|| {
            let asset = meshes.get(mesh)?;
            let material = materials.get(material.untyped())?;
            allocator.mesh_vertex_slice(&mesh)?;
            if asset.indexed() {
                allocator.mesh_index_slice(&mesh)?;
            }
            // Extraction also stores ordinary position AABBs in the metadata
            // slab. Only compressed positions/UVs read that slab in standard
            // forward, deferred and shadow shaders. Keep their readiness gate.
            let metadata =
                if needs_vertex_decode_metadata(asset.layout.0.get_attribute_compression()) {
                    let slice = allocator.mesh_metadata_slice(&mesh);
                    if slice.is_none() && allocator.mesh_slabs(&mesh)?.metadata_slab_id.is_some() {
                        return None;
                    }
                    slice
                } else {
                    None
                };
            let metadata_buffer = metadata
                .as_ref()
                .map_or(&fallback.buffer, |slice| slice.buffer);
            Some(ResolvedBinding {
                key: Binding {
                    rows: RowBinding {
                        metadata_index: metadata.map_or(0, |s| s.range.start),
                        material_slot: material.binding.slot,
                    },
                    metadata_buffer: metadata_buffer.id(),
                },
                metadata: metadata_buffer.clone(),
            })
        });
        let Some(ResolvedBinding { key, metadata }) = binding else {
            group.invalidate(UploadReason::Unavailable);
            continue;
        };
        let action = group.prepare_action(*key);
        if action == PrepareAction::Ready {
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
        let bind_group = page.bindings.entry(key.metadata_buffer).or_insert_with(|| {
            Arc::new(pipeline.mesh_layouts.model_only(
                &device,
                &cache,
                &storage.as_entire_binding(),
                metadata,
            ))
        });
        let prepared = Prepared {
            key: *key,
            bind_group: bind_group.clone(),
        };
        if action == PrepareAction::Rebind {
            group.prepared = Ok(prepared);
        } else {
            scratch.pending.push(PendingUpload {
                entity,
                page: group.page,
                range: group.range.clone(),
                prepared,
            });
        }
    }

    scratch.flush(&mut buffers, &queue, stride, measurement.as_mut());
    for page in buffers.pages.values_mut() {
        page.bindings
            .retain(|_, binding| Arc::strong_count(binding) > 1);
    }
    bindings.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_lod_aabbs_do_not_require_a_vertex_decode_binding() {
        use MeshAttributeCompressionFlags as Flags;
        use bevy_asset::RenderAssetUsages;
        use bevy_mesh::{MeshCompressionArgs, MeshVertexBufferLayouts};

        let mut layouts = MeshVertexBufferLayouts::default();
        for (compression, expected) in [
            (Flags::empty(), false),
            (Flags::COMPRESS_NORMAL | Flags::COMPRESS_TANGENT, false),
            (Flags::COMPRESS_POSITION, true),
            (Flags::COMPRESS_UV0, true),
            (Flags::COMPRESS_UV1, true),
        ] {
            let uvs = vec![[0., 0.], [1., 0.], [0., 1.]];
            let mut mesh = Mesh::new(
                PrimitiveTopology::TriangleList,
                RenderAssetUsages::RENDER_WORLD,
            )
            .with_inserted_attribute(
                Mesh::ATTRIBUTE_POSITION,
                vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]],
            )
            .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0., 0., 1.]; 3])
            .with_inserted_attribute(Mesh::ATTRIBUTE_TANGENT, vec![[1., 0., 0., 1.]; 3])
            .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uvs.clone())
            .with_inserted_attribute(Mesh::ATTRIBUTE_UV_1, uvs)
            .compressed_mesh(&MeshCompressionArgs {
                compress_attributes: compression,
                ..MeshCompressionArgs::none()
            })
            .unwrap();
            let extracted = mesh.take_gpu_data().unwrap();
            if compression.is_empty() {
                // Real render-only Coastal LODs each acquire their own metadata
                // slab entry for these bounds even without vertex compression.
                assert!(extracted.final_aabb.is_some());
            }
            let layout = extracted.get_mesh_vertex_buffer_layout(&mut layouts);
            assert_eq!(
                needs_vertex_decode_metadata(layout.0.get_attribute_compression()),
                expected
            );
        }
    }

    #[test]
    fn resident_lod_change_rebinds_valid_rows_after_readiness_gap() {
        let first = AssetId::Uuid {
            uuid: Uuid::from_u128(1),
        };
        let next = AssetId::Uuid {
            uuid: Uuid::from_u128(2),
        };
        let poses: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY; 3]);
        let source = Source {
            mesh: Some(first),
            material: Some(AssetId::default()),
            model: ModelProperties {
                transform: Affine3A::IDENTITY,
                flags: 0,
                tag: Some(17),
            },
        };
        let material = source.material.unwrap().untyped();
        assert!(source.matches_assets(first, material));
        assert!(!source.matches_assets(next, material));
        assert!(
            !source.matches_assets(
                first,
                AssetId::<StandardMaterial>::Uuid {
                    uuid: Uuid::from_u128(859)
                }
                .untyped()
            )
        );
        let key = Binding {
            rows: RowBinding {
                material_slot: MaterialBindGroupSlot(2),
                metadata_index: 3,
            },
            metadata_buffer: BufferId::new(),
        };
        let mut group = Group {
            draw_slot: None,
            descriptor_index: None,
            bounds: None,
            poses: poses.clone(),
            source,
            page: PageKey::Room(1),
            range: 8..11,
            // A previously uploaded range can outlive the asset/bind group.
            resident_rows: Some(key.rows),
            prepared: Err(UploadReason::Unavailable),
        };
        let lod = Source {
            mesh: Some(next),
            ..source
        };
        group.update_source(lod, &poses);
        group.invalidate(UploadReason::Unavailable);
        let new_slab = Binding {
            metadata_buffer: BufferId::new(),
            ..key
        };
        assert!(group.prepared.is_err());
        assert_eq!(group.prepare_action(new_slab), PrepareAction::Rebind);
        assert_eq!(group.range, 8..11);

        for changed in [
            RowBinding {
                material_slot: MaterialBindGroupSlot(4),
                ..key.rows
            },
            RowBinding {
                metadata_index: 5,
                ..key.rows
            },
        ] {
            assert_eq!(
                group.prepare_action(Binding {
                    rows: changed,
                    ..new_slab
                }),
                PrepareAction::Upload
            );
        }
        for model in [
            ModelProperties {
                transform: Affine3A::from_translation(Vec3::Y),
                ..source.model
            },
            ModelProperties {
                flags: 1,
                ..source.model
            },
            ModelProperties {
                tag: Some(21),
                ..source.model
            },
        ] {
            group.source = lod;
            group.resident_rows = Some(key.rows);
            group.update_source(Source { model, ..source }, &poses);
            assert_eq!(group.prepare_action(key), PrepareAction::Upload);
        }
        group.resident_rows = Some(key.rows);
        group.update_source(group.source, &Arc::from([Affine3A::IDENTITY; 3]));
        assert_eq!(group.prepare_action(key), PrepareAction::Upload);
    }

    #[test]
    fn static_vertex_addresses_match_whole_slab_draws_across_lods() {
        // Main and compatible shadow replacements can use different slabs/ranges.
        for (allocated, stride) in [(119..127, 32), (23..29, 48), (0..6, 16)] {
            let (offset, local) = local_vertex_stream(allocated.clone(), stride);
            assert_eq!(local.start, 0);
            // Non-indexed draws consume the entire selected allocation.
            for (absolute, vertex) in allocated.clone().zip(local.clone()) {
                assert_eq!(
                    u64::from(absolute) * stride,
                    offset + u64::from(vertex) * stride
                );
            }
            assert_eq!(allocated.len(), local.len());
            // Indexed draws still fetch the same vertex through their local indices.
            for index in [2, 0, 4] {
                assert_eq!(
                    u64::from(allocated.start + index) * stride,
                    offset + u64::from(local.start + index) * stride
                );
            }
        }
    }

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
        let source = ModelProperties {
            transform: Affine3A::IDENTITY,
            flags: 0,
            tag: None,
        };
        let key = RowBinding {
            metadata_index: 0,
            material_slot: MaterialBindGroupSlot(0),
        };
        let moved = ModelProperties {
            transform: Affine3A::from_translation(Vec3::Y),
            tag: Some(65),
            ..source
        };
        let other = RowBinding {
            metadata_index: 17,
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
                        0,
                        key.material_slot,
                        None,
                        None,
                        None,
                        source.tag,
                        Some(key.metadata_index),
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
