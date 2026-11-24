//! Keyed readiness of a previously prepared primary C3 rigid opaque stock draw.

use super::*;
use crate::{
    RenderMaterialInstances, ShadowBatchSetKey, ShadowBinKey,
    SpecializedShadowMaterialPipelineCache,
    render::light::{StockShadowQueue, StockShadowQueueResult},
};
use alloc::sync::Arc;
use bevy_camera::visibility::RenderLayers;
use bevy_material::RenderPhaseType;
use bevy_mesh::Mesh3d;
use bevy_render::{
    mesh::MeshMetadataFallbackBuffer,
    render_phase::{BinnedRenderPhaseType, InputUniformIndex},
    view::RenderShadowMapVisibleEntities,
};

/// Warm stock readiness for one retained rigid group in a fixed primary C3 view.
/// The producer separately owns the packed source, exact cooked mesh bytes and atlas.
pub struct WarmOpaqueShadowDraw {
    view: ShadowOverlayView,
    batch: ShadowBatchSetKey,
    bin: ShadowBinKey,
    uniform: InputUniformIndex,
    poses: Weak<[Affine3A]>,
    draw: OpaqueShadowDraw,
    rows: RowInputs,
}

// A previous model binding is reusable only while its owner and all the inputs to
// static_instances::prepare's row/binding key are still current after PrepareAssets.
struct RowInputs {
    model: Arc<()>,
    mesh_generation: u64,
    fallback: BufferId,
    material_group: u32,
    material_slot: u32,
}

impl RowInputs {
    fn current(world: &World, entity: MainEntity, source: OpaqueShadowSource) -> Option<Self> {
        let material = world
            .get_resource::<ErasedRenderAssets<PreparedMaterial>>()?
            .get(source.material.untyped())?;
        if !material.properties.shadows_enabled
            || !matches!(material.properties.alpha_mode, AlphaMode::Opaque)
            || !matches!(
                material.properties.render_phase_type,
                RenderPhaseType::Opaque
            )
        {
            return None;
        }
        Some(Self {
            model: world
                .get_resource::<StaticMeshInstanceBuffers>()?
                .depth_generation(entity)?,
            mesh_generation: world
                .get_resource::<MeshAllocator>()?
                .content_generation()?,
            fallback: world
                .get_resource::<MeshMetadataFallbackBuffer>()?
                .buffer
                .id(),
            material_group: material.binding.group.0,
            material_slot: material.binding.slot.0,
        })
    }

    fn matches(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.model, &current.model)
            && self.mesh_generation == current.mesh_generation
            && self.fallback == current.fallback
            && self.material_group == current.material_group
            && self.material_slot == current.material_slot
    }
}

impl WarmOpaqueShadowDraw {
    /// Observe only the requested stock item's prepared direct bin during warm-up.
    pub fn capture_entity(
        world: &World,
        view: &ShadowOverlayView,
        main: MainEntity,
        render: Entity,
        poses: Weak<[Affine3A]>,
    ) -> Option<Self> {
        let (batch, bin, _) = queue_item(world, view, main, render)?;
        let item = world
            .get_resource::<ViewBinnedRenderPhases<Shadow>>()?
            .get(&view.retained)?
            .prepared_direct_unbatchable(batch, bin, main, render)?;
        Self::capture(world, view, &item, PreparedBinnedItemKind::Unbatchable, poses)
    }

    /// Capture after stock preparation from an actual item in the supplied physical view.
    pub fn capture(
        world: &World,
        view: &ShadowOverlayView,
        item: &Shadow,
        kind: PreparedBinnedItemKind,
        poses: Weak<[Affine3A]>,
    ) -> Option<Self> {
        if kind != PreparedBinnedItemKind::Unbatchable {
            return None;
        }
        let entity = item.main_entity();
        let (batch, bin, uniform) = queue_item(world, view, entity, item.entity())?;
        if batch != item.batch_set_key || bin != item.bin_key {
            return None;
        }
        let stock = ShadowDepthSeedDraws::new(world, view)?;
        let source = stock.source(entity, &poses)?;
        let draw = stock.opaque(item, source)?;
        let rows = RowInputs::current(world, entity, source)?;
        Some(Self {
            view: view.clone(),
            batch,
            bin,
            uniform,
            poses,
            draw,
            rows,
        })
    }

    /// The packed placement owner must name the same ordered model rows.
    pub fn matches_pose_owner(&self, poses: &Weak<[Affine3A]>) -> bool {
        self.poses.ptr_eq(poses)
    }

    /// Physical geometry, bindings and ranges from the original stock observation.
    pub fn observed_draw(&self) -> &OpaqueShadowDraw {
        &self.draw
    }

    pub(in crate::render) fn observed_view(&self) -> &ShadowOverlayView {
        &self.view
    }

    /// Return the current stock source on a subsequent frame with matching queue eligibility,
    /// model, material, geometry and primary cascade layout.
    pub fn current(&self, world: &World, view: &ShadowOverlayView) -> Option<OpaqueShadowSource> {
        let same_layout = ShadowOverlayView {
            frame: view.frame,
            ..self.view.clone()
        };
        if self.view.frame == view.frame || same_layout != *view {
            return None;
        }
        let entity = self.draw.entity;
        let render = self.draw.render_entity;
        let (batch, bin, uniform) = queue_item(world, view, entity, render)?;
        if batch != self.batch || bin != self.bin || uniform != self.uniform {
            return None;
        }
        let stock = ShadowDepthSeedDraws::new(world, view)?;
        let source = stock.source(entity, &self.poses)?;
        if !self
            .rows
            .matches(&RowInputs::current(world, entity, source)?)
        {
            return None;
        }

        // StaticMeshInstanceBuffers owns the actual range used by this tuple.
        // The single direct phase slot is only used to resolve its physical draw.
        let item = Shadow {
            batch_set_key: batch,
            bin_key: bin,
            representative_entity: (render, entity),
            batch_range: self.draw.phase_range.clone(),
            extra_index: PhaseItemExtraIndex::None,
        };
        (stock.opaque(&item, source)? == self.draw).then_some(source)
    }
}

fn queue_item(
    world: &World,
    view: &ShadowOverlayView,
    main: MainEntity,
    render: Entity,
) -> Option<(ShadowBatchSetKey, ShadowBinKey, InputUniformIndex)> {
    if view.retained.subview_index != 3
        || !world
            .get_resource::<StaticMeshShadowLods>()?
            .primary_current(view.view, view.frame)
    {
        return None;
    }
    let LightEntity::Directional {
        light_entity,
        cascade_index: 3,
    } = world.get::<LightEntity>(view.view)?
    else {
        return None;
    };
    let (_, visible) = world
        .get::<RenderShadowMapVisibleEntities>(*light_entity)?
        .subviews
        .get(&view.retained)?;
    if !visible
        .get::<Mesh3d>()?
        .entity_pair_is_visible(render, main)
    {
        return None;
    }
    let specialized = world
        .get_resource::<SpecializedShadowMaterialPipelineCache>()?
        .get(&view.retained)?;
    let queue = StockShadowQueue {
        meshes: world.get_resource::<RenderMeshInstances>()?,
        materials: world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?,
        material_instances: world.get_resource::<RenderMaterialInstances>()?,
        allocator: world.get_resource::<MeshAllocator>()?,
        preprocessing: world.get_resource()?,
    };
    match queue.classify(main, specialized, world.get::<RenderLayers>(view.view)?) {
        StockShadowQueueResult::Ready(
            batch,
            bin,
            uniform,
            BinnedRenderPhaseType::UnbatchableMesh,
        ) => Some((batch, bin, uniform)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_rows_require_current_owner_allocator_and_material_binding() {
        let model = Arc::new(());
        let fallback = BufferId::new();
        let original = || RowInputs {
            model: model.clone(),
            mesh_generation: 8,
            fallback,
            material_group: 1,
            material_slot: 12,
        };
        let saved = original();
        assert!(saved.matches(&original()));
        for changed in [
            RowInputs {
                model: Arc::new(()),
                ..original()
            },
            RowInputs {
                mesh_generation: 9,
                ..original()
            },
            RowInputs {
                fallback: BufferId::new(),
                ..original()
            },
            RowInputs {
                material_group: 2,
                ..original()
            },
            RowInputs {
                material_slot: 13,
                ..original()
            },
        ] {
            assert!(!saved.matches(&changed));
        }
    }
}
