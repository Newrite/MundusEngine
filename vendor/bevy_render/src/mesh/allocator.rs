//! Manages mesh vertex and index buffers.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
use bevy_app::{App, Plugin};
use bevy_asset::AssetId;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::{
    change_detection::DetectChanges as _,
    resource::Resource,
    schedule::IntoScheduleConfigs as _,
    system::{Res, ResMut},
    world::{FromWorld, World},
};
use bevy_log::warn;
use bevy_mesh::Indices;
use bevy_shape::{Aabb2d, BoundingVolume};
use glam::Vec4;
use smallvec::SmallVec;
use wgpu::{BufferUsages, COPY_BUFFER_ALIGNMENT, DownlevelFlags};

#[cfg(feature = "morph")]
use bevy_mesh::morph::MorphAttributes;

use crate::{
    GpuResourceAppExt, Render, RenderApp, RenderStartup, RenderSystems,
    mesh::{Mesh, MeshMetadata, MeshVertexBufferLayouts, RenderMesh},
    render_asset::{
        ExtractedAssets, PrepareNextFrameAssets, collect_render_assets_to_reextract, prepare_assets,
    },
    render_resource::BufferId,
    renderer::{RenderAdapter, RenderDevice, RenderQueue},
    slab_allocator::{
        Slab, SlabAllocationBufferSlice, SlabAllocator, SlabAllocatorSettings, SlabGroupError,
        SlabId, SlabItem, SlabItemLayout, SlabMemoryUsage, SlabRequest,
    },
};

/// A plugin that manages GPU memory for mesh data.
pub struct MeshAllocatorPlugin;

/// Priority of an application-owned, freshly extracted mesh.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedMeshPriority {
    /// First coverage for a visible mesh.
    Coverage,
    /// A mesh that already has coverage or serves an optional view.
    Ordinary,
}

/// A reservation for new backing buffers, including temporary buffer overlap.
pub trait MeshGrowthReservation: Send {
    /// Transfer responsibility for installed backing to the budget owner.
    ///
    /// Called after successful preparation of the buffers and scheduling the
    /// data copies. A reservation dropped without commit must release its charge.
    fn commit(self: Box<Self>);
}

/// An application policy consulted only when a managed mesh needs new backing.
pub trait ManagedMeshUploadBudget: Send + Sync + 'static {
    /// Changes when previously denied growth may be permitted. The allocator
    /// separately tracks changes to its available backed slots.
    fn revision(&self) -> u64;

    /// Reserves the full additional buffer size before the allocator grows.
    fn reserve_growth(
        &self,
        additional_buffer_bytes: u64,
        priority: ManagedMeshPriority,
    ) -> Option<Box<dyn MeshGrowthReservation>>;

    /// Observes actual allocator-owned backing, including unmanaged meshes and
    /// detached resize sources still awaiting queue completion.
    fn observe_backing(&self, _usage: SlabMemoryUsage) {}

    /// Publishes the minimum additional backing blocking a fresh coverage
    /// allocation so the budget can plan reclamation.
    fn set_coverage_growth_need(&self, _bytes: Option<u64>) {}
}

/// Progress of a fresh application-managed mesh, before material publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedMeshUploadStatus {
    /// The CPU payload is waiting for space in the allocator.
    Deferred {
        /// Full size of the denied additional buffers.
        additional_buffer_bytes: u64,
    },
    /// The allocator installed the mesh. The app still waits for `RenderMesh`.
    Allocated,
    /// The CPU payload was discarded before allocation.
    Canceled,
    /// The request could not be allocated because its mesh layout is invalid.
    Rejected,
    /// Device recovery invalidated the allocation after preparation consumed
    /// its CPU source. The application can retry with a fresh source asset.
    DeviceLost,
}

#[derive(Clone, Copy)]
struct ManagedMeshRequest {
    id: AssetId<Mesh>,
    priority: ManagedMeshPriority,
    cancel: bool,
}

const MANAGED_MESH_TRACE: &str = "bevy_render::mesh::allocator::managed";

#[derive(Clone, Copy, PartialEq, Eq)]
struct ManagedMeshAttempt {
    budget_revision: u64,
    allocator_generation: u64,
    priority: ManagedMeshPriority,
}

/// Optional render-world admission gate for an application's single uploading mesh.
///
/// The application sets its current fresh asset ID during extraction. Such a
/// mesh must stay privately owned until allocation and render preparation both
/// complete. Other meshes use ordinary Bevy allocation and preparation.
#[derive(Resource)]
pub struct ManagedMeshUpload {
    budget: Arc<dyn ManagedMeshUploadBudget>,
    request: Option<ManagedMeshRequest>,
    status: Option<ManagedMeshUploadStatus>,
    denied: Option<ManagedMeshAttempt>,
    backing: Option<SlabMemoryUsage>,
    coverage_growth_need: Option<u64>,
}

impl ManagedMeshUpload {
    /// Creates the render-world resource. The app owns the backing policy.
    pub fn new(budget: Arc<dyn ManagedMeshUploadBudget>) -> Self {
        Self {
            budget,
            request: None,
            status: None,
            denied: None,
            backing: None,
            coverage_growth_need: None,
        }
    }

    /// Tracks a fresh (previously unallocated) privately held mesh asset ID.
    pub fn request(&mut self, id: AssetId<Mesh>, priority: ManagedMeshPriority) {
        if let Some(request) = &mut self.request {
            if request.id == id {
                if request.priority != priority {
                    request.priority = priority;
                    self.update_coverage_growth_need();
                }
                return;
            }
        }
        self.clear_request();
        self.request = Some(ManagedMeshRequest {
            id,
            priority,
            cancel: false,
        });
    }

    /// Requests cancellation before allocation. A previously allocated mesh
    /// still follows normal handle retirement and queue completion.
    pub fn cancel(&mut self, id: AssetId<Mesh>) {
        if let Some(request) = &mut self.request {
            if request.id == id && !request.cancel {
                request.cancel = true;
                self.update_coverage_growth_need();
            }
        }
    }

    /// Reports the result for the current exact asset ID.
    pub fn status(&self, id: AssetId<Mesh>) -> Option<ManagedMeshUploadStatus> {
        self.request.filter(|request| request.id == id)?;
        self.status
    }

    /// Clears tracking after completion. The application must request and
    /// observe cancellation before releasing a deferred upload reservation.
    pub fn clear_request(&mut self) {
        self.request = None;
        self.status = None;
        self.denied = None;
        self.update_coverage_growth_need();
    }

    fn set_status(&mut self, status: ManagedMeshUploadStatus) {
        if self.status != Some(status) {
            self.status = Some(status);
            self.update_coverage_growth_need();
        }
    }

    fn update_coverage_growth_need(&mut self) {
        let need = match (self.request, self.status) {
            (
                Some(ManagedMeshRequest {
                    priority: ManagedMeshPriority::Coverage,
                    cancel: false,
                    ..
                }),
                Some(ManagedMeshUploadStatus::Deferred {
                    additional_buffer_bytes,
                }),
            ) if additional_buffer_bytes != 0 => Some(additional_buffer_bytes),
            _ => None,
        };
        if self.coverage_growth_need != need {
            self.coverage_growth_need = need;
            self.budget.set_coverage_growth_need(need);
        }
    }

    fn take_candidate(
        &mut self,
        extracted: &mut ExtractedAssets<RenderMesh>,
        waiting: &mut PrepareNextFrameAssets<RenderMesh>,
    ) -> Option<(ManagedMeshRequest, Mesh)> {
        let previous = waiting.take_deferred_before_prepare();
        let request = self.request?;
        if self.status == Some(ManagedMeshUploadStatus::Allocated) {
            return None;
        }
        let fresh = extracted
            .extracted
            .iter()
            .position(|(id, _)| *id == request.id)
            .map(|index| extracted.extracted.remove(index).1);
        extracted.added.remove(&request.id);
        let modified = extracted.modified.remove(&request.id);
        if self.status == Some(ManagedMeshUploadStatus::DeviceLost) {
            return None;
        }
        let unused = extracted.removed.contains(&request.id);
        if request.cancel || modified || unused {
            // Unused is still forwarded for normal RenderAsset cleanup.
            if self.status != Some(ManagedMeshUploadStatus::Canceled) {
                self.set_status(ManagedMeshUploadStatus::Canceled);
                tracing::trace!(
                    target: MANAGED_MESH_TRACE,
                    asset = ?request.id,
                    priority = ?request.priority,
                    operation = "canceled",
                    requested = request.cancel,
                    modified,
                    unused,
                    "managed mesh allocation"
                );
            }
            self.denied = None;
            return None;
        }
        if matches!(
            self.status,
            Some(ManagedMeshUploadStatus::Canceled | ManagedMeshUploadStatus::Rejected)
        ) {
            return None;
        }
        let mesh = if let Some(mesh) = fresh {
            self.denied = None;
            mesh
        } else {
            let (id, mesh) = previous?;
            if id != request.id {
                return None;
            }
            mesh
        };
        Some((request, mesh))
    }

    fn next_attempt(
        &self,
        priority: ManagedMeshPriority,
        allocator_generation: u64,
        allocator_changed: bool,
    ) -> Option<ManagedMeshAttempt> {
        let attempt = ManagedMeshAttempt {
            budget_revision: self.budget.revision(),
            allocator_generation,
            priority,
        };
        (allocator_changed || self.denied != Some(attempt)).then_some(attempt)
    }

    fn publish_allocated(
        &mut self,
        id: AssetId<Mesh>,
        mesh: Mesh,
        extracted: &mut ExtractedAssets<RenderMesh>,
    ) {
        // Generic preparation sees exactly one fresh payload. If its write
        // limiter queues it, that is an ordinary prepare retry, not another
        // physical allocation attempt.
        extracted.added.insert(id);
        extracted.extracted.push((id, mesh));
        self.set_status(ManagedMeshUploadStatus::Allocated);
        self.denied = None;
    }

    fn reset_backing(&mut self, allocator: &MeshAllocator) {
        if matches!(self.status, Some(ManagedMeshUploadStatus::Deferred { .. })) {
            // The previous attempt described a different allocator's holes.
            self.status = None;
            self.denied = None;
            self.update_coverage_growth_need();
        }
        self.publish_backing(allocator.memory_usage());
    }

    fn publish_backing(&mut self, usage: SlabMemoryUsage) {
        self.backing = Some(usage);
        self.budget.observe_backing(usage);
    }

    fn observe_backing(&mut self, allocator: &MeshAllocator, changed: bool) {
        if !changed
            && self
                .backing
                .is_some_and(|previous| previous.resize_source_bytes_in_flight == 0)
        {
            return;
        }
        let usage = allocator.memory_usage();
        if self.backing.is_none_or(|previous| {
            previous.created_buffer_bytes != usage.created_buffer_bytes
                || previous.detached_buffer_bytes != usage.detached_buffer_bytes
                || previous.resize_source_bytes_in_flight != usage.resize_source_bytes_in_flight
        }) {
            self.publish_backing(usage);
        }
    }
}

/// Manages the assignment of mesh data to GPU buffers.
///
/// The Bevy renderer tries to pack vertex and index data for multiple meshes
/// together so that multiple meshes can be drawn back-to-back without any
/// rebinding. This resource manages these buffers.
///
/// The [`MeshAllocatorSettings`] allows you to tune the behavior of the
/// allocator for better performance with your use case. Most applications won't
/// need to change the settings from their default values.
///
#[derive(Resource, Deref, DerefMut)]
pub struct MeshAllocator {
    /// Holds all buffers and offset allocators.
    #[deref]
    slab_allocator: SlabAllocator<MeshSlabItem>,

    /// Whether we can pack multiple vertex arrays into a single slab on this
    /// platform.
    ///
    /// This corresponds to [`DownlevelFlags::BASE_VERTEX`], which is unset on
    /// WebGL 2. On this platform, we must give each vertex array its own
    /// buffer, because we can't adjust the first vertex when we perform a draw.
    general_vertex_slabs_supported: bool,
    // Includes uploads that reuse the same buffer and address.
    content_generation: u64,
    // Changes when removals or uploads can change the set of backed holes.
    allocation_generation: u64,
}

/// Tunable parameters that customize the behavior of the allocator.
///
/// Generally, these parameters adjust the tradeoff between memory fragmentation
/// and speed. You can adjust them as desired for your application. Most
/// applications can stick with the default values.
#[derive(Resource, Deref, DerefMut)]
pub struct MeshAllocatorSettings {
    #[deref]
    pub slab_allocator_settings: SlabAllocatorSettings,

    /// Additional buffer usages to add to any vertex or index buffers created.
    pub extra_buffer_usages: BufferUsages,
}

impl Default for MeshAllocatorSettings {
    fn default() -> MeshAllocatorSettings {
        MeshAllocatorSettings {
            slab_allocator_settings: SlabAllocatorSettings::default(),
            extra_buffer_usages: BufferUsages::empty(),
        }
    }
}

/// The [`ElementLayout`] for morph displacements.
///
/// All morph displacements currently have the same element layout, so we only
/// need one of these.
#[cfg(feature = "morph")]
const MORPH_ATTRIBUTE_ELEMENT_LAYOUT: ElementLayout = ElementLayout {
    class: ElementClass::MorphTarget,
    size: size_of::<MorphAttributes>() as u64,
    elements_per_slot: 1,
    buffer_usages: ElementClass::MorphTarget.buffer_usages(true),
};

/// The ID of a single slab.
pub type MeshSlabId = SlabId<MeshSlabItem>;

/// Identity and descriptor size of a buffer currently owned by a mesh slab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshBacking {
    /// The allocator's slab for this buffer.
    pub slab: MeshSlabId,
    /// Identity of this allocation of the backing buffer.
    pub buffer: BufferId,
    /// The buffer descriptor size in bytes.
    pub bytes: u64,
}

/// The slab buffer and location within that slab in which each mesh is
/// allocated.
pub type MeshBufferSlice<'a> = SlabAllocationBufferSlice<'a, MeshSlabItem>;

/// The [`SlabItem`] implementation that describes the information needed to
/// allocate and free meshes.
pub struct MeshSlabItem;

impl SlabItem for MeshSlabItem {
    type Key = MeshAllocationKey;
    type Layout = ElementLayout;
    fn label() -> Cow<'static, str> {
        "mesh".into()
    }
}

/// IDs of the slabs associated with a single mesh.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct MeshSlabs {
    /// The slab storing the mesh's vertex data.
    pub vertex_slab_id: MeshSlabId,
    /// The slab storing the mesh's index data, if the mesh is indexed.
    pub index_slab_id: Option<MeshSlabId>,
    /// The slab storing the mesh's metadata.
    pub metadata_slab_id: Option<MeshSlabId>,
    /// The slab storing the mesh's morph target displacements, if the mesh has
    /// morph targets.
    #[cfg(feature = "morph")]
    pub morph_target_slab_id: Option<MeshSlabId>,
}

impl Slab<MeshSlabItem> {
    /// Returns the type of buffer that this is: vertex, index, metadata or morph target.
    pub fn element_class(&self) -> ElementClass {
        self.element_layout().class
    }
}

/// The handle used to retrieve a single mesh allocation.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeshAllocationKey {
    /// The ID of the mesh asset.
    pub mesh_id: AssetId<Mesh>,
    /// The type of data: vertex data, index data, or morph data.
    pub class: ElementClass,
}

impl MeshAllocationKey {
    /// Creates a new [`MeshAllocationKey`] for the given mesh asset ID and
    /// class.
    pub fn new(mesh_id: AssetId<Mesh>, class: ElementClass) -> Self {
        Self { mesh_id, class }
    }
}

/// The type of element that a mesh slab can store.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ElementClass {
    /// Per-mesh metadata, except for meshes without `final_aabb` and `final_uv_ranges`.
    Metadata,
    /// Data for a vertex.
    Vertex,
    /// A vertex index.
    Index,
    #[cfg(feature = "morph")]
    /// Displacement data for a morph target.
    MorphTarget,
}

/// Information about the size of individual elements within a slab.
///
/// Slab objects are allocated in units of *slots*. Usually, each element takes
/// up one slot, and so elements and slots are equivalent. Occasionally,
/// however, a slot may consist of 2 or even 4 elements. This occurs when the
/// size of an element isn't divisible by [`COPY_BUFFER_ALIGNMENT`]. When we
/// resize buffers, we perform GPU-to-GPU copies to shuffle the existing
/// elements into their new positions, and such copies must be on
/// [`COPY_BUFFER_ALIGNMENT`] boundaries. Slots solve this problem by
/// guaranteeing that the size of an allocation quantum is divisible by both the
/// size of an element and [`COPY_BUFFER_ALIGNMENT`], so we can relocate it
/// freely.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ElementLayout {
    class: ElementClass,

    /// The size in bytes of a single element.
    size: u64,

    /// The number of elements that make up a single slot.
    ///
    /// Usually, this is 1, but it can be different if [`ElementLayout::size`]
    /// isn't divisible by 4. See the comment in [`ElementLayout`] for more
    /// details.
    elements_per_slot: u32,

    buffer_usages: BufferUsages,
}

impl Plugin for MeshAllocatorPlugin {
    fn build(&self, app: &mut App) {
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_resource::<MeshAllocatorSettings>()
            .add_systems(
                Render,
                allocate_and_free_meshes
                    .in_set(RenderSystems::PrepareAssets)
                    .before(prepare_assets::<RenderMesh>),
            )
            .add_systems(
                RenderStartup,
                recover_managed_mesh_retry.before(collect_render_assets_to_reextract::<RenderMesh>),
            );
    }

    fn finish(&self, app: &mut App) {
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        // The `RenderAdapter` isn't available until now, so we can't do this in
        // [`Plugin::build`].
        render_app.init_gpu_resource::<MeshAllocator>().add_systems(
            RenderStartup,
            observe_mesh_backing_baseline
                .after(crate::init_gpu_resource::<MeshAllocator>)
                .after(recover_managed_mesh_retry),
        );
    }
}

fn observe_mesh_backing_baseline(
    managed: Option<ResMut<ManagedMeshUpload>>,
    allocator: Res<MeshAllocator>,
) {
    if let Some(mut gate) = managed {
        // Publish the empty allocator before uploads can make its cumulative
        // counter equal or exceed the old device's counter.
        gate.reset_backing(&allocator);
    }
}

fn recover_managed_mesh_retry(
    managed: Option<ResMut<ManagedMeshUpload>>,
    mut waiting: ResMut<PrepareNextFrameAssets<RenderMesh>>,
) {
    let Some(mut gate) = managed else {
        return;
    };
    let Some(request) = gate.request else {
        return;
    };
    if gate.status != Some(ManagedMeshUploadStatus::Allocated) {
        return;
    }
    if waiting.recover_retry_before_prepare(request.id) {
        // The old allocator's slices are gone. The retained render-only
        // source must pass allocation again before generic preparation.
        gate.status = None;
    } else {
        // RenderStartup also drains the old prepared meshes before the
        // application's Extract observer can see this outcome.
        gate.set_status(ManagedMeshUploadStatus::DeviceLost);
    }
    gate.denied = None;
}

fn managed_buffer_fits(byte_len: u64, device_limit: u64) -> bool {
    byte_len
        .checked_next_multiple_of(COPY_BUFFER_ALIGNMENT)
        .is_some_and(|buffer_bytes| buffer_bytes <= device_limit)
}

fn trace_managed_mesh_result(
    request: ManagedMeshRequest,
    operation: &str,
    [created_before_ordinary, created_before_managed]: [u128; 2],
    granted_buffer_bytes: u64,
    allocator: &MeshAllocator,
) {
    tracing::trace!(
        target: MANAGED_MESH_TRACE,
        asset = ?request.id,
        priority = ?request.priority,
        operation,
        granted_buffer_bytes,
        created_before_ordinary = %created_before_ordinary,
        created_before_managed = %created_before_managed,
        created_after_managed = %allocator.memory_usage().created_buffer_bytes,
        "managed mesh allocation"
    );
}

impl FromWorld for MeshAllocator {
    fn from_world(world: &mut World) -> Self {
        // Note whether we're on WebGL 2. In this case, we must give every
        // vertex array its own slab.
        let render_adapter = world.resource::<RenderAdapter>();
        let general_vertex_slabs_supported = render_adapter
            .get_downlevel_capabilities()
            .flags
            .contains(DownlevelFlags::BASE_VERTEX);

        // Take the `extra_buffer_usages` from the mesh allocator settings into
        // account.
        let mesh_allocator_settings = world.resource::<MeshAllocatorSettings>();
        let mut slab_allocator = SlabAllocator::new();
        slab_allocator.extra_buffer_usages |= mesh_allocator_settings.extra_buffer_usages;

        Self {
            slab_allocator,
            general_vertex_slabs_supported,
            content_generation: 1,
            allocation_generation: 1,
        }
    }
}

/// A system that processes newly-extracted or newly-removed meshes and writes
/// their data into buffers or frees their data as appropriate.
pub fn allocate_and_free_meshes(
    mut mesh_allocator: ResMut<MeshAllocator>,
    mesh_allocator_settings: Res<MeshAllocatorSettings>,
    mut extracted_meshes: ResMut<ExtractedAssets<RenderMesh>>,
    mut waiting: ResMut<PrepareNextFrameAssets<RenderMesh>>,
    mut managed: Option<ResMut<ManagedMeshUpload>>,
    mut mesh_vertex_buffer_layouts: ResMut<MeshVertexBufferLayouts>,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
) {
    // Clear the list of meshes displaced by last frame's slab growth.
    mesh_allocator.clear_displaced_keys();

    let candidate = managed
        .as_mut()
        .and_then(|gate| gate.take_candidate(&mut extracted_meshes, &mut waiting));
    let trace_attempt =
        candidate.is_some() && tracing::enabled!(target: MANAGED_MESH_TRACE, tracing::Level::TRACE);
    let created_before_ordinary = (trace_attempt && !extracted_meshes.extracted.is_empty())
        .then(|| mesh_allocator.memory_usage().created_buffer_bytes);
    let ordinary_changed = !extracted_meshes.extracted.is_empty()
        || !extracted_meshes.removed.is_empty()
        || !extracted_meshes.modified.is_empty()
        || !extracted_meshes.added.is_empty();
    if ordinary_changed {
        mesh_allocator.content_generation = mesh_allocator.content_generation.saturating_add(1);
    }
    // Process removed or modified meshes.
    let previous_allocations = mesh_allocator.key_to_slab.len();
    mesh_allocator.free_meshes(&extracted_meshes);
    let freed = previous_allocations != mesh_allocator.key_to_slab.len();

    // Process newly-added or modified meshes.
    let allocated = mesh_allocator.allocate_meshes(
        &mesh_allocator_settings,
        &extracted_meshes,
        &mut mesh_vertex_buffer_layouts,
        &render_device,
        &render_queue,
    );
    if freed || allocated {
        mesh_allocator.allocation_generation = mesh_allocator.allocation_generation.wrapping_add(1);
    }
    let device_changed = render_device.is_changed();
    if let Some(gate) = &mut managed {
        gate.observe_backing(&mesh_allocator, freed || allocated);
    }

    let (Some((request, mesh)), Some(gate)) = (candidate, managed.as_mut()) else {
        return;
    };
    let Some(attempt) = gate.next_attempt(
        request.priority,
        mesh_allocator.allocation_generation,
        device_changed || mesh_allocator_settings.is_changed(),
    ) else {
        waiting.defer_before_prepare(request.id, mesh);
        return;
    };
    let created_before_managed = trace_attempt.then(|| {
        let after_ordinary = mesh_allocator.memory_usage().created_buffer_bytes;
        [
            created_before_ordinary.unwrap_or(after_ordinary),
            after_ordinary,
        ]
    });

    let limits = render_device.limits();
    let requests = MeshAllocator::mesh_requests(
        request.id,
        &mesh,
        &mut mesh_vertex_buffer_layouts,
        mesh_allocator.general_vertex_slabs_supported,
        !crate::storage_buffers_are_unsupported(&limits),
    );
    if requests.is_empty()
        || requests
            .iter()
            .any(|request| !managed_buffer_fits(request.byte_len, limits.max_buffer_size))
    {
        warn!("Managed mesh {:?} has an invalid buffer size", request.id);
        gate.set_status(ManagedMeshUploadStatus::Rejected);
        if let Some(backing) = created_before_managed {
            trace_managed_mesh_result(request, "rejected", backing, 0, &mesh_allocator);
        }
        return;
    }
    let mut growth = None;
    let mut granted_buffer_bytes = 0;
    let mut stage = mesh_allocator.stage_allocation();
    let max_slab_size = mesh_allocator_settings
        .max_slab_size
        .min(limits.max_buffer_size);
    let settings = SlabAllocatorSettings {
        min_slab_size: mesh_allocator_settings.min_slab_size.min(max_slab_size),
        max_slab_size,
        large_threshold: mesh_allocator_settings.large_threshold,
        growth_factor: mesh_allocator_settings.growth_factor,
    };
    let result = stage.try_allocate_group(&requests, &settings, |bytes| {
        growth = gate.budget.reserve_growth(bytes, request.priority);
        let admitted = growth.is_some();
        if trace_attempt {
            if admitted {
                granted_buffer_bytes = bytes;
            }
            tracing::trace!(
                target: MANAGED_MESH_TRACE,
                asset = ?request.id,
                priority = ?request.priority,
                operation = "growth_offer",
                additional_buffer_bytes = bytes,
                admitted,
                "managed mesh allocation"
            );
        }
        admitted
    });
    let operation = match result {
        Ok(()) => {
            stage.commit(&render_device, &render_queue);
            mesh_allocator.copy_mesh_data(&request.id, &mesh, &render_device, &render_queue);
            let operation = if let Some(reservation) = growth {
                reservation.commit();
                "allocated"
            } else {
                "backed_reuse"
            };
            gate.observe_backing(&mesh_allocator, true);
            if !ordinary_changed {
                mesh_allocator.content_generation =
                    mesh_allocator.content_generation.saturating_add(1);
            }
            mesh_allocator.allocation_generation =
                mesh_allocator.allocation_generation.wrapping_add(1);
            gate.publish_allocated(request.id, mesh, &mut extracted_meshes);
            operation
        }
        Err(SlabGroupError::Deferred {
            additional_buffer_bytes,
        }) => {
            drop(stage);
            waiting.defer_before_prepare(request.id, mesh);
            gate.set_status(ManagedMeshUploadStatus::Deferred {
                additional_buffer_bytes,
            });
            gate.denied = Some(attempt);
            "deferred"
        }
        Err(error) => {
            drop(stage);
            warn!("Cannot allocate managed mesh {:?}: {:?}", request.id, error);
            gate.set_status(ManagedMeshUploadStatus::Rejected);
            gate.denied = None;
            "rejected"
        }
    };
    if let Some(backing) = created_before_managed {
        trace_managed_mesh_result(
            request,
            operation,
            backing,
            granted_buffer_bytes,
            &mesh_allocator,
        );
    }
}

impl MeshAllocator {
    /// Generation of geometry uploaded by this allocator. Exhaustion disables certificates.
    pub fn content_generation(&self) -> Option<u64> {
        (self.content_generation < u64::MAX && self.slab_allocator.extra_buffer_usages.is_empty())
            .then_some(self.content_generation)
    }

    /// Current nonempty buffers for which the mesh is the sole occupant.
    ///
    /// Whole-buffer removal requires an empty slab after the mesh is removed.
    /// Recheck exclusivity before requesting removal. These sizes describe
    /// allocator ownership, while submission and driver release occur separately.
    pub fn exclusive_backing(&self, mesh: &AssetId<Mesh>) -> SmallVec<[MeshBacking; 4]> {
        let mut result = SmallVec::<[MeshBacking; 4]>::new();
        for class in [
            ElementClass::Metadata,
            ElementClass::Vertex,
            ElementClass::Index,
            #[cfg(feature = "morph")]
            ElementClass::MorphTarget,
        ] {
            let key = MeshAllocationKey::new(*mesh, class);
            let Some((slab, buffer)) = self.slab_allocator.exclusive_backing(&key) else {
                continue;
            };
            let (id, bytes) = (buffer.id(), buffer.size());
            if bytes != 0 && !result.iter().any(|backing| backing.buffer == id) {
                result.push(MeshBacking {
                    slab,
                    buffer: id,
                    bytes,
                });
            }
        }
        result
    }

    /// Whether the allocator still owns the quoted buffer under its slab ID.
    pub fn has_backing(&self, backing: MeshBacking) -> bool {
        self.buffer_for_slab(backing.slab)
            .is_some_and(|buffer| buffer.id() == backing.buffer && buffer.size() == backing.bytes)
    }

    /// Returns the buffer and range within that buffer of the metadata for
    /// the mesh with the given ID.
    ///
    /// If the mesh wasn't allocated, returns None.
    pub fn mesh_metadata_slice(&self, mesh_id: &AssetId<Mesh>) -> Option<MeshBufferSlice<'_>> {
        self.slab_allocation_slice(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Metadata),
            *self.mesh_id_to_metadata_slab(mesh_id)?,
        )
    }

    /// Meshes that had the buffer under their vertex or index data replaced this frame by a slab
    /// they were already resident in growing, so that anything caching those buffers can rebuild
    /// just the affected entries.
    ///
    /// **It is not the full set of meshes whose buffers changed this frame, and is not meant to be.**
    /// Callers must handle [`ExtractedAssets`] themselves if they want the full set of changed buffers.
    ///
    /// A mesh is yielded twice if both its vertex and its index slab grew, since those are separate
    /// allocations, so deduplicate if repeating the work per mesh would be expensive.
    ///
    /// Morph target and metadata allocations are filtered out.
    ///
    /// See [`SlabAllocator::keys_displaced_by_slab_growth`], which this wraps.
    pub fn meshes_displaced_by_slab_growth(&self) -> impl Iterator<Item = AssetId<Mesh>> {
        self.keys_displaced_by_slab_growth()
            .iter()
            .filter(|key| matches!(key.class, ElementClass::Vertex | ElementClass::Index))
            .map(|key| key.mesh_id)
    }

    /// Returns the buffer and range within that buffer of the vertex data for
    /// the mesh with the given ID.
    ///
    /// If the mesh wasn't allocated, returns None.
    pub fn mesh_vertex_slice(&self, mesh_id: &AssetId<Mesh>) -> Option<MeshBufferSlice<'_>> {
        self.slab_allocation_slice(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Vertex),
            *self.mesh_id_to_vertex_slab(mesh_id)?,
        )
    }

    /// Returns the buffer and range within that buffer of the index data for
    /// the mesh with the given ID.
    ///
    /// If the mesh has no index data or wasn't allocated, returns None.
    pub fn mesh_index_slice(&self, mesh_id: &AssetId<Mesh>) -> Option<MeshBufferSlice<'_>> {
        self.slab_allocation_slice(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Index),
            *self.mesh_id_to_index_slab(mesh_id)?,
        )
    }

    /// Returns the buffer and range within that buffer of the morph target data
    /// for the mesh with the given ID.
    ///
    /// If the mesh has no morph target data or wasn't allocated, returns None.
    #[cfg(feature = "morph")]
    pub fn mesh_morph_target_slice(&self, mesh_id: &AssetId<Mesh>) -> Option<MeshBufferSlice<'_>> {
        self.slab_allocation_slice(
            &MeshAllocationKey::new(*mesh_id, ElementClass::MorphTarget),
            *self.mesh_id_to_morph_target_slab(mesh_id)?,
        )
    }

    /// Returns the IDs of the vertex buffer and index buffer respectively for
    /// the mesh with the given ID.
    ///
    /// If the mesh wasn't allocated, or has no index data in the case of the
    /// index buffer, the corresponding element in the returned tuple will be
    /// None.
    pub fn mesh_slabs(&self, mesh_id: &AssetId<Mesh>) -> Option<MeshSlabs> {
        Some(MeshSlabs {
            vertex_slab_id: self.mesh_id_to_vertex_slab(mesh_id).cloned()?,
            index_slab_id: self.mesh_id_to_index_slab(mesh_id).cloned(),
            metadata_slab_id: self.mesh_id_to_metadata_slab(mesh_id).cloned(),
            #[cfg(feature = "morph")]
            morph_target_slab_id: self.mesh_id_to_morph_target_slab(mesh_id).cloned(),
        })
    }

    /// Returns the number of index allocations that this mesh allocator
    /// manages.
    pub fn index_allocation_count(&self) -> usize {
        self.key_to_slab
            .keys()
            .filter(|key| key.class == ElementClass::Index)
            .count()
    }

    /// Given the ID of a mesh, returns the ID of the slab that contains the
    /// metadata for that mesh, if it exists.
    fn mesh_id_to_metadata_slab(&self, mesh_id: &AssetId<Mesh>) -> Option<&SlabId<MeshSlabItem>> {
        self.key_to_slab
            .get(&MeshAllocationKey::new(*mesh_id, ElementClass::Metadata))
    }

    /// Given the ID of a mesh, returns the ID of the slab that contains the
    /// vertex data for that mesh, if it exists.
    fn mesh_id_to_vertex_slab(&self, mesh_id: &AssetId<Mesh>) -> Option<&SlabId<MeshSlabItem>> {
        self.key_to_slab
            .get(&MeshAllocationKey::new(*mesh_id, ElementClass::Vertex))
    }

    /// Given the ID of a mesh, returns the ID of the slab that contains the
    /// index data for that mesh, if it exists.
    fn mesh_id_to_index_slab(&self, mesh_id: &AssetId<Mesh>) -> Option<&SlabId<MeshSlabItem>> {
        self.key_to_slab
            .get(&MeshAllocationKey::new(*mesh_id, ElementClass::Index))
    }

    /// Given the ID of a mesh, returns the ID of the slab that contains the
    /// morph target data for that mesh, if it exists.
    #[cfg(feature = "morph")]
    fn mesh_id_to_morph_target_slab(
        &self,
        mesh_id: &AssetId<Mesh>,
    ) -> Option<&SlabId<MeshSlabItem>> {
        self.key_to_slab
            .get(&MeshAllocationKey::new(*mesh_id, ElementClass::MorphTarget))
    }

    /// Returns an iterator over all slabs that contain morph targets.
    #[cfg(feature = "morph")]
    pub fn morph_target_slabs(&self) -> impl Iterator<Item = MeshSlabId> {
        self.slabs().iter().filter_map(|(slab_id, slab)| {
            if matches!(slab.element_class(), ElementClass::MorphTarget) {
                Some(*slab_id)
            } else {
                None
            }
        })
    }

    pub fn metadata_slabs(&self) -> impl Iterator<Item = MeshSlabId> {
        self.slabs().iter().filter_map(|(slab_id, slab)| {
            if matches!(slab.element_class(), ElementClass::Metadata) {
                Some(*slab_id)
            } else {
                None
            }
        })
    }

    /// Processes newly-loaded meshes, allocating room in the slabs for their
    /// mesh data and performing upload operations as appropriate.
    fn allocate_meshes(
        &mut self,
        mesh_allocator_settings: &MeshAllocatorSettings,
        extracted_meshes: &ExtractedAssets<RenderMesh>,
        mesh_vertex_buffer_layouts: &mut MeshVertexBufferLayouts,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) -> bool {
        if extracted_meshes.extracted.is_empty() {
            return false;
        }
        let general_vertices = self.general_vertex_slabs_supported;
        let metadata_storage = !crate::storage_buffers_are_unsupported(&render_device.limits());
        let mut allocation_stage = self.slab_allocator.stage_allocation();
        let mut allocated = false;

        // Loop over each mesh that was extracted this frame.
        for (mesh_id, mesh) in &extracted_meshes.extracted {
            let requests = Self::mesh_requests(
                *mesh_id,
                mesh,
                mesh_vertex_buffer_layouts,
                general_vertices,
                metadata_storage,
            );
            if requests.is_empty() {
                warn!("Mesh {:?} contains no vertices.", mesh_id);
                continue;
            }
            allocated = true;
            for request in requests {
                if request.dedicated {
                    allocation_stage.allocate_large(&request.key, request.layout);
                } else {
                    allocation_stage.allocate(
                        &request.key,
                        request.byte_len,
                        request.layout,
                        mesh_allocator_settings,
                    );
                }
            }
        }

        // Perform growth.
        allocation_stage.commit(render_device, render_queue);

        // Copy new mesh data in.
        for (mesh_id, mesh) in &extracted_meshes.extracted {
            if mesh.get_vertex_buffer_size() != 0 {
                self.copy_mesh_data(mesh_id, mesh, render_device, render_queue);
            }
        }
        allocated
    }

    fn mesh_requests(
        id: AssetId<Mesh>,
        mesh: &Mesh,
        layouts: &mut MeshVertexBufferLayouts,
        general_vertices: bool,
        metadata_storage: bool,
    ) -> SmallVec<[SlabRequest<MeshSlabItem>; 4]> {
        let mut requests = SmallVec::new();
        let vertex_buffer_size = mesh.get_vertex_buffer_size() as u64;
        if vertex_buffer_size == 0 {
            return requests;
        }
        if mesh.final_aabb.is_some() || mesh.final_uv_ranges.iter().any(Option::is_some) {
            requests.push(SlabRequest {
                key: MeshAllocationKey::new(id, ElementClass::Metadata),
                layout: ElementLayout::metadata(metadata_storage),
                byte_len: size_of::<MeshMetadata>() as u64,
                dedicated: !metadata_storage,
            });
        }
        requests.push(SlabRequest {
            key: MeshAllocationKey::new(id, ElementClass::Vertex),
            layout: ElementLayout::vertex(layouts, mesh),
            byte_len: vertex_buffer_size,
            dedicated: !general_vertices,
        });
        if let (Some(indices), Some(layout)) =
            (mesh.get_index_buffer_bytes(), ElementLayout::index(mesh))
        {
            requests.push(SlabRequest {
                key: MeshAllocationKey::new(id, ElementClass::Index),
                layout,
                byte_len: indices.len() as u64,
                dedicated: false,
            });
        }
        #[cfg(feature = "morph")]
        if let Some(morph_targets) = mesh.get_morph_targets() {
            requests.push(SlabRequest {
                key: MeshAllocationKey::new(id, ElementClass::MorphTarget),
                layout: MORPH_ATTRIBUTE_ELEMENT_LAYOUT,
                byte_len: size_of_val(morph_targets) as u64,
                dedicated: false,
            });
        }
        requests
    }

    fn copy_mesh_data(
        &mut self,
        mesh_id: &AssetId<Mesh>,
        mesh: &Mesh,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        self.copy_mesh_metadata(mesh_id, mesh, render_device, render_queue);
        self.copy_mesh_vertex_data(mesh_id, mesh, render_device, render_queue);
        self.copy_mesh_index_data(mesh_id, mesh, render_device, render_queue);
        #[cfg(feature = "morph")]
        self.copy_mesh_morph_target_data(mesh_id, mesh, render_device, render_queue);
    }

    /// Copies vertex array data from a mesh into the appropriate spot in the
    /// slab.
    fn copy_mesh_metadata(
        &mut self,
        mesh_id: &AssetId<Mesh>,
        mesh: &Mesh,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        const UV_RANGES_NONE: [Option<Aabb2d>; 2] = [None; 2];
        let metadata = match (mesh.final_aabb, mesh.final_uv_ranges) {
            (None, UV_RANGES_NONE) => return,
            _ => {
                let (aabb_center, aabb_half_extents) = mesh
                    .final_aabb
                    .map(|aabb| (aabb.center().into(), aabb.half_size().into()))
                    .unwrap_or_default();
                let uv_channels_min_and_extents = mesh.final_uv_ranges.map(|maybe_uv| {
                    maybe_uv
                        .map(|aabb2d| {
                            Vec4::new(
                                aabb2d.min.x,
                                aabb2d.min.y,
                                aabb2d.max.x - aabb2d.min.x,
                                aabb2d.max.y - aabb2d.min.y,
                            )
                        })
                        .unwrap_or(Vec4::new(0.0, 0.0, 1.0, 1.0))
                });
                MeshMetadata {
                    aabb_center,
                    aabb_half_extents,
                    uv_channels_min_and_extents,
                    ..Default::default()
                }
            }
        };
        // Call the generic function.
        self.copy_element_data(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Metadata),
            size_of::<MeshMetadata>(),
            |mut slice| slice.copy_from_slice(bytemuck::cast_slice(&[metadata])),
            render_device,
            render_queue,
        );
    }

    /// Copies vertex array data from a mesh into the appropriate spot in the
    /// slab.
    fn copy_mesh_vertex_data(
        &mut self,
        mesh_id: &AssetId<Mesh>,
        mesh: &Mesh,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        // Call the generic function.
        self.copy_element_data(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Vertex),
            mesh.get_vertex_buffer_size(),
            |slice| mesh.write_packed_vertex_buffer_data(slice),
            render_device,
            render_queue,
        );
    }

    /// Copies index array data from a mesh into the appropriate spot in the
    /// slab.
    fn copy_mesh_index_data(
        &mut self,
        mesh_id: &AssetId<Mesh>,
        mesh: &Mesh,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        let Some(index_data) = mesh.get_index_buffer_bytes() else {
            return;
        };

        // Call the generic function.
        self.copy_element_data(
            &MeshAllocationKey::new(*mesh_id, ElementClass::Index),
            index_data.len(),
            |mut slice| slice.copy_from_slice(index_data),
            render_device,
            render_queue,
        );
    }

    /// Copies morph target array data from a mesh into the appropriate spot in
    /// the slab.
    #[cfg(feature = "morph")]
    fn copy_mesh_morph_target_data(
        &mut self,
        mesh_id: &AssetId<Mesh>,
        mesh: &Mesh,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        let Some(morph_targets) = mesh.get_morph_targets() else {
            return;
        };

        // Call the generic function.
        self.copy_element_data(
            &MeshAllocationKey::new(*mesh_id, ElementClass::MorphTarget),
            size_of_val(morph_targets),
            |mut slice| slice.copy_from_slice(bytemuck::cast_slice(morph_targets)),
            render_device,
            render_queue,
        );
    }

    /// Frees allocations for meshes that were removed, modified, or re-extracted
    /// this frame.
    fn free_meshes(&mut self, extracted_meshes: &ExtractedAssets<RenderMesh>) {
        let mut deallocation_stage = self.slab_allocator.stage_deallocation();

        // TODO: Consider explicitly reusing allocations for changed meshes of
        // the same size

        // Free every mesh that `allocate_meshes` is about to reallocate. Despite
        // its name, `added` holds every mesh extracted this frame rather than only
        // the new ones, so it's exactly that set. This catches a mesh
        // removed from `Assets` and reinserted under the same ID, which arrives as
        // `Removed` then `Added` and so never appears in `modified`.
        let meshes_to_free = extracted_meshes
            .removed
            .iter()
            .chain(extracted_meshes.modified.iter())
            .chain(extracted_meshes.added.iter());

        for mesh_id in meshes_to_free {
            deallocation_stage.free(&MeshAllocationKey::new(*mesh_id, ElementClass::Metadata));
            deallocation_stage.free(&MeshAllocationKey::new(*mesh_id, ElementClass::Vertex));
            deallocation_stage.free(&MeshAllocationKey::new(*mesh_id, ElementClass::Index));
            #[cfg(feature = "morph")]
            deallocation_stage.free(&MeshAllocationKey::new(*mesh_id, ElementClass::MorphTarget));
        }

        deallocation_stage.commit();
    }
}

impl ElementLayout {
    /// Creates an [`ElementLayout`] for mesh data of the given class (vertex or
    /// index) with the given byte size.
    fn new(class: ElementClass, size: u64) -> ElementLayout {
        const {
            assert!(4 == COPY_BUFFER_ALIGNMENT);
        }

        // Use `ElementLayout::metadata` instead, as it needs to specify whether to use storage buffer.
        assert!(class != ElementClass::Metadata);

        // this is equivalent to `4 / gcd(4,size)` but lets us not implement gcd.
        // ping @atlv if above assert ever fails (likely never)
        let elements_per_slot = [1, 4, 2, 4][size as usize & 3];
        ElementLayout {
            class,
            size,
            // Make sure that slot boundaries begin and end on
            // `COPY_BUFFER_ALIGNMENT`-byte (4-byte) boundaries.
            elements_per_slot,
            buffer_usages: class.buffer_usages(true),
        }
    }

    fn metadata(storage_buffers_are_usable: bool) -> ElementLayout {
        ElementLayout {
            class: ElementClass::Metadata,
            size: size_of::<MeshMetadata>() as u64,
            elements_per_slot: 1,
            buffer_usages: ElementClass::Metadata.buffer_usages(storage_buffers_are_usable),
        }
    }

    /// Creates the appropriate [`ElementLayout`] for the given mesh's vertex
    /// data.
    fn vertex(
        mesh_vertex_buffer_layouts: &mut MeshVertexBufferLayouts,
        mesh: &Mesh,
    ) -> ElementLayout {
        let mesh_vertex_buffer_layout =
            mesh.get_mesh_vertex_buffer_layout(mesh_vertex_buffer_layouts);
        ElementLayout::new(
            ElementClass::Vertex,
            mesh_vertex_buffer_layout.0.layout().array_stride,
        )
    }

    /// Creates the appropriate [`ElementLayout`] for the given mesh's index
    /// data.
    fn index(mesh: &Mesh) -> Option<ElementLayout> {
        let size = match mesh.indices()? {
            Indices::U16(_) => 2,
            Indices::U32(_) => 4,
        };
        Some(ElementLayout::new(ElementClass::Index, size))
    }
}

impl SlabItemLayout for ElementLayout {
    fn size(&self) -> u64 {
        self.size
    }

    fn elements_per_slot(&self) -> u32 {
        self.elements_per_slot
    }

    fn buffer_usages(&self) -> BufferUsages {
        self.buffer_usages
    }
}

impl ElementClass {
    /// Returns the `wgpu` [`BufferUsages`] appropriate for a buffer of this
    /// class.
    const fn buffer_usages(&self, metadata_use_storage_buffer: bool) -> BufferUsages {
        match *self {
            ElementClass::Metadata => {
                if metadata_use_storage_buffer {
                    BufferUsages::STORAGE
                } else {
                    BufferUsages::UNIFORM
                }
            }
            ElementClass::Vertex => BufferUsages::VERTEX,
            ElementClass::Index => BufferUsages::INDEX,
            #[cfg(feature = "morph")]
            ElementClass::MorphTarget => BufferUsages::STORAGE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{render_asset::RenderAssets, test_utils::create_dummy_device};
    use bevy_asset::{RenderAssetUsages, uuid::Uuid};
    use bevy_ecs::schedule::Schedule;
    use bevy_mesh::PrimitiveTopology;
    use bevy_shape::Aabb3d;
    use glam::{Vec2, Vec3};
    use std::sync::Mutex;

    fn test_mesh() -> Mesh {
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0f32, 0.0, 0.0]; 64]);
        mesh
    }

    /// A mesh that exercises every [`ElementClass`] at once.
    fn full_mesh() -> Mesh {
        let mut mesh = test_mesh();
        mesh.insert_indices(Indices::U32((0..64).collect()));
        mesh.final_aabb = Some(Aabb3d::new(Vec3::ZERO, Vec3::ONE));
        mesh.final_uv_ranges[0] = Some(Aabb2d::new(Vec2::ZERO, Vec2::ONE));
        #[cfg(feature = "morph")]
        mesh.set_morph_targets(vec![MorphAttributes::default(); 64]);
        mesh
    }

    /// A mesh whose vertex layout differs from [`test_mesh`], so that it sorts
    /// into a different general slab.
    fn wider_vertex_mesh() -> Mesh {
        let mut mesh = test_mesh();
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0f32, 0.0, 1.0]; 64]);
        mesh
    }

    /// Builds a [`MeshAllocator`] backed by an empty slab allocator.
    ///
    /// Clearing `general_vertex_slabs_supported` sends every vertex array into a
    /// slab of its own.
    fn mesh_allocator(general_vertex_slabs_supported: bool) -> MeshAllocator {
        MeshAllocator {
            slab_allocator: SlabAllocator::new(),
            general_vertex_slabs_supported,
            content_generation: 1,
            allocation_generation: 1,
        }
    }

    /// Allocator tuning with a small large-object threshold, so that an
    /// otherwise modest test mesh is big enough to demand a slab of its own.
    fn small_slab_settings() -> MeshAllocatorSettings {
        MeshAllocatorSettings {
            slab_allocator_settings: SlabAllocatorSettings {
                min_slab_size: 1024,
                max_slab_size: 4096,
                large_threshold: 512,
                growth_factor: 1.5,
            },
            extra_buffer_usages: BufferUsages::empty(),
        }
    }

    fn mesh_id(id: u128) -> AssetId<Mesh> {
        AssetId::<Mesh>::Uuid {
            uuid: Uuid::from_u128(id),
        }
    }

    #[test]
    fn exclusive_backing_excludes_shared_mesh_classes() {
        let (device, queue) = create_dummy_device();
        let mut allocator = mesh_allocator(false); // Dedicated vertex buffers.
        let mut layouts = MeshVertexBufferLayouts::default();
        let first = mesh_id(1);
        let second = mesh_id(2);
        let mut extracted = extracted_mesh(first, full_mesh());
        extracted.extracted.push((second, full_mesh()));
        extracted.added.insert(second);
        allocator.allocate_meshes(
            &MeshAllocatorSettings::default(),
            &extracted,
            &mut layouts,
            &device,
            &queue,
        );

        let quote = allocator.exclusive_backing(&first);
        let vertices = allocator.mesh_vertex_slice(&first).unwrap();
        assert_eq!(
            quote.as_slice(),
            [MeshBacking {
                slab: *allocator.mesh_id_to_vertex_slab(&first).unwrap(),
                buffer: vertices.buffer.id(),
                bytes: vertices.buffer.size(),
            }]
        );
        assert_eq!(
            allocator.mesh_id_to_index_slab(&first),
            allocator.mesh_id_to_index_slab(&second),
        );
        assert!(allocator.has_backing(quote[0]));
        let mut removed = ExtractedAssets::default();
        removed.removed.insert(first);
        allocator.free_meshes(&removed);
        assert!(!allocator.has_backing(quote[0]));
        assert!(allocator.buffer_for_slab(quote[0].slab).is_none());
        assert!(allocator.mesh_index_slice(&second).is_some());
    }

    #[test]
    fn exclusive_backing_rechecks_pending_refill_and_replaced_buffer() {
        let (device, queue) = create_dummy_device();
        let mut allocator = mesh_allocator(true);
        let settings = SlabAllocatorSettings {
            large_threshold: 4096,
            ..small_slab_settings().slab_allocator_settings
        };
        let layout = ElementLayout::new(ElementClass::Vertex, 4);
        let [first, second, third] =
            [1, 2, 3].map(|id| MeshAllocationKey::new(mesh_id(id), ElementClass::Vertex));
        let mut stage = allocator.stage_allocation();
        stage.allocate(&first, 384, layout, &settings);
        assert!(stage.allocator.exclusive_backing(&first).is_none()); // No buffer yet.
        stage.commit(&device, &queue);
        allocator.copy_element_data(&first, 384, |_| {}, &device, &queue);
        let quote = allocator.exclusive_backing(&first.mesh_id);
        assert_eq!(quote.len(), 1);
        let quote = quote[0];

        let mut stage = allocator.stage_allocation();
        stage.allocate(&second, 384, layout, &settings);
        assert!(stage.allocator.exclusive_backing(&first).is_none());
        stage.commit(&device, &queue);
        allocator.copy_element_data(&second, 384, |_| {}, &device, &queue);
        assert!(allocator.exclusive_backing(&first.mesh_id).is_empty());
        assert!(allocator.has_backing(quote));

        let mut stage = allocator.stage_allocation();
        stage.allocate(&third, quote.bytes, layout, &settings);
        stage.commit(&device, &queue);
        allocator.copy_element_data(&third, quote.bytes as usize, |_| {}, &device, &queue);
        let replacement = allocator.buffer_for_slab(quote.slab).unwrap();
        assert_ne!(replacement.id(), quote.buffer);
        assert!(replacement.size() > quote.bytes);
        assert!(!allocator.has_backing(quote));
    }

    #[derive(Default)]
    struct TestBudget {
        revision: core::sync::atomic::AtomicU64,
        backing_receipts: Mutex<Vec<u128>>,
        coverage_growth_needs: Mutex<Vec<Option<u64>>>,
    }

    impl ManagedMeshUploadBudget for TestBudget {
        fn revision(&self) -> u64 {
            self.revision.load(core::sync::atomic::Ordering::Relaxed)
        }

        fn reserve_growth(
            &self,
            _additional_buffer_bytes: u64,
            _priority: ManagedMeshPriority,
        ) -> Option<Box<dyn MeshGrowthReservation>> {
            None
        }

        fn observe_backing(&self, usage: SlabMemoryUsage) {
            self.backing_receipts
                .lock()
                .unwrap()
                .push(usage.created_buffer_bytes);
        }

        fn set_coverage_growth_need(&self, bytes: Option<u64>) {
            self.coverage_growth_needs.lock().unwrap().push(bytes);
        }
    }

    #[test]
    fn device_recovery_reports_empty_backing_before_larger_new_growth() {
        let budget = Arc::new(TestBudget::default());
        let mut gate = ManagedMeshUpload::new(budget.clone());
        let id = mesh_id(1);
        gate.request(id, ManagedMeshPriority::Coverage);
        gate.set_status(ManagedMeshUploadStatus::Deferred {
            additional_buffer_bytes: 8,
        });
        let backing = |bytes| SlabMemoryUsage {
            created_buffer_bytes: bytes,
            ..Default::default()
        };
        gate.publish_backing(backing(4));
        let mut world = World::new();
        world.insert_resource(gate);
        world.insert_resource(mesh_allocator(true));
        let mut startup = Schedule::new(RenderStartup);
        startup.add_systems(observe_mesh_backing_baseline);
        startup.run(&mut world);
        world
            .resource_mut::<ManagedMeshUpload>()
            .publish_backing(backing(6));

        assert_eq!(*budget.backing_receipts.lock().unwrap(), [4, 0, 6]);
        assert_eq!(
            *budget.coverage_growth_needs.lock().unwrap(),
            [Some(8), None]
        );
        assert_eq!(world.resource::<ManagedMeshUpload>().status(id), None);
    }

    #[test]
    fn device_recovery_reports_loss_of_an_already_consumed_source() {
        let id = mesh_id(1);
        let mut gate = ManagedMeshUpload::new(Arc::new(TestBudget::default()));
        gate.request(id, ManagedMeshPriority::Coverage);
        gate.set_status(ManagedMeshUploadStatus::Allocated);
        let mut world = World::new();
        world.insert_resource(gate);
        world.insert_resource(RenderAssets::<RenderMesh>::default());
        world.insert_resource(PrepareNextFrameAssets::<RenderMesh>::default());
        let mut startup = Schedule::new(RenderStartup);
        startup.add_systems(
            recover_managed_mesh_retry.before(collect_render_assets_to_reextract::<RenderMesh>),
        );
        startup.run(&mut world);

        assert_eq!(
            world.resource::<ManagedMeshUpload>().status(id),
            Some(ManagedMeshUploadStatus::DeviceLost),
        );
    }

    #[test]
    fn coverage_growth_need_follows_the_current_deferred_request() {
        use ManagedMeshPriority::{Coverage, Ordinary};
        use ManagedMeshUploadStatus::{Allocated, Canceled, Deferred, Rejected};

        let budget = Arc::new(TestBudget::default());
        let mut gate = ManagedMeshUpload::new(budget.clone());
        let id = mesh_id(1);
        let deferred = |bytes| Deferred {
            additional_buffer_bytes: bytes,
        };
        gate.request(id, Coverage);
        gate.set_status(deferred(0));
        gate.set_status(deferred(32));
        gate.set_status(deferred(32));
        gate.request(id, Coverage);
        gate.request(id, Ordinary);
        gate.request(id, Coverage);
        gate.cancel(mesh_id(2));
        gate.cancel(id);
        gate.set_status(Canceled);
        gate.request(mesh_id(2), Coverage);
        gate.set_status(deferred(24));
        gate.set_status(Rejected);
        gate.request(mesh_id(3), Coverage);
        gate.set_status(deferred(16));
        gate.set_status(Allocated);
        gate.request(mesh_id(4), Coverage);
        gate.set_status(deferred(8));
        gate.request(mesh_id(5), Coverage);
        gate.set_status(deferred(4));
        gate.clear_request();
        gate.clear_request();

        assert_eq!(
            *budget.coverage_growth_needs.lock().unwrap(),
            [
                Some(32),
                None,
                Some(32),
                None,
                Some(24),
                None,
                Some(16),
                None,
                Some(8),
                None,
                Some(4),
                None
            ]
        );
    }

    #[test]
    fn managed_cpu_payload_stays_private_until_retry_or_cancel() {
        let id = mesh_id(1);
        let unrelated = mesh_id(2);
        let mut gate = ManagedMeshUpload::new(Arc::new(TestBudget::default()));
        gate.request(id, ManagedMeshPriority::Ordinary);
        let mut extracted = extracted_mesh(id, test_mesh());
        extracted.extracted.push((unrelated, test_mesh()));
        extracted.added.insert(unrelated);
        let mut waiting = PrepareNextFrameAssets::default();

        let (request, mesh) = gate.take_candidate(&mut extracted, &mut waiting).unwrap();
        assert_eq!(request.id, id);
        assert_eq!(extracted.extracted.len(), 1);
        assert_eq!(extracted.extracted[0].0, unrelated);
        assert!(!extracted.added.contains(&id));
        assert!(extracted.added.contains(&unrelated));
        waiting.defer_before_prepare(id, mesh);

        let mut world = World::new();
        world.insert_resource(waiting);
        assert!(!PrepareNextFrameAssets::<RenderMesh>::is_quiescent(&world));
        assert!(!PrepareNextFrameAssets::<RenderMesh>::is_quiescent_for(
            &world,
            &[id]
        ));
        assert!(PrepareNextFrameAssets::<RenderMesh>::is_quiescent_for(
            &world,
            &[unrelated]
        ));

        // The caller still holds the asset. An explicit cancellation frees the
        // deferred payload without waiting for a circular Unused dependency.
        gate.cancel(id);
        assert!(
            gate.take_candidate(
                &mut extracted,
                &mut world.resource_mut::<PrepareNextFrameAssets<RenderMesh>>(),
            )
            .is_none()
        );
        assert_eq!(gate.status(id), Some(ManagedMeshUploadStatus::Canceled));
        assert_eq!(gate.status(unrelated), None);
        assert!(extracted.removed.is_empty());
        assert!(PrepareNextFrameAssets::<RenderMesh>::is_quiescent(&world));
    }

    #[test]
    fn deferred_mesh_retries_only_when_admission_or_backing_changes() {
        use core::sync::atomic::Ordering::Relaxed;

        let id = mesh_id(1);
        let budget = Arc::new(TestBudget::default());
        let mut gate = ManagedMeshUpload::new(budget.clone());
        gate.request(id, ManagedMeshPriority::Ordinary);
        let denied = gate
            .next_attempt(ManagedMeshPriority::Ordinary, 1, false)
            .unwrap();
        gate.denied = Some(denied);
        assert!(
            gate.next_attempt(ManagedMeshPriority::Ordinary, 1, false)
                .is_none()
        );
        assert!(
            gate.next_attempt(ManagedMeshPriority::Ordinary, 2, false)
                .is_some()
        );
        assert!(
            gate.next_attempt(ManagedMeshPriority::Ordinary, 1, true)
                .is_some()
        );
        budget.revision.store(1, Relaxed);
        let retry = gate
            .next_attempt(ManagedMeshPriority::Ordinary, 1, false)
            .unwrap();
        gate.denied = Some(retry);
        assert!(
            gate.next_attempt(ManagedMeshPriority::Ordinary, 1, false)
                .is_none()
        );
        assert!(
            gate.next_attempt(ManagedMeshPriority::Coverage, 1, false)
                .is_some()
        );
    }

    #[test]
    fn managed_unused_cancels_a_pending_mesh_and_leaves_renderer_unload_intact() {
        let id = mesh_id(1);
        let mut gate = ManagedMeshUpload::new(Arc::new(TestBudget::default()));
        let mut waiting = PrepareNextFrameAssets::default();
        let mut extracted = ExtractedAssets::default();
        gate.request(id, ManagedMeshPriority::Coverage);
        waiting.defer_before_prepare(id, test_mesh());
        extracted.removed.insert(id);

        assert!(gate.take_candidate(&mut extracted, &mut waiting).is_none());
        assert_eq!(gate.status(id), Some(ManagedMeshUploadStatus::Canceled));
        assert!(extracted.removed.contains(&id));
        assert!(waiting.take_deferred_before_prepare().is_none());
    }

    #[test]
    fn a_committed_managed_mesh_is_returned_once_to_normal_preparation() {
        let id = mesh_id(1);
        let mut gate = ManagedMeshUpload::new(Arc::new(TestBudget::default()));
        let mut waiting = PrepareNextFrameAssets::default();
        let mut extracted = extracted_mesh(id, test_mesh());
        gate.request(id, ManagedMeshPriority::Coverage);
        let (request, mesh) = gate.take_candidate(&mut extracted, &mut waiting).unwrap();
        waiting.defer_before_prepare(id, mesh);
        let (retry, mesh) = gate.take_candidate(&mut extracted, &mut waiting).unwrap();
        assert_eq!(retry.id, request.id);
        gate.publish_allocated(retry.id, mesh, &mut extracted);
        assert_eq!(gate.status(id), Some(ManagedMeshUploadStatus::Allocated));

        // A stale cancellation after commit must leave the generic prepare
        // queue and physical allocation owned by normal Unused retirement.
        gate.cancel(id);
        assert!(gate.take_candidate(&mut extracted, &mut waiting).is_none());
        assert_eq!(extracted.extracted.len(), 1);
        assert!(extracted.added.contains(&id));
        assert_eq!(gate.status(id), Some(ManagedMeshUploadStatus::Allocated));
    }

    #[test]
    fn managed_buffer_limit_applies_to_the_padded_descriptor() {
        assert!(!managed_buffer_fits(6, 6));
        assert!(!managed_buffer_fits(6, 7));
        assert!(managed_buffer_fits(6, 8));
        assert!(managed_buffer_fits(8, 8));
        assert!(!managed_buffer_fits(u64::MAX, u64::MAX));
    }

    /// Whether the allocator currently holds an allocation of the given class
    /// for the given mesh.
    fn has_allocation(
        mesh_allocator: &MeshAllocator,
        mesh_id: AssetId<Mesh>,
        class: ElementClass,
    ) -> bool {
        mesh_allocator
            .key_to_slab
            .contains_key(&MeshAllocationKey::new(mesh_id, class))
    }

    /// Builds the extraction output for a mesh that was extracted this frame.
    ///
    /// This mirrors what `extract_render_asset` produces for an
    /// `AssetEvent::Added`: the mesh lands in `extracted` and `added`, and in
    /// neither `removed` nor `modified`.
    fn extracted_mesh(id: AssetId<Mesh>, mesh: Mesh) -> ExtractedAssets<RenderMesh> {
        let mut extracted_meshes = ExtractedAssets::<RenderMesh>::default();
        extracted_meshes.extracted.push((id, mesh));
        extracted_meshes.added.insert(id);
        extracted_meshes
    }

    /// Builds the extraction output for a mesh modified in place this frame.
    ///
    /// This mirrors what `extract_render_asset` produces for an
    /// `AssetEvent::Modified`, as caused by `Assets::get_mut`: the mesh is
    /// re-extracted, so it lands in `modified` on top of `extracted` and `added`.
    fn modified_mesh(id: AssetId<Mesh>, mesh: Mesh) -> ExtractedAssets<RenderMesh> {
        let mut extracted_meshes = extracted_mesh(id, mesh);
        extracted_meshes.modified.insert(id);
        extracted_meshes
    }

    /// `free_meshes` must release meshes that are merely being re-extracted, not
    /// only those flagged `removed` or `modified`.
    #[test]
    fn free_meshes_releases_reextracted_meshes() {
        let (render_device, render_queue) = create_dummy_device();
        let settings = MeshAllocatorSettings::default();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(true);

        let mesh_id = mesh_id(1);
        let extracted_meshes = extracted_mesh(mesh_id, test_mesh());

        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_meshes,
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );
        assert!(mesh_allocator.mesh_vertex_slice(&mesh_id).is_some());

        // Being present in `added` alone must be enough to release the previous
        // allocation.
        mesh_allocator.free_meshes(&extracted_meshes);

        assert!(
            mesh_allocator.key_to_slab.is_empty(),
            "a re-extracted mesh was not freed, so its old allocation would leak"
        );
        assert_eq!(mesh_allocator.slab_count(), 0);
    }

    /// A mesh flagged `modified` must be freed even when it isn't re-extracted.
    ///
    /// `added` covers meshes that come back around for reallocation, but a mesh
    /// can be modified and then leave `Assets` without emitting `Unused`, in
    /// which case `modified` is the only record we get of it.
    #[test]
    fn free_meshes_releases_modified_meshes_that_were_not_reextracted() {
        let (render_device, render_queue) = create_dummy_device();
        let settings = MeshAllocatorSettings::default();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(true);

        let mesh_id = mesh_id(1);
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_mesh(mesh_id, test_mesh()),
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );
        assert!(mesh_allocator.mesh_vertex_slice(&mesh_id).is_some());

        let mut extracted_meshes = ExtractedAssets::<RenderMesh>::default();
        extracted_meshes.modified.insert(mesh_id);
        mesh_allocator.free_meshes(&extracted_meshes);

        assert!(
            mesh_allocator.key_to_slab.is_empty(),
            "a modified mesh that wasn't re-extracted was not freed"
        );
        assert_eq!(mesh_allocator.slab_count(), 0);
    }

    /// `free_meshes` must release every class of allocation a mesh holds, not
    /// just its vertex data.
    #[test]
    fn free_meshes_releases_every_element_class() {
        let (render_device, render_queue) = create_dummy_device();
        let settings = MeshAllocatorSettings::default();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(true);

        let mesh_id = mesh_id(1);
        let extracted_meshes = extracted_mesh(mesh_id, full_mesh());
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_meshes,
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );

        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::Vertex
        ));
        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::Index
        ));
        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::Metadata
        ));
        #[cfg(feature = "morph")]
        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::MorphTarget
        ));

        mesh_allocator.free_meshes(&extracted_meshes);

        assert!(
            mesh_allocator.key_to_slab.is_empty(),
            "at least one element class was left allocated, so it would leak"
        );
        assert_eq!(mesh_allocator.slab_count(), 0);
    }

    /// A mesh that loses part of its data on re-extraction must give up the
    /// matching allocations, which nothing will reallocate.
    #[test]
    fn reextracting_a_mesh_that_drops_its_extra_data_frees_those_allocations() {
        let (render_device, render_queue) = create_dummy_device();
        let settings = MeshAllocatorSettings::default();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(true);

        let mesh_id = mesh_id(1);
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_mesh(mesh_id, full_mesh()),
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );
        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::Index
        ));

        // The same ID comes back as a bare vertex-only mesh.
        let extracted_meshes = extracted_mesh(mesh_id, test_mesh());
        mesh_allocator.free_meshes(&extracted_meshes);
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_meshes,
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );

        assert!(has_allocation(
            &mesh_allocator,
            mesh_id,
            ElementClass::Vertex
        ));
        assert!(
            !has_allocation(&mesh_allocator, mesh_id, ElementClass::Index),
            "index data was dropped by the mesh but its allocation survived"
        );
        assert!(
            !has_allocation(&mesh_allocator, mesh_id, ElementClass::Metadata),
            "metadata was dropped by the mesh but its allocation survived"
        );
        #[cfg(feature = "morph")]
        assert!(
            !has_allocation(&mesh_allocator, mesh_id, ElementClass::MorphTarget),
            "morph targets were dropped by the mesh but their allocation survived"
        );
    }

    /// Changing a mesh's vertex layout moves it to a different slab, and the
    /// slab it leaves behind must be reclaimed.
    #[test]
    fn reextracting_a_mesh_with_a_new_vertex_layout_reclaims_the_old_slab() {
        let (render_device, render_queue) = create_dummy_device();
        let settings = MeshAllocatorSettings::default();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(true);

        let mesh_id = mesh_id(1);
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_mesh(mesh_id, test_mesh()),
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );
        assert_eq!(mesh_allocator.slab_count(), 1);
        let original_slab =
            mesh_allocator.key_to_slab[&MeshAllocationKey::new(mesh_id, ElementClass::Vertex)];

        // Adding a normal attribute widens the vertex, which needs a slab with a
        // different element layout.
        let extracted_meshes = extracted_mesh(mesh_id, wider_vertex_mesh());
        mesh_allocator.free_meshes(&extracted_meshes);
        mesh_allocator.allocate_meshes(
            &settings,
            &extracted_meshes,
            &mut mesh_vertex_buffer_layouts,
            &render_device,
            &render_queue,
        );

        let new_slab =
            mesh_allocator.key_to_slab[&MeshAllocationKey::new(mesh_id, ElementClass::Vertex)];
        assert_ne!(
            new_slab, original_slab,
            "the wider vertex should have landed in a slab with a different layout"
        );
        assert_eq!(
            mesh_allocator.slab_count(),
            1,
            "the slab the mesh moved out of was not reclaimed"
        );
        assert!(mesh_allocator.mesh_vertex_slice(&mesh_id).is_some());
    }

    /// One frame-loop scenario for [`assert_steady_state`].
    struct SteadyStateCase {
        /// Whether the mesh arrives as merely re-extracted or as modified.
        build: fn(AssetId<Mesh>, Mesh) -> ExtractedAssets<RenderMesh>,
        build_mesh: fn() -> Mesh,
        settings: MeshAllocatorSettings,
        general_vertex_slabs_supported: bool,
    }

    impl Default for SteadyStateCase {
        fn default() -> Self {
            Self {
                build: extracted_mesh,
                build_mesh: test_mesh,
                settings: MeshAllocatorSettings::default(),
                general_vertex_slabs_supported: true,
            }
        }
    }

    /// Runs `rounds` frames of free-then-allocate over a single mesh ID and
    /// asserts that slab memory reaches a steady state.
    fn assert_steady_state(case: SteadyStateCase, rounds: usize) {
        let SteadyStateCase {
            build,
            build_mesh,
            settings,
            general_vertex_slabs_supported,
        } = case;

        let (render_device, render_queue) = create_dummy_device();
        let mut mesh_vertex_buffer_layouts = MeshVertexBufferLayouts::default();
        let mut mesh_allocator = mesh_allocator(general_vertex_slabs_supported);

        let mesh_id = mesh_id(1);

        let mut baseline = None;
        for _ in 0..rounds {
            let extracted_meshes = build(mesh_id, build_mesh());
            mesh_allocator.free_meshes(&extracted_meshes);
            mesh_allocator.allocate_meshes(
                &settings,
                &extracted_meshes,
                &mut mesh_vertex_buffer_layouts,
                &render_device,
                &render_queue,
            );

            let size = mesh_allocator.slabs_size();
            let slab_count = mesh_allocator.slab_count();
            match baseline {
                None => baseline = Some((size, slab_count)),
                Some(baseline) => {
                    assert_eq!(
                        (size, slab_count),
                        baseline,
                        "slab memory grew across frames"
                    );
                }
            }
        }

        assert!(mesh_allocator.mesh_vertex_slice(&mesh_id).is_some());
    }

    /// Re-extracting the same mesh ID every frame must reach a steady state.
    #[test]
    fn reextracting_the_same_mesh_does_not_grow_the_slabs() {
        assert_steady_state(SteadyStateCase::default(), 32);
    }

    /// Modifying the same mesh in place every frame must reach a steady state.
    #[test]
    fn modifying_a_mesh_in_place_does_not_grow_the_slabs() {
        assert_steady_state(
            SteadyStateCase {
                build: modified_mesh,
                ..SteadyStateCase::default()
            },
            32,
        );
    }

    /// A mesh carrying every element class must reach a steady state too, so
    /// that a leak confined to one class cannot hide behind the vertex data.
    #[test]
    fn reextracting_a_mesh_with_every_element_class_does_not_grow_the_slabs() {
        assert_steady_state(
            SteadyStateCase {
                build_mesh: full_mesh,
                ..SteadyStateCase::default()
            },
            32,
        );
    }

    /// Data too big to share a general slab gets one of its own, so a missed
    /// free leaks a whole slab rather than a slot inside one.
    #[test]
    fn reextracting_a_mesh_too_large_for_a_general_slab_does_not_grow_the_slabs() {
        assert_steady_state(
            SteadyStateCase {
                build_mesh: full_mesh,
                settings: small_slab_settings(),
                ..SteadyStateCase::default()
            },
            32,
        );
    }

    /// The other route to a dedicated slab, taken when the platform cannot
    /// share vertex slabs at all.
    #[test]
    fn reextracting_a_mesh_without_general_vertex_slabs_does_not_grow_the_slabs() {
        assert_steady_state(
            SteadyStateCase {
                build_mesh: full_mesh,
                general_vertex_slabs_supported: false,
                ..SteadyStateCase::default()
            },
            32,
        );
    }
}
