use super::*;
use crate::{RenderMaterialInstances, StandardMaterial, WarmOpaqueShadowDraw};
use bevy_asset::UntypedAssetId;
use bevy_render::mesh::allocator::MeshBufferSlice;
use core::ops::Range;

/// All physical inputs for one mesh, resolved together before binding a buffer.
pub struct ShadowDrawGeometry<'a> {
    /// Selected render asset.
    pub id: AssetId<Mesh>,
    pub(super) mesh: &'a RenderMesh,
    pub(super) vertex: MeshBufferSlice<'a>,
    pub(super) index: Option<MeshBufferSlice<'a>>,
    pub(super) paired: Option<paired_cards::CardDraw<'a>>,
}

pub(crate) struct PreparedShadowGeometry<'a> {
    pub mesh: &'a RenderMesh,
    pub vertex: &'a MeshBufferSlice<'a>,
    pub index_buffer: BufferId,
    pub index_format: IndexFormat,
    pub indices: Range<u32>,
    pub paired_pipeline: Option<(CachedRenderPipelineId, RenderPipelineId)>,
}

impl<'a> ShadowDrawGeometry<'a> {
    /// Issue the selected rigid indexed draw. Resolve the complete range before
    /// the caller's binding callback so an unsupported draw can use its tuple.
    pub(crate) fn draw_ready_indexed(
        &self,
        pass: &mut TrackedRenderPass<'a>,
        instances: Range<u32>,
        bind: impl FnOnce(&mut TrackedRenderPass<'a>),
    ) -> bool {
        let (offset, vertices) = static_instances::local_vertex_stream(
            self.vertex.range.clone(),
            self.mesh.layout.0.layout().array_stride,
        );
        if let Some(cards) = &self.paired {
            bind(pass);
            pass.set_vertex_buffer(0, self.vertex.buffer.slice(offset..));
            cards.draw(pass, vertices.start as i32, instances);
            return true;
        }
        let (
            Some(index),
            RenderMeshBufferInfo::Indexed {
                count,
                index_format,
            },
        ) = (&self.index, &self.mesh.buffer_info)
        else {
            return false;
        };
        let Some(end) = index.range.start.checked_add(*count) else {
            return false;
        };
        if *count == 0 || end > index.range.end {
            return false;
        }
        bind(pass);
        pass.set_vertex_buffer(0, self.vertex.buffer.slice(offset..));
        pass.set_index_buffer(index.buffer.slice(..), *index_format);
        pass.draw_indexed(index.range.start..end, vertices.start as i32, instances);
        true
    }

    pub(crate) fn get(
        id: AssetId<Mesh>,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<Self> {
        let mesh = meshes.get(id)?;
        let vertex = allocator.mesh_vertex_slice(&id)?;
        let index = match mesh.buffer_info {
            RenderMeshBufferInfo::Indexed { .. } => Some(allocator.mesh_index_slice(&id)?),
            RenderMeshBufferInfo::NonIndexed => None,
        };
        Some(Self {
            id,
            mesh,
            vertex,
            index,
            paired: None,
        })
    }

    pub(crate) fn prepared_indexed(&self) -> Option<PreparedShadowGeometry<'_>> {
        let (index_buffer, index_format, indices, paired_pipeline) =
            if let Some(cards) = &self.paired {
                let (buffer, range, pipeline) = cards.indexed();
                (
                    buffer,
                    IndexFormat::Uint32,
                    range,
                    Some((cards.cached, pipeline)),
                )
            } else {
                let index = self.index.as_ref()?;
                let RenderMeshBufferInfo::Indexed {
                    count,
                    index_format,
                } = self.mesh.buffer_info
                else {
                    return None;
                };
                let end = index.range.start.checked_add(count)?;
                if count == 0 || end > index.range.end {
                    return None;
                }
                (
                    index.buffer.id(),
                    index_format,
                    index.range.start..end,
                    None,
                )
            };
        Some(PreparedShadowGeometry {
            mesh: self.mesh,
            vertex: &self.vertex,
            index_buffer,
            index_format,
            indices,
            paired_pipeline,
        })
    }

    pub(crate) fn stock_indexed(
        &self,
    ) -> Option<(&RenderMesh, &MeshBufferSlice<'a>, &MeshBufferSlice<'a>)> {
        if self.paired.is_some() {
            return None;
        }
        Some((self.mesh, &self.vertex, self.index.as_ref()?))
    }

    /// Number of indexed triangles in the compatible alternate.
    pub fn indexed_triangles(&self) -> u64 {
        match self.mesh.buffer_info {
            RenderMeshBufferInfo::Indexed { count, .. } => u64::from(count / 3),
            RenderMeshBufferInfo::NonIndexed => 0,
        }
    }
}

#[derive(Default)]
struct ShadowLodView {
    entity: Option<Entity>,
    targets: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
    groups: Option<HashMap<MainEntity, ShadowGroupLod>>,
}

struct ShadowGroupLod {
    source: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    target: AssetId<Mesh>,
}

impl ShadowGroupLod {
    fn matches(&self, source: AssetId<Mesh>, material: UntypedAssetId) -> bool {
        self.source == source && self.material.untyped() == material
    }
}

impl ShadowLodView {
    fn reset(&mut self, entity: Option<Entity>) {
        self.entity = entity;
        self.targets.clear();
        if let Some(groups) = &mut self.groups {
            groups.clear();
        }
    }
}

pub(super) fn compatible_static_mesh(
    original: &RenderMesh,
    alternate: &RenderMesh,
    source_count: u32,
    count: u32,
) -> bool {
    count > 0 && count < source_count && compatible_static_layout(original, alternate)
}

pub(crate) fn compatible_static_layout(original: &RenderMesh, alternate: &RenderMesh) -> bool {
    !(original.primitive_topology() != PrimitiveTopology::TriangleList
        || original.layout != alternate.layout
        || original.key_bits.bits() != alternate.key_bits.bits()
        || original.has_morph_targets()
        || alternate.has_morph_targets()
        || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
        || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
        || !original.layout.0.get_attribute_compression().is_empty())
}

/// Optional direct static geometry choices for the current prepared shadow views.
/// Contains weak IDs only. Rebuild after asset preparation each render frame,
/// before shadow diagnostics and draws read the same immutable resources.
#[derive(Resource, Default)]
pub struct StaticMeshShadowLods {
    primary: ShadowLodView,
    primary_frame: Option<u32>,
    used: Option<HashMap<AssetId<Mesh>, core::sync::atomic::AtomicBool>>,
    additional: Option<[ShadowLodView; 3]>,
}

impl StaticMeshShadowLods {
    /// This frame's primary cascade, also used by the paired-card diagnostics.
    pub fn prepared_view(&self) -> Option<Entity> {
        self.primary.entity
    }

    /// Primary view geometry before per-draw material validation.
    pub fn effective_candidate(&self, source: AssetId<Mesh>) -> AssetId<Mesh> {
        self.primary.targets.get(&source).copied().unwrap_or(source)
    }

    /// Discard last frame's eligibility, including when a camera or demand disappears.
    pub fn begin(&mut self, frame: u32, view: Option<Entity>) {
        self.primary_frame = Some(frame);
        if let Some(used) = &mut self.used {
            used.clear();
        }
        self.primary.reset(view);
        if let Some(slots) = &mut self.additional {
            for slot in slots {
                slot.reset(None);
            }
        }
    }

    pub(crate) fn primary_current(&self, view: Entity, frame: u32) -> bool {
        self.primary_frame == Some(frame) && self.primary.entity == Some(view)
    }

    /// The early selector sealed this exact view in this frame, including a source fallback.
    pub fn current_candidate(
        &self,
        view: Entity,
        frame: u32,
        source: AssetId<Mesh>,
    ) -> Option<AssetId<Mesh>> {
        if self.primary_frame != Some(frame) {
            return None;
        }
        let slot = self.view(view)?;
        Some(slot.targets.get(&source).copied().unwrap_or(source))
    }

    /// Enable a last-frame use receipt only for a resident target the policy may retain.
    pub fn watch_resident_use(&mut self, target: AssetId<Mesh>) {
        self.used.get_or_insert_default().entry(target).or_default();
    }

    pub fn resident_was_drawn(&self, target: AssetId<Mesh>) -> bool {
        self.used
            .as_ref()
            .and_then(|used| used.get(&target))
            .is_some_and(|drawn| drawn.load(core::sync::atomic::Ordering::Relaxed))
    }

    pub(super) fn mark_resident_draw(&self, view: Entity, target: AssetId<Mesh>) {
        if let Some(used) = &self.used
            && self.view(view).is_some()
            && let Some(flag) = used.get(&target)
        {
            flag.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Register one of the three optional additional views for this frame.
    pub fn add_view(&mut self, view: Entity) -> bool {
        if self.view(view).is_some() {
            return false;
        }
        let Some(slot) = self
            .additional
            .get_or_insert_default()
            .iter_mut()
            .find(|slot| slot.entity.is_none())
        else {
            return false;
        };
        slot.entity = Some(view);
        true
    }

    fn view(&self, entity: Entity) -> Option<&ShadowLodView> {
        if self.primary.entity == Some(entity) {
            return Some(&self.primary);
        }
        self.additional
            .as_ref()?
            .iter()
            .find(|slot| slot.entity == Some(entity))
    }

    /// Prepared source and replacement mesh IDs for this shadow view. The draw
    /// still checks the material and physical allocations before binding them.
    pub fn candidates(
        &self,
        view: Entity,
    ) -> impl Iterator<Item = (AssetId<Mesh>, AssetId<Mesh>)> + '_ {
        self.view(view)
            .into_iter()
            .flat_map(|slot| &slot.targets)
            .map(|(&source, &target)| (source, target))
    }

    /// Register the first compatible resident alternative. The caller supplies
    /// candidates in preference order and certifies their geometric error.
    pub fn try_insert(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        self.insert_geometry(view, source, target, meshes, allocator, false)
    }

    /// Current full indexed vertex/index allocation for an authored rigid source or fallback.
    pub fn resident_geometry_ready(
        id: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        let Some(mesh) = meshes.get(id) else {
            return false;
        };
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            return false;
        };
        compatible_static_layout(mesh, mesh)
            && mesh.vertex_count > 0
            && count > 0
            && allocator
                .mesh_vertex_slice(&id)
                .is_some_and(|s| s.range.len() >= mesh.vertex_count as usize)
            && allocator
                .mesh_index_slice(&id)
                .is_some_and(|s| s.range.len() >= count as usize)
    }

    /// The owning shadow view selected an independently authored tier, which may be finer.
    pub fn try_insert_resident(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        self.insert_geometry(view, source, target, meshes, allocator, true)
    }

    fn insert_geometry(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        independent: bool,
    ) -> bool {
        let Some(slot) = (if self.primary.entity == Some(view) {
            Some(&mut self.primary)
        } else {
            self.additional
                .as_mut()
                .and_then(|slots| slots.iter_mut().find(|slot| slot.entity == Some(view)))
        }) else {
            return false;
        };
        let Some(original) = meshes.get(source) else {
            return false;
        };
        let Some(alternate) = meshes.get(target) else {
            return false;
        };
        let (
            RenderMeshBufferInfo::Indexed {
                count: source_count,
                ..
            },
            RenderMeshBufferInfo::Indexed { count, .. },
        ) = (&original.buffer_info, &alternate.buffer_info)
        else {
            return false;
        };
        if independent {
            if source == target || !compatible_static_layout(original, alternate) {
                return false;
            }
            if ![source, target]
                .into_iter()
                .all(|id| Self::resident_geometry_ready(id, meshes, allocator))
            {
                return false;
            }
        } else if !compatible_static_mesh(original, alternate, *source_count, *count)
            || [source, target].into_iter().any(|id| {
                allocator.mesh_vertex_slice(&id).is_none()
                    || allocator.mesh_index_slice(&id).is_none()
            })
        {
            return false;
        }
        slot.targets.insert(source, target);
        true
    }

    /// Refine one current opaque main C3 draw while leaving its broad
    /// fallback intact. The caller certifies local receiver need and tier error.
    pub fn try_insert_opaque_group_refinement(
        &mut self,
        proof: &WarmOpaqueShadowDraw,
        target: AssetId<Mesh>,
        remaining_index_references: u64,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Option<u64> {
        let view = proof.observed_view();
        let draw = proof.observed_draw();
        if !self.primary_current(view.view, view.frame)
            || view.retained.subview_index != 3
            || self
                .primary
                .groups
                .as_ref()
                .is_some_and(|groups| groups.contains_key(&draw.entity))
            || self.effective_candidate(draw.mesh) != draw.effective_mesh
            || !Self::resident_geometry_ready(target, meshes, allocator)
        {
            return None;
        }
        let original = meshes.get(draw.mesh)?;
        let alternate = meshes.get(target)?;
        let RenderMeshBufferInfo::Indexed { count, .. } = alternate.buffer_info else {
            return None;
        };
        if !compatible_static_layout(original, alternate) {
            return None;
        }
        let extra = refinement_references(
            u32::try_from(draw.indices.len()).ok()?,
            count,
            u32::try_from(draw.instances.len()).ok()?,
            remaining_index_references,
        )?;
        self.primary.groups.get_or_insert_default().insert(
            draw.entity,
            ShadowGroupLod {
                source: draw.mesh,
                material: draw.material,
                target,
            },
        );
        Some(extra)
    }

    /// Effective alternate and index count for a ready direct static group.
    /// A custom vertex shader may interpret the original model header differently.
    pub fn replacement<'a>(
        &self,
        view: Entity,
        source: AssetId<Mesh>,
        materials: &RenderMaterialInstances,
        entity: MainEntity,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let choices = self.view(view)?;
        let material = materials.mesh_material(entity)?;
        if material.type_id() != TypeId::of::<StandardMaterial>() {
            return None;
        }
        if let Some(group) = choices
            .groups
            .as_ref()
            .and_then(|groups| groups.get(&entity))
            && group.matches(source, material)
            && let Some(geometry) = ShadowDrawGeometry::get(group.target, meshes, allocator)
        {
            return Some(geometry);
        }
        ShadowDrawGeometry::get(*choices.targets.get(&source)?, meshes, allocator)
    }
}

fn refinement_references(
    fallback_indices: u32,
    candidate_indices: u32,
    members: u32,
    remaining: u64,
) -> Option<u64> {
    let added = u64::from(candidate_indices.checked_sub(fallback_indices)?) * u64::from(members);
    (added > 0 && added <= remaining).then_some(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_group_refinement_requires_the_same_current_source_and_material() {
        let [source, other, target] = [1, 2, 3].map(|id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        });
        let [material, other_material] = [4, 5].map(|id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        });
        let group = ShadowGroupLod {
            source,
            material,
            target,
        };
        assert!(group.matches(source, material.untyped()));
        assert!(!group.matches(other, material.untyped()));
        assert!(!group.matches(source, other_material.untyped()));
    }

    #[test]
    fn receiver_refinement_charges_only_positive_added_indices_for_actual_instances() {
        assert_eq!(refinement_references(12, 18, 4, 24), Some(24));
        assert_eq!(refinement_references(12, 18, 4, 23), None);
        assert_eq!(refinement_references(12, 6, 4, 99), None);
        assert_eq!(refinement_references(12, 12, 4, 99), None);
        assert_eq!(refinement_references(12, 18, 0, 99), None);
    }

    #[test]
    fn additional_choices_are_bounded_view_local_and_cleared_each_frame() {
        let mut world = World::new();
        let [primary, main_c2, mirror_c2, mirror_c3, unsupported] =
            core::array::from_fn(|_| world.spawn_empty().id());
        let [source, near, far] = [1, 2, 3].map(|id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        });
        let mut lods = StaticMeshShadowLods::default();
        lods.begin(8, Some(primary));
        assert!(lods.primary_current(primary, 8));
        assert!(!lods.primary_current(primary, 9));
        assert!(!lods.primary_current(mirror_c3, 8));
        for view in [main_c2, mirror_c2, mirror_c3] {
            assert!(lods.add_view(view));
        }
        assert!(!lods.add_view(primary));
        assert!(!lods.add_view(unsupported));
        lods.primary.targets.insert(source, far);
        lods.additional.as_mut().unwrap()[0]
            .targets
            .insert(source, near);
        assert_eq!(lods.prepared_view(), Some(primary));
        assert_eq!(lods.effective_candidate(source), far);
        assert_eq!(lods.candidates(main_c2).next(), Some((source, near)));
        assert_eq!(lods.candidates(unsupported).next(), None);
        lods.begin(9, None);
        assert!(!lods.primary_current(primary, 9));
        assert!(lods.add_view(mirror_c2));
        assert_eq!(lods.prepared_view(), None);
        assert_eq!(lods.effective_candidate(source), source);
        for view in [primary, main_c2, mirror_c2, mirror_c3] {
            assert_eq!(lods.candidates(view).next(), None);
        }
    }
}
