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

    pub(crate) fn choice(
        &self,
        entity: MainEntity,
        source: AssetId<Mesh>,
        models: &StaticMeshInstanceBuffers,
    ) -> Option<&PlanarChoice> {
        let choice = self.choices.get(&entity)?;
        choice.current(entity, source, models).then_some(choice)
    }
}

impl PlanarChoice {
    pub(super) fn current(
        &self,
        entity: MainEntity,
        source: AssetId<Mesh>,
        models: &StaticMeshInstanceBuffers,
    ) -> bool {
        self.source == source && models.depth_source(entity).is_some_and(|model| {
            model.mesh == source && model.material == self.material &&
                models.matches_cooked_poses(entity, &self.poses)
        })
    }

    pub(crate) fn geometry<'a>(
        &self,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let source = meshes.get(self.source)?;
        let target = ShadowDrawGeometry::get(self.target, meshes, allocator)?;
        let RenderMeshBufferInfo::Indexed {
            count: source_count,
            ..
        } = source.buffer_info
        else {
            return None;
        };
        let RenderMeshBufferInfo::Indexed { count, .. } = target.mesh.buffer_info else {
            return None;
        };
        shadow_lods::compatible_static_mesh(source, target.mesh, source_count, count)
            .then_some(target)
    }
}

/// Called only by the checked color recording, never by an ordinary camera phase.
pub(crate) struct DrawPlanarMesh;
impl<P: PhaseItem> RenderCommand<P> for DrawPlanarMesh {
    type Param = (
        MeshGeometryParams,
        SRes<PlanarMeshLods>,
        SRes<StaticMeshInstanceBuffers>,
    );
    type ViewQuery = (
        Has<PreprocessBindGroups>,
        &'static ExtractedView,
        &'static crate::PlanarWaterCapture,
    );
    type ItemQuery = ();
    fn render<'w>(
        item: &P,
        (preprocess, view, capture): ROQueryItem<Self::ViewQuery>,
        _: Option<()>,
        (params, lods, models): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        if !lods.matches(view, capture.0) {
            return RenderCommandResult::Skip;
        }
        DrawMesh::render_geometry(
            item,
            preprocess,
            params,
            pass,
            |source, meshes, allocator, _| {
                lods.choice(item.main_entity(), source, &models)?
                    .geometry(meshes, allocator)
            },
            |_, _, _| {},
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct IndexedOperands {
    pub start: u32,
    pub end: u32,
    pub base: u32,
    pub vertex: (BufferId, u64),
    pub index: (BufferId, IndexFormat),
}

pub(crate) fn indexed_operands(
    meshes: &RenderAssets<RenderMesh>,
    allocator: &MeshAllocator,
    mesh: AssetId<Mesh>,
    static_model: bool,
) -> Result<IndexedOperands, &'static str> {
    let prepared = meshes.get(mesh).ok_or("render mesh")?;
    let RenderMeshBufferInfo::Indexed {
        count,
        index_format,
    } = prepared.buffer_info
    else {
        return Err("nonindexed color mesh");
    };
    let vertex = allocator
        .mesh_vertex_slice(&mesh)
        .ok_or("current vertex slice")?;
    let index = allocator
        .mesh_index_slice(&mesh)
        .ok_or("current index slice")?;
    let stride = prepared.layout.0.layout().array_stride;
    let index_width = match index_format {
        IndexFormat::Uint16 => 2,
        IndexFormat::Uint32 => 4,
    };
    let vertex_end = vertex
        .range
        .start
        .checked_add(prepared.vertex_count)
        .ok_or("vertex count")?;
    let index_end = index.range.start.checked_add(count).ok_or("index count")?;
    if count == 0
        || prepared.vertex_count == 0
        || stride == 0
        || vertex_end > vertex.range.end
        || index_end > index.range.end
        || u64::from(vertex_end)
            .checked_mul(stride)
            .is_none_or(|end| end > vertex.buffer.size())
        || u64::from(index_end) * index_width > index.buffer.size()
    {
        return Err("current mesh slice bounds");
    }
    let (base, vertex_offset) = if static_model {
        (0, u64::from(vertex.range.start) * stride)
    } else {
        (
            i32::try_from(vertex.range.start).map_err(|_| "base vertex")? as u32,
            0,
        )
    };
    Ok(IndexedOperands {
        start: index.range.start,
        end: index_end,
        base,
        vertex: (vertex.buffer.id(), vertex_offset),
        index: (index.buffer.id(), index_format),
    })
}
