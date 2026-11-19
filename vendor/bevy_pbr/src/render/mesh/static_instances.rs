//! Direct, model-only PBR draws for repeated static, opaque meshes.
use super::*;
use bevy_camera::visibility::NoAutoAabb;
use bevy_math::Affine3A;
use bevy_render::erased_render_asset::ErasedRenderAssets;
use bevy_render::material_bind_groups::MaterialBindGroupSlot;

/// Immutable transforms in the entity's local coordinates for a direct, storage-backed draw.
///
/// Supply a local-space AABB enclosing every transformed mesh. Use with an opaque
/// standard material and a rigid mesh without skinning, morph targets, lightmaps
/// or per-instance visibility ranges. Each participating view must use direct drawing.
#[derive(Clone, Component)]
#[require(NoAutoAabb, NoAutomaticBatching)]
pub struct StaticMeshInstances(Arc<[Affine3A]>);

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
        Some(Self(poses))
    }

    /// Ordered local-space transforms represented by this draw.
    pub fn transforms(&self) -> &[Affine3A] {
        &self.0
    }

    /// Encoded bytes per element of the standard PBR mesh storage array.
    pub fn instance_stride() -> u64 {
        MeshUniform::min_size().get()
    }

    /// Largest single draw supported by the device's model storage binding.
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
pub(super) struct Binding {
    first_vertex: u32,
    metadata_index: Option<u32>,
    metadata_buffer: BufferId,
    metadata_slab: Option<MeshSlabId>,
    material_slot: MaterialBindGroupSlot,
}

struct Prepared {
    key: Binding,
    bind_group: BindGroup,
    bytes: u64,
}

struct Group {
    poses: Arc<[Affine3A]>,
    source: Source,
    prepared: Option<Prepared>,
}

impl Group {
    fn invalidate(&mut self, bytes: &mut u64) {
        if let Some(old) = self.prepared.take() {
            *bytes -= old.bytes;
        }
    }
}

/// Current render-world model buffer and binding readiness for opted-in draws.
#[derive(Resource, Default)]
pub struct StaticMeshInstanceBuffers {
    groups: MainEntityHashMap<Group>,
    bytes: u64,
}

impl StaticMeshInstanceBuffers {
    /// Returns the number of instances prepared for this entity generation and exact mesh.
    pub fn instance_count(&self, entity: MainEntity, mesh: AssetId<Mesh>) -> Option<u32> {
        let group = self.groups.get(&entity)?;
        (group.prepared.is_some() && group.source.mesh == Some(mesh))
            .then_some(group.poses.len() as u32)
    }

    /// Bytes of live instance storage owned by the prepared group bindings.
    pub fn resident_bytes(&self) -> u64 {
        self.bytes
    }

    pub(super) fn draw<P: PhaseItem>(&self, item: &P, mesh: Option<AssetId<Mesh>>) -> Draw<'_> {
        let Some(group) = self.groups.get(&item.main_entity()) else {
            return Draw::Ordinary;
        };
        if matches!(item.extra_index(), PhaseItemExtraIndex::None)
            && group.source.mesh == mesh
            && let Some(prepared) = &group.prepared
        {
            return Draw::Ready(&prepared.bind_group, group.poses.len() as u32);
        }
        Draw::Pending
    }
}

pub(super) enum Draw<'a> {
    Ordinary,
    Pending,
    Ready(&'a BindGroup, u32),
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
    let StaticMeshInstanceBuffers { groups, bytes } = &mut *buffers;
    for entity in removed.read() {
        if let Some(mut group) = groups.remove(&MainEntity::from(entity)) {
            group.invalidate(bytes);
        }
    }
    for (entity, poses, mesh, material, transform, no_shadow, transmitted, tag) in &query {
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
        match groups.entry(entity.into()) {
            Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                if group.source != source || !Arc::ptr_eq(&group.poses, &poses.0) {
                    group.invalidate(bytes);
                    group.source = source;
                    group.poses = poses.0.clone();
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(Group {
                    source,
                    poses: poses.0.clone(),
                    prepared: None,
                });
            }
        }
    }
}

type BindingCache = HashMap<(AssetId<Mesh>, AssetId<StandardMaterial>), Option<Binding>>;

pub(super) fn prepare(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocator: Res<MeshAllocator>,
    fallback: Res<MeshMetadataFallbackBuffer>,
    pipeline: Res<MeshPipeline>,
    cache: Res<PipelineCache>,
    mut bindings: Local<BindingCache>,
) {
    if buffers.groups.is_empty() {
        return;
    }
    let capacity = StaticMeshInstances::capacity(&device);
    bindings.clear();
    let StaticMeshInstanceBuffers { groups, bytes } = &mut *buffers;
    for group in groups.values_mut() {
        let Some((mesh, material)) = group.source.mesh.zip(group.source.material) else {
            group.invalidate(bytes);
            continue;
        };
        if group.poses.len() > capacity as usize {
            group.invalidate(bytes);
            continue;
        }
        // Spatial groups commonly share the same mesh and material. Read slab
        // and asset state once per pair per frame, including pending pairs.
        let binding = bindings.entry((mesh, material)).or_insert_with(|| {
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
            let key = Binding {
                first_vertex,
                metadata_index: metadata.map(|s| s.range.start),
                metadata_buffer: metadata_buffer.id(),
                metadata_slab,
                material_slot: material.binding.slot,
            };
            Some(key)
        });
        let Some(key) = *binding else {
            group.invalidate(bytes);
            continue;
        };
        if group.prepared.as_ref().is_some_and(|p| p.key == key) {
            continue;
        }
        group.invalidate(bytes);
        let metadata = key
            .metadata_slab
            .and_then(|slab| allocator.buffer_for_slab(slab))
            .unwrap_or(&fallback.buffer);
        let uniforms: Vec<_> = group
            .poses
            .iter()
            .map(|pose| {
                let world = group.source.transform * *pose;
                let mut flags = MeshFlags::from_bits_retain(group.source.flags);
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
                    key.first_vertex,
                    key.material_slot,
                    None,
                    None,
                    None,
                    group.source.tag,
                    key.metadata_index,
                )
            })
            .collect();
        let mut storage = StorageBuffer::from(uniforms);
        storage.write_buffer(&device, &queue);
        let bind_group = pipeline.mesh_layouts.model_only(
            &device,
            &cache,
            &storage.binding().unwrap(),
            metadata,
        );
        let size = storage.buffer().unwrap().size();
        *bytes += size;
        // The bind group holds the GPU buffer. Release both CPU staging arrays.
        group.prepared = Some(Prepared {
            key,
            bind_group,
            bytes: size,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
