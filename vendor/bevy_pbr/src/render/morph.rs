use core::{iter, mem, ops::Range};

use bevy_asset::AssetId;
use bevy_camera::visibility::ViewVisibility;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::prelude::*;
use bevy_mesh::morph::{MAX_MORPH_WEIGHTS, MeshMorphWeights, MorphWeights};
use bevy_mesh::{Mesh, Mesh3d};
use bevy_platform::collections::hash_map::Entry;
use bevy_render::mesh::RenderMesh;
use bevy_render::mesh::allocator::MeshAllocator;
use bevy_render::render_asset::RenderAssets;
use bevy_render::render_resource::ShaderType;
use bevy_render::sync_world::{MainEntity, MainEntityHashMap, MainEntityHashSet};
use bevy_render::{
    Extract,
    batching::NoAutomaticBatching,
    render_resource::{BufferUsages, RawBufferVec},
    renderer::{RenderDevice, RenderQueue},
};
use bytemuck::{NoUninit, Pod, Zeroable};

use crate::skin;

#[derive(Component)]
pub struct MorphIndex {
    pub index: u32,
}

/// The index of the [`GpuMorphDescriptor`] in the `morph_descriptors` buffer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Deref, DerefMut)]
pub struct MorphDescriptorIndex(pub u32);

/// Maps each mesh affected by morph targets to the applicable offset within the
/// [`MorphUniforms`] buffer.
///
/// We store both the current frame's mapping and the previous frame's mapping
/// for the purposes of motion vector calculation.
#[derive(Resource)]
pub enum MorphIndices {
    /// The variant used when storage buffers aren't supported on the current
    /// platform.
    Uniform {
        /// Maps each entity with a morphed mesh to the appropriate offset within
        /// [`MorphUniforms::current_buffer`].
        current: MainEntityHashMap<MorphIndex>,

        /// Maps each entity with a morphed mesh to the appropriate offset within
        /// [`MorphUniforms::prev_buffer`].
        prev: MainEntityHashMap<MorphIndex>,
    },

    /// The variant used when storage buffers are supported on the current
    /// platform.
    Storage {
        /// Maps each entity with a morphed mesh to the [`MorphWeightsInfo`].
        morph_weights_info: MainEntityHashMap<MorphWeightsInfo>,
        /// Maps each entity with a morphed mesh to the [`GpuMorphDescriptor`]
        /// in the `morph_descriptors` buffer.
        gpu_descriptor_indices: MainEntityHashMap<MorphDescriptorIndex>,
        /// Indices in the `morph_descriptors` buffer available for use.
        gpu_descriptor_free_list: Vec<MorphDescriptorIndex>,
        /// Entities whose [`GpuMorphDescriptor`] can't be built yet because the
        /// render mesh or its morph-target allocation hasn't arrived.
        ///
        /// Rebuilt every frame in [`prepare_morph_descriptors`].
        pending_descriptors: MainEntityHashSet,
    },
}

/// Information that the CPU needs about each morh target for the purposes of
/// weight calculation.
#[derive(Clone, Copy)]
pub struct MorphWeightsInfo {
    /// The offset to the first weight for this mesh instance in the
    /// `morph_weights` buffer.
    current_weight_offset: u32,
    /// The offset to the first weight for this mesh instance in the
    /// `prev_morph_weights` buffer, if applicable
    pub(crate) prev_weight_offset: Option<u32>,
    /// The total number of morph targets that this mesh instance has.
    weight_count: u32,
    /// The mesh asset that supplies this instance's morph targets.
    ///
    /// The mesh is captured during extraction because
    /// [`prepare_morph_descriptors`] runs before `RenderMeshInstances` is
    /// populated when the GPU instance builder is in use.
    mesh_id: AssetId<Mesh>,
}

impl FromWorld for MorphIndices {
    fn from_world(world: &mut World) -> MorphIndices {
        let render_device = world.resource::<RenderDevice>();

        if skin::skins_use_uniform_buffers(&render_device.limits()) {
            MorphIndices::Uniform {
                current: MainEntityHashMap::default(),
                prev: MainEntityHashMap::default(),
            }
        } else {
            MorphIndices::Storage {
                morph_weights_info: MainEntityHashMap::default(),
                gpu_descriptor_indices: MainEntityHashMap::default(),
                gpu_descriptor_free_list: vec![],
                pending_descriptors: MainEntityHashSet::default(),
            }
        }
    }
}

/// The GPU buffers containing morph weights for all meshes with morph targets.
///
/// This is double-buffered: we store the weights of the previous frame in
/// addition to those of the current frame. This is for motion vector
/// calculation. Every frame, we swap buffers and reuse the morph target weight
/// buffer from two frames ago for the current frame.
#[derive(Resource)]
pub struct MorphUniforms {
    /// The morph weights for the current frame.
    pub current_buffer: RawBufferVec<f32>,
    /// The morph weights for the previous frame.
    pub prev_buffer: RawBufferVec<f32>,
    /// Information that the GPU needs about each morph target.
    ///
    /// This is only present if morph targets use storage buffers. If the
    /// platform doesn't support storage buffers, we're using morph target
    /// images instead, and the shader can determine the relevant info from the
    /// texture dimensions.
    pub descriptors_buffer: Option<RawBufferVec<GpuMorphDescriptor>>,
}

impl FromWorld for MorphUniforms {
    fn from_world(world: &mut World) -> MorphUniforms {
        let render_device = world.resource::<RenderDevice>();

        let skins_use_uniform_buffers = skin::skins_use_uniform_buffers(&render_device.limits());

        let buffer_usages = BufferUsages::COPY_DST
            | (if skins_use_uniform_buffers {
                BufferUsages::UNIFORM
            } else {
                BufferUsages::STORAGE
            });

        MorphUniforms {
            current_buffer: RawBufferVec::new(buffer_usages),
            prev_buffer: RawBufferVec::new(buffer_usages),
            descriptors_buffer: if skins_use_uniform_buffers {
                None
            } else {
                Some(RawBufferVec::new(
                    BufferUsages::COPY_DST | BufferUsages::STORAGE,
                ))
            },
        }
    }
}

impl MorphUniforms {
    /// Swaps the current buffer and previous buffer, and clears out the new
    /// current buffer in preparation for a new frame.
    fn prepare_for_new_frame(&mut self) {
        mem::swap(&mut self.current_buffer, &mut self.prev_buffer);
        self.current_buffer.clear();
    }
}

impl MorphIndices {
    /// Returns the extracted current storage range and previous offset owned
    /// by this entity before descriptor publication.
    pub fn morph_weight_ranges(
        &self,
        main_entity: MainEntity,
    ) -> Option<(Range<u32>, Option<u32>)> {
        let Self::Storage {
            morph_weights_info, ..
        } = self
        else {
            return None;
        };
        let info = morph_weights_info.get(&main_entity)?;
        let start = info.current_weight_offset;
        Some((start..start + info.weight_count, info.prev_weight_offset))
    }

    /// Returns the publication gate status for the storage path.
    pub fn morph_publication_pending(&self, main_entity: MainEntity) -> Option<bool> {
        matches!(self, Self::Storage { .. }).then(|| self.morph_descriptor_pending(main_entity))
    }

    /// Returns the index of the morph descriptor in the morph descriptor table
    /// for the given entity.
    ///
    /// As morph descriptors are only present if the platform supports storage
    /// buffers, this method returns `None` if the platform doesn't support
    /// them.
    pub fn morph_descriptor_index(&self, main_entity: MainEntity) -> Option<MorphDescriptorIndex> {
        match *self {
            MorphIndices::Uniform { .. } => None,
            MorphIndices::Storage {
                ref gpu_descriptor_indices,
                ..
            } => gpu_descriptor_indices.get(&main_entity).copied(),
        }
    }

    /// Returns true if the [`GpuMorphDescriptor`] of the given mesh instance
    /// can't be built yet because its render mesh or morph-target allocation
    /// is still pending.
    ///
    /// A [`MeshInputUniform`] that carries `u32::MAX` instead of a descriptor
    /// index isn't rewritten when the descriptor later arrives, so the GPU
    /// instance builder must not publish the instance until this is false.
    /// Entities whose mesh legitimately has no morph targets are never
    /// pending.
    pub fn morph_descriptor_pending(&self, main_entity: MainEntity) -> bool {
        match *self {
            MorphIndices::Uniform { .. } => false,
            MorphIndices::Storage {
                ref pending_descriptors,
                ..
            } => pending_descriptors.contains(&main_entity),
        }
    }
}

/// Information that the GPU needs about a single mesh instance that uses morph
/// targets.
#[derive(Clone, Copy, Default, ShaderType, Pod, Zeroable)]
#[repr(C)]
pub struct GpuMorphDescriptor {
    /// The index of the first morph target weight in the `morph_weights` array.
    pub current_weights_offset: u32,
    /// The index of the first morph target weight in the `prev_morph_weights`
    /// array.
    pub prev_weights_offset: u32,
    /// The index of the first morph target for this mesh in the
    /// `MorphAttributes` array.
    pub targets_offset: u32,
    /// The number of vertices in the mesh.
    pub vertex_count: u32,
    /// The number of morph targets this mesh has.
    pub weight_count: u32,
}

/// A system that writes the buffers inside [`MorphUniforms`] to the GPU.
pub fn write_morph_buffers(
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    mut uniform: ResMut<MorphUniforms>,
) {
    if uniform.current_buffer.is_empty() {
        return;
    }
    let len = uniform.current_buffer.len();
    uniform.current_buffer.reserve(len, &render_device);
    uniform
        .current_buffer
        .write_buffer(&render_device, &render_queue);

    // We don't need to write `uniform.prev_buffer` because we already wrote it
    // last frame, and the data should still be on the GPU.

    if let Some(ref mut descriptors_buffer) = uniform.descriptors_buffer {
        if descriptors_buffer.is_empty() {
            descriptors_buffer.push(GpuMorphDescriptor::default());
        }
        descriptors_buffer.write_buffer(&render_device, &render_queue);
    }
}

const fn can_align(step: usize, target: usize) -> bool {
    step.is_multiple_of(target) || target.is_multiple_of(step)
}

const WGPU_MIN_ALIGN: usize = 256;

/// Align a [`RawBufferVec`] to `N` bytes by padding the end with `T::default()` values.
fn add_to_alignment<T: NoUninit + Default>(buffer: &mut RawBufferVec<T>) {
    let n = WGPU_MIN_ALIGN;
    let t_size = size_of::<T>();
    if !can_align(n, t_size) {
        // This panic is stripped at compile time, due to n, t_size and can_align being const
        panic!(
            "RawBufferVec should contain only types with a size multiple or divisible by {n}, \
            {} has a size of {t_size}, which is neither multiple or divisible by {n}",
            core::any::type_name::<T>()
        );
    }

    let buffer_size = buffer.len();
    let byte_size = t_size * buffer_size;
    let bytes_over_n = byte_size % n;
    if bytes_over_n == 0 {
        return;
    }
    let bytes_to_add = n - bytes_over_n;
    let ts_to_add = bytes_to_add / t_size;
    buffer.extend(iter::repeat_with(T::default).take(ts_to_add));
}

// Notes on implementation: see comment on top of the extract_skins system in skin module.
// This works similarly, but for `f32` instead of `Mat4`
pub fn extract_morphs(
    morph_indices: ResMut<MorphIndices>,
    uniform: ResMut<MorphUniforms>,
    query: Extract<Query<(Entity, &ViewVisibility, &MeshMorphWeights, Option<&Mesh3d>)>>,
    weights_query: Extract<Query<&MorphWeights>>,
    render_device: Res<RenderDevice>,
) {
    // Borrow check workaround.
    let (morph_indices, uniform) = (morph_indices.into_inner(), uniform.into_inner());

    let morphs_use_uniform_buffers = skin::skins_use_uniform_buffers(&render_device.limits());

    // Swap buffers. We need to keep the previous frame's buffer around for the
    // purposes of motion vector computation.
    let maybe_old_morph_target_info = match *morph_indices {
        MorphIndices::Uniform {
            ref mut current,
            ref mut prev,
        } => {
            mem::swap(current, prev);
            current.clear();
            None
        }
        MorphIndices::Storage {
            morph_weights_info: ref mut morph_target_info,
            ..
        } => Some(mem::take(morph_target_info)),
    };

    uniform.prepare_for_new_frame();

    // Loop over each entity with morph targets.
    for (entity, view_visibility, mesh_weights, mesh) in &query {
        if !view_visibility.get() {
            continue;
        }
        let Ok(weights) = (match mesh_weights {
            MeshMorphWeights::Reference(entity) => {
                weights_query.get(*entity).map(MorphWeights::weights)
            }
            MeshMorphWeights::Value { weights } => Ok(weights.as_slice()),
        }) else {
            continue;
        };

        // Write the weights to the buffer. If we're using uniform buffers, then
        // we have to pad out the buffer to its fixed length.
        let start = uniform.current_buffer.len();
        if morphs_use_uniform_buffers {
            let legal_weights = weights
                .iter()
                .chain(iter::repeat(&0.0))
                .take(MAX_MORPH_WEIGHTS)
                .copied();
            uniform.current_buffer.extend(legal_weights);
            add_to_alignment::<f32>(&mut uniform.current_buffer);
        } else {
            uniform.current_buffer.extend(weights.iter().copied());
        }

        // Find the index of the weights for the previous frame in the buffer.
        let maybe_prev_weights_offset =
            maybe_old_morph_target_info
                .as_ref()
                .and_then(|old_morph_target_info| {
                    old_morph_target_info
                        .get(&MainEntity::from(entity))
                        .map(|morph_target_info| morph_target_info.current_weight_offset)
                });

        // Store the location of the weights for future use.
        match *morph_indices {
            MorphIndices::Uniform {
                ref mut current, ..
            } => {
                let index = (start * size_of::<f32>()) as u32;
                current.insert(entity.into(), MorphIndex { index });
            }
            MorphIndices::Storage {
                morph_weights_info: ref mut morph_target_info,
                ..
            } => {
                let Some(mesh) = mesh else {
                    continue;
                };
                morph_target_info.insert(
                    entity.into(),
                    MorphWeightsInfo {
                        current_weight_offset: start as u32,
                        prev_weight_offset: maybe_prev_weights_offset,
                        weight_count: weights.len() as u32,
                        mesh_id: mesh.id(),
                    },
                );
            }
        }
    }
}

/// Whether a storage-path [`GpuMorphDescriptor`] can be built this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MorphDescriptorReadiness {
    /// The render mesh and its morph-target allocation are both available.
    Ready,
    /// The render mesh hasn't arrived yet, or the allocation can't be looked up.
    Pending,
    /// The mesh arrived and legitimately has no morph targets, so it needs no
    /// descriptor and stays eligible for ordinary rendering.
    NotMorphed,
}

/// Classifies one extracted morph entity from its two render-side inputs.
///
/// Kept separate from the `RenderAssets`/`MeshAllocator` lookups so the
/// pending policy itself can be checked without a GPU.
fn descriptor_readiness(
    mesh_has_morph_targets: Option<bool>,
    morph_targets_allocated: bool,
) -> MorphDescriptorReadiness {
    match mesh_has_morph_targets {
        None => MorphDescriptorReadiness::Pending,
        Some(false) => MorphDescriptorReadiness::NotMorphed,
        Some(true) if !morph_targets_allocated => MorphDescriptorReadiness::Pending,
        Some(true) => MorphDescriptorReadiness::Ready,
    }
}

/// What happened to one morph entity during a single frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MorphDescriptorStep {
    /// The descriptor was written; the instance may be published.
    Placed(MorphDescriptorIndex),
    /// The instance must not be published until its inputs arrive.
    Pending,
    /// The mesh has no morph targets, so there is nothing to place.
    Skipped,
}

/// Places this frame's descriptor for one morph entity, if its inputs are
/// ready, and reports how the GPU instance builder should treat the entity.
///
/// Descriptor slots are stable per entity while the entity stays extracted:
/// an entity that already owns a slot keeps it, and a slot is only handed out
/// when the entity is new. Slots of entities that disappear are recycled by
/// the caller through the free list.
#[expect(
    clippy::too_many_arguments,
    reason = "one entity's frame inputs, kept explicit so the policy is testable"
)]
fn update_morph_descriptor(
    entity: MainEntity,
    info: &MorphWeightsInfo,
    mesh_has_morph_targets: Option<bool>,
    morph_targets_range: Option<Range<u32>>,
    mesh_vertex_count: u32,
    indices: &mut MainEntityHashMap<MorphDescriptorIndex>,
    free_list: &mut Vec<MorphDescriptorIndex>,
    descriptors: &mut RawBufferVec<GpuMorphDescriptor>,
) -> MorphDescriptorStep {
    match descriptor_readiness(mesh_has_morph_targets, morph_targets_range.is_some()) {
        MorphDescriptorReadiness::Ready => {}
        MorphDescriptorReadiness::Pending => return MorphDescriptorStep::Pending,
        MorphDescriptorReadiness::NotMorphed => return MorphDescriptorStep::Skipped,
    }
    let Some(morph_targets_range) = morph_targets_range else {
        return MorphDescriptorStep::Skipped;
    };

    let descriptor = GpuMorphDescriptor {
        current_weights_offset: info.current_weight_offset,
        prev_weights_offset: info.prev_weight_offset.unwrap_or(!0),
        targets_offset: morph_targets_range.start,
        vertex_count: mesh_vertex_count,
        weight_count: info.weight_count,
    };

    // The `MeshInputUniform` stores this index, and `MeshInputUniform`s aren't
    // rewritten unless the mesh instance changes, so an entity that already
    // owns a slot must keep it.
    let descriptor_index = match indices.entry(entity) {
        Entry::Occupied(occupied_entry) => {
            let descriptor_index = *occupied_entry.get();
            descriptors.set(descriptor_index.0, descriptor);
            descriptor_index
        }
        Entry::Vacant(vacant_entry) => {
            let descriptor_index = match free_list.pop() {
                Some(free_descriptor_index) => {
                    descriptors.set(free_descriptor_index.0, descriptor);
                    free_descriptor_index
                }
                None => MorphDescriptorIndex(descriptors.push(descriptor) as u32),
            };
            vacant_entry.insert(descriptor_index);
            descriptor_index
        }
    };

    MorphDescriptorStep::Placed(descriptor_index)
}

/// Retires descriptor slots of entities that are no longer extracted, returning
/// their slots to the free list.
///
/// Entities that are still extracted keep their slot even while their
/// descriptor is pending, so a pending instance never loses the identity that
/// its `MeshInputUniform` would have carried.
fn expire_absent_descriptors(
    indices: &mut MainEntityHashMap<MorphDescriptorIndex>,
    free_list: &mut Vec<MorphDescriptorIndex>,
    live: &MainEntityHashMap<MorphWeightsInfo>,
) {
    indices.retain(|main_entity, descriptor_index| {
        let is_live = live.contains_key(main_entity);
        if !is_live {
            free_list.push(*descriptor_index);
        }
        is_live
    });
}

/// A system that writes [`GpuMorphDescriptor`] values to the [`MorphUniforms`]
/// for each mesh instance with morph targets.
///
/// Morph descriptors are only used when the platform supports storage buffers.
/// If it doesn't, this system does nothing.
///
/// A mesh instance is published to the GPU instance builder only once its
/// descriptor exists: the builder stores the descriptor index in a
/// `MeshInputUniform` that isn't rewritten when the descriptor later arrives.
/// Instances still waiting on their mesh or on the mesh's morph-target
/// allocation are recorded in [`MorphIndices::morph_descriptor_pending`],
/// which makes the builder return its ordinary not-ready result so the
/// existing `MeshesToReextractNextFrame` retry path picks them up again
/// without any main-world change.
pub fn prepare_morph_descriptors(
    mut morph_indices: ResMut<MorphIndices>,
    mut morph_uniforms: ResMut<MorphUniforms>,
    meshes: Res<RenderAssets<RenderMesh>>,
    mesh_allocator: Res<MeshAllocator>,
) {
    // Don't do anything unless the platform supports storage buffers.
    let (
        &mut MorphIndices::Storage {
            morph_weights_info: ref morph_target_info,
            ref mut gpu_descriptor_indices,
            ref mut gpu_descriptor_free_list,
            ref mut pending_descriptors,
        },
        &mut Some(ref mut descriptors_buffer),
    ) = (&mut *morph_indices, &mut morph_uniforms.descriptors_buffer)
    else {
        return;
    };

    // Pending state describes only this frame's inputs.
    pending_descriptors.clear();

    for (&morph_target_main_entity, morph_target_info) in morph_target_info {
        let mesh_id = morph_target_info.mesh_id;
        let mesh = meshes.get(mesh_id);
        let morph_targets_slice = mesh_allocator.mesh_morph_target_slice(&mesh_id);
        let step = update_morph_descriptor(
            morph_target_main_entity,
            morph_target_info,
            mesh.map(RenderMesh::has_morph_targets),
            morph_targets_slice.map(|slice| slice.range.clone()),
            mesh.map_or(0, |mesh| mesh.vertex_count),
            gpu_descriptor_indices,
            gpu_descriptor_free_list,
            descriptors_buffer,
        );
        if step == MorphDescriptorStep::Pending {
            pending_descriptors.insert(morph_target_main_entity);
        }
    }

    expire_absent_descriptors(
        gpu_descriptor_indices,
        gpu_descriptor_free_list,
        morph_target_info,
    );
}

// NOTE: Because morph targets require per-morph target texture bindings, they cannot
// currently be batched on platforms without storage buffers.
pub fn no_automatic_morph_batching(
    mut commands: Commands,
    query: Query<Entity, (With<MeshMorphWeights>, Without<NoAutomaticBatching>)>,
    render_device: Res<RenderDevice>,
) {
    // We *can* batch mesh instances with morph targets if the platform supports
    // storage buffers.
    if !skin::skins_use_uniform_buffers(&render_device.limits()) {
        return;
    }

    for entity in &query {
        commands.entity(entity).try_insert(NoAutomaticBatching);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_ecs::world::World;

    fn weights_info() -> MorphWeightsInfo {
        MorphWeightsInfo {
            current_weight_offset: 4,
            prev_weight_offset: Some(8),
            weight_count: 1,
            mesh_id: AssetId::<Mesh>::default(),
        }
    }

    fn main_entity(world: &mut World) -> MainEntity {
        MainEntity::from(world.spawn_empty().id())
    }

    fn descriptor_buffer() -> RawBufferVec<GpuMorphDescriptor> {
        RawBufferVec::new(BufferUsages::STORAGE)
    }

    #[test]
    fn readiness_waits_for_the_mesh_and_its_allocation_but_not_for_unmorphed_meshes() {
        use MorphDescriptorReadiness::{NotMorphed, Pending, Ready};

        // The render mesh hasn't arrived yet.
        assert_eq!(descriptor_readiness(None, false), Pending);
        assert_eq!(descriptor_readiness(None, true), Pending);
        // RenderMesh is ready but the morph-target allocation isn't.
        assert_eq!(descriptor_readiness(Some(true), false), Pending);
        assert_eq!(descriptor_readiness(Some(true), true), Ready);
        // An ordinary mesh without morph targets stays eligible at any point.
        assert_eq!(descriptor_readiness(Some(false), false), NotMorphed);
        assert_eq!(descriptor_readiness(Some(false), true), NotMorphed);
    }

    #[test]
    fn a_pending_allocation_holds_the_instance_and_recovers_without_a_slot_change() {
        let mut world = World::new();
        let subject = main_entity(&mut world);
        let info = weights_info();
        let mut indices = MainEntityHashMap::default();
        let mut free_list = Vec::new();
        let mut descriptors = descriptor_buffer();

        // The mesh is ready but its morph-target allocation is absent. Nothing
        // may be published, and no descriptor slot may be handed out yet.
        assert_eq!(
            update_morph_descriptor(
                subject,
                &info,
                Some(true),
                None,
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            ),
            MorphDescriptorStep::Pending
        );
        assert!(indices.is_empty());
        assert_eq!(descriptors.len(), 0);

        // Releasing the allocation creates the descriptor.
        let placed = update_morph_descriptor(
            subject,
            &info,
            Some(true),
            Some(16..20),
            4,
            &mut indices,
            &mut free_list,
            &mut descriptors,
        );
        let MorphDescriptorStep::Placed(slot) = placed else {
            panic!("a released allocation must place a descriptor")
        };
        assert_eq!(slot, MorphDescriptorIndex(0));
        let descriptor = *descriptors.get(slot.0).unwrap();
        assert_eq!(descriptor.current_weights_offset, 4);
        assert_eq!(descriptor.prev_weights_offset, 8);
        assert_eq!(descriptor.targets_offset, 16);
        assert_eq!(descriptor.vertex_count, 4);
        assert_eq!(descriptor.weight_count, 1);
        assert_eq!(indices.get(&subject).copied(), Some(slot));

        // A later input loss and release must not move the published slot.
        assert_eq!(
            update_morph_descriptor(
                subject,
                &info,
                Some(true),
                None,
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            ),
            MorphDescriptorStep::Pending
        );
        assert_eq!(
            update_morph_descriptor(
                subject,
                &info,
                Some(true),
                Some(24..28),
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            ),
            MorphDescriptorStep::Placed(slot)
        );
        assert_eq!(descriptors.get(slot.0).unwrap().targets_offset, 24);
        assert_eq!(descriptors.len(), 1);

        // An ordinary mesh without morph targets consumes no slot and is not
        // reported pending.
        let unmorphed = main_entity(&mut world);
        assert_eq!(
            update_morph_descriptor(
                unmorphed,
                &info,
                Some(false),
                None,
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            ),
            MorphDescriptorStep::Skipped
        );
        assert_eq!(indices.len(), 1);
    }

    #[test]
    fn vanished_entities_recycle_their_descriptor_slots() {
        let mut world = World::new();
        let first = main_entity(&mut world);
        let second = main_entity(&mut world);
        let info = weights_info();
        let mut indices = MainEntityHashMap::default();
        let mut free_list = Vec::new();
        let mut descriptors = descriptor_buffer();

        for slot in 0..2 {
            let placed = update_morph_descriptor(
                if slot == 0 { first } else { second },
                &info,
                Some(true),
                Some(slot as u32..slot as u32 + 4),
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            );
            assert_eq!(
                placed,
                MorphDescriptorStep::Placed(MorphDescriptorIndex(slot))
            );
        }

        // `second` leaves the extracted set; only extracted entities are live.
        let mut live = MainEntityHashMap::default();
        live.insert(first, info);
        expire_absent_descriptors(&mut indices, &mut free_list, &live);
        assert_eq!(indices.len(), 1);
        assert_eq!(free_list, vec![MorphDescriptorIndex(1)]);

        // The next new instance reuses the freed slot instead of growing the
        // buffer, so descriptor indices stay bounded by live entities.
        let third = main_entity(&mut world);
        assert_eq!(
            update_morph_descriptor(
                third,
                &info,
                Some(true),
                Some(32..36),
                4,
                &mut indices,
                &mut free_list,
                &mut descriptors,
            ),
            MorphDescriptorStep::Placed(MorphDescriptorIndex(1))
        );
        assert_eq!(descriptors.len(), 2);
        assert!(free_list.is_empty());
        assert_eq!(descriptors.get(1).unwrap().targets_offset, 32);
    }
}
