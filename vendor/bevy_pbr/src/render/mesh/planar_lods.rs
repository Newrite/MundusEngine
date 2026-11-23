use super::*;
use bevy_math::{Affine3A, Mat4, UVec2, Vec4Swizzles};
use bevy_render::sync_world::{MainEntity, MainEntityHashMap};
use std::sync::Weak;

#[derive(Clone)]
pub(crate) struct PlanarChoice {
    pub source: AssetId<Mesh>,
    pub target: AssetId<Mesh>,
    pub levels: (usize, usize),
    material: AssetId<crate::StandardMaterial>,
    poses: Weak<[Affine3A]>,
}

/// Current cook-authorized alternatives for a single reflected eye. These weak
/// identities do not admit or retain a mesh allocation.
#[derive(Default, Resource)]
pub struct PlanarMeshLods {
    owner: Option<(crate::PlanarWaterLink, Mat4, Mat4, UVec2)>,
    choices: MainEntityHashMap<PlanarChoice>,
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
        let model = models.depth_source(entity)?;
        (choice.source == source
            && model.mesh == source
            && model.material == choice.material
            && models.matches_cooked_poses(entity, &choice.poses))
        .then_some(choice)
    }
}

impl PlanarChoice {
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
        <DrawMesh as RenderCommand<P>>::Param,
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
        )
    }
}
