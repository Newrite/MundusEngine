use super::*;
use crate::{RenderMaterialInstances, StandardMaterial};
use bevy_render::mesh::allocator::MeshBufferSlice;

/// All physical inputs for one mesh, resolved together before binding a buffer.
pub struct ShadowDrawGeometry<'a> {
    /// Selected render asset.
    pub id: AssetId<Mesh>,
    pub(super) mesh: &'a RenderMesh,
    pub(super) vertex: MeshBufferSlice<'a>,
    pub(super) index: Option<MeshBufferSlice<'a>>,
    pub(super) paired: Option<paired_cards::CardDraw<'a>>,
}

impl<'a> ShadowDrawGeometry<'a> {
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

/// Optional direct static geometry choices for one prepared shadow view.
/// Contains weak IDs only. Rebuild after asset preparation each render frame,
/// before shadow diagnostics and draws read the same immutable resources.
#[derive(Resource, Default)]
pub struct StaticMeshShadowLods {
    view: Option<Entity>,
    targets: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
}

impl StaticMeshShadowLods {
    /// This frame's eligible direct camera-owned cascade.
    pub fn prepared_view(&self) -> Option<Entity> {
        self.view
    }

    /// Geometry selected for the source before per-draw material validation.
    pub fn effective_candidate(&self, source: AssetId<Mesh>) -> AssetId<Mesh> {
        self.targets.get(&source).copied().unwrap_or(source)
    }
    /// Discard last frame's eligibility, including when a camera or demand disappears.
    pub fn begin(&mut self, view: Option<Entity>) {
        self.view = view;
        self.targets.clear();
    }

    /// Prepared source and replacement mesh IDs for this shadow view. The draw
    /// still checks the material and physical allocations before binding them.
    pub fn candidates(
        &self,
        view: Entity,
    ) -> impl Iterator<Item = (AssetId<Mesh>, AssetId<Mesh>)> + '_ {
        (self.view == Some(view))
            .then_some(&self.targets)
            .into_iter()
            .flatten()
            .map(|(&source, &target)| (source, target))
    }

    /// Register the first compatible resident alternative. The caller supplies
    /// candidates in preference order and certifies their geometric error.
    pub fn try_insert(
        &mut self,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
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
        if self.view.is_none()
            || *count == 0
            || count >= source_count
            || original.primitive_topology() != PrimitiveTopology::TriangleList
            || original.layout != alternate.layout
            || original.key_bits.bits() != alternate.key_bits.bits()
            || original.has_morph_targets()
            || alternate.has_morph_targets()
            || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
            || !original.layout.0.get_attribute_compression().is_empty()
            || [source, target].into_iter().any(|id| {
                allocator.mesh_vertex_slice(&id).is_none()
                    || allocator.mesh_index_slice(&id).is_none()
            })
        {
            return false;
        }
        self.targets.insert(source, target);
        true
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
        if self.view != Some(view) {
            return None;
        }
        let choice = self.targets.get(&source)?;
        if materials.mesh_material(entity)?.type_id() != TypeId::of::<StandardMaterial>() {
            return None;
        }
        ShadowDrawGeometry::get(*choice, meshes, allocator)
    }
}
