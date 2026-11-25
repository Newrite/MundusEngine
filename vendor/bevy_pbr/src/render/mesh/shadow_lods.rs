use super::*;
use crate::{OpaqueShadowSource, RenderMaterialInstances, StandardMaterial, WarmOpaqueShadowDraw};
use bevy_asset::UntypedAssetId;
use bevy_ecs::entity::EntityHashMap;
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
    pub(super) compact: Option<compact_shadow::CompactDraw<'a>>,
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
        if let Some(compact) = &self.compact {
            bind(pass);
            compact.draw(pass, instances);
            return true;
        }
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
            compact: None,
        })
    }

    pub(crate) fn prepared_indexed(&self) -> Option<PreparedShadowGeometry<'_>> {
        if self.compact.is_some() {
            return None;
        }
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
        if self.paired.is_some() || self.compact.is_some() {
            return None;
        }
        Some((self.mesh, &self.vertex, self.index.as_ref()?))
    }

    /// Physical mesh handle, element count and compact tier of an indexed draw.
    pub(super) fn indexed_submission(&self) -> Option<(AssetId<Mesh>, u32, Option<usize>)> {
        if let Some(compact) = &self.compact {
            return Some((compact.mesh, compact.indices(), Some(compact.tier)));
        }
        if let Some(paired) = &self.paired {
            let (_, span, _) = paired.indexed();
            return Some((self.id, span.end - span.start, None));
        }
        match self.mesh.buffer_info {
            RenderMeshBufferInfo::Indexed { count, .. } => Some((self.id, count, None)),
            RenderMeshBufferInfo::NonIndexed => None,
        }
    }

    /// Number of indexed triangles in the compatible alternate.
    pub fn indexed_triangles(&self) -> u64 {
        self.indexed_submission().map_or(0, |(_, count, _)| u64::from(count / 3))
    }
}

#[derive(Default)]
struct ShadowLodTargets {
    meshes: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
    groups: HashMap<MainEntity, ShadowGroupLod>,
    compact: HashMap<MainEntity, CompactGroupLod>,
}

struct CompactGroupLod {
    source: OpaqueShadowSource,
    generation: alloc::sync::Weak<()>,
    tier: usize,
}

impl CompactGroupLod {
    fn matches(&self, source: OpaqueShadowSource, material: UntypedAssetId, token: &Arc<()>) -> bool {
        source == self.source
            && material == self.source.material.untyped()
            && Arc::as_ptr(token) == self.generation.as_ptr()
    }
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
    frame: Option<u32>,
    primary: Option<Entity>,
    view_slots: EntityHashMap<usize>,
    // Reuse target maps by registration slot. View identities belong to the
    // current frame, so new entities do not leave unused maps behind.
    view_targets: Vec<ShadowLodTargets>,
}

impl StaticMeshShadowLods {
    /// This frame's primary cascade, also used by the paired-card diagnostics.
    pub fn prepared_view(&self) -> Option<Entity> {
        self.primary
    }

    /// Primary view geometry before per-draw material validation.
    pub fn effective_candidate(&self, source: AssetId<Mesh>) -> AssetId<Mesh> {
        self.primary
            .and_then(|view| self.view(view)?.meshes.get(&source).copied())
            .unwrap_or(source)
    }

    /// Discard last frame's eligibility, including when a camera or demand disappears.
    pub fn begin(&mut self, frame: u32, view: Option<Entity>) {
        for targets in &mut self.view_targets[..self.view_slots.len()] {
            targets.meshes.clear();
            targets.groups.clear();
            targets.compact.clear();
        }
        self.view_slots.clear();
        self.frame = Some(frame);
        self.primary = view;
        if let Some(view) = view {
            self.add_view(view);
        }
    }

    /// Open this frame if no directional selector has done so already.
    pub fn begin_if_needed(&mut self, frame: u32) {
        if self.frame != Some(frame) {
            self.begin(frame, None);
        }
    }

    pub(crate) fn primary_current(&self, view: Entity, frame: u32) -> bool {
        self.frame == Some(frame) && self.primary == Some(view)
    }

    pub(crate) fn has_receiver_refinement(&self, view: Entity, frame: u32) -> bool {
        self.primary_current(view, frame)
            && self
                .view(view)
                .is_some_and(|targets| !targets.groups.is_empty())
    }

    /// The early selector sealed this exact view in this frame, including a source fallback.
    pub fn current_candidate(
        &self,
        view: Entity,
        frame: u32,
        source: AssetId<Mesh>,
    ) -> Option<AssetId<Mesh>> {
        if self.frame != Some(frame) {
            return None;
        }
        let targets = self.view(view)?;
        Some(targets.meshes.get(&source).copied().unwrap_or(source))
    }

    /// Register a prepared render view for the frame opened by `begin`.
    pub fn add_view(&mut self, view: Entity) -> bool {
        if self.frame.is_none() {
            return false;
        }
        let slot = self.view_slots.len();
        let Entry::Vacant(entry) = self.view_slots.entry(view) else {
            return false;
        };
        if slot == self.view_targets.len() {
            self.view_targets.push(ShadowLodTargets::default());
        }
        entry.insert(slot);
        true
    }

    fn view(&self, entity: Entity) -> Option<&ShadowLodTargets> {
        let slot = *self.view_slots.get(&entity)?;
        Some(&self.view_targets[slot])
    }

    /// Prepared source and replacement mesh IDs for this shadow view. The draw
    /// still checks the material and physical allocations before binding them.
    pub fn candidates(
        &self,
        view: Entity,
    ) -> impl Iterator<Item = (AssetId<Mesh>, AssetId<Mesh>)> + '_ {
        self.view(view)
            .into_iter()
            .flat_map(|targets| &targets.meshes)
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
        let Some(&slot) = self.view_slots.get(&view) else {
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
        self.view_targets[slot].meshes.insert(source, target);
        true
    }

    /// Install a ready authored tier for a current direct rigid caster group.
    /// The caller certifies the light-space error and supplies the source
    /// tuple obtained from the prepared model owner.
    pub fn try_insert_caster_group(
        &mut self,
        view: Entity,
        entity: MainEntity,
        source: OpaqueShadowSource,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        let Some(&slot) = self.view_slots.get(&view) else {
            return false;
        };
        let Some(original) = meshes.get(source.mesh) else {
            return false;
        };
        let Some(alternate) = meshes.get(target) else {
            return false;
        };
        if source.mesh == target
            || !compatible_static_layout(original, alternate)
            || !Self::resident_geometry_ready(target, meshes, allocator)
        {
            return false;
        }
        self.view_targets[slot].groups.insert(
            entity,
            ShadowGroupLod {
                source: source.mesh,
                material: source.material,
                target,
            },
        );
        true
    }

    /// Nominate one authored compact tier using the current physical group's selection.
    /// The viewer certifies the projected error; the source color mesh stays the fallback
    /// and the compact producer independently attests the requested asset and tier.
    pub fn try_insert_compact_caster_group(
        &mut self,
        view: Entity,
        entity: MainEntity,
        group: &LocalShadowGroup,
        tier: usize,
    ) -> bool {
        let Some(&slot) = self.view_slots.get(&view) else { return false; };
        self.view_targets[slot].compact.insert(entity, CompactGroupLod {
            source: group.source,
            generation: Arc::downgrade(&group.generation),
            tier,
        });
        true
    }

    pub(super) fn compact_caster_tier(
        &self,
        view: Entity,
        entity: MainEntity,
        groups: &StaticMeshInstanceBuffers,
        materials: &RenderMaterialInstances,
    ) -> Option<(AssetId<Mesh>, usize)> {
        let choice = self.view(view)?.compact.get(&entity)?;
        choice.matches(groups.depth_source(entity)?, materials.mesh_material(entity)?,
            &groups.depth_generation(entity)?).then_some((choice.source.mesh, choice.tier))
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
        let &slot = self.view_slots.get(&view.view)?;
        if !self.primary_current(view.view, view.frame)
            || view.retained.subview_index != 3
            || self.view_targets[slot].groups.contains_key(&draw.entity)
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
        self.view_targets[slot].groups.insert(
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
        if let Some(group) = choices.groups.get(&entity)
            && group.matches(source, material)
            && let Some(geometry) = ShadowDrawGeometry::get(group.target, meshes, allocator)
        {
            return Some(geometry);
        }
        ShadowDrawGeometry::get(*choices.meshes.get(&source)?, meshes, allocator)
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
    fn compact_group_nomination_requires_current_rows_surface_and_light_view() {
        let mut world = World::new();
        let view = world.spawn_empty().id();
        let group_id = MainEntity::from(world.spawn_empty().id());
        let group = LocalShadowGroup {
            source: OpaqueShadowSource {
                mesh: AssetId::default(), material: AssetId::default(), members: 2,
            },
            aabb: bevy_camera::primitives::Aabb::default(),
            world_from_local: bevy_math::Affine3A::IDENTITY,
            max_scale: 1.,
            generation: Arc::new(()),
        };
        let mut choices = StaticMeshShadowLods::default();
        choices.begin(1, None);
        assert!(!choices.try_insert_compact_caster_group(view, group_id, &group, 2));
        choices.add_view(view);
        assert!(choices.try_insert_compact_caster_group(view, group_id, &group, 2));
        let nomination = &choices.view(view).unwrap().compact[&group_id];
        let material = group.source.material.untyped();
        assert_eq!(nomination.tier, 2);
        assert!(nomination.matches(group.source, material, &group.generation));
        assert!(!nomination.matches(group.source, material, &Arc::new(())));
        assert!(!nomination.matches(group.source, group.source.mesh.untyped(), &group.generation));
        assert!(!nomination.matches(OpaqueShadowSource { members: 1, ..group.source }, material, &group.generation));
        choices.begin(2, Some(view));
        assert!(choices.view(view).unwrap().compact.is_empty());
    }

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
    fn prepared_choices_are_view_local_and_reuse_storage_after_frame_turnover() {
        let mut world = World::new();
        let primary = world.spawn_empty().id();
        let extra: [_; 7] = core::array::from_fn(|_| world.spawn_empty().id());
        let mesh = |id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        };
        let [source, primary_target, fallback] = [1, 2, 3].map(mesh);
        let mut lods = StaticMeshShadowLods::default();
        assert!(!lods.add_view(primary));
        lods.begin(8, Some(primary));
        assert!(lods.primary_current(primary, 8));
        assert!(!lods.primary_current(primary, 9));
        assert!(!lods.primary_current(extra[6], 8));
        assert!(!lods.add_view(primary));
        let primary_slot = lods.view_slots[&primary];
        lods.view_targets[primary_slot].meshes.insert(source, primary_target);
        for (index, view) in extra.into_iter().enumerate() {
            assert!(lods.add_view(view));
            assert_eq!(lods.current_candidate(view, 8, fallback), Some(fallback));
            let target = mesh(index as u128 + 4);
            let slot = lods.view_slots[&view];
            lods.view_targets[slot].meshes.insert(source, target);
            assert!(!lods.add_view(view));
            assert_eq!(lods.current_candidate(view, 8, source), Some(target));
            assert_eq!(lods.current_candidate(view, 9, source), None);
            assert_eq!(lods.candidates(view).next(), Some((source, target)));
        }
        assert_eq!(lods.prepared_view(), Some(primary));
        assert_eq!(lods.effective_candidate(source), primary_target);
        let mut previous = [primary; 8];
        previous[1..].copy_from_slice(&extra);
        let capacity: Vec<_> = lods
            .view_targets
            .iter()
            .map(|targets| targets.meshes.capacity())
            .collect();
        for frame in 9..=12 {
            lods.begin(frame, None);
            assert_eq!(lods.prepared_view(), None);
            assert_eq!(lods.effective_candidate(source), source);
            for view in previous {
                assert!(world.despawn(view));
                assert_eq!(lods.current_candidate(view, frame, source), None);
                assert_eq!(lods.candidates(view).next(), None);
            }
            previous = core::array::from_fn(|_| world.spawn_empty().id());
            for view in previous {
                assert!(lods.add_view(view));
                assert_eq!(lods.current_candidate(view, frame, source), Some(source));
            }
            assert_eq!(lods.view_slots.len(), previous.len());
            assert_eq!(lods.view_targets.len(), previous.len());
            assert!(
                lods.view_targets
                    .iter()
                    .zip(&capacity)
                    .all(|(targets, &capacity)| targets.meshes.capacity() == capacity)
            );
        }
        lods.begin(13, Some(previous[7]));
        assert!(lods.primary_current(previous[7], 13));
        assert_eq!(
            lods.current_candidate(previous[7], 13, source),
            Some(source)
        );
        for &view in &previous[..7] {
            assert_eq!(lods.candidates(view).next(), None);
        }
    }
}
