use super::*;
use bevy_math::{Affine3A, Mat4, UVec2, Vec4Swizzles};
use bevy_render::sync_world::{MainEntity, MainEntityHashMap};
use std::sync::Weak;

#[derive(Clone)]
pub(crate) struct PlanarChoice {
    pub source: AssetId<Mesh>,
    pub target: AssetId<Mesh>,
    pub levels: (usize, usize),
    pub(super) material: AssetId<crate::StandardMaterial>,
    poses: Weak<[Affine3A]>,
}

/// Current cook-authorized alternatives for a single reflected eye. These weak
/// identities do not admit or retain a mesh allocation.
#[derive(Default, Resource)]
pub struct PlanarMeshLods {
    owner: Option<(crate::PlanarWaterLink, Mat4, Mat4, UVec2)>,
    pub(super) choices: MainEntityHashMap<PlanarChoice>,
}

impl PlanarMeshLods {
    /// Withdraw all nominations when the view or its physical target disappears.
    pub fn clear(&mut self) {
        self.owner = None;
        self.choices.clear();
    }

    /// Start a new set for these exact producer coordinates and viewport.
    pub fn begin(
        &mut self,
        link: crate::PlanarWaterLink,
        world_from_view: Mat4,
        clip_from_view: Mat4,
        extent: UVec2,
    ) {
        self.choices.clear();
        self.owner = Some((link, world_from_view, clip_from_view, extent));
    }

    pub fn len(&self) -> usize {
        self.choices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.choices.is_empty()
    }

    pub fn insert(
        &mut self,
        entity: Entity,
        source: AssetId<Mesh>,
        material: AssetId<crate::StandardMaterial>,
        target: AssetId<Mesh>,
        from: usize,
        to: usize,
        poses: Weak<[Affine3A]>,
    ) {
        if from < to && source != target {
            self.choices.insert(
                entity.into(),
                PlanarChoice {
                    source,
                    target,
                    levels: (from, to),
                    material,
                    poses,
                },
            );
        }
    }

    pub(crate) fn matches(&self, view: &ExtractedView, link: crate::PlanarWaterLink) -> bool {
        view.retained_view_entity.main_entity.id() == link.mirror
            && view.viewport.xy() == UVec2::ZERO
            && self.owner
                == Some((
                    link,
                    view.world_from_view.to_matrix(),
                    view.clip_from_view,
                    view.viewport.zw(),
                ))
    }
}

impl PlanarChoice {
    pub(super) fn current(
        &self,
        entity: MainEntity,
        source: AssetId<Mesh>,
        models: &StaticMeshInstanceBuffers,
    ) -> bool {
        self.source == source
            && models.depth_source(entity).is_some_and(|model| {
                model.mesh == source
                    && model.material == self.material
                    && models.matches_cooked_poses(entity, &self.poses)
            })
    }

    pub(super) fn source_index_count(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Option<u32> {
        let source = ShadowDrawGeometry::get(self.source, meshes, allocator)?;
        let target = ShadowDrawGeometry::get(self.target, meshes, allocator)?;
        let source_count = indexed_count(&source)?;
        let target_count = indexed_count(&target)?;
        shadow_lods::compatible_static_mesh(source.mesh, target.mesh, source_count, target_count)
            .then_some(source_count)
    }
}

/// Resolve both static allocations before any reflected pass draws. Static
/// instance rows bind the vertex span at base zero.
fn indexed_count(geometry: &ShadowDrawGeometry<'_>) -> Option<u32> {
    let mesh = geometry.mesh;
    let index = geometry.index.as_ref()?;
    let RenderMeshBufferInfo::Indexed {
        count,
        index_format,
    } = mesh.buffer_info
    else {
        return None;
    };
    let stride = mesh.layout.0.layout().array_stride;
    let width = match index_format {
        IndexFormat::Uint16 => 2,
        IndexFormat::Uint32 => 4,
    };
    let vertex_end = geometry.vertex.range.start.checked_add(mesh.vertex_count)?;
    let index_end = index.range.start.checked_add(count)?;
    (count != 0
        && mesh.vertex_count != 0
        && stride != 0
        && vertex_end <= geometry.vertex.range.end
        && index_end <= index.range.end
        && u64::from(vertex_end).checked_mul(stride)? <= geometry.vertex.buffer.size()
        && u64::from(index_end) * width <= index.buffer.size())
    .then_some(count)
}
