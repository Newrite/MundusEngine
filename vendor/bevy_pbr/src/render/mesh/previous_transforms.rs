use super::{
    InstanceInputUniformBuffer, MeshInputUniform, PreviousInstanceInputUniformBuffer,
    PreviousMeshInputUniform,
};
use bevy_ecs::resource::Resource;

/// Controls the GPU mesh input history optimization in the render world.
#[derive(Resource, Debug, Default)]
pub struct MeshTransformHistory {
    /// Reuse the current model transform when all twelve float words match the previous model transform.
    pub skip_identical: bool,
    /// Record occupied-slot writes on each path for the current render frame.
    pub count_writes: bool,
    /// Latest completed mesh collection. Its frame must match before consuming the counters.
    pub sample: Option<MeshTransformHistorySample>,
}

/// Counts from the GPU mesh input collector, before the dummy-buffer check.
#[derive(Clone, Copy, Debug, Default)]
pub struct MeshTransformHistorySample {
    /// Bevy render frame on which collection completed.
    pub frame: u32,
    /// Wall duration of the mesh collector on this submission, including worker synchronization.
    pub collect_elapsed: core::time::Duration,
    /// Existing slots updated directly by parallel GPU-culling workers.
    pub parallel_occupied: u64,
    /// Previous-transform pushes omitted from those parallel updates.
    pub parallel_skipped: u64,
    /// Existing slots updated by the queued consumer.
    pub queued_occupied: u64,
    /// Previous-transform pushes omitted from those queued updates.
    pub queued_skipped: u64,
    /// Vacant entity insertions, including recycled slots.
    pub new_slots: u64,
}

impl MeshInputUniform {
    /// Update the current mesh slot in full. Returns whether its previous-matrix push was skipped.
    pub(super) fn replace_occupied(
        mut self,
        slot: u32,
        current: &InstanceInputUniformBuffer<Self>,
        previous: &PreviousInstanceInputUniformBuffer<PreviousMeshInputUniform>,
        skip_identical: bool,
    ) -> bool {
        let old = current.get_unchecked(slot).world_from_local;
        // With the sentinel, mesh_preprocess uses this same matrix for both previous and
        // current object space. Previous view, skin and morph state are independent.
        let skipped = skip_identical
            && bytemuck::bytes_of(&old) == bytemuck::bytes_of(&self.world_from_local);
        self.previous_input_index = if skipped {
            u32::MAX
        } else {
            previous.push(PreviousMeshInputUniform {
                world_from_local: old,
            })
        };
        current.set(slot, self);
        skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::mesh::{
        RenderMeshInstanceGpuPrepared, RenderMeshInstanceSharedFlat, remove_mesh_input_uniform,
    };
    use bevy_ecs::entity::Entity;
    use bevy_math::Vec4;
    use bevy_render::sync_world::{MainEntity, MainEntityHashMap};

    fn input(word: u32, tag: u32) -> MeshInputUniform {
        MeshInputUniform {
            world_from_local: [Vec4::splat(f32::from_bits(word)), Vec4::Y, Vec4::Z],
            previous_input_index: u32::MAX,
            tag,
            timestamp: tag,
            metadata_index: tag,
            current_skin_index: tag + 1,
            morph_descriptor_index: tag + 2,
            ..Default::default()
        }
    }

    #[test]
    fn previous_transform_elision_compares_exact_words_and_preserves_all_current_data() {
        let mut current = InstanceInputUniformBuffer::new();
        let mut previous = PreviousInstanceInputUniformBuffer::new();
        previous.reserve(8);
        const NAN: u32 = 0x7fc0_1234;
        let slot = current.add(input(0, 0));
        let mut pushes = 0;
        for (tag, (word, enabled, skipped)) in [
            (0, false, false),
            (0, true, true),
            (0x8000_0000, true, false),
            (NAN, true, false),
            (NAN, true, true),
            (NAN + 1, true, false),
            (1.0_f32.to_bits(), true, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut expected = input(word, tag as u32 + 3);
            assert_eq!(
                expected.replace_occupied(slot, &current, &previous, enabled),
                skipped
            );
            expected.previous_input_index = if skipped {
                u32::MAX
            } else {
                let index = pushes;
                pushes += 1;
                index
            };
            assert_eq!(
                bytemuck::bytes_of(&current.get_unchecked(slot)),
                bytemuck::bytes_of(&expected)
            );
        }
        assert_eq!(previous.push(PreviousMeshInputUniform::default()), pushes);
    }

    #[test]
    fn previous_transform_elision_preserves_same_entity_lod_replacement_and_vacant_slot_reuse() {
        let mut current = InstanceInputUniformBuffer::new();
        let mut previous = PreviousInstanceInputUniformBuffer::new();
        previous.reserve(3);
        let mut instances = MainEntityHashMap::default();
        let entity = |i| MainEntity::from(Entity::from_raw_u32(i).unwrap());
        let prepared = |tag| {
            let asset_id = bevy_asset::AssetId::<bevy_mesh::Mesh>::Uuid {
                uuid: bevy_asset::uuid::Uuid::from_u128(u128::from(tag)),
            }
            .into();
            let shared = RenderMeshInstanceSharedFlat {
                asset_id,
                tag,
                ..Default::default()
            };
            RenderMeshInstanceGpuPrepared {
                shared,
                mesh_input_uniform: input(0, tag),
                render_layers: None,
            }
        };
        let (slot, first) =
            prepared(1).update(entity(1), &mut instances, &mut current, &previous, true);
        assert_eq!(first, None);
        let replacement = prepared(2);
        let replacement_asset: bevy_asset::AssetId<bevy_mesh::Mesh> =
            replacement.shared.asset_id.into();
        assert_eq!(
            replacement.update(entity(1), &mut instances, &mut current, &previous, true),
            (slot, Some(true))
        );
        assert_eq!(
            instances.get(&entity(1)).unwrap().shared.mesh_asset_id(),
            replacement_asset
        );
        assert_eq!(current.get(slot).unwrap().metadata_index, 2);
        assert_eq!(
            remove_mesh_input_uniform(entity(1), &mut instances, &mut current),
            Some(slot)
        );
        assert!(current.get(slot).is_none());
        assert_eq!(
            prepared(3).update(entity(2), &mut instances, &mut current, &previous, true),
            (slot, None)
        );
        assert_eq!(current.get(slot).unwrap().previous_input_index, u32::MAX);
        assert_eq!(previous.push(PreviousMeshInputUniform::default()), 0);
    }
}
