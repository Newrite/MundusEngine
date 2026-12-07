//! Direct, model-only PBR draws for repeated static opaque or alpha-masked meshes.
//!
//! Each page holds the standard model rows. Direct draws bind the selected mesh
//! at the vertex stream origin, so switching resident geometry can reuse the
//! same rows. Extraction refreshes those sources from component changes and
//! removals. The selected assets must resolve on every frame. A change to the
//! material slot or metadata index updates those fields in the resident rows.
//! Changing only the metadata buffer needs a new bind group.
mod primary;
mod page_pool;
mod row_bindings;
pub(super) use row_bindings::install_row_binding_updates;
use row_bindings::RowBindingUpdates;
pub use page_pool::StaticMeshPagePool;
#[cfg(feature = "render-debug")]
pub(super) use primary::deferred_lease_draw_function;
pub use primary::{
    StaticMeshDeferredWork, StaticMeshStockMotionSupport, StaticMeshStockSupportBlock, StaticMeshStockSupportEpoch, StaticMeshStockWorkItem,
    StaticMeshPromotionStatus, RequestStaticMeshPrimary, StaticMeshPacketPhases, StaticMeshPrimaryIntent, StaticMeshPrimaryPacket,
    StaticMeshCutScope, StaticMeshPrimaryCut, StaticMeshRegionalDonor,
    StaticMeshCoverageSlab, StaticMeshCoverageBasis, StaticMeshCanonicalRun, StaticMeshCanonicalRows,
    StaticMeshRegionalBinding,
    StaticMeshStockRoster, StaticMeshStockCoverage, StaticMeshSubmittedCover, StaticMeshPromotionCoverage, StaticMeshPromotionCandidate, StaticMeshPromotionPreparation,
    StaticMeshPrimarySteady, StaticMeshPrimaryWork, StaticMeshSourceReceipt, StaticMeshSourceRecipes,
    install_static_mesh_primary_steady, leased_deferred_mask_material, leased_deferred_opaque_material,
};
pub(super) use primary::extract_primary;
mod ranges;
pub use ranges::{StaticMeshInstanceRange, StaticMeshRangeFrontier, StaticMeshRangeReceipt};
pub(super) use ranges::{extract_ranges, prepare_ranges};

use super::*;
use bevy_camera::visibility::{GpuFrustumCandidate, NoAutoAabb, NoFrustumCulling};
use bevy_ecs::{lifecycle::HookContext, world::DeferredWorld};
use bevy_math::Affine3A;
use bevy_render::dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation};
use bevy_render::erased_render_asset::ErasedRenderAssets;
use bevy_render::material_bind_groups::{MaterialBindGroupIndex, MaterialBindGroupSlot};
use bevy_render::{MainWorld, sync_world::RenderEntity};
use std::sync::{Mutex, OnceLock, Weak, atomic::AtomicU64};

/// Immutable transforms in the entity's local coordinates for a direct, storage-backed draw.
///
/// Supply a local-space AABB enclosing every transformed mesh. Use with an opaque
/// or alpha-masked standard material and a rigid mesh without skinning, morph targets,
/// lightmaps or per-instance visibility ranges. Local shadow views can mix these draws with ordinary GPU batches.
#[derive(Component)]
#[require(NoAutoAabb, NoAutomaticBatching)]
pub struct StaticMeshInstances {
    poses: Arc<[Affine3A]>,
    page: Option<PageAssignment>,
}

/// One mesh tag per transform, in the order of its static draw.
#[derive(Component)]
#[component(
    immutable,
    storage = "SparseSet",
    on_insert = mark_row_tags,
    on_remove = mark_row_tags,
)]
pub struct StaticMeshRowTags(Arc<[u32]>);

impl StaticMeshRowTags {
    pub fn new(instances: &StaticMeshInstances, tags: Arc<[u32]>) -> Option<Self> {
        (tags.len() == instances.poses.len()).then_some(Self(tags))
    }
}

/// Enable row-specific mesh tags for views that need rendered placement identity.
pub fn install_static_mesh_row_tags(app: &mut App) {
    if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
        render_app
            .init_resource::<RenderStaticMeshRowTags>()
            .add_systems(ExtractSchedule, extract_row_tags.after(extract));
        app.init_resource::<PendingStaticMeshRowTags>();
    }
}

#[derive(Resource, Default)]
struct PendingStaticMeshRowTags(MainEntityHashSet);

fn mark_row_tags(mut world: DeferredWorld, context: HookContext) {
    if let Some(mut pending) = world.get_resource_mut::<PendingStaticMeshRowTags>() {
        pending.0.insert(context.entity.into());
    }
}

/// Suspend an existing [`StaticMeshInstances`] storage owner while retaining its
/// model page and uploaded row data. The owner and its aliases cannot draw until
/// this marker is removed and the renderer validates the current binding.
/// Withdraw the owner from active coverage cuts before inserting this marker.
#[derive(Component)]
pub struct DormantStaticMeshInstances;

// Maximum absolute row sum of M^T M bounds its largest eigenvalue, including shear.
pub(super) fn scale_bound(transform: &Affine3A) -> f64 {
    if !transform.is_finite() {
        return f64::INFINITY;
    }
    let m = transform.matrix3;
    let axes = [m.x_axis, m.y_axis, m.z_axis].map(|a| a.as_dvec3());
    axes.iter()
        .map(|a| axes.iter().map(|b| a.dot(*b).abs()).sum::<f64>())
        .fold(0.0, f64::max)
        .sqrt()
        * (1.0 + 8.0 * f64::EPSILON)
}

fn world_scale(root: &Affine3A, local: f64) -> f64 {
    if *root == Affine3A::IDENTITY { local } else { scale_bound(root) * local }
}

/// Largest current world-space amplification for a source mesh across all its extracted static groups.
/// Collected only when a shadow policy requests it.
#[derive(Resource, Default)]
pub struct StaticShadowCasterScales(HashMap<AssetId<Mesh>, std::collections::BTreeMap<u64, usize>>);
impl StaticShadowCasterScales {
    pub fn get(&self, source: AssetId<Mesh>) -> Option<f64> {
        self.0
            .get(&source)?
            .last_key_value()
            .map(|(&bits, _)| f64::from_bits(bits))
    }

    fn remove(&mut self, source: Option<AssetId<Mesh>>, scale: f64) {
        let Some(source) = source else {
            return;
        };
        let Some(scales) = self.0.get_mut(&source) else {
            return;
        };
        let key = scale.to_bits();
        let count = scales.get_mut(&key).expect("registered caster scale");
        *count -= 1;
        if *count == 0 {
            scales.remove(&key);
        }
        if scales.is_empty() {
            self.0.remove(&source);
        }
    }

    fn insert(
        &mut self,
        source: Option<AssetId<Mesh>>,
        root: &Affine3A,
        models: &StaticMeshInstances,
    ) -> f64 {
        let Some(source) = source else {
            return 0.;
        };
        let bound = world_scale(root, models.max_scale());
        *self
            .0
            .entry(source)
            .or_default()
            .entry(bound.to_bits())
            .or_default() += 1;
        bound
    }
}

struct PagePlan {
    count: u32,
    backing: Option<PageBacking>,
}

enum PageBacking {
    Dedicated(ManagedPage),
    Pooled(page_pool::ModelPageAllocation),
}

// Main-world plans and render-world groups reference the same backing. A
// temporarily withdrawn group can re-extract the plan without creating or
// charging a second buffer.
struct ManagedPage {
    identity: u64,
    reservation: Mutex<DedicatedGpuReservation>,
    buffer: OnceLock<Buffer>,
}

impl ManagedPage {
    fn new(reservation: DedicatedGpuReservation) -> Self {
        static NEXT_BACKING: AtomicU64 = AtomicU64::new(0);
        Self {
            identity: NEXT_BACKING.fetch_add(1, Ordering::Relaxed),
            reservation: Mutex::new(reservation),
            buffer: OnceLock::new(),
        }
    }

    fn buffer(
        &self,
        device: &RenderDevice,
        descriptor: &BufferDescriptor<'_>,
        bytes: &Arc<AtomicU64>,
    ) -> Buffer {
        self.buffer
            .get_or_init(|| {
                let mut permit = self
                    .reservation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                debug_assert_eq!(permit.bytes(), descriptor.size);
                permit.begin_allocation();
                let buffer = device.create_buffer(descriptor);
                let retired = buffer.clone();
                let bytes = bytes.clone();
                bytes.fetch_add(retired.size(), Ordering::Relaxed);
                permit.destroy_after_use(move || {
                    let owned_bytes = retired.size();
                    retired.destroy();
                    bytes.fetch_sub(owned_bytes, Ordering::Relaxed);
                    tracing::debug!(target: "mundus_static_pages", event = "retire_release", page = ?retired.id(), owned_bytes, "static model page");
                });
                permit.confirm();
                buffer
            })
            .clone()
    }
}

impl PagePlan {
    fn new(count: u32, reservation: Option<DedicatedGpuReservation>) -> Arc<Self> {
        Arc::new(Self {
            count,
            backing: reservation.map(|permit| PageBacking::Dedicated(ManagedPage::new(permit))),
        })
    }

    fn start(&self) -> u32 {
        match &self.backing {
            Some(PageBacking::Pooled(allocation)) => allocation.offset(),
            _ => 0,
        }
    }
}

struct PageAssignment {
    plan: Arc<PagePlan>,
    first: u32,
}

/// Non-owning reference to a logical page for physical memory reclamation.
pub struct StaticMeshPageRef(Weak<PagePlan>);

/// Physical ownership observed while a logical page is live.
pub struct StaticMeshBacking {
    /// Identifies the same backing across live pages during a reclaim scan.
    pub identity: u64,
    /// All live page plans, including prepared plans that are awaiting publication.
    pub live_pages: usize,
    /// Physical bytes released after every page and its GPU readers retire.
    pub bytes: u64,
}

impl StaticMeshPageRef {
    /// Whether two references see the same logical page reservation.
    pub fn same_page(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }

    /// Observe the physical allocation shared by the current plans.
    pub fn backing(&self) -> Option<StaticMeshBacking> {
        let plan = self.0.upgrade()?;
        Some(match plan.backing.as_ref()? {
            PageBacking::Pooled(allocation) => allocation.occupancy(),
            PageBacking::Dedicated(backing) => StaticMeshBacking {
                identity: backing.identity,
                live_pages: 1,
                bytes: u64::from(plan.count) * StaticMeshInstances::instance_stride(),
            },
        })
    }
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

    /// Replace the validated transforms without reallocating the group's range
    /// in its model buffer. The same ordered members retain their tags.
    /// Returns false if the instance count changed.
    #[must_use]
    pub fn replace_transforms(&mut self, replacement: Self) -> bool {
        if self.poses.len() != replacement.poses.len() {
            return false;
        }
        self.poses = replacement.poses;
        true
    }

    /// Upper bound on local distance amplification by any model in this group.
    pub fn max_scale(&self) -> f64 {
        self.poses.iter().map(scale_bound).fold(0.0, f64::max)
    }

    /// Weak identity for an ordered set of certified local-space poses.
    pub fn pose_lifetime(&self) -> Weak<[Affine3A]> {
        Arc::downgrade(&self.poses)
    }

    /// Assigns consecutive whole groups to exact-size pages owned by this call.
    /// A group larger than `capacity` remains a standalone draw.
    pub fn assign_pages<'a>(groups: impl IntoIterator<Item = &'a mut Self>, capacity: u32) {
        Self::plan_pages(groups, capacity, None);
    }

    /// Attach a permit acquired before packing this group's transforms.
    /// The reservation must cover exactly its one dedicated content page.
    pub fn with_reserved_page(mut self, reservation: DedicatedGpuReservation) -> Option<Self> {
        let count = self.poses.len() as u32;
        if reservation.bytes() != u64::from(count) * Self::instance_stride() {
            return None;
        }
        self.page = Some(PageAssignment {
            plan: PagePlan::new(count, Some(reservation)),
            first: 0,
        });
        Some(self)
    }

    /// Reserve backing for consecutive whole groups before publishing their draws.
    /// Returns the admitted prefix. The caller keeps ordinary coverage for every
    /// subsequent group. Dropping an unallocated plan immediately cancels its permit.
    pub fn admit_pages<'a>(
        groups: impl IntoIterator<Item = &'a mut Self>,
        capacity: u32,
        budget: &DedicatedGpuBudget,
    ) -> usize {
        Self::plan_pages(groups, capacity, Some(&|count| {
            let bytes = u64::from(count) * Self::instance_stride();
            Some(PagePlan::new(count, Some(budget.reserve(bytes)?)))
        }))
    }

    /// Admit logical pages using shared physical storage and the same prefix policy.
    pub fn admit_pooled_pages<'a>(
        groups: impl IntoIterator<Item = &'a mut Self>,
        capacity: u32,
        pool: &StaticMeshPagePool,
    ) -> usize {
        Self::plan_pages(groups, capacity, Some(&|count| {
            Some(Arc::new(PagePlan {
                count,
                backing: Some(PageBacking::Pooled(pool.allocate(count, capacity)?)),
            }))
        }))
    }

    fn plan_pages<'a>(
        groups: impl IntoIterator<Item = &'a mut Self>,
        capacity: u32,
        allocate: Option<&dyn Fn(u32) -> Option<Arc<PagePlan>>>,
    ) -> usize {
        fn finish(
            groups: &mut [&mut StaticMeshInstances],
            count: u32,
            allocate: Option<&dyn Fn(u32) -> Option<Arc<PagePlan>>>,
        ) -> usize {
            if groups.is_empty() {
                return 0;
            }
            let plan = if let Some(allocate) = allocate {
                if let Some(plan) = allocate(count) {
                    plan
                } else if groups.len() == 1 {
                    return 0;
                } else {
                    // A partial page can still fit. Keep draw priority and avoid
                    // a separate headroom query racing other budget consumers.
                    let (left, right) = groups.split_at_mut(groups.len() / 2);
                    let left_count = left.iter().map(|group| group.poses.len() as u32).sum();
                    let admitted = finish(left, left_count, Some(allocate));
                    return if admitted == left.len() {
                        admitted + finish(right, count - left_count, Some(allocate))
                    } else {
                        admitted
                    };
                }
            } else {
                PagePlan::new(count, None)
            };
            let mut first = plan.start();
            for group in groups.iter_mut() {
                group.page = Some(PageAssignment {
                    plan: plan.clone(),
                    first,
                });
                first += group.poses.len() as u32;
            }
            groups.len()
        }

        let mut pending = Vec::new();
        let mut used = 0u32;
        let mut admitted = 0;
        for group in groups {
            let count = group.poses.len() as u32;
            if count > capacity && allocate.is_none() {
                group.page = None;
                continue;
            }
            if used.checked_add(count).is_none_or(|end| end > capacity) {
                let n = finish(&mut pending, used, allocate);
                admitted += n;
                if n < pending.len() {
                    return admitted;
                }
                pending.clear();
                used = 0;
            }
            if count > capacity {
                group.page = None;
                return admitted;
            }
            pending.push(group);
            used += count;
        }
        admitted + finish(&mut pending, used, allocate)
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

    /// Weak ownership witness for a published logical page.
    pub fn page_ref(&self) -> Option<StaticMeshPageRef> {
        Some(StaticMeshPageRef(Arc::downgrade(&self.page.as_ref()?.plan)))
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

#[derive(Clone, Copy, PartialEq)]
struct Source {
    mesh: Option<AssetId<Mesh>>,
    material: Option<AssetId<StandardMaterial>>,
    model: ModelProperties,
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
    material_group: MaterialBindGroupIndex,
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

/// Current prepared static rows and conservative bounds for local shadow LOD selection.
pub struct LocalShadowGroup {
    pub source: crate::OpaqueShadowSource,
    pub aabb: Aabb,
    pub world_from_local: Affine3A,
    pub max_scale: f64,
    pub generation: Arc<()>,
}

pub(super) struct StockModelRows<'a> {
    pub(super) buffer: &'a Buffer,
    pub(super) binding: &'a BindGroup,
    pub(super) range: core::ops::Range<u32>,
    pub(super) material: AssetId<StandardMaterial>,
    pub(super) material_group: MaterialBindGroupIndex,
}

struct Group {
    aabb: Option<Aabb>,
    gpu_frustum_candidate: bool,
    local_policy_scale: OnceLock<f64>,
    // Allocate a witness only for observers of these exact prepared rows.
    depth_generation: OnceLock<Arc<()>>,
    shadow_scale: f64,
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
        self.depth_generation.take();
        if matches!(&self.prepared, Err(old) if *old <= reason) {
            return;
        }
        self.prepared = Err(reason);
    }

    fn update_source(&mut self, source: Source, poses: &Arc<[Affine3A]>) {
        let pose_changed = self.source.model != source.model || !Arc::ptr_eq(&self.poses, poses);
        if pose_changed {
            self.local_policy_scale.take();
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
    plan: Option<Arc<PagePlan>>,
    count: u32,
    groups: usize,
    used_by_ranges: bool,
    buffer: Option<Buffer>,
}

fn retain_page(pages: &mut HashMap<PageKey, Page>, key: PageKey, instances: &StaticMeshInstances) {
    let page = pages.entry(key).or_insert_with(|| Page {
        plan: instances.page.as_ref().map(|page| page.plan.clone()),
        count: instances.page_instance_count(),
        groups: 0,
        used_by_ranges: false,
        buffer: None,
    });
    page.groups += 1;
}

fn release_page(
    pages: &mut HashMap<PageKey, Page>,
    key: PageKey,
    entity: MainEntity,
    bytes: &AtomicU64,
) -> Option<Buffer> {
    let Entry::Occupied(mut entry) = pages.entry(key) else {
        unreachable!("extracted static group owns a page");
    };
    entry.get_mut().groups -= 1;
    if entry.get().groups == 0 {
        let page = entry.remove();
        if let Some(buffer) = page.buffer {
            // Managed ownership and its single last-reader fence follow the shared plan.
            if page
                .plan
                .as_ref()
                .is_some_and(|plan| plan.backing.is_some())
            {
                return None;
            }
            if page.used_by_ranges {
                return Some(buffer);
            }
            bytes.fetch_sub(buffer.size(), Ordering::Relaxed);
            tracing::debug!(target: "mundus_static_pages", event = "release", page = ?buffer.id(),
                entity = ?entity, entity_bits = entity.id().to_bits(), count = page.count,
                owned_bytes = buffer.size(), total_bytes = bytes.load(Ordering::Relaxed),
                "static model page");
        }
    }
    None
}

/// Current render-world model buffer and binding readiness for opted-in draws.
#[derive(Resource, Default)]
pub struct StaticMeshInstanceBuffers {
    groups: MainEntityHashMap<Group>,
    dormant_groups: MainEntityHashMap<Group>,
    local_role_changes: MainEntityHashMap<Entity>,
    pages: HashMap<PageKey, Page>,
    // Logical pages sharing backing also share their raster model binding.
    model_bind_groups: HashMap<(BufferId, BufferId), Arc<BindGroup>>,
    pub(super) stock_changes: MainEntityHashSet,
    ranges: MainEntityHashMap<Option<ranges::Candidate>>,
    retired: ranges::RetiredPages,
    primary: primary::PrimaryFrame,
    partition_writes: MainEntityHashMap<Arc<ranges::Partition>>,
    bytes: Arc<AtomicU64>,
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
    /// Token from the owner of the physical model rows. In-place model or range changes
    /// and loss of draw readiness revoke it, including on a shared page.
    pub(crate) fn depth_generation(&self, entity: MainEntity) -> Option<Arc<()>> {
        let group = self.groups.get(&entity)?;
        group.prepared.as_ref().ok()?;
        Some(group.depth_generation.get_or_init(|| Arc::new(())).clone())
    }

    pub(crate) fn depth_source(&self, entity: MainEntity) -> Option<crate::OpaqueShadowSource> {
        Self::prepared_depth_source(self.groups.get(&entity)?)
    }

    fn prepared_depth_source(group: &Group) -> Option<crate::OpaqueShadowSource> {
        group.prepared.as_ref().ok()?;
        Some(crate::OpaqueShadowSource {
            mesh: group.source.mesh?,
            material: group.source.material?,
            members: group.poses.len().try_into().ok()?,
        })
    }

    /// Inspect the ready source and ordered world-space rows of a static group.
    pub fn shadow_group(&self, entity: MainEntity) -> Option<(crate::OpaqueShadowSource, Arc<[Affine3A]>)> {
        let group = self.groups.get(&entity)?;
        if group.source.model.transform != Affine3A::IDENTITY {
            return None;
        }
        Some((Self::prepared_depth_source(group)?, group.poses.clone()))
    }

    /// Check the current extracted rows against a cooked world-space group.
    pub fn matches_cooked_poses(&self, entity: MainEntity, poses: &Weak<[Affine3A]>) -> bool {
        self.groups.get(&entity).is_some_and(|group| {
            group.source.model.transform == Affine3A::IDENTITY
                && std::ptr::eq(Arc::as_ptr(&group.poses), poses.as_ptr())
        })
    }

    pub(crate) fn depth_source_with_poses(
        &self,
        entity: MainEntity,
        poses: &Weak<[Affine3A]>,
    ) -> Option<crate::OpaqueShadowSource> {
        let group = self.groups.get(&entity)?;
        if group.source.model.transform != Affine3A::IDENTITY
            || !std::ptr::eq(Arc::as_ptr(&group.poses), poses.as_ptr())
        {
            return None;
        }
        Self::prepared_depth_source(group)
    }

    /// Ordinary shadow groups bind their own full page range. A view-specific
    /// subrange on the same representative has different draw eligibility.
    pub(crate) fn direct_shadow_source_with_poses(&self, entity: MainEntity, poses: &Weak<[Affine3A]>) -> Option<crate::OpaqueShadowSource> {
        if self.ranges.contains_key(&entity) { return None; }
        self.depth_source_with_poses(entity, poses)
    }

    /// Borrow a prepared immutable static model binding for the same physical storage owner.
    /// Shaders using this binding must consume exactly this group's world-space rows.
    pub(crate) fn opaque_packet_rows(
        &self,
        owner: MainEntity,
        poses: &Weak<[Affine3A]>,
        expected: crate::OpaqueShadowSource,
    ) -> Option<(BindGroup, core::ops::Range<u32>)> {
        if self.depth_source_with_poses(owner, poses)? != expected {
            return None;
        }
        let group = self.groups.get(&owner)?;
        Some((
            (*group.prepared.as_ref().ok()?.bind_group).clone(),
            group.range.clone(),
        ))
    }

    /// Prepared metadata for this representative. The first local demand computes a
    /// missing scale once; all faces reuse it until the transforms change.
    pub fn local_shadow_group(&self, main: MainEntity) -> Option<LocalShadowGroup> {
        let group = self.groups.get(&main)?;
        let source = Self::prepared_depth_source(group)?;
        let aabb = group.aabb?;
        let max_scale = Self::shadow_policy_scale(group)?;
        Some(LocalShadowGroup {
            source,
            aabb,
            world_from_local: group.source.model.transform,
            max_scale,
            generation: self.depth_generation(main)?,
        })
    }

    /// Directional qualification uses the current indexed source and cached
    /// scale without acquiring a local depth-generation witness.
    pub(crate) fn directional_shadow_group(&self, main: MainEntity) -> Option<(crate::OpaqueShadowSource, f64)> {
        let group = self.groups.get(&main)?;
        group.aabb?;
        Some((Self::prepared_depth_source(group)?, Self::shadow_policy_scale(group)?))
    }

    pub(crate) fn directional_opaque_scale(
        &self,
        main: MainEntity,
        mesh: AssetId<Mesh>,
        material: bevy_asset::UntypedAssetId,
    ) -> Option<f64> {
        if self.ranges.contains_key(&main) {
            return None;
        }
        let group = self.groups.get(&main)?;
        let source = Self::prepared_depth_source(group)?;
        if source.mesh != mesh || source.material.untyped() != material {
            return None;
        }
        Self::shadow_policy_scale(group)
    }

    fn shadow_policy_scale(group: &Group) -> Option<f64> {
        let max_scale = if group.shadow_scale > 0. {
            group.shadow_scale
        } else {
            *group.local_policy_scale.get_or_init(|| {
                let local = group.poses.iter().map(scale_bound).fold(0., f64::max);
                world_scale(&group.source.model.transform, local)
            })
        };
        (max_scale.is_finite() && max_scale > 0.).then_some(max_scale)
    }

    pub(crate) fn local_role_changes(&self) -> &MainEntityHashMap<Entity> {
        &self.local_role_changes
    }

    pub(crate) fn local_group_source(&self, main: MainEntity) -> Option<(AssetId<Mesh>, AssetId<StandardMaterial>)> {
        let group = self.groups.get(&main)?;
        group.source.mesh.zip(group.source.material)
    }

    /// Whether an entity belongs to the static model path, including pending and dormant groups.
    pub fn contains_group(&self, entity: MainEntity) -> bool {
        self.groups.contains_key(&entity)
            || self.ranges.contains_key(&entity)
            || self.dormant_groups.contains_key(&entity)
    }

    /// Returns the number of instances prepared for this entity generation and exact mesh.
    pub fn instance_count(&self, entity: MainEntity, mesh: AssetId<Mesh>) -> Option<u32> {
        let group = self.groups.get(&entity)?;
        (group.prepared.is_ok() && group.source.mesh == Some(mesh))
            .then_some(group.poses.len() as u32)
    }

    pub(crate) fn bound_material_slot(&self, entity: MainEntity) -> Option<MaterialBindGroupSlot> {
        Some(self.groups.get(&entity)?.prepared.as_ref().ok()?.key.rows.material_slot)
    }

    pub(crate) fn owns_rigid_rows(&self, entity: MainEntity, mesh: AssetId<Mesh>, material: bevy_asset::UntypedAssetId) -> bool {
        !self.ranges.contains_key(&entity)
            && self.groups.get(&entity).is_some_and(|group| group.source.mesh == Some(mesh)
                && group.source.material.is_some_and(|asset| asset.untyped() == material))
    }

    /// Current rigid group in one lookup. Range aliases and partition
    /// representatives keep their own draw command and per-source accounting.
    fn stock_rigid_group(
        &self, entity: MainEntity, mesh: AssetId<Mesh>,
    ) -> Option<(&Group, &Prepared)> {
        if self.ranges.contains_key(&entity) { return None; }
        let group = self.groups.get(&entity)?;
        let prepared = group.prepared.as_ref().ok()?;
        if group.source.mesh != Some(mesh) || group.range.is_empty() { return None; }
        Some((group, prepared))
    }

    pub(crate) fn rigid_row_changes(&self) -> &MainEntityHashSet {
        &self.stock_changes
    }

    pub(crate) fn stock_rigid_rows(
        &self, entity: MainEntity, mesh: AssetId<Mesh>,
    ) -> Option<(&BindGroup, core::ops::Range<u32>, AssetId<StandardMaterial>, MaterialBindGroupSlot)> {
        let (group, prepared) = self.stock_rigid_group(entity, mesh)?;
        Some((&prepared.bind_group, group.range.clone(), group.source.material?, prepared.key.rows.material_slot))
    }

    pub(super) fn stock_rigid_model(
        &self, entity: MainEntity, mesh: AssetId<Mesh>,
    ) -> Option<StockModelRows<'_>> {
        let (group, prepared) = self.stock_rigid_group(entity, mesh)?;
        Some(StockModelRows {
            buffer: self.pages.get(&group.page)?.buffer.as_ref()?,
            binding: &prepared.bind_group,
            range: group.range.clone(),
            material: group.source.material?,
            material_group: prepared.key.material_group,
        })
    }

    /// The batch owner supplies an AABB over these model poses and every
    /// validated authored tier. A different binding or a subset has no claim on it.
    #[cfg(feature = "render-debug")]
    pub(crate) fn diagnostic_authored_group_bounds(
        &self,
        entity: MainEntity,
        source: AssetId<Mesh>,
        binding: &BindGroup,
        rows: &core::ops::Range<u32>,
    ) -> Option<[[f32; 3]; 2]> {
        let (group, prepared) = self.stock_rigid_group(entity, source)?;
        if !group.gpu_frustum_candidate || group.range != *rows || prepared.bind_group.id() != binding.id() {
            return None;
        }
        let bounds = group.aabb?;
        let pose = group.source.model.transform;
        let center = pose.transform_point3a(bounds.center);
        let half = pose.matrix3.x_axis.abs() * bounds.half_extents.x
            + pose.matrix3.y_axis.abs() * bounds.half_extents.y
            + pose.matrix3.z_axis.abs() * bounds.half_extents.z;
        (center.is_finite() && half.is_finite() && half.min_element() >= 0.0)
            .then_some([center.to_array(), half.to_array()])
    }

    pub(super) fn gpu_frustum_bounds(&self, entity: MainEntity) -> Option<(&Aabb, &Affine3A)> {
        let group = self.groups.get(&entity)?;
        group.gpu_frustum_candidate.then_some((group.aabb.as_ref()?, &group.source.model.transform))
    }

    pub(super) fn bind_model_metadata(
        &mut self,
        pipeline: &MeshPipeline,
        device: &RenderDevice,
        cache: &PipelineCache,
        model: &Buffer,
        metadata: &Buffer,
    ) -> Arc<BindGroup> {
        self.model_bind_groups.entry((model.id(), metadata.id()))
            .or_insert_with(|| Arc::new(pipeline.mesh_layouts.model_only(
                device, cache, &model.as_entire_binding(), metadata,
            )))
            .clone()
    }

    /// Bytes of physical model storage, including managed and range pages awaiting their last GPU readers.
    pub fn resident_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn draw<P: PhaseItem>(&self, item: &P, mesh: Option<AssetId<Mesh>>) -> Draw<'_> {
        self.draw_in_view(item, mesh, None)
    }

    pub(super) fn draw_in_view<P: PhaseItem>(
        &self,
        item: &P,
        mesh: Option<AssetId<Mesh>>,
        eye: Option<Entity>,
    ) -> Draw<'_> {
        if self.primary_blocks::<P>(eye, item.main_entity()) { return Draw::Pending; }
        if let Some(candidate) = self.ranges.get(&item.main_entity()) {
            let Some(candidate) = candidate else { return Draw::Pending };
            if candidate.admitted() && eye == Some(candidate.eye)
                && matches!(item.extra_index(), PhaseItemExtraIndex::None)
                && stock_planar_lods::static_color_phase::<P>().is_some()
                && candidate.source.mesh == mesh
                && let Some(range) = &candidate.ready
                && let Some(group) = self.groups.get(&candidate.owner)
                && let Ok(prepared) = &group.prepared
            {
                return Draw::Ready(&prepared.bind_group, range.clone());
            }
            return Draw::Pending;
        }
        let entity = item.main_entity();
        let Some(group) = self.groups.get(&entity) else {
            if self.dormant_groups.contains_key(&entity) {
                return Draw::Pending;
            }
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

pub(crate) enum Draw<'a> {
    Ordinary,
    Pending,
    Ready(&'a BindGroup, core::ops::Range<u32>),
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

type StaticSourceQuery = (
    Entity,
    Read<StaticMeshInstances>,
    Option<Read<Aabb>>,
    Option<Read<Mesh3d>>,
    Option<Read<MeshMaterial3d<StandardMaterial>>>,
    Option<Read<GlobalTransform>>,
    Has<NotShadowReceiver>,
    Has<TransmittedShadowReceiver>,
    Option<Read<MeshTag>>,
    Has<GpuFrustumCandidate>,
    Has<NoFrustumCulling>,
    Has<DormantStaticMeshInstances>,
);

type ChangedStaticSource = Or<(
    Changed<StaticMeshInstances>,
    Changed<Aabb>,
    Changed<Mesh3d>,
    Changed<MeshMaterial3d<StandardMaterial>>,
    Changed<GlobalTransform>,
    Changed<NotShadowReceiver>,
    Changed<TransmittedShadowReceiver>,
    Changed<MeshTag>,
    Changed<GpuFrustumCandidate>,
    Changed<NoFrustumCulling>,
    Added<DormantStaticMeshInstances>,
)>;

#[derive(bevy_ecs::system::SystemParam)]
pub(super) struct StaticSourceChanges<'w, 's> {
    changed: Query<'w, 's, StaticSourceQuery, ChangedStaticSource>,
    current: Query<'w, 's, StaticSourceQuery>,
    removed_aabb: RemovedComponents<'w, 's, Aabb>,
    removed_mesh: RemovedComponents<'w, 's, Mesh3d>,
    removed_material: RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
    removed_transform: RemovedComponents<'w, 's, GlobalTransform>,
    removed_no_shadow: RemovedComponents<'w, 's, NotShadowReceiver>,
    removed_transmitted: RemovedComponents<'w, 's, TransmittedShadowReceiver>,
    removed_tag: RemovedComponents<'w, 's, MeshTag>,
    removed_gpu_frustum_candidate: RemovedComponents<'w, 's, GpuFrustumCandidate>,
    removed_no_frustum: RemovedComponents<'w, 's, NoFrustumCulling>,
    removed_dormant: RemovedComponents<'w, 's, DormantStaticMeshInstances>,
    removed_sources: Local<'s, EntityHashSet>,
}

impl StaticSourceChanges<'_, '_> {
    fn visit(&mut self, mut update: impl FnMut(ROQueryItem<'_, '_, StaticSourceQuery>)) {
        // An absent optional component cannot match Changed. Re-read the live
        // source after removals, including when several inputs disappeared at once.
        self.removed_sources.clear();
        self.removed_sources.extend(
            self.removed_aabb
                .read()
                .chain(self.removed_mesh.read())
                .chain(self.removed_material.read())
                .chain(self.removed_transform.read())
                .chain(self.removed_no_shadow.read())
                .chain(self.removed_transmitted.read())
                .chain(self.removed_tag.read())
                .chain(self.removed_gpu_frustum_candidate.read())
                .chain(self.removed_no_frustum.read())
                .chain(self.removed_dormant.read()),
        );
        for row in &self.changed {
            self.removed_sources.remove(row.0);
            update(row);
        }
        for row in self.current.iter_many(self.removed_sources.iter().copied()).flatten() {
            update(row);
        }
    }
}

/// Move ownership without touching its page reference or uploaded row key.
/// On waking, extraction restores the scale from the current source and
/// preparation validates the current asset binding before publishing it.
fn set_group_dormancy(
    groups: &mut MainEntityHashMap<Group>,
    dormant_groups: &mut MainEntityHashMap<Group>,
    scales: Option<&mut StaticShadowCasterScales>,
    entity: MainEntity,
    dormant: bool,
) -> bool {
    if dormant {
        let Some(mut group) = groups.remove(&entity) else {
            return false;
        };
        if let Some(scales) = scales {
            scales.remove(group.source.mesh, group.shadow_scale);
        }
        group.shadow_scale = 0.;
        group.invalidate(UploadReason::BindingKey);
        dormant_groups.insert(entity, group);
    } else {
        let Some(group) = dormant_groups.remove(&entity) else {
            return false;
        };
        groups.insert(entity, group);
    }
    true
}

pub(super) fn extract(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    mut scales: Option<ResMut<StaticShadowCasterScales>>,
    queue: Res<RenderQueue>,
    mut removed: Extract<RemovedComponents<StaticMeshInstances>>,
    synced: Extract<Query<RenderEntity>>,
    mut sources: Extract<StaticSourceChanges>,
) {
    let StaticMeshInstanceBuffers {
        groups,
        dormant_groups,
        pages,
        bytes,
        retired,
        local_role_changes,
        stock_changes,
        ..
    } = &mut *buffers;
    retired.collect(bytes);
    local_role_changes.clear();
    stock_changes.clear();
    let mut role_changed = |main: MainEntity| {
        if let Ok(render) = synced.get(main.id()) {
            local_role_changes.insert(main, render);
        }
    };
    for entity in removed.read() {
        let entity = MainEntity::from(entity);
        let active = groups.remove(&entity);
        let was_active = active.is_some();
        if let Some(group) = active.or_else(|| dormant_groups.remove(&entity)) {
            stock_changes.insert(entity);
            role_changed(entity);
            if was_active && let Some(scales) = scales.as_deref_mut() {
                scales.remove(group.source.mesh, group.shadow_scale);
            }
            let page = group.page;
            drop(group);
            retired.enqueue(release_page(pages, page, entity, bytes), &queue);
        }
    }
    sources.visit(|(entity, instances, aabb, mesh, material, transform, no_shadow, transmitted, tag, gpu_frustum_candidate, no_frustum, dormant)| {
        let entity = MainEntity::from(entity);
        stock_changes.insert(entity);
        let moved = (dormant || !dormant_groups.is_empty())
            && set_group_dormancy(groups, dormant_groups, scales.as_deref_mut(), entity, dormant);
        let bank = if dormant { &mut *dormant_groups } else { &mut *groups };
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
        match bank.entry(entity) {
            Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                group.aabb = aabb.copied();
                group.gpu_frustum_candidate = gpu_frustum_candidate && !no_frustum;
                if moved || (!dormant && (group.source.mesh != source.mesh || group.source.material != source.material)) {
                    role_changed(entity);
                }
                if group.page != page || group.range != range {
                    group.resident_rows = None;
                    group.invalidate(UploadReason::PageRange);
                    retired.enqueue(release_page(pages, group.page, entity, bytes), &queue);
                    retain_page(pages, page, instances);
                    group.page = page;
                    group.range = range;
                }
                if !dormant && let Some(scales) = scales.as_deref_mut()
                    && (moved || group.source.mesh != source.mesh
                        || group.source.model.transform != source.model.transform
                        || !Arc::ptr_eq(&group.poses, &instances.poses))
                {
                    if !moved {
                        scales.remove(group.source.mesh, group.shadow_scale);
                    }
                    group.shadow_scale =
                        scales.insert(source.mesh, &source.model.transform, instances);
                }
                group.update_source(source, &instances.poses);
            }
            Entry::Vacant(entry) => {
                role_changed(entity);
                retain_page(pages, page, instances);
                entry.insert(Group {
                    aabb: aabb.copied(),
                    gpu_frustum_candidate: gpu_frustum_candidate && !no_frustum,
                    local_policy_scale: OnceLock::new(),
                    depth_generation: OnceLock::new(),
                    shadow_scale: if dormant {
                        0.
                    } else {
                        scales.as_deref_mut().map_or(0., |s| {
                            s.insert(source.mesh, &source.model.transform, instances)
                        })
                    },
                    source,
                    poses: instances.poses.clone(),
                    page,
                    range,
                    resident_rows: None,
                    prepared: Err(UploadReason::Initial),
                });
            }
        }
    });
}

#[derive(Resource, Default)]
pub(super) struct RenderStaticMeshRowTags(MainEntityHashMap<Arc<[u32]>>);

impl RenderStaticMeshRowTags {
    fn set(&mut self, entity: MainEntity, tags: Option<&StaticMeshRowTags>) -> bool {
        match tags {
            Some(StaticMeshRowTags(tags)) => {
                if self.0.get(&entity).is_some_and(|old| Arc::ptr_eq(old, tags)) {
                    return false;
                }
                self.0.insert(entity, tags.clone());
                true
            }
            None => self.0.remove(&entity).is_some(),
        }
    }
}

fn extract_row_tags(
    mut main: ResMut<MainWorld>,
    mut cache: ResMut<RenderStaticMeshRowTags>,
    mut instances: ResMut<StaticMeshInstanceBuffers>,
) {
    let StaticMeshInstanceBuffers {
        groups,
        dormant_groups,
        stock_changes,
        ..
    } = &mut *instances;
    let mut pending = std::mem::take(&mut main.resource_mut::<PendingStaticMeshRowTags>().0);
    // Stock extraction already tracks group replacement and retirement. The
    // component hooks add tag-only edits so idle frames need no group scan.
    pending.extend(stock_changes.iter().copied());
    for entity in pending.drain() {
        let tags = main.get::<StaticMeshRowTags>(entity.id()).filter(|tags| {
            main.get::<StaticMeshInstances>(entity.id())
                .is_some_and(|instances| instances.poses.len() == tags.0.len())
        });
        if cache.set(entity, tags)
            && let Some(group) = groups.get_mut(&entity).or_else(|| dormant_groups.get_mut(&entity))
        {
            group.resident_rows = None;
            group.invalidate(UploadReason::OtherSource);
        }
    }
    main.resource_mut::<PendingStaticMeshRowTags>().0 = pending;
}

pub(super) struct ResolvedBinding {
    key: Binding,
    metadata: Buffer,
}

type BindingCache = HashMap<(AssetId<Mesh>, AssetId<StandardMaterial>), Option<ResolvedBinding>>;

pub(super) fn needs_vertex_decode_metadata(compression: MeshAttributeCompressionFlags) -> bool {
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

struct PendingBindingUpdate {
    upload: PendingUpload,
    storage: BufferId,
}

#[derive(Default)]
pub(super) struct UploadScratch {
    pending: Vec<PendingUpload>,
    binding_updates: Vec<PendingBindingUpdate>,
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
        self.uniforms.extend(
            poses
                .iter()
                .map(|pose| Self::row(pose, model, binding, model.tag)),
        );
    }

    fn append_tagged(
        &mut self,
        poses: &[Affine3A],
        model: &ModelProperties,
        binding: RowBinding,
        tags: &[u32],
    ) {
        assert_eq!(poses.len(), tags.len());
        self.uniforms.extend(
            poses
                .iter()
                .zip(tags)
                .map(|(pose, &tag)| Self::row(pose, model, binding, Some(tag))),
        );
    }

    fn row(
        pose: &Affine3A,
        model: &ModelProperties,
        binding: RowBinding,
        tag: Option<u32>,
    ) -> MeshUniform {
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
            tag,
            Some(binding.metadata_index),
        )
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
        row_tags: Option<&RenderStaticMeshRowTags>,
        mut measurement: Option<&mut PrepareMeasurement<'_>>,
    ) {
        let max_instances = (MAX_UPLOAD_BYTES / stride) as u32;
        let Self { pending, encoding, .. } = self;
        let StaticMeshInstanceBuffers {
            groups,
            pages,
            bytes,
            partition_writes,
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
            if let Some(tags) = row_tags {
                for upload in run {
                    let group = &groups[&upload.entity];
                    let model = &group.source.model;
                    let key = upload.prepared.key.rows;
                    if let Some(tags) = tags.0.get(&upload.entity) {
                        encoder.append_tagged(&group.poses, model, key, tags);
                    } else {
                        encoder.append(&group.poses, model, key);
                    }
                }
            } else {
                for upload in run {
                    let group = &groups[&upload.entity];
                    encoder.append(&group.poses, &group.source.model, upload.prepared.key.rows);
                }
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
            if !partition_writes.is_empty() && let Some(owner) = partition_writes.get(&upload.entity) {
                owner.writes.fetch_add(1, Ordering::Relaxed);
                owner.written.fetch_add(member_bytes, Ordering::Relaxed);
            }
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
                    offset_bytes = u64::from(upload.range.start) * stride, upload_bytes = member_bytes, owned_bytes = storage.size(), total_bytes = bytes.load(Ordering::Relaxed),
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
    row_tags: Option<Res<RenderStaticMeshRowTags>>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocator: Res<MeshAllocator>,
    fallback: Res<MeshMetadataFallbackBuffer>,
    pipeline: Res<MeshPipeline>,
    cache: Res<PipelineCache>,
    (mut row_updates, budget, frame): (
        Option<ResMut<RowBindingUpdates>>,
        Option<Res<StaticGpuSceneBudget>>,
        Res<FrameCount>,
    ),
    mut bindings: Local<BindingCache>,
    mut scratch: Local<UploadScratch>,
) {
    let mut measurement = stats.as_deref_mut().map(PrepareMeasurement::begin);
    let budget = budget.as_deref().map(|budget| budget.0.as_ref());
    let can_patch = row_updates
        .as_deref_mut()
        .is_some_and(|updates| updates.prepare_frame(budget));
    if buffers.groups.is_empty() {
        // The last active group may have gone dormant and dropped its binding.
        buffers.model_bind_groups.retain(|_, binding| Arc::strong_count(binding) > 1);
        return;
    }
    let capacity = StaticMeshInstances::capacity(&device);
    let stride = StaticMeshInstances::instance_stride();
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        model_bind_groups,
        stock_changes,
        partition_writes,
        bytes,
        ..
    } = &mut *buffers;
    for (&entity, group) in groups.iter_mut() {
        let Some((mesh, material)) = group.source.mesh.zip(group.source.material) else {
            if group.prepared.is_ok() {
                stock_changes.insert(entity);
            }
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
                    material_group: material.binding.group,
                    metadata_buffer: metadata_buffer.id(),
                },
                metadata: metadata_buffer.clone(),
            })
        });
        let Some(ResolvedBinding { key, metadata }) = binding else {
            if group.prepared.is_ok() {
                stock_changes.insert(entity);
            }
            group.invalidate(UploadReason::Unavailable);
            continue;
        };
        let action = group.prepare_action(*key);
        if action == PrepareAction::Ready {
            continue;
        }
        // The indirect job reads its row fields on the GPU. Only availability
        // or a change to the bound groups affects its submission identity.
        if group.prepared.as_ref().ok().is_none_or(|previous| {
            previous.key.material_group != key.material_group
                || previous.key.metadata_buffer != key.metadata_buffer
        }) {
            stock_changes.insert(entity);
        }
        group.depth_generation.take();
        let page = pages
            .get_mut(&group.page)
            .expect("extracted static group owns a page");
        if page.count > capacity {
            stock_changes.insert(entity);
            group.invalidate(UploadReason::Unavailable);
            continue;
        }
        let storage = page.buffer.get_or_insert_with(|| {
            let descriptor = BufferDescriptor {
                label: Some("static mesh model page"),
                size: u64::from(page.count) * stride,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            };
            let buffer = match page.plan.as_ref().and_then(|plan| plan.backing.as_ref()) {
                Some(PageBacking::Dedicated(managed)) => managed.buffer(&device, &descriptor, bytes),
                Some(PageBacking::Pooled(allocation)) => allocation.buffer(&device, bytes),
                None => {
                    let buffer = device.create_buffer(&descriptor);
                    bytes.fetch_add(buffer.size(), Ordering::Relaxed);
                    buffer
                }
            };
            let pooled = page.plan.as_ref().is_some_and(|plan| matches!(plan.backing, Some(PageBacking::Pooled(_))));
            tracing::debug!(target: "mundus_static_pages", event = if pooled { "attach" } else { "allocate" }, page = ?buffer.id(),
                entity = ?entity, entity_bits = entity.id().to_bits(), count = page.count,
                owned_bytes = buffer.size(), total_bytes = bytes.load(Ordering::Relaxed),
                "static model page");
            buffer
        });
        let bind_group = model_bind_groups.entry((storage.id(), key.metadata_buffer)).or_insert_with(|| {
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
            let upload = PendingUpload {
                entity,
                page: group.page,
                range: group.range.clone(),
                prepared,
            };
            if can_patch && group.resident_rows.is_some() {
                scratch.binding_updates.push(PendingBindingUpdate {
                    upload,
                    storage: storage.id(),
                });
            } else {
                scratch.pending.push(upload);
            }
        }
    }

    if !scratch.binding_updates.is_empty() {
        let updates = row_updates.as_deref_mut().expect("available row binding updates");
        let budget = budget.expect("shared row update budget");
        if updates.stage(
            &mut scratch.binding_updates,
            pages,
            budget,
            &device,
            &queue,
            &cache,
            frame.0,
        ) {
            for patch in scratch.binding_updates.drain(..) {
                let upload = patch.upload;
                let group = groups.get_mut(&upload.entity).expect("queued static group");
                group.resident_rows = Some(upload.prepared.key.rows);
                group.prepared = Ok(upload.prepared);
                if let Some(owner) = partition_writes.get(&upload.entity) {
                    owner.writes.fetch_add(1, Ordering::Relaxed);
                    owner.written.fetch_add(row_bindings::UPDATE_BYTES, Ordering::Relaxed);
                }
            }
        } else {
            let UploadScratch { pending, binding_updates, .. } = &mut *scratch;
            pending.extend(binding_updates.drain(..).map(|patch| patch.upload));
        }
    }
    scratch.flush(&mut buffers, &queue, stride, row_tags.as_deref(), measurement.as_mut());
    buffers.model_bind_groups.retain(|_, binding| Arc::strong_count(binding) > 1);
    bindings.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_row_tags_queue_inserts_replacements_and_removals() {
        let mut world = World::new();
        world.init_resource::<PendingStaticMeshRowTags>();
        let instances = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
        let tags = |value| StaticMeshRowTags::new(&instances, Arc::from([value])).unwrap();
        let entity = world.spawn(tags(1)).id();
        let render_key = MainEntity::from(entity);
        let expect_change = |world: &mut World| {
            let mut changes = world.resource_mut::<PendingStaticMeshRowTags>();
            assert_eq!(changes.0.len(), 1);
            assert!(changes.0.remove(&render_key));
        };
        expect_change(&mut world);
        world.entity_mut(entity).insert(tags(2));
        expect_change(&mut world);
        world.entity_mut(entity).remove::<StaticMeshRowTags>();
        expect_change(&mut world);
    }

    #[test]
    fn source_extraction_reports_dormancy_changes_once() {
        #[derive(Resource, Default)]
        struct Observed(Vec<(Entity, bool)>);

        let mut world = World::new();
        world.init_resource::<Observed>();
        let entity = world
            .spawn(StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap())
            .id();
        let mut schedule = Schedule::default();
        schedule.add_systems(|mut sources: StaticSourceChanges, mut observed: ResMut<Observed>| {
            observed.0.clear();
            sources.visit(|row| observed.0.push((row.0, row.11)));
        });
        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(entity, false)]);

        world.entity_mut(entity).insert(DormantStaticMeshInstances);
        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(entity, true)]);
        schedule.run(&mut world);
        assert!(world.resource::<Observed>().0.is_empty());

        world.entity_mut(entity).remove::<DormantStaticMeshInstances>();
        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(entity, false)]);
        schedule.run(&mut world);
        assert!(world.resource::<Observed>().0.is_empty());
    }

    #[test]
    fn dormant_groups_keep_rows_and_revalidate_before_reuse() {
        let entity = Entity::PLACEHOLDER.into();
        let mesh = AssetId::<Mesh>::default();
        let instances = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
        let mut scales = StaticShadowCasterScales::default();
        let shadow_scale = scales.insert(Some(mesh), &Affine3A::IDENTITY, &instances);
        let rows = RowBinding {
            material_slot: MaterialBindGroupSlot(2),
            metadata_index: 3,
        };
        let binding = Binding {
            rows,
            material_group: MaterialBindGroupIndex(1),
            metadata_buffer: BufferId::new(),
        };
        let page = PageKey::Standalone(entity);
        let mut buffers = StaticMeshInstanceBuffers::default();
        retain_page(&mut buffers.pages, page, &instances);
        buffers.groups.insert(
            entity,
            Group {
                aabb: None,
                gpu_frustum_candidate: false,
                local_policy_scale: OnceLock::new(),
                depth_generation: OnceLock::from(Arc::new(())),
                shadow_scale,
                poses: instances.poses.clone(),
                source: Source {
                    mesh: Some(mesh),
                    material: None,
                    model: ModelProperties {
                        transform: Affine3A::IDENTITY,
                        flags: 0,
                        tag: None,
                    },
                },
                page,
                range: 0..1,
                resident_rows: Some(rows),
                prepared: Err(UploadReason::Unavailable),
            },
        );
        let change = |buffers: &mut StaticMeshInstanceBuffers,
                      scales: &mut StaticShadowCasterScales,
                      dormant| {
            set_group_dormancy(
                &mut buffers.groups,
                &mut buffers.dormant_groups,
                Some(scales),
                entity,
                dormant,
            )
        };
        assert!(change(&mut buffers, &mut scales, true));
        assert!(!change(&mut buffers, &mut scales, true));
        assert!(!buffers.groups.contains_key(&entity));
        assert!(buffers.contains_group(entity));
        assert!(buffers.depth_generation(entity).is_none());
        assert!(buffers.dormant_groups[&entity].depth_generation.get().is_none());
        assert!(scales.get(mesh).is_none());
        assert_eq!(buffers.pages[&page].groups, 1);

        assert!(change(&mut buffers, &mut scales, false));
        let group = &buffers.groups[&entity];
        assert!(group.prepared.is_err());
        assert_eq!(group.prepare_action(binding), PrepareAction::Rebind);
        for changed in [
            RowBinding { metadata_index: 4, ..rows },
            RowBinding { material_slot: MaterialBindGroupSlot(4), ..rows },
        ] {
            assert_eq!(
                group.prepare_action(Binding { rows: changed, ..binding }),
                PrepareAction::Upload
            );
        }
        assert_eq!(buffers.pages[&page].groups, 1);
    }

    #[test]
    fn static_source_changes_visit_current_rows_once() {
        #[derive(Resource, Default)]
        struct Observed(Vec<(Entity, Option<u32>, bool)>);

        let mut world = World::new();
        world.init_resource::<Observed>();
        let source = world
            .spawn((
                StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap(),
                MeshTag::new(7),
                NotShadowReceiver,
            ))
            .id();
        let unrelated = world.spawn(MeshTag::new(8)).id();
        let mut schedule = Schedule::default();
        schedule.add_systems(|mut sources: StaticSourceChanges, mut observed: ResMut<Observed>| {
            observed.0.clear();
            sources.visit(|row| {
                observed
                    .0
                    .push((row.0, row.8.map(|tag| tag.value), row.6));
            });
        });

        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(source, Some(7), true)]);

        world.entity_mut(unrelated).remove::<MeshTag>();
        schedule.run(&mut world);
        assert!(world.resource::<Observed>().0.is_empty());

        world
            .entity_mut(source)
            .remove::<(MeshTag, NotShadowReceiver)>();
        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(source, None, false)]);

        world.entity_mut(source).insert(MeshTag::new(9));
        schedule.run(&mut world);
        assert_eq!(world.resource::<Observed>().0, [(source, Some(9), false)]);
    }

    #[test]
    fn removing_largest_caster_restores_current_source_scale() {
        let mesh = Some(AssetId::<Mesh>::default());
        let models = StaticMeshInstances::new(vec![Affine3A::IDENTITY].into()).unwrap();
        let mut scales = StaticShadowCasterScales::default();
        let unit = scales.insert(mesh, &Affine3A::IDENTITY, &models);
        let large = scales.insert(mesh, &Affine3A::from_scale(Vec3::splat(4.)), &models);
        assert!(large >= 4. && large < 4.00001);
        assert_eq!(scales.get(mesh.unwrap()), Some(large));
        scales.remove(mesh, large);
        assert_eq!(scales.get(mesh.unwrap()), Some(unit));
        scales.remove(mesh, unit);
        assert!(scales.get(mesh.unwrap()).is_none());
    }

    #[test]
    fn cooked_pose_receipt_requires_the_same_rows_and_parent_transform() {
        let instances = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY; 3])).unwrap();
        let receipt = instances.pose_lifetime();
        let entity = MainEntity::from(Entity::PLACEHOLDER);
        let mut buffers = StaticMeshInstanceBuffers::default();
        let mut source = Source {
            mesh: Some(AssetId::default()),
            material: Some(AssetId::default()),
            model: ModelProperties {
                transform: Affine3A::IDENTITY,
                flags: 0,
                tag: None,
            },
        };
        buffers.groups.insert(
            entity,
            Group {
                aabb: None,
                gpu_frustum_candidate: false,
                local_policy_scale: OnceLock::new(),
                depth_generation: OnceLock::new(),
                shadow_scale: 0.,
                poses: instances.poses.clone(),
                source,
                page: PageKey::Standalone(entity),
                range: 0..3,
                resident_rows: None,
                prepared: Err(UploadReason::Initial),
            },
        );
        assert!(buffers.matches_cooked_poses(entity, &receipt));
        let another = Arc::from([Affine3A::IDENTITY; 3]);
        buffers
            .groups
            .get_mut(&entity)
            .unwrap()
            .update_source(source, &another);
        assert!(!buffers.matches_cooked_poses(entity, &receipt));
        source.model.transform = Affine3A::from_translation(Vec3::X);
        buffers
            .groups
            .get_mut(&entity)
            .unwrap()
            .update_source(source, &instances.poses);
        assert!(!buffers.matches_cooked_poses(entity, &receipt));
    }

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
        let key = Binding {
            rows: RowBinding {
                material_slot: MaterialBindGroupSlot(2),
                metadata_index: 3,
            },
            material_group: MaterialBindGroupIndex(2),
            metadata_buffer: BufferId::new(),
        };
        let mut group = Group {
            aabb: None,
            gpu_frustum_candidate: false,
            local_policy_scale: OnceLock::new(),
            depth_generation: OnceLock::new(),
            shadow_scale: 0.,
            poses: poses.clone(),
            source,
            page: PageKey::Room(1),
            range: 8..11,
            // A previously uploaded range can outlive the asset/bind group.
            resident_rows: Some(key.rows),
            prepared: Err(UploadReason::Unavailable),
        };
        let generation = Arc::new(());
        group.depth_generation.set(generation.clone()).unwrap();
        group.update_source(source, &poses);
        assert!(Arc::ptr_eq(
            group.depth_generation.get().unwrap(),
            &generation
        ));
        let lod = Source {
            mesh: Some(next),
            ..source
        };
        group.update_source(lod, &poses);
        assert!(group.depth_generation.get().is_none());
        group.depth_generation.set(Arc::new(())).unwrap();
        group.invalidate(UploadReason::Unavailable);
        assert!(group.depth_generation.get().is_none());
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
        let bytes = AtomicU64::new(0);
        let entity = MainEntity::from(Entity::PLACEHOLDER);
        retain_page(&mut pages, key(&first), &first);
        retain_page(&mut pages, key(&second), &second);
        retain_page(&mut pages, key(&reloaded), &reloaded);
        assert!(release_page(&mut pages, key(&first), entity, &bytes).is_none());
        assert_eq!(pages[&key(&second)].count, 5);
        assert_eq!(pages[&key(&second)].groups, 1);
        assert_eq!(second.instance_range(), 2..5);
        assert!(release_page(&mut pages, key(&second), entity, &bytes).is_none());
        assert!(!pages.contains_key(&key(&second)));
        assert!(pages.contains_key(&key(&reloaded)));
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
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

        let mut group = StaticMeshInstances::new(Arc::from(poses)).unwrap();
        assert!(StaticMeshRowTags::new(&group, Arc::from([19])).is_none());
        let tags = StaticMeshRowTags::new(&group, Arc::from([19, 3])).unwrap();
        let mut cache = RenderStaticMeshRowTags::default();
        let entity = MainEntity::from(Entity::PLACEHOLDER);
        assert!(cache.set(entity, Some(&tags)));
        assert!(!cache.set(entity, Some(&tags)));
        let replacement = StaticMeshInstances::new(Arc::from([
            Affine3A::from_translation(Vec3::Y),
            Affine3A::from_translation(Vec3::Z),
        ]))
        .unwrap();
        assert!(group.replace_transforms(replacement));
        encoder.begin(2);
        encoder.append_tagged(group.transforms(), &moved, key, &cache.0[&entity]);
        assert!(encoder.uniforms.iter().map(|row| row.tag).eq([19, 3]));
        assert!(cache.set(entity, None));
        assert!(!cache.set(entity, None));
        assert!(cache.0.is_empty());
    }
}
