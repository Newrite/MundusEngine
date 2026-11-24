//! A general-purpose allocator that manages a set of GPU buffer slabs.

use alloc::borrow::Cow;
use bevy_derive::{Deref, DerefMut};
use bevy_log::error;
use bevy_platform::collections::{HashMap, HashSet, hash_map::Entry};
use bevy_platform::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use core::{
    cmp::Ordering,
    fmt::{self, Debug, Display, Formatter},
    hash::{Hash, Hasher},
    marker::PhantomData,
    ops::Range,
};
use nonmax::NonMaxU32;
use offset_allocator::{Allocation, Allocator};
use wgpu::{BufferDescriptor, BufferSize, BufferUsages, CommandEncoderDescriptor, WriteOnly};

use crate::{
    render_resource::Buffer,
    renderer::{RenderDevice, RenderQueue},
};

/// A general-purpose allocator that manages a set of GPU buffer slabs.
///
/// You can use this allocator to pack data that needs to be accessible by the
/// GPU into a small set of buffers, known as *slabs*. Each individual slab is
/// expected to contain homogeneous data of a single type. However, you can use
/// a single allocator to manage multiple slabs, each of which can have a
/// different data layout. Objects managed by the allocator are referenced with
/// a *key* that you can define.
///
/// To use this allocator, implement the [`SlabItem`] trait; see the
/// documentation of that trait for details.
///
/// For performance, you'll want to batch your allocation and deallocation
/// operations to be performed at a single point in the frame. To perform
/// allocation, call [`Self::stage_allocation`] to obtain an
/// [`AllocationStage`], call [`AllocationStage::allocate`] to allocate
/// individual objects, and then *commit* the allocation transaction using
/// [`AllocationStage::commit`]. Likewise, to perform deallocation, call
/// [`Self::stage_deallocation`] to obtain a [`DeallocationStage`], call
/// [`DeallocationStage::free`] to free objects, and then call
/// [`DeallocationStage::commit`]. Once you've committed an allocation stage,
/// you can copy new data into the slabs via [`Self::copy_element_data`].
///
/// Within each slab, or hardware buffer, the underlying allocation algorithm
/// is [`offset_allocator`], a Rust port of Sebastian Aaltonen's hard-real-time
/// C++ `OffsetAllocator`. Slabs start small and then grow as their contents
/// fill up, up to a maximum size limit. To reduce fragmentation, objects that
/// are too large bypass this system and receive their own buffers.
///
/// The [`SlabAllocatorSettings`] allows you to tune the behavior of the
/// allocator for better performance with your use case.
///
/// See [`crate::mesh::allocator::MeshAllocator`] for an example of usage.
pub struct SlabAllocator<I>
where
    I: SlabItem,
{
    /// Holds all buffers and allocators.
    slabs: HashMap<SlabId<I>, Slab<I>>,

    /// The next slab ID to assign.
    next_slab_id: SlabId<I>,

    /// Maps slab allocation keys to the ID of the slabs that hold their data.
    pub key_to_slab: HashMap<I::Key, SlabId<I>>,

    /// Maps a layout to the slabs that hold elements of that layout.
    ///
    /// This is used when allocating, so that we can find the appropriate slab
    /// to place an object in.
    slab_layouts: HashMap<I::Layout, Vec<SlabId<I>>>,

    /// Additional buffer usages to add to any vertex or index buffers created.
    pub extra_buffer_usages: BufferUsages,

    /// Keys that were resident in a slab whose [`Buffer`] was replaced by growth since
    /// [`Self::clear_displaced_keys`] was last called.
    displaced_keys: Vec<I::Key>,

    memory: SlabMemoryCounters,
}

/// Buffer ownership and allocation activity for one allocator instance.
/// Buffer sizes are descriptor bytes. Driver heap allocations and external
/// references to detached buffers are outside this observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlabMemoryUsage {
    /// Currently owned buffers. A pending slab may have no buffer yet.
    pub buffer_count: usize,
    /// Sum of currently owned buffer sizes, including dedicated buffers.
    pub current_buffer_bytes: u64,
    /// General-slab ranges reserved for upload, including slot padding.
    pub pending_general_slot_bytes: u64,
    /// General-slab ranges published by the allocator, including slot padding.
    pub resident_general_slot_bytes: u64,
    /// Currently owned dedicated buffers. Their size is known at creation.
    pub dedicated_buffer_bytes: u64,
    /// Total size of buffers this allocator created during its lifetime.
    pub created_buffer_bytes: u128,
    /// Total size of buffers detached by removal or replacement.
    pub detached_buffer_bytes: u128,
    /// Detached source buffers whose resize copy completion is still unobserved.
    pub resize_source_bytes_in_flight: u64,
}

#[derive(Default)]
struct SlabMemoryCounters {
    buffer_count: usize,
    pending_general_slot_bytes: u64,
    resident_general_slot_bytes: u64,
    dedicated_buffer_bytes: u64,
    created_buffer_bytes: u128,
    detached_buffer_bytes: u128,
    resize_source_bytes_in_flight: Arc<AtomicU64>,
}

impl SlabMemoryCounters {
    fn created(&mut self, bytes: u64) {
        self.buffer_count += 1;
        self.created_buffer_bytes += u128::from(bytes);
    }

    fn detached(&mut self, bytes: u64) {
        self.buffer_count -= 1;
        self.detached_buffer_bytes += u128::from(bytes);
    }

    fn resize_copy(&self, bytes: u64) -> impl FnOnce() + Send + 'static {
        let in_flight = Arc::clone(&self.resize_source_bytes_in_flight);
        in_flight.fetch_add(bytes, Relaxed);
        move || {
            in_flight.fetch_sub(bytes, Relaxed);
        }
    }
}

/// One fresh key in an atomic allocation group.
pub struct SlabRequest<I: SlabItem> {
    /// A key that is unique in the group and absent from the allocator.
    pub key: I::Key,
    /// Layout used to find compatible slabs.
    pub layout: I::Layout,
    /// Exact unpadded payload length passed to the subsequent upload.
    pub byte_len: u64,
    /// Require a dedicated buffer even below the allocator's large-object threshold.
    pub dedicated: bool,
}

/// An allocation group that could not be admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabGroupError {
    /// A requested key is already allocated or repeated within the group.
    KeyInUse,
    /// A layout, range, or total buffer size cannot be represented.
    InvalidSize,
    /// Growth was declined. All tentative ranges have been returned.
    Deferred {
        /// Lowest additional descriptor-byte offer declined for this group.
        additional_buffer_bytes: u64,
    },
}

/// Describes the type of the data that a [`SlabAllocator`] will store.
///
/// The actual type that you implement this trait on doesn't matter; only the
/// associated types [`Self::Key`] and [`Self::Layout`] do. Typically, you
/// implement this trait on a unit struct.
///
/// See [`crate::mesh::allocator::MeshSlabItem`] for an example of usage.
pub trait SlabItem {
    /// The key that's used to look up items in the allocator.
    type Key: Clone + PartialEq + Eq + Hash;

    /// A type that describes the layout of items within a single slab.
    ///
    /// If this slab allocator only allocates items of a single type, this type
    /// can simply be a unit struct. However, if you wish to have a single slab
    /// allocator that manages slabs of differing types, you can store metadata
    /// within values of this type that describes the size and alignment
    /// requirements of the objects within the slab. Each slab that the slab
    /// allocator manages contains an instance of this value so that it can
    /// track size and alignment requirements for that slab.
    type Layout: SlabItemLayout;

    /// Returns a suitable debugging label describing the type of elements that
    /// this slab item stores.
    fn label() -> Cow<'static, str>;
}

/// A trait that defines information necessary to determine the size and
/// alignment of objects within a slab.
pub trait SlabItemLayout: Clone + PartialEq + Eq + Hash {
    /// The size in bytes of a single element.
    ///
    /// This is the smallest size that this allocator can allocate, and all
    /// allocations must have a byte size that is a multiple of this value.
    fn size(&self) -> u64;

    /// The number of elements that make up a single slot.
    fn elements_per_slot(&self) -> u32;

    /// The `wgpu` buffer usages that the slab allocator will specify when
    /// creating buffers.
    ///
    /// `BufferUsages::COPY_DST` and `BufferUsages::COPY_SRC` are always
    /// included, regardless of what you specify here.
    fn buffer_usages(&self) -> BufferUsages;
}

/// Internal helper methods for [`SlabItemLayout`]s.
trait SlabItemLayoutExt {
    /// Returns the size in bytes of a single slot.
    fn slot_size(&self) -> u64;
}

impl<I> SlabItemLayoutExt for I
where
    I: SlabItemLayout,
{
    fn slot_size(&self) -> u64 {
        self.size() * self.elements_per_slot() as u64
    }
}

/// Tunable parameters that customize the behavior of the allocator.
///
/// Generally, these parameters adjust the tradeoff between memory fragmentation
/// and performance. You can adjust them as desired for your application. Most
/// applications can stick with the default values.
pub struct SlabAllocatorSettings {
    /// The minimum size of a slab (hardware buffer), in bytes.
    ///
    /// The default value is 1 MiB.
    pub min_slab_size: u64,

    /// The maximum size of a slab (hardware buffer), in bytes.
    ///
    /// When a slab reaches this limit, a new slab is created.
    ///
    /// The default value is 512 MiB.
    pub max_slab_size: u64,

    /// The maximum size of vertex or index data that can be placed in a general
    /// slab, in bytes.
    ///
    /// If an allocation exceeds this size limit, that data is placed in its own
    /// slab. This reduces fragmentation at the cost of more buffer management
    /// overhead.
    ///
    /// The default value is 256 MiB.
    pub large_threshold: u64,

    /// The factor by which we scale a slab when growing it.
    ///
    /// This value must be greater than 1. Higher values result in more
    /// fragmentation but fewer expensive copy operations when growing the
    /// buffer.
    ///
    /// The default value is 1.5.
    pub growth_factor: f64,
}

impl Default for SlabAllocatorSettings {
    fn default() -> Self {
        Self {
            // 1 MiB
            min_slab_size: 1024 * 1024,
            // 512 MiB
            max_slab_size: 1024 * 1024 * 512,
            // 256 MiB
            large_threshold: 1024 * 1024 * 256,
            // 1.5× growth
            growth_factor: 1.5,
        }
    }
}

/// The index of a single slab.
#[derive(Deref, DerefMut)]
#[repr(transparent)]
pub struct SlabId<I>
where
    I: SlabItem,
{
    /// A value that represents the ID of the slab.
    #[deref]
    pub id: NonMaxU32,
    phantom: PhantomData<I>,
}

impl<I> Clone for SlabId<I>
where
    I: SlabItem,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<I> Copy for SlabId<I> where I: SlabItem {}

impl<I> Default for SlabId<I>
where
    I: SlabItem,
{
    fn default() -> Self {
        SlabId {
            id: NonMaxU32::default(),
            phantom: PhantomData,
        }
    }
}

impl<I> PartialEq for SlabId<I>
where
    I: SlabItem,
{
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<I> Eq for SlabId<I> where I: SlabItem {}

impl<I> PartialOrd for SlabId<I>
where
    I: SlabItem,
{
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<I> Ord for SlabId<I>
where
    I: SlabItem,
{
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(other)
    }
}

impl<I> Hash for SlabId<I>
where
    I: SlabItem,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl<I> Debug for SlabId<I>
where
    I: SlabItem,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlabId").field("id", &self.id).finish()
    }
}

/// Data for a single slab.
#[expect(
    clippy::large_enum_variant,
    reason = "See https://github.com/bevyengine/bevy/issues/19220"
)]
pub enum Slab<I>
where
    I: SlabItem,
{
    /// A slab that can contain multiple objects.
    General(GeneralSlab<I>),
    /// A slab that contains a single object.
    LargeObject(LargeObjectSlab<I>),
}

/// A resizable slab that can contain multiple objects.
///
/// This is the normal type of slab used for objects that are below the
/// [`SlabAllocatorSettings::large_threshold`]. Slabs are divided into *slots*,
/// which are described in detail in the [`SlabItemLayout`] documentation.
pub struct GeneralSlab<I>
where
    I: SlabItem,
{
    /// The [`Allocator`] that manages the objects in this slab.
    allocator: Allocator,

    /// The GPU buffer that backs this slab.
    ///
    /// This may be `None` if the buffer hasn't been created yet. We delay
    /// creation of buffers until performing all the allocations for a single
    /// frame, so that we don't needlessly create and resize buffers when many
    /// objects are allocated all at once.
    buffer: Option<Buffer>,

    /// Allocations that are on the GPU.
    ///
    /// The range is in slots.
    resident_allocations: HashMap<I::Key, SlabAllocation>,

    /// Allocations that are waiting to be uploaded to the GPU.
    ///
    /// The range is in slots.
    pending_allocations: HashMap<I::Key, SlabAllocation>,

    /// The layout of a single element (vertex or index).
    element_layout: I::Layout,

    /// The size of this slab in slots.
    current_slot_capacity: u32,
}

/// A slab that contains a single object.
///
/// Typically, this is for objects that exceed the
/// [`SlabAllocatorSettings::large_threshold`]. Additionally, some uses of the
/// slab allocator may wish to force objects to possess their own slab. For
/// instance, due to platform limitations (vertex arrays on WebGL 2), the mesh
/// allocator sometimes needs to place meshes that would otherwise be allocated
/// together with other meshes in their own slab.
pub struct LargeObjectSlab<I>
where
    I: SlabItem,
{
    /// The GPU buffer that backs this slab.
    ///
    /// This may be `None` if the buffer hasn't been created yet.
    buffer: Option<Buffer>,

    /// The layout of a single element (vertex or index).
    element_layout: I::Layout,
    /// Requested payload length. Known at group admission or at legacy upload.
    data_byte_len: Option<u64>,
}

/// The location of an allocation and the slab it's contained in.
struct SlabItemAllocation<I>
where
    I: SlabItem,
{
    /// The ID of the slab.
    slab_id: SlabId<I>,
    /// Holds the actual allocation.
    slab_allocation: SlabAllocation,
}

impl<I> Slab<I>
where
    I: SlabItem,
{
    /// Returns the GPU buffer corresponding to this slab, if it's been
    /// uploaded.
    pub fn buffer(&self) -> Option<&Buffer> {
        match self {
            Slab::General(general_slab) => general_slab.buffer.as_ref(),
            Slab::LargeObject(large_object_slab) => large_object_slab.buffer.as_ref(),
        }
    }

    /// Returns the size of this slab in bytes.
    pub fn buffer_size(&self) -> u64 {
        match self.buffer() {
            Some(buffer) => buffer.size(),
            None => 0,
        }
    }

    /// Returns the [`SlabItemLayout`] associated with this slab.
    pub fn element_layout(&self) -> &I::Layout {
        match self {
            Slab::General(general_slab) => &general_slab.element_layout,
            Slab::LargeObject(large_object_slab) => &large_object_slab.element_layout,
        }
    }
}

/// An object that allows batched allocation.
///
/// In order to perform allocations, you create one of these objects with
/// [`SlabAllocator::stage_allocation`], allocate into it with
/// [`Self::allocate`], and finally commit it with [`Self::commit`]. Always
/// make sure to call [`Self::commit`]; if you don't, buffers that were
/// supposed to be enlarged won't be.
pub struct AllocationStage<'a, I>
where
    I: SlabItem,
{
    /// The allocator that we're allocating objects into.
    pub allocator: &'a mut SlabAllocator<I>,
    /// The set of slabs that have grown and need to be reallocated.
    slabs_to_reallocate: HashMap<SlabId<I>, SlabToReallocate>,
    /// IDs of slabs that became empty because everything in them was
    /// reallocated elsewhere.
    empty_slabs: HashSet<SlabId<I>>,
}

impl<'a, I> Drop for AllocationStage<'a, I>
where
    I: SlabItem,
{
    fn drop(&mut self) {
        if !self.slabs_to_reallocate.is_empty() || !self.empty_slabs.is_empty() {
            error!(
                "Dropping an `AllocationStage` with uncommitted reallocations or slab free \
                operations. You should call `AllocationStage::commit`."
            );
        }
    }
}

impl<'a, I> AllocationStage<'a, I>
where
    I: SlabItem,
{
    /// Allocates space for an object of the given size with the given key and layout.
    ///
    /// If the key already corresponds to a live allocation, that allocation is
    /// freed first. Prefer freeing it through a [`DeallocationStage`] before the
    /// allocation stage begins, so that the allocator has every one of the
    /// frame's holes to choose from rather than just this object's.
    pub fn allocate(
        &mut self,
        key: &I::Key,
        data_byte_len: u64,
        layout: I::Layout,
        settings: &SlabAllocatorSettings,
    ) {
        self.allocator
            .free_existing_allocation(key, &mut self.empty_slabs);
        self.allocator.allocate(
            key,
            data_byte_len,
            layout,
            &mut self.slabs_to_reallocate,
            settings,
        );
    }

    /// Reserves all fresh keys together. Already backed ranges and ranges in a
    /// descriptor already planned by this stage require no additional bytes.
    /// A first resize costs the full replacement descriptor while its source
    /// remains live. Extending the same planned resize costs only its increment.
    ///
    /// The callback is skipped for a zero-cost group. A positive offer first
    /// prefers packing into existing slabs. If declined, a strictly cheaper
    /// placement may be offered once. Returning false must leave no reservation;
    /// returning true commits the group and ends the offers. On error, no keys
    /// or growth are published. Commit the stage and upload each accepted key.
    pub fn try_allocate_group(
        &mut self,
        requests: &[SlabRequest<I>],
        settings: &SlabAllocatorSettings,
        mut admit_growth: impl FnMut(u64) -> bool,
    ) -> Result<(), SlabGroupError> {
        let mut keys = HashSet::<&I::Key>::default();
        for request in requests {
            if self.allocator.key_to_slab.contains_key(&request.key) || !keys.insert(&request.key) {
                return Err(SlabGroupError::KeyInUse);
            }
        }

        let mut denied_cost = None;
        loop {
            let mut trial = SlabGroupTrial {
                stage: self,
                ranges: Vec::new(),
                growth: HashMap::default(),
                fresh: Vec::new(),
                dedicated: Vec::new(),
            };
            for request in requests {
                trial.reserve(request, settings, denied_cost.is_some())?;
            }

            let bytes = trial.additional_buffer_bytes()?;
            if let Some(previous) = denied_cost
                && bytes >= previous
            {
                return Err(SlabGroupError::Deferred {
                    additional_buffer_bytes: previous,
                });
            }
            if bytes == 0 || admit_growth(bytes) {
                trial.publish(settings);
                return Ok(());
            }
            if denied_cost.is_some() || trial.growth.is_empty() {
                return Err(SlabGroupError::Deferred {
                    additional_buffer_bytes: bytes,
                });
            }
            // Dropping the first trial restores its offsets and capacities.
            denied_cost = Some(bytes);
        }
    }

    /// Allocates an object into its own dedicated slab.
    ///
    /// As with [`Self::allocate`], a live allocation under the same key is freed
    /// first.
    pub fn allocate_large(&mut self, key: &I::Key, layout: I::Layout) {
        self.allocator
            .free_existing_allocation(key, &mut self.empty_slabs);
        self.allocator.allocate_large(key, layout);
    }

    /// Completes the transaction, performing any queued resize operations.
    pub fn commit(mut self, render_device: &RenderDevice, render_queue: &RenderQueue) {
        // Drop slabs that were emptied by their contents being reallocated
        // elsewhere. Do this before growing anything, so that we never create a
        // buffer for a slab we're about to throw away.
        self.allocator.free_empty_slabs(self.empty_slabs.drain());

        for (slab_id, slab_to_grow) in self.slabs_to_reallocate.drain() {
            // The slab may have been freed just above.
            if !self.allocator.slabs.contains_key(&slab_id) {
                continue;
            }
            self.allocator
                .reallocate_slab(render_device, render_queue, slab_id, slab_to_grow);
        }
    }
}

/// The first member of a new layout can be priced without constructing the
/// offset allocator's node pool. Materialize only on acceptance or when a
/// second compatible member needs to test this same tentative slab.
struct FreshSlab<'r, I: SlabItem> {
    first: &'r SlabRequest<I>,
    slots: u32,
    padding: u32,
    initial_capacity: u32,
    slab: Option<GeneralSlab<I>>,
}

impl<I: SlabItem> FreshSlab<'_, I> {
    fn materialize(&mut self, settings: &SlabAllocatorSettings) -> &mut GeneralSlab<I> {
        self.slab.get_or_insert_with(|| {
            let (mut slab, range) = GeneralSlab::new(
                settings,
                self.first.layout.clone(),
                self.slots,
                self.padding,
            );
            slab.pending_allocations
                .insert(self.first.key.clone(), range);
            slab
        })
    }
}

/// Only offset handles and tentative capacities in preexisting slabs require
/// undo. Maps, staged GPU copies, and ownership counters are untouched until
/// admission. Drop also restores existing slabs if the callback unwinds.
struct SlabGroupTrial<'s, 'a, 'r, I: SlabItem> {
    stage: &'s mut AllocationStage<'a, I>,
    ranges: Vec<(&'r I::Key, SlabId<I>, SlabAllocation)>,
    growth: HashMap<SlabId<I>, SlabToReallocate>,
    fresh: Vec<FreshSlab<'r, I>>,
    dedicated: Vec<(&'r SlabRequest<I>, u64)>,
}

impl<I: SlabItem> Drop for SlabGroupTrial<'_, '_, '_, I> {
    fn drop(&mut self) {
        let slabs = &mut self.stage.allocator.slabs;
        for (_, id, range) in self.ranges.drain(..).rev() {
            let Some(Slab::General(slab)) = slabs.get_mut(&id) else {
                unreachable!()
            };
            slab.allocator.free(range.allocation);
        }
        for (id, old) in self.growth.drain() {
            let Some(Slab::General(slab)) = slabs.get_mut(&id) else {
                unreachable!()
            };
            slab.current_slot_capacity = old.old_slot_capacity;
        }
    }
}

impl<'r, I: SlabItem> SlabGroupTrial<'_, '_, 'r, I> {
    fn reserve(
        &mut self,
        request: &'r SlabRequest<I>,
        settings: &SlabAllocatorSettings,
        prefer_lower_cost: bool,
    ) -> Result<(), SlabGroupError> {
        let layout = &request.layout;
        let slot_size = layout
            .size()
            .checked_mul(u64::from(layout.elements_per_slot()))
            .filter(|&size| size != 0)
            .ok_or(SlabGroupError::InvalidSize)?;
        if request.byte_len == 0 {
            return Err(SlabGroupError::InvalidSize);
        }
        let elements = u32::try_from(request.byte_len.div_ceil(layout.size()))
            .map_err(|_| SlabGroupError::InvalidSize)?;
        let slots = elements.div_ceil(layout.elements_per_slot());
        let padding =
            (u64::from(slots) * u64::from(layout.elements_per_slot()) - u64::from(elements)) as u32;
        let occupied = u128::from(slots) * u128::from(slot_size);
        if request.dedicated
            || occupied >= u128::from(settings.large_threshold.min(settings.max_slab_size))
        {
            self.dedicated.push((
                request,
                dedicated_buffer_bytes(request.byte_len).ok_or(SlabGroupError::InvalidSize)?,
            ));
            return Ok(());
        }

        let fresh_capacity = || initial_capacities(settings, slot_size, slots).0;
        let allocator = &mut *self.stage.allocator;
        let candidates = allocator
            .slab_layouts
            .get(layout)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // Prefer existing buffers, then space already paid for in this stage,
        // then positive growth. A candidate's virtual tail is never a free fit.
        for placement in [Placement::Backed, Placement::Planned, Placement::Grow] {
            for &id in candidates {
                let Some(Slab::General(slab)) = allocator.slabs.get_mut(&id) else {
                    unreachable!()
                };
                let old_slot_capacity = slab.current_slot_capacity;
                if let Some(range) = slab.reserve_range(slots, padding, placement, settings) {
                    if slab.current_slot_capacity != old_slot_capacity {
                        // A resize first replaces the entire live descriptor.
                        // Once a resize is planned, only its increment is new.
                        if prefer_lower_cost {
                            let incremental_slots =
                                if self.stage.slabs_to_reallocate.contains_key(&id)
                                    || self.growth.contains_key(&id)
                                {
                                    slab.current_slot_capacity - old_slot_capacity
                                } else {
                                    slab.current_slot_capacity
                                };
                            if incremental_slots > fresh_capacity() {
                                slab.allocator.free(range.allocation);
                                slab.current_slot_capacity = old_slot_capacity;
                                continue;
                            }
                        }
                        self.growth
                            .entry(id)
                            .or_insert(SlabToReallocate { old_slot_capacity });
                    }
                    self.ranges.push((&request.key, id, range));
                    return Ok(());
                }
            }
            if matches!(placement, Placement::Backed) {
                continue;
            }
            for proposal in &mut self.fresh {
                if proposal.first.layout != *layout {
                    continue;
                }
                let slab = proposal.materialize(settings);
                if let Some(range) = slab.reserve_range(slots, padding, placement, settings) {
                    slab.pending_allocations.insert(request.key.clone(), range);
                    return Ok(());
                }
            }
        }

        self.fresh.push(FreshSlab {
            first: request,
            slots,
            padding,
            initial_capacity: fresh_capacity(),
            slab: None,
        });
        Ok(())
    }

    fn additional_buffer_bytes(&self) -> Result<u64, SlabGroupError> {
        let mut total = 0u128;
        for (id, original) in &self.growth {
            let Slab::General(slab) = &self.stage.allocator.slabs[id] else {
                unreachable!()
            };
            let already_planned = if self.stage.slabs_to_reallocate.contains_key(id) {
                original.old_slot_capacity
            } else {
                0
            };
            total += u128::from(slab.current_slot_capacity - already_planned)
                * u128::from(slab.element_layout.slot_size());
        }
        for proposal in &self.fresh {
            let capacity = proposal
                .slab
                .as_ref()
                .map_or(proposal.initial_capacity, |s| s.current_slot_capacity);
            total += u128::from(capacity) * u128::from(proposal.first.layout.slot_size());
        }
        total += self
            .dedicated
            .iter()
            .map(|(_, bytes)| u128::from(*bytes))
            .sum::<u128>();
        u64::try_from(total).map_err(|_| SlabGroupError::InvalidSize)
    }

    fn publish(&mut self, settings: &SlabAllocatorSettings) {
        let allocator = &mut *self.stage.allocator;
        for (id, original) in self.growth.drain() {
            self.stage.slabs_to_reallocate.entry(id).or_insert(original);
        }
        for (key, id, range) in self.ranges.drain(..) {
            let Some(Slab::General(slab)) = allocator.slabs.get_mut(&id) else {
                unreachable!()
            };
            allocator.memory.pending_general_slot_bytes +=
                u64::from(range.slot_count) * slab.element_layout.slot_size();
            slab.pending_allocations.insert(key.clone(), range);
            allocator.record_allocation(key, id);
        }
        for mut proposal in self.fresh.drain(..) {
            proposal.materialize(settings);
            let slab = proposal.slab.take().unwrap();
            let id = SlabAllocator::<I>::take_slab_id(&mut allocator.next_slab_id);
            for (key, range) in &slab.pending_allocations {
                allocator.record_allocation(key, id);
                allocator.memory.pending_general_slot_bytes +=
                    u64::from(range.slot_count) * slab.element_layout.slot_size();
            }
            allocator
                .slab_layouts
                .entry(slab.element_layout.clone())
                .or_default()
                .push(id);
            allocator.slabs.insert(id, Slab::General(slab));
            self.stage
                .slabs_to_reallocate
                .insert(id, SlabToReallocate::default());
        }
        for (request, _) in self.dedicated.drain(..) {
            allocator.allocate_dedicated(
                &request.key,
                request.layout.clone(),
                Some(request.byte_len),
            );
        }
    }
}

/// An object that enables batched deallocation.
///
/// To free objects from a [`SlabAllocator`], call
/// [`SlabAllocator::stage_deallocation`] to create a [`DeallocationStage`],
/// call [`Self::free`] to deallocate objects, and finally call
/// [`Self::commit`]. You must call [`Self::commit`] in order to ensure that
/// newly-empty slabs are deallocated.
pub struct DeallocationStage<'a, I>
where
    I: SlabItem,
{
    /// The allocator in which objects are to be freed.
    pub allocator: &'a mut SlabAllocator<I>,
    /// IDs of slabs that have become empty.
    empty_slabs: HashSet<SlabId<I>>,
}

impl<'a, I> Drop for DeallocationStage<'a, I>
where
    I: SlabItem,
{
    fn drop(&mut self) {
        if !self.empty_slabs.is_empty() {
            error!(
                "Dropping a `DeallocationStage` with uncommitted slab free operations. You should \
                call `DeallocationStage::commit`."
            );
        }
    }
}

impl<'a, I> DeallocationStage<'a, I>
where
    I: SlabItem,
{
    /// Schedules a free operation for the allocation with the given key.
    ///
    /// Freeing a key that holds no allocation is a no-op, so callers are free to
    /// speculatively free keys that may never have been allocated.
    pub fn free(&mut self, key: &I::Key) {
        self.allocator
            .free_existing_allocation(key, &mut self.empty_slabs);
    }

    /// Performs all the free operations.
    ///
    /// You must call this method if you called [`Self::free`].
    pub fn commit(mut self) {
        self.allocator.free_empty_slabs(self.empty_slabs.drain());
    }
}

/// An allocation within a slab.
#[derive(Clone)]
struct SlabAllocation {
    /// The actual [`Allocator`] handle, needed to free the allocation.
    allocation: Allocation,
    /// The number of slots that this allocation takes up.
    slot_count: u32,
    /// The number of slots at the end of the allocation that are considered
    /// padding.
    padding: u32,
}

/// The hardware buffer that slab-allocated data lives in, as well as the range
/// within that buffer.
pub struct SlabAllocationBufferSlice<'a, I>
where
    I: SlabItem,
{
    /// The buffer that the data resides in.
    pub buffer: &'a Buffer,

    /// The range of elements within this buffer that the data resides in,
    /// measured in elements.
    ///
    /// This is an element range, not a byte range. For vertex data, this is
    /// measured in increments of a single vertex. (Thus, if a vertex is 32
    /// bytes long, then this range is in units of 32 bytes each.) For index
    /// data, this is measured in increments of a single index value (2 or 4
    /// bytes). Draw commands generally take their ranges in elements, not
    /// bytes, so this is the most convenient unit in this case.
    pub range: Range<u32>,

    phantom: PhantomData<I>,
}

/// Holds information about a slab that's scheduled to be allocated or
/// reallocated.
#[derive(Default)]
pub struct SlabToReallocate {
    /// The capacity of the slab before we decided to grow it.
    old_slot_capacity: u32,
}

impl<I> Display for SlabId<I>
where
    I: SlabItem,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.id, f)
    }
}

impl<I> Default for SlabAllocator<I>
where
    I: SlabItem,
{
    fn default() -> Self {
        Self {
            slabs: HashMap::default(),
            next_slab_id: SlabId {
                id: NonMaxU32::default(),
                phantom: PhantomData,
            },
            key_to_slab: HashMap::default(),
            slab_layouts: HashMap::default(),
            extra_buffer_usages: BufferUsages::empty(),
            displaced_keys: Vec::new(),
            memory: SlabMemoryCounters::default(),
        }
    }
}

impl<I> SlabAllocator<I>
where
    I: SlabItem,
{
    /// Creates a new empty slab allocator.
    pub fn new() -> Self {
        Self::default()
    }

    /// All slabs owned by this allocator, including slabs awaiting a buffer.
    pub fn slabs(&self) -> &HashMap<SlabId<I>, Slab<I>> {
        &self.slabs
    }

    /// The keys that were already resident in a slab and had the [`Buffer`] behind them replaced by
    /// that slab growing, so that consumers caching buffers can rebuild just the affected entries.
    ///
    /// This accumulates until [`Self::clear_displaced_keys`], so it is only correct
    /// for a consumer that runs after the allocator has been updated for the frame and before the
    /// list is cleared.
    pub fn keys_displaced_by_slab_growth(&self) -> &[I::Key] {
        &self.displaced_keys
    }

    /// Drops the accumulated [`Self::keys_displaced_by_slab_growth`], starting a new round of
    /// invalidations.
    pub fn clear_displaced_keys(&mut self) {
        self.displaced_keys.clear();
    }

    /// Creates an [`AllocationStage`], enabling batched allocation of objects
    /// in this slab.
    ///
    /// Allocation of objects in the slab requires calling this function,
    /// calling [`AllocationStage::allocate`] on the resulting
    /// [`AllocationStage`], and finally calling [`AllocationStage::commit`].
    /// Grouping allocations into a batch, preferably at most one per frame, is
    /// the most efficient way to perform many allocations at once.
    pub fn stage_allocation(&'_ mut self) -> AllocationStage<'_, I> {
        AllocationStage {
            allocator: self,
            slabs_to_reallocate: HashMap::default(),
            empty_slabs: HashSet::default(),
        }
    }

    /// Creates a [`DeallocationStage`], enabling batched deallocation.
    ///
    /// Deallocation of objects in the slab requires calling this function,
    /// calling [`DeallocationStage::free`] on the resulting
    /// [`DeallocationStage`], and finally calling
    /// [`DeallocationStage::commit`]. Grouping deallocations into a batch,
    /// preferably at most one per frame, is the most efficient way to perform
    /// many deallocations at once.
    pub fn stage_deallocation(&'_ mut self) -> DeallocationStage<'_, I> {
        DeallocationStage {
            allocator: self,
            empty_slabs: HashSet::default(),
        }
    }

    /// Allocates space for data with the given byte size and layout in the
    /// appropriate slab, creating that slab if necessary.
    fn allocate(
        &mut self,
        key: &I::Key,
        data_byte_len: u64,
        layout: I::Layout,
        slabs_to_grow: &mut HashMap<SlabId<I>, SlabToReallocate>,
        settings: &SlabAllocatorSettings,
    ) {
        debug_assert!(!self.key_to_slab.contains_key(key));

        let data_element_count = data_byte_len.div_ceil(layout.size()) as u32;
        let data_slot_count = data_element_count.div_ceil(layout.elements_per_slot());
        let padding = data_slot_count * layout.elements_per_slot() - data_element_count;

        // If the data is too large for a slab, give it a slab of its own.
        if data_slot_count as u64 * layout.slot_size()
            >= settings.large_threshold.min(settings.max_slab_size)
        {
            self.allocate_large(key, layout);
        } else {
            self.allocate_general(
                key,
                data_slot_count,
                padding,
                layout,
                slabs_to_grow,
                settings,
            );
        }
    }

    /// Allocates space for data with the given slot size and layout in the
    /// appropriate general slab.
    fn allocate_general(
        &mut self,
        key: &I::Key,
        data_slot_count: u32,
        padding: u32,
        layout: I::Layout,
        slabs_to_grow: &mut HashMap<SlabId<I>, SlabToReallocate>,
        settings: &SlabAllocatorSettings,
    ) {
        let candidate_slabs = self.slab_layouts.entry(layout.clone()).or_default();

        // Loop through the slabs that accept elements of the appropriate type
        // and try to allocate the data inside them. We go with the first one
        // that succeeds.
        let mut data_allocation = None;
        for &slab_id in &*candidate_slabs {
            let Some(Slab::General(slab)) = self.slabs.get_mut(&slab_id) else {
                unreachable!("Slab not found")
            };

            let Some(allocation) = slab.allocator.allocate(data_slot_count) else {
                continue;
            };

            // Try to fit the object in the slab, growing if necessary.
            match slab.grow_if_necessary(allocation.offset + data_slot_count, settings) {
                SlabGrowthResult::NoGrowthNeeded => {}
                SlabGrowthResult::NeededGrowth(slab_to_reallocate) => {
                    // If we already grew the slab this frame, don't replace the
                    // `SlabToReallocate` entry. We want to keep the entry
                    // corresponding to the size that the slab had at the start
                    // of the frame, so that we can copy only the used portion
                    // of the initial buffer to the new one.
                    if let Entry::Vacant(vacant_entry) = slabs_to_grow.entry(slab_id) {
                        vacant_entry.insert(slab_to_reallocate);
                    }
                }
                SlabGrowthResult::CantGrow => {
                    slab.allocator.free(allocation);
                    continue;
                }
            }

            data_allocation = Some(SlabItemAllocation {
                slab_id,
                slab_allocation: SlabAllocation {
                    allocation,
                    slot_count: data_slot_count,
                    padding,
                },
            });
            break;
        }

        // If we still have no allocation, make a new slab.
        if data_allocation.is_none() {
            let new_slab_id = Self::take_slab_id(&mut self.next_slab_id);

            let (new_slab, slab_allocation) =
                GeneralSlab::new(settings, layout, data_slot_count, padding);
            data_allocation = Some(SlabItemAllocation {
                slab_id: new_slab_id,
                slab_allocation,
            });

            self.slabs.insert(new_slab_id, Slab::General(new_slab));
            candidate_slabs.push(new_slab_id);
            slabs_to_grow.insert(new_slab_id, SlabToReallocate::default());
        }

        let data_allocation = data_allocation.expect("Should have been able to allocate");

        // Mark the allocation as pending. Don't copy it in just yet; further
        // data loaded this frame may result in its final allocation location
        // changing.
        if let Some(Slab::General(general_slab)) = self.slabs.get_mut(&data_allocation.slab_id) {
            self.memory.pending_general_slot_bytes +=
                u64::from(data_slot_count) * general_slab.element_layout.slot_size();
            general_slab
                .pending_allocations
                .insert(key.clone(), data_allocation.slab_allocation);
        };

        self.record_allocation(key, data_allocation.slab_id);
    }

    /// Allocates an object into its own dedicated slab.
    fn allocate_large(&mut self, key: &I::Key, layout: I::Layout) {
        self.allocate_dedicated(key, layout, None);
    }

    fn take_slab_id(next: &mut SlabId<I>) -> SlabId<I> {
        let id = *next;
        next.id = NonMaxU32::new(id.id.get() + 1).unwrap_or_default();
        id
    }

    fn allocate_dedicated(&mut self, key: &I::Key, layout: I::Layout, data_byte_len: Option<u64>) {
        let new_slab_id = Self::take_slab_id(&mut self.next_slab_id);

        self.record_allocation(key, new_slab_id);

        self.slabs.insert(
            new_slab_id,
            Slab::LargeObject(LargeObjectSlab {
                buffer: None,
                data_byte_len,
                element_layout: layout,
            }),
        );
    }

    /// Frees whatever allocation the given key currently holds, if any.
    ///
    /// If this empties the allocation's slab, that slab is added to the
    /// `empty_slabs` set for the caller to reclaim on commit.
    fn free_existing_allocation(&mut self, key: &I::Key, empty_slabs: &mut HashSet<SlabId<I>>) {
        if let Some(slab_id) = self.key_to_slab.remove(key) {
            self.free_allocation_in_slab(key, slab_id, empty_slabs);
        }
    }

    /// Given a slab and the key corresponding to an object within it, marks
    /// the allocation as free.
    ///
    /// If this results in the slab becoming empty, this function adds the slab
    /// to the `empty_slabs` set.
    fn free_allocation_in_slab(
        &mut self,
        key: &I::Key,
        slab_id: SlabId<I>,
        empty_slabs: &mut HashSet<SlabId<I>>,
    ) {
        let Some(slab) = self.slabs.get_mut(&slab_id) else {
            error!("Double free: attempted to free data in a nonexistent slab");
            return;
        };

        match *slab {
            Slab::General(ref mut general_slab) => {
                let (slab_allocation, charged) =
                    if let Some(range) = general_slab.resident_allocations.remove(key) {
                        (range, &mut self.memory.resident_general_slot_bytes)
                    } else if let Some(range) = general_slab.pending_allocations.remove(key) {
                        (range, &mut self.memory.pending_general_slot_bytes)
                    } else {
                        return;
                    };
                *charged -=
                    u64::from(slab_allocation.slot_count) * general_slab.element_layout.slot_size();
                general_slab.allocator.free(slab_allocation.allocation);

                if general_slab.is_empty() {
                    empty_slabs.insert(slab_id);
                }
            }
            Slab::LargeObject(_) => {
                empty_slabs.insert(slab_id);
            }
        }
    }

    /// Reallocates a slab that needs to be resized, or allocates a new slab.
    ///
    /// This performs the actual growth operation that
    /// [`GeneralSlab::grow_if_necessary`] scheduled. We do the growth in two
    /// phases so that, if a slab grows multiple times in the same frame, only
    /// one new buffer is reallocated, rather than reallocating the buffer
    /// multiple times.
    fn reallocate_slab(
        &mut self,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
        slab_id: SlabId<I>,
        slab_to_grow: SlabToReallocate,
    ) {
        let Some(Slab::General(slab)) = self.slabs.get_mut(&slab_id) else {
            error!("Couldn't find slab {} to grow", slab_id);
            return;
        };

        let old_buffer = slab.buffer.take();

        if old_buffer.is_some() {
            self.displaced_keys
                .extend(slab.resident_allocations.keys().cloned());
        }

        let buffer_usages = BufferUsages::COPY_SRC
            | BufferUsages::COPY_DST
            | slab.element_layout.buffer_usages()
            | self.extra_buffer_usages;

        // Create the buffer.
        let new_buffer = render_device.create_buffer(&BufferDescriptor {
            label: Some(&format!(
                "general {} slab {} ({}buffer)",
                I::label(),
                slab_id,
                buffer_usages_to_str(buffer_usages)
            )),
            size: slab.current_slot_capacity as u64 * slab.element_layout.slot_size(),
            usage: buffer_usages,
            mapped_at_creation: false,
        });

        self.memory.created(new_buffer.size());
        slab.buffer = Some(new_buffer.clone());

        let Some(old_buffer) = old_buffer else { return };
        self.memory.detached(old_buffer.size());

        // In order to do buffer copies, we need a command encoder.
        let mut encoder = render_device.create_command_encoder(&CommandEncoderDescriptor {
            label: Some(&*format!("{} slab resize encoder", I::label())),
        });

        // Copy the data from the old buffer into the new one.
        encoder.copy_buffer_to_buffer(
            &old_buffer,
            0,
            &new_buffer,
            0,
            slab_to_grow.old_slot_capacity as u64 * slab.element_layout.slot_size(),
        );

        encoder.on_submitted_work_done(self.memory.resize_copy(old_buffer.size()));
        let command_buffer = encoder.finish();
        render_queue.submit([command_buffer]);
    }

    /// Records the location of the given newly-allocated data in the
    /// [`Self::key_to_slab`] table.
    fn record_allocation(&mut self, key: &I::Key, slab_id: SlabId<I>) {
        self.key_to_slab.insert(key.clone(), slab_id);
    }

    /// Returns the GPU buffer corresponding to the slab with the given ID if
    /// that slab has been uploaded to the GPU.
    pub fn buffer_for_slab(&self, slab_id: SlabId<I>) -> Option<&Buffer> {
        self.slabs.get(&slab_id).and_then(|slab| slab.buffer())
    }

    /// Returns the current buffer of a slab occupied solely by this key.
    pub(crate) fn exclusive_backing(&self, key: &I::Key) -> Option<(SlabId<I>, &Buffer)> {
        let id = *self.key_to_slab.get(key)?;
        let slab = self.slabs.get(&id)?;
        if let Slab::General(general) = slab {
            let sole_occupant = match (
                general.resident_allocations.len(),
                general.pending_allocations.len(),
            ) {
                (1, 0) => general.resident_allocations.contains_key(key),
                (0, 1) => general.pending_allocations.contains_key(key),
                _ => false,
            };
            if !sole_occupant {
                return None;
            }
        }
        Some((id, slab.buffer()?))
    }

    /// Given a slab and the key of data located with it, returns the buffer
    /// and range of that data within the slab.
    pub fn slab_allocation_slice(
        &self,
        key: &I::Key,
        slab_id: SlabId<I>,
    ) -> Option<SlabAllocationBufferSlice<'_, I>> {
        match self.slabs.get(&slab_id)? {
            Slab::General(general_slab) => {
                let slab_allocation = general_slab.resident_allocations.get(key)?;
                Some(SlabAllocationBufferSlice {
                    buffer: general_slab.buffer.as_ref()?,
                    range: (slab_allocation.allocation.offset
                        * general_slab.element_layout.elements_per_slot())
                        ..((u64::from(
                            slab_allocation.allocation.offset + slab_allocation.slot_count,
                        ) * u64::from(general_slab.element_layout.elements_per_slot()))
                            - u64::from(slab_allocation.padding)) as u32,
                    phantom: PhantomData,
                })
            }

            Slab::LargeObject(large_object_slab) => {
                let buffer = large_object_slab.buffer.as_ref()?;
                Some(SlabAllocationBufferSlice {
                    buffer,
                    range: 0..((large_object_slab.data_byte_len?
                        / large_object_slab.element_layout.size())
                        as u32),
                    phantom: PhantomData,
                })
            }
        }
    }

    fn free_empty_slabs(&mut self, empty_slabs: impl Iterator<Item = SlabId<I>>) {
        for empty_slab in empty_slabs {
            // The slab may have been refilled since it was marked empty, because
            // a reallocated object usually lands back in the hole it just left.
            // Destroying the slab here would take live data with it, so skip.
            if let Some(Slab::General(general_slab)) = self.slabs.get(&empty_slab)
                && !general_slab.is_empty()
            {
                continue;
            }

            let Some(slab) = self.slabs.remove(&empty_slab) else {
                continue;
            };
            if let Some(buffer) = slab.buffer() {
                self.memory.detached(buffer.size());
                if matches!(&slab, Slab::LargeObject(_)) {
                    self.memory.dedicated_buffer_bytes -= buffer.size();
                }
            }
            if let Slab::General(slab) = slab
                && let Entry::Occupied(mut layouts) = self.slab_layouts.entry(slab.element_layout)
            {
                layouts.get_mut().retain(|id| *id != empty_slab);
                if layouts.get().is_empty() {
                    layouts.remove();
                }
            }
        }
    }

    /// Get the number of allocated slabs
    pub fn slab_count(&self) -> usize {
        self.slabs.len()
    }

    /// Get the total size of all allocated slabs
    pub fn slabs_size(&self) -> u64 {
        (self.memory.created_buffer_bytes - self.memory.detached_buffer_bytes) as u64
    }

    /// Reads the maintained counters without visiting slabs or their allocations.
    pub fn memory_usage(&self) -> SlabMemoryUsage {
        let memory = &self.memory;
        SlabMemoryUsage {
            buffer_count: memory.buffer_count,
            current_buffer_bytes: self.slabs_size(),
            pending_general_slot_bytes: memory.pending_general_slot_bytes,
            resident_general_slot_bytes: memory.resident_general_slot_bytes,
            dedicated_buffer_bytes: memory.dedicated_buffer_bytes,
            created_buffer_bytes: memory.created_buffer_bytes,
            detached_buffer_bytes: memory.detached_buffer_bytes,
            resize_source_bytes_in_flight: memory.resize_source_bytes_in_flight.load(Relaxed),
        }
    }

    /// Copies data into an allocated slab.
    ///
    /// `len` specifies the size of the data to be copied *in bytes*. The given
    /// `fill_data` callback is expected to write the data into the given slice;
    /// this callback approach avoids a copy.
    pub fn copy_element_data(
        &mut self,
        key: &I::Key,
        len: usize,
        fill_data: impl Fn(WriteOnly<[u8]>),
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        let Some(slab_id) = self.key_to_slab.get(key) else {
            error!("Use-after-free: attempted to copy element data for an unallocated key");
            return;
        };
        let Some(slab) = self.slabs.get_mut(slab_id) else {
            error!("Use-after-free: attempted to copy element data into a nonexistent slab");
            return;
        };

        match *slab {
            Slab::General(ref mut general_slab) => {
                let Some(buffer) = &general_slab.buffer else {
                    return;
                };
                let Some(allocated_range) = general_slab.pending_allocations.remove(key) else {
                    return;
                };

                let slot_size = general_slab.element_layout.slot_size();

                // round up size to a multiple of the slot size to satisfy wgpu
                // alignment requirements
                if let Some(size) = BufferSize::new((len as u64).next_multiple_of(slot_size)) {
                    // Write the data in.
                    if let Some(mut buffer) = render_queue.write_buffer_with(
                        buffer,
                        allocated_range.allocation.offset as u64 * slot_size,
                        size,
                    ) {
                        let slice = buffer.slice(..len);
                        fill_data(slice);
                    }
                }

                // Mark the allocation as resident.
                let bytes = u64::from(allocated_range.slot_count) * slot_size;
                self.memory.pending_general_slot_bytes -= bytes;
                self.memory.resident_general_slot_bytes += bytes;
                general_slab
                    .resident_allocations
                    .insert(key.clone(), allocated_range);
            }

            Slab::LargeObject(ref mut large_object_slab) => {
                if large_object_slab.buffer.is_some() {
                    return;
                }
                let payload = len as u64;
                if large_object_slab
                    .data_byte_len
                    .is_some_and(|expected| expected != payload)
                {
                    error!("Dedicated slab upload length differs from its reservation");
                    return;
                }
                let Some(buffer_bytes) = dedicated_buffer_bytes(payload) else {
                    error!("Dedicated slab upload size overflows its buffer descriptor");
                    return;
                };

                // Create the buffer and its data in one go.
                let buffer_usages = large_object_slab.element_layout.buffer_usages()
                    | BufferUsages::COPY_DST
                    | self.extra_buffer_usages;
                let buffer = render_device.create_buffer(&BufferDescriptor {
                    label: Some(&format!(
                        "large {} slab {} ({}buffer)",
                        I::label(),
                        slab_id,
                        buffer_usages_to_str(buffer_usages)
                    )),
                    size: buffer_bytes,
                    usage: buffer_usages,
                    mapped_at_creation: true,
                });
                {
                    let mut slice = buffer.slice(..).get_mapped_range_mut().unwrap();

                    fill_data(slice.slice(..len));
                }
                buffer.unmap();
                let bytes = buffer.size();
                large_object_slab.buffer = Some(buffer);
                large_object_slab.data_byte_len = Some(payload);
                self.memory.created(bytes);
                self.memory.dedicated_buffer_bytes += bytes;
            }
        }
    }
}

fn dedicated_buffer_bytes(payload: u64) -> Option<u64> {
    payload.checked_next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
}

fn initial_capacities(settings: &SlabAllocatorSettings, slot_size: u64, slots: u32) -> (u32, u32) {
    let max_slots = u32::try_from(settings.max_slab_size / slot_size).unwrap_or(u32::MAX);
    // Preserve the usual bin-rounded first allocation and descriptor size. At
    // the limit of u32 the rounded bin may overflow; the bounded search also
    // supports an exact unrounded range.
    let min_allocator_slots = offset_allocator::ext::min_allocator_size(slots).max(slots);
    let capacity = settings
        .min_slab_size
        .div_ceil(slot_size)
        .max(u64::from(min_allocator_slots))
        .min(u64::from(max_slots)) as u32;
    (capacity, max_slots.max(min_allocator_slots))
}

#[derive(Clone, Copy)]
enum Placement {
    Backed,
    Planned,
    Grow,
}

/// The results of [`GeneralSlab::grow_if_necessary`].
enum SlabGrowthResult {
    /// The data already fits in the slab; the slab doesn't need to grow.
    NoGrowthNeeded,
    /// The slab needed to grow.
    ///
    /// The [`SlabToReallocate`] contains the old capacity of the slab.
    NeededGrowth(SlabToReallocate),
    /// The slab wanted to grow but couldn't because it hit its maximum size.
    CantGrow,
}

impl<I> GeneralSlab<I>
where
    I: SlabItem,
{
    /// Creates a new growable slab big enough to hold a single element of
    /// `data_slot_count` size with the given `layout`.
    fn new(
        settings: &SlabAllocatorSettings,
        layout: I::Layout,
        data_slot_count: u32,
        padding: u32,
    ) -> (GeneralSlab<I>, SlabAllocation) {
        let slot_size = layout.slot_size();
        let (initial_slab_slot_capacity, virtual_slots) =
            initial_capacities(settings, slot_size, data_slot_count);
        let mut new_slab = GeneralSlab {
            allocator: Allocator::new(virtual_slots),
            buffer: None,
            resident_allocations: HashMap::default(),
            pending_allocations: HashMap::default(),
            element_layout: layout,
            current_slot_capacity: initial_slab_slot_capacity,
        };

        let allocation = new_slab
            .allocator
            .allocate_within(data_slot_count, initial_slab_slot_capacity)
            .expect("first item must fit in a fresh slab");
        (
            new_slab,
            SlabAllocation {
                allocation,
                slot_count: data_slot_count,
                padding,
            },
        )
    }

    fn reserve_range(
        &mut self,
        slots: u32,
        padding: u32,
        placement: Placement,
        settings: &SlabAllocatorSettings,
    ) -> Option<SlabAllocation> {
        // Public slice ranges are u32 element indices, including on layouts
        // where a slot contains multiple elements.
        let slot_size = self.element_layout.slot_size();
        let representable = ((u64::from(u32::MAX) + u64::from(padding))
            / u64::from(self.element_layout.elements_per_slot()))
            as u32;
        let backed = self
            .buffer
            .as_ref()
            .map_or(0, |buffer| (buffer.size() / slot_size) as u32);
        let limit = match placement {
            Placement::Backed => backed,
            Placement::Planned if self.current_slot_capacity <= backed => return None,
            Placement::Planned => self.current_slot_capacity,
            Placement::Grow => {
                let max_slots =
                    u32::try_from(settings.max_slab_size / slot_size).unwrap_or(u32::MAX);
                if max_slots <= self.current_slot_capacity {
                    return None;
                }
                max_slots
            }
        };
        let allocation = self
            .allocator
            .allocate_within(slots, limit.min(representable))?;
        if matches!(
            self.grow_if_necessary(allocation.offset + slots, settings),
            SlabGrowthResult::CantGrow
        ) {
            self.allocator.free(allocation);
            return None;
        }
        Some(SlabAllocation {
            allocation,
            slot_count: slots,
            padding,
        })
    }

    /// Checks to see if the size of this slab is at least `new_size_in_slots`
    /// and grows the slab if it isn't.
    ///
    /// The returned [`SlabGrowthResult`] describes whether the slab needed to
    /// grow and whether, if so, it was successful in doing so.
    fn grow_if_necessary(
        &mut self,
        new_size_in_slots: u32,
        settings: &SlabAllocatorSettings,
    ) -> SlabGrowthResult {
        // Is the slab big enough already?
        let initial_slot_capacity = self.current_slot_capacity;
        if self.current_slot_capacity >= new_size_in_slots {
            return SlabGrowthResult::NoGrowthNeeded;
        }

        let max_slots = u32::try_from(settings.max_slab_size / self.element_layout.slot_size())
            .unwrap_or(u32::MAX);
        if new_size_in_slots > max_slots {
            return SlabGrowthResult::CantGrow;
        }
        let mut capacity = initial_slot_capacity;
        while capacity < new_size_in_slots {
            let next =
                ((f64::from(capacity) * settings.growth_factor).ceil() as u32).min(max_slots);
            if next <= capacity {
                return SlabGrowthResult::CantGrow;
            }
            capacity = next;
        }

        self.current_slot_capacity = capacity;
        SlabGrowthResult::NeededGrowth(SlabToReallocate {
            old_slot_capacity: initial_slot_capacity,
        })
    }

    /// Returns true if this slab is empty.
    fn is_empty(&self) -> bool {
        self.resident_allocations.is_empty() && self.pending_allocations.is_empty()
    }
}

/// Returns a string describing the given buffer usages.
fn buffer_usages_to_str(buffer_usages: BufferUsages) -> &'static str {
    if buffer_usages.contains(BufferUsages::VERTEX) {
        "vertex "
    } else if buffer_usages.contains(BufferUsages::INDEX) {
        "index "
    } else if buffer_usages.contains(BufferUsages::STORAGE) {
        "storage "
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::create_dummy_device;

    /// A [`SlabItem`] for tests, keyed by a plain integer.
    struct TestItem;

    impl SlabItem for TestItem {
        type Key = u32;
        type Layout = TestLayout;

        fn label() -> Cow<'static, str> {
            "test".into()
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct TestLayout(u64, u32);

    const VERTEX: TestLayout = TestLayout(4, 1);
    const INDEX: TestLayout = TestLayout(2, 2);

    impl SlabItemLayout for TestLayout {
        fn size(&self) -> u64 {
            self.0
        }

        fn elements_per_slot(&self) -> u32 {
            self.1
        }

        fn buffer_usages(&self) -> BufferUsages {
            BufferUsages::VERTEX
        }
    }

    /// Small slabs, so that a leak shows up as slab growth within a few rounds.
    fn test_settings() -> SlabAllocatorSettings {
        SlabAllocatorSettings {
            // 256 slots.
            min_slab_size: 1024,
            // 1024 slots.
            max_slab_size: 4096,
            large_threshold: 4096,
            growth_factor: 1.5,
        }
    }

    fn request(key: u32, layout: TestLayout, byte_len: u64) -> SlabRequest<TestItem> {
        SlabRequest {
            key,
            layout,
            byte_len,
            dedicated: false,
        }
    }

    #[test]
    fn declined_group_restores_every_class_and_existing_range() {
        let (device, queue) = create_dummy_device();
        let settings = SlabAllocatorSettings {
            min_slab_size: 32,
            max_slab_size: 128,
            growth_factor: 2.,
            ..test_settings()
        };
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut initial = allocator.stage_allocation();
        initial
            .try_allocate_group(
                &[request(0, VERTEX, 24), request(1, INDEX, 16)],
                &settings,
                |cost| cost == 64,
            )
            .unwrap();
        initial.commit(&device, &queue);
        let before = allocator.memory_usage();
        let next_id = allocator.next_slab_id;
        let vertex_slab = allocator.key_to_slab[&0];
        let mut stage = allocator.stage_allocation();
        let mut dedicated = request(6, INDEX, 6);
        dedicated.dedicated = true;
        let group = [
            request(2, VERTEX, 8),
            request(3, INDEX, 8),
            request(4, VERTEX, 16),
            request(5, TestLayout(8, 1), 8),
            dedicated,
        ];
        for _ in 0..3 {
            // Full 64-byte replacement + new 32-byte slab + dedicated 8.
            let mut offers = Vec::new();
            assert_eq!(
                stage.try_allocate_group(&group, &settings, |cost| {
                    offers.push(cost);
                    false
                }),
                Err(SlabGroupError::Deferred {
                    additional_buffer_bytes: 72
                })
            );
            assert_eq!(offers, [104, 72]);
            assert_eq!(stage.allocator.memory_usage(), before);
            assert_eq!(stage.allocator.next_slab_id, next_id);
            assert_eq!(stage.allocator.key_to_slab.len(), 2);
            assert_eq!(stage.allocator.slab_layouts.len(), 2);
            assert!(stage.slabs_to_reallocate.is_empty());
        }
        stage
            .try_allocate_group(
                &[request(2, VERTEX, 8), request(3, INDEX, 16)],
                &settings,
                |_| panic!("already backed"),
            )
            .unwrap();
        let Slab::General(slab) = &stage.allocator.slabs[&vertex_slab] else {
            unreachable!()
        };
        assert_eq!(slab.pending_allocations[&2].allocation.offset, 6);
        stage.commit(&device, &queue);
        assert_eq!(allocator.memory_usage().created_buffer_bytes, 64);
    }

    #[test]
    fn granted_growth_charges_full_replacement_once_then_only_planned_increment() {
        let (device, queue) = create_dummy_device();
        let settings = SlabAllocatorSettings {
            min_slab_size: 16,
            max_slab_size: 256,
            growth_factor: 2.,
            ..test_settings()
        };
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut stage = allocator.stage_allocation();
        stage
            .try_allocate_group(
                &[request(0, VERTEX, 8), request(1, VERTEX, 8)],
                &settings,
                |cost| cost == 16,
            )
            .unwrap();
        stage.commit(&device, &queue);

        let mut stage = allocator.stage_allocation();
        stage
            .try_allocate_group(&[request(2, VERTEX, 8)], &settings, |cost| cost == 32)
            .unwrap();
        stage
            .try_allocate_group(&[request(3, VERTEX, 8)], &settings, |_| {
                panic!("already planned")
            })
            .unwrap();
        assert_eq!(
            stage.try_allocate_group(&[request(4, VERTEX, 4)], &settings, |_| false),
            Err(SlabGroupError::Deferred {
                additional_buffer_bytes: 16
            })
        );
        stage
            .try_allocate_group(&[request(4, VERTEX, 4)], &settings, |cost| cost == 32)
            .unwrap();
        assert_eq!(stage.allocator.memory_usage().current_buffer_bytes, 16);
        let id = stage.allocator.key_to_slab[&0];
        assert_eq!(stage.slabs_to_reallocate[&id].old_slot_capacity, 4);
        stage.commit(&device, &queue);
        let after = allocator.memory_usage();
        assert_eq!(after.created_buffer_bytes, 16 + 64);
        assert_eq!(after.detached_buffer_bytes, 16);
        assert_eq!(after.current_buffer_bytes, 64);
    }

    #[test]
    fn denied_replacement_can_use_a_cheaper_new_slab() {
        let (device, queue) = create_dummy_device();
        let settings = SlabAllocatorSettings {
            min_slab_size: 16,
            max_slab_size: 256,
            growth_factor: 1.5,
            ..test_settings()
        };
        for (budget, expected_offers) in [(16, &[96, 16][..]), (96, &[96][..])] {
            let mut allocator = SlabAllocator::<TestItem>::new();
            let mut stage = allocator.stage_allocation();
            stage
                .try_allocate_group(&[request(0, VERTEX, 64)], &settings, |cost| cost == 64)
                .unwrap();
            stage.commit(&device, &queue);

            let mut stage = allocator.stage_allocation();
            let mut offers = Vec::new();
            stage
                .try_allocate_group(&[request(1, VERTEX, 8)], &settings, |cost| {
                    offers.push(cost);
                    cost <= budget
                })
                .unwrap();
            assert_eq!(offers, expected_offers);
            let added_bytes = *offers.last().unwrap();
            stage.commit(&device, &queue);
            let shared = allocator.key_to_slab[&0] == allocator.key_to_slab[&1];
            assert_eq!(shared, budget == 96);
            assert_eq!(
                allocator.memory_usage().created_buffer_bytes,
                u128::from(64 + added_bytes)
            );
            assert_eq!(
                allocator.memory_usage().detached_buffer_bytes,
                if shared { 64 } else { 0 }
            );
        }
    }

    #[test]
    fn group_uses_another_compatible_backing_before_growing_first_candidate() {
        let (device, queue) = create_dummy_device();
        let mut settings = SlabAllocatorSettings {
            min_slab_size: 16,
            max_slab_size: 128,
            growth_factor: 2.,
            ..test_settings()
        };
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut stage = allocator.stage_allocation();
        stage.allocate(&0, 16, VERTEX, &settings);
        settings.max_slab_size = 16;
        stage.allocate(&1, 8, VERTEX, &settings);
        stage.commit(&device, &queue);
        assert_ne!(allocator.key_to_slab[&0], allocator.key_to_slab[&1]);
        settings.max_slab_size = 128;
        let mut stage = allocator.stage_allocation();
        stage
            .try_allocate_group(&[request(2, VERTEX, 8)], &settings, |_| {
                panic!("backed fit in second slab")
            })
            .unwrap();
        assert_eq!(
            stage.allocator.key_to_slab[&2],
            stage.allocator.key_to_slab[&1]
        );
        stage.commit(&device, &queue);
        assert_eq!(allocator.memory_usage().created_buffer_bytes, 32);
    }

    #[test]
    fn dedicated_group_prices_aligned_buffers_and_keeps_payload_ranges() {
        let (device, queue) = create_dummy_device();
        let settings = SlabAllocatorSettings {
            large_threshold: 16,
            ..test_settings()
        };
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut stage = allocator.stage_allocation();
        let mut forced = request(0, INDEX, 6);
        forced.dedicated = true;
        let group = [forced, request(1, INDEX, 18)];
        stage
            .try_allocate_group(&group, &settings, |bytes| bytes == 8 + 20)
            .unwrap();
        stage.commit(&device, &queue);
        allocator.copy_element_data(&0, 10, |_| panic!("length mismatch"), &device, &queue);
        assert_eq!(allocator.memory_usage().dedicated_buffer_bytes, 0);
        for request in &group {
            allocator.copy_element_data(
                &request.key,
                request.byte_len as usize,
                |_| {},
                &device,
                &queue,
            );
            let slice = allocator
                .slab_allocation_slice(&request.key, allocator.key_to_slab[&request.key])
                .unwrap();
            assert_eq!(slice.range.end, (request.byte_len / 2) as u32);
        }
        assert_eq!(allocator.memory_usage().dedicated_buffer_bytes, 28);
    }

    #[test]
    fn invalid_group_and_duplicate_keys_publish_no_partial_state() {
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut stage = allocator.stage_allocation();
        let settings = test_settings();
        for (last, error) in [
            (request(1, INDEX, 4), SlabGroupError::KeyInUse),
            (request(2, TestLayout(0, 1), 4), SlabGroupError::InvalidSize),
            (
                request(2, TestLayout(u64::MAX, 2), 16),
                SlabGroupError::InvalidSize,
            ),
            (request(2, VERTEX, u64::MAX), SlabGroupError::InvalidSize),
        ] {
            assert_eq!(
                stage.try_allocate_group(&[request(1, VERTEX, 4), last], &settings, |_| panic!(
                    "invalid group"
                )),
                Err(error)
            );
            assert!(stage.allocator.slabs.is_empty());
            assert!(stage.allocator.key_to_slab.is_empty());
        }
    }

    #[test]
    fn rejected_growth_preserves_offsets_and_scheduled_capacity() {
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut growth = HashMap::default();
        let mut settings = SlabAllocatorSettings {
            min_slab_size: 12,
            max_slab_size: 61,
            ..test_settings()
        };
        allocator.allocate(&0, 12, VERTEX, &mut growth, &settings);
        let first = allocator.key_to_slab[&0];
        growth.clear();

        // The existing offset allocator has room for twelve more slots. The
        // new byte limit allows only eight of them to be physically backed.
        settings.max_slab_size = 45;
        for key in 1..=4 {
            allocator.allocate(&key, 36, VERTEX, &mut growth, &settings);
            assert_ne!(allocator.key_to_slab[&key], first);
            let Slab::General(slab) = &allocator.slabs[&first] else {
                unreachable!()
            };
            assert_eq!(slab.current_slot_capacity, 3);
            assert_eq!(slab.allocator.storage_report().total_free_space, 12);
            assert!(!growth.contains_key(&first));
            let mut free = allocator.stage_deallocation();
            free.free(&key);
            free.commit();
            growth.clear();
        }

        allocator.allocate(&5, 32, VERTEX, &mut growth, &settings);
        assert_eq!(allocator.key_to_slab[&5], first);
        let Slab::General(slab) = &allocator.slabs[&first] else {
            unreachable!()
        };
        assert_eq!(slab.pending_allocations[&5].allocation.offset, 3);
        assert_eq!(slab.current_slot_capacity, 11);
        assert_eq!(growth[&first].old_slot_capacity, 3);
    }

    #[test]
    fn offset_bin_rounding_does_not_enlarge_the_backing_buffer() {
        let settings = SlabAllocatorSettings {
            min_slab_size: 4,
            max_slab_size: 133,
            ..test_settings()
        };
        let mut allocator = SlabAllocator::<TestItem>::new();
        let mut growth = HashMap::default();
        allocator.allocate(&0, 132, VERTEX, &mut growth, &settings);
        let first = allocator.key_to_slab[&0];
        let Slab::General(slab) = &allocator.slabs[&first] else {
            unreachable!()
        };
        assert_eq!(slab.current_slot_capacity, 33);
        assert_eq!(slab.pending_allocations[&0].slot_count, 33);
        allocator.allocate(&1, 4, VERTEX, &mut growth, &settings);
        assert_ne!(allocator.key_to_slab[&1], first);
    }

    /// Allocates `byte_len` bytes under each of `keys` and marks the results
    /// resident, as a frame of [`MeshAllocator`](crate::mesh::MeshAllocator)
    /// would.
    fn allocate_round(
        allocator: &mut SlabAllocator<TestItem>,
        keys: impl Iterator<Item = u32> + Clone,
        byte_len: u64,
        device: &RenderDevice,
        queue: &RenderQueue,
    ) {
        let mut stage = allocator.stage_allocation();
        for key in keys.clone() {
            stage.allocate(&key, byte_len, VERTEX, &test_settings());
        }
        stage.commit(device, queue);

        for key in keys {
            allocator.copy_element_data(&key, byte_len as usize, |_| {}, device, queue);
        }
    }

    #[test]
    fn memory_usage_tracks_shared_ranges_growth_and_dedicated_buffers() {
        let (device, queue) = create_dummy_device();
        let mut allocator = SlabAllocator::<TestItem>::new();
        allocate_round(&mut allocator, 0..2, 384, &device, &queue);
        let initial = allocator.memory_usage();
        assert_eq!(initial.current_buffer_bytes, 1024);
        assert_eq!(initial.resident_general_slot_bytes, 768);
        assert_eq!(initial.created_buffer_bytes, 1024);

        let mut free = allocator.stage_deallocation();
        free.free(&0);
        free.commit();
        let hole = allocator.memory_usage();
        assert_eq!(hole.resident_general_slot_bytes, 384);
        assert_eq!(hole.detached_buffer_bytes, 0);
        allocate_round(&mut allocator, 2..3, 384, &device, &queue);
        assert_eq!(allocator.memory_usage(), initial);

        let mut stage = allocator.stage_allocation();
        stage.allocate(&3, 512, VERTEX, &test_settings());
        stage.allocate_large(&4, VERTEX);
        stage.commit(&device, &queue);
        let grown = allocator.memory_usage();
        assert_eq!(grown.buffer_count, 1);
        assert_eq!(grown.current_buffer_bytes, 1536);
        assert_eq!(grown.created_buffer_bytes, 2560);
        assert_eq!(grown.detached_buffer_bytes, 1024);
        assert_eq!(grown.pending_general_slot_bytes, 512);
        assert_eq!(grown.resident_general_slot_bytes, 768);
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        assert_eq!(allocator.memory_usage().resize_source_bytes_in_flight, 0);

        allocator.copy_element_data(&4, 128, |_| {}, &device, &queue);
        let with_dedicated = allocator.memory_usage();
        assert_eq!(with_dedicated.buffer_count, 2);
        assert_eq!(with_dedicated.current_buffer_bytes, 1664);
        assert_eq!(with_dedicated.dedicated_buffer_bytes, 128);
        let mut free = allocator.stage_deallocation();
        for key in 1..=4 {
            free.free(&key);
        }
        free.commit();
        assert_eq!(
            allocator.memory_usage(),
            SlabMemoryUsage {
                created_buffer_bytes: 2688,
                detached_buffer_bytes: 2688,
                ..Default::default()
            }
        );
    }

    #[test]
    fn resize_source_bytes_follow_individual_copy_completions() {
        let allocator = SlabAllocator::<TestItem>::new();
        let first = allocator.memory.resize_copy(1024);
        let second = allocator.memory.resize_copy(1536);
        assert_eq!(allocator.memory_usage().resize_source_bytes_in_flight, 2560);
        first();
        assert_eq!(allocator.memory_usage().resize_source_bytes_in_flight, 1536);
        second();
        assert_eq!(allocator.memory_usage().resize_source_bytes_in_flight, 0);
    }

    /// Reallocating a key that's still live must free its previous allocation
    /// rather than orphaning it.
    #[test]
    fn reallocating_a_live_key_frees_the_old_allocation() {
        let (device, queue) = create_dummy_device();
        let mut allocator = SlabAllocator::<TestItem>::new();

        allocate_round(&mut allocator, 0..8, 256, &device, &queue);

        let baseline_size = allocator.slabs_size();
        let baseline_slabs = allocator.slab_count();
        assert!(baseline_size > 0, "nothing was allocated");

        // Reallocate the same keys, without ever freeing them, many times over.
        for _ in 0..32 {
            allocate_round(&mut allocator, 0..8, 256, &device, &queue);
        }

        assert_eq!(
            allocator.slabs_size(),
            baseline_size,
            "reallocating live keys grew the slabs, so old allocations leaked"
        );
        assert_eq!(allocator.slab_count(), baseline_slabs);
        assert_eq!(allocator.key_to_slab.len(), 8);

        // Every key must still be readable.
        for key in 0..8u32 {
            let slab_id = allocator.key_to_slab[&key];
            assert!(allocator.slab_allocation_slice(&key, slab_id).is_some());
        }
    }

    /// A slab emptied by a reallocation that lands back in that same slab must
    /// not be destroyed on commit.
    #[test]
    fn slab_refilled_during_allocation_is_not_freed() {
        let (device, queue) = create_dummy_device();
        let mut allocator = SlabAllocator::<TestItem>::new();

        allocate_round(&mut allocator, 0..1, 256, &device, &queue);
        let slab_id = allocator.key_to_slab[&0];

        // Freeing the sole occupant marks the slab empty mid-stage; the
        // reallocation then drops straight back into it.
        allocate_round(&mut allocator, 0..1, 256, &device, &queue);

        assert_eq!(allocator.slab_count(), 1, "the live slab was destroyed");
        assert_eq!(allocator.key_to_slab[&0], slab_id);
        assert!(allocator.slab_allocation_slice(&0, slab_id).is_some());
    }

    /// Allocates a dedicated slab for each of `keys` through
    /// [`AllocationStage::allocate_large`].
    fn allocate_large_round(
        allocator: &mut SlabAllocator<TestItem>,
        keys: impl Iterator<Item = u32>,
        device: &RenderDevice,
        queue: &RenderQueue,
    ) {
        let mut stage = allocator.stage_allocation();
        for key in keys {
            stage.allocate_large(&key, VERTEX);
        }
        stage.commit(device, queue);
    }

    /// [`AllocationStage::allocate_large`] must free a live allocation under the
    /// same key, just as [`AllocationStage::allocate`] does. Each one takes a
    /// brand new slab, so a missed free leaks a whole slab per round.
    #[test]
    fn reallocating_a_live_key_with_allocate_large_frees_the_old_allocation() {
        let (device, queue) = create_dummy_device();
        let mut allocator = SlabAllocator::<TestItem>::new();

        allocate_large_round(&mut allocator, 0..4, &device, &queue);
        assert_eq!(allocator.slab_count(), 4);

        for _ in 0..32 {
            allocate_large_round(&mut allocator, 0..4, &device, &queue);
        }

        assert_eq!(
            allocator.slab_count(),
            4,
            "reallocating live keys left the previous dedicated slabs behind"
        );
        assert_eq!(allocator.key_to_slab.len(), 4);
    }

    /// A slab genuinely emptied during an allocation stage must be reclaimed, or
    /// the fix for reallocation would just trade one leak for another.
    #[test]
    fn slab_emptied_during_allocation_is_freed() {
        let (device, queue) = create_dummy_device();
        let mut allocator = SlabAllocator::<TestItem>::new();

        allocate_round(&mut allocator, 0..1, 256, &device, &queue);
        assert_eq!(allocator.slab_count(), 1);

        // Reallocate the sole occupant at a size that forces it into a slab of
        // its own, leaving the general slab empty.
        allocate_round(&mut allocator, 0..1, 8192, &device, &queue);

        assert_eq!(
            allocator.slab_count(),
            1,
            "the emptied general slab was not reclaimed"
        );
        let slab_id = allocator.key_to_slab[&0];
        assert!(matches!(
            allocator.slabs.get(&slab_id),
            Some(Slab::LargeObject(_))
        ));
    }
}
