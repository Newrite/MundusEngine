//! Color representatives borrowing rows from a hidden stock PBR storage owner.
use super::*;
use bevy_camera::visibility::Visibility;
use bevy_render::material_bind_groups::MaterialBindGroupAllocators;
use bevy_render::sync_world::RenderEntity;
use core::ops::Range;
use core::sync::atomic::AtomicBool;

/// One direct-camera stock PBR draw borrowing a contiguous part of a hidden
/// immutable model group. The representative needs its own tight local AABB,
/// the owner's mesh, standard material, transform, flags and tag. Supply one
/// selected representative per disjoint span. Despawn it to release ownership.
/// Removing just its range withdraws the draw until a new selection is supplied.
#[derive(Component)]
#[require(RangeRepresentative, NoAutoAabb, NoAutomaticBatching, NotShadowCaster)]
pub struct StaticMeshInstanceRange {
    owner: Entity,
    eye: Entity,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    poses: Weak<[Affine3A]>,
    rows: Range<u32>,
}

impl StaticMeshInstanceRange {
    /// Relative indices within the owner's poses, independent of page packing.
    pub fn new(
        owner: Entity,
        eye: Entity,
        storage: &StaticMeshInstances,
        mesh: AssetId<Mesh>,
        material: AssetId<StandardMaterial>,
        rows: Range<u32>,
    ) -> Option<Self> {
        absolute_range(&storage.instance_range(), &rows)?;
        Some(Self {
            owner,
            eye,
            mesh,
            material,
            poses: storage.pose_lifetime(),
            rows,
        })
    }
}

#[derive(Component, Default)]
pub(in crate::render::mesh) struct RangeRepresentative;

fn absolute_range(owner: &Range<u32>, rows: &Range<u32>) -> Option<Range<u32>> {
    let start = owner.start.checked_add(rows.start)?;
    let end = owner.start.checked_add(rows.end)?;
    (start < end && end <= owner.end).then_some(start..end)
}

pub(super) struct Candidate {
    pub(super) owner: MainEntity,
    pub(super) eye: Entity,
    pub(super) source: Source,
    rows: Range<u32>,
    pub(super) ready: Option<Range<u32>>,
}

impl StaticMeshInstanceBuffers {
    pub(in crate::render::mesh) fn is_range(&self, entity: MainEntity) -> bool {
        self.ranges.contains_key(&entity)
    }

    /// Current physical model range for a representative and its render-world eye.
    /// Available after PrepareStaticMeshInstances; the actual stock pass also
    /// needs its normal pipeline/mesh/view bindings and a direct phase item.
    pub fn prepared_instance_range(&self, entity: MainEntity, eye: Entity) -> Option<Range<u32>> {
        let candidate = self.ranges.get(&entity)?.as_ref()?;
        (candidate.eye == eye)
            .then(|| candidate.ready.clone())
            .flatten()
    }
}

// The extraction runs after the previous render schedule has submitted its
// commands. A retired buffer stays charged until the queue has drained every
// earlier reader, even if its former PageKey is reused by the next generation.
#[derive(Default)]
pub(super) struct RetiredPages(Vec<(Buffer, Arc<AtomicBool>)>);

impl RetiredPages {
    pub(super) fn enqueue(&mut self, buffer: Option<Buffer>, queue: &RenderQueue) {
        if let Some(buffer) = buffer {
            let done = Arc::new(AtomicBool::new(false));
            let fence = done.clone();
            queue.on_submitted_work_done(move || fence.store(true, Ordering::Release));
            self.0.push((buffer, done));
        }
    }

    pub(super) fn collect(&mut self, bytes: &mut u64) {
        self.0.retain(|(buffer, done)| {
            if done.load(Ordering::Acquire) {
                *bytes -= buffer.size();
                false
            } else {
                true
            }
        });
    }
}

type Supported = (
    Without<NoCpuCulling>,
    Without<SkinnedMesh>,
    Without<Lightmap>,
    Without<VisibilityRange>,
);

pub(in crate::render::mesh) fn extract_ranges(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    representatives: Extract<
        Query<(Entity, Option<&StaticMeshInstanceRange>), With<RangeRepresentative>>,
    >,
    sources: Extract<
        Query<
            (
                &Mesh3d,
                &MeshMaterial3d<StandardMaterial>,
                &GlobalTransform,
                Has<NotShadowReceiver>,
                Has<TransmittedShadowReceiver>,
                Option<&MeshTag>,
                &Aabb,
            ),
            (
                Supported,
                With<NoAutoAabb>,
                With<NoAutomaticBatching>,
                With<NotShadowCaster>,
                Without<StaticMeshInstances>,
            ),
        >,
    >,
    owners: Extract<
        Query<
            &Visibility,
            (
                Supported,
                With<StaticMeshInstances>,
                Without<RangeRepresentative>,
            ),
        >,
    >,
    eyes: Extract<Query<(RenderEntity, &Camera), With<NoIndirectDrawing>>>,
) {
    buffers.ranges.clear();
    for (entity, selection) in &representatives {
        let candidate = selection.and_then(|selection| {
            if *owners.get(selection.owner).ok()? != Visibility::Hidden {
                return None;
            }
            let (eye, camera) = eyes.get(selection.eye).ok()?;
            if !camera.is_active {
                return None;
            }
            let (mesh, material, transform, no_shadow, transmitted, tag, aabb) =
                sources.get(entity).ok()?;
            if mesh.id() != selection.mesh
                || material.id() != selection.material
                || transform.affine() != Affine3A::IDENTITY
                || !aabb.center.is_finite()
                || !aabb.half_extents.is_finite()
                || aabb.half_extents.min_element() < 0.0
            {
                return None;
            }
            let source = Source {
                mesh: Some(mesh.id()),
                material: Some(material.id()),
                model: ModelProperties {
                    transform: transform.affine(),
                    flags: MeshFlags::from_components(
                        transform,
                        None,
                        None,
                        false,
                        no_shadow,
                        transmitted,
                    )
                    .bits(),
                    tag: tag.map(|tag| tag.value),
                },
            };
            let owner = MainEntity::from(selection.owner);
            let group = buffers.groups.get(&owner)?;
            if source != group.source
                || !std::ptr::eq(Arc::as_ptr(&group.poses), selection.poses.as_ptr())
            {
                return None;
            }
            Some(Candidate {
                owner,
                eye,
                source,
                rows: selection.rows.clone(),
                ready: None,
            })
        });
        buffers.ranges.insert(entity.into(), candidate);
    }
}

pub(in crate::render::mesh) fn prepare_ranges(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    material_instances: Res<RenderMaterialInstances>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    bindings: Option<Res<MaterialBindGroupAllocators>>,
) {
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        ranges,
        ..
    } = &mut *buffers;
    for (&entity, candidate) in ranges.iter_mut() {
        let Some(candidate) = candidate else { continue };
        candidate.ready = (|| {
            let group = groups.get(&candidate.owner)?;
            let bound = group.prepared.as_ref().ok()?;
            let geometry = ShadowDrawGeometry::get(candidate.source.mesh?, &meshes, &allocator)?;
            let mesh = geometry.mesh;
            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
                return None;
            };
            let index = geometry.index?;
            if count == 0 || index.range.start.checked_add(count)? > index.range.end {
                return None;
            }
            let material = candidate.source.material?.untyped();
            let prepared = materials.get(material)?;
            if mesh.primitive_topology() != PrimitiveTopology::TriangleList
                || mesh.has_morph_targets()
                || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
                || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
                || material_instances.mesh_material(entity) != Some(material)
                || prepared.binding.slot != bound.key.rows.material_slot
                || prepared.properties.reads_view_transmission_texture
                || !matches!(
                    prepared.properties.alpha_mode,
                    AlphaMode::Opaque | AlphaMode::Mask(_)
                )
            {
                return None;
            }
            material_instances.bind_group(entity, &materials, bindings.as_deref()?)?;
            let rows = absolute_range(&group.range, &candidate.rows)?;
            let page = pages.get_mut(&group.page)?;
            if rows.end > page.count || page.buffer.is_none() {
                return None;
            }
            page.used_by_ranges = true;
            Some(rows)
        })();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_use_the_group_offset_and_never_enter_adjacent_groups() {
        assert_eq!(absolute_range(&(7..19), &(0..12)), Some(7..19));
        assert_eq!(absolute_range(&(7..19), &(4..8)), Some(11..15));
        assert!(absolute_range(&(7..19), &(8..8)).is_none());
        assert!(absolute_range(&(7..19), &(6..5)).is_none());
        assert!(absolute_range(&(7..19), &(8..13)).is_none());
        assert!(absolute_range(&(u32::MAX - 8..u32::MAX), &(4..10)).is_none());
    }
}
