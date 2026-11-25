//! Conservative raster bounds for the ordinary residual of a mixed local layer.
//! GPU culling may remove candidates. Every candidate it could keep is included.
use crate::{
    LightEntity, LocalShadowGroupCommands, MeshInputUniform, MeshUniform, PrepassPipeline,
    RenderMaterialInstances, RenderMeshInstances, Shadow, SpecializedShadowMaterialPipelineCache,
    StandardMaterial, StaticMeshInstanceBuffers,
    render::{
        light::{StockShadowQueue, StockShadowQueueResult},
        shadow_tile_overlay::{stock_rigid_depth_pipeline, uses_cooked_positions},
    },
};
use bevy_camera::visibility::RenderLayers;
use bevy_ecs::prelude::*;
use bevy_math::{Affine3, Affine3Ext as _, DMat4, DVec2, DVec3, DVec4, Mat4, UVec2, Vec3};
use bevy_render::{
    batching::gpu_preprocessing::BatchedInstanceBuffers,
    camera::TemporalJitter,
    mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
    occlusion_culling::OcclusionCulling,
    render_asset::RenderAssets,
    render_phase::{BinnedRenderPhase, BinnedRenderPhaseType},
    render_resource::PipelineCache,
    view::{ExtractedView, NoIndirectDrawing},
};
use core::any::TypeId;

pub(super) fn residual_rect(
    world: &World,
    entity: Entity,
    view: &ExtractedView,
    phase: &BinnedRenderPhase<Shadow>,
) -> Option<[u32; 4]> {
    // This limits proof work. Larger phases retain their complete restore.
    const MAX_CANDIDATES: usize = 16;
    if !matches!(
        world.get::<LightEntity>(entity)?,
        LightEntity::Point { .. } | LightEntity::Spot { .. }
    ) || world.get::<NoIndirectDrawing>(entity).is_some()
        || world.get::<OcclusionCulling>(entity).is_some()
        || world.get::<TemporalJitter>(entity).is_some()
        || view.invert_culling
        || view.clip_from_world.is_some()
        || view.viewport.x != 0
        || view.viewport.y != 0
        || view.viewport.z == 0
        || view.viewport.w == 0
    {
        return None;
    }
    // Match prepare_view_uniforms, including the f32 multiplication before upload.
    let clip = view.clip_from_view * view.world_from_view.to_matrix().inverse();
    let size = UVec2::new(view.viewport.z, view.viewport.w);
    let instances = world.get_resource::<RenderMeshInstances>()?;
    if !matches!(instances, RenderMeshInstances::GpuBuilding(_)) {
        return None;
    }
    let allocator = world.get_resource::<MeshAllocator>()?;
    let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
    let uniforms = world.get_resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>()?;
    let pipelines = world.get_resource::<PipelineCache>()?;
    let shader = world
        .get_resource::<PrepassPipeline>()?
        .default_prepass_shader
        .id();
    let commands = world.get_resource::<LocalShadowGroupCommands>()?;
    let groups = world.get_resource::<StaticMeshInstanceBuffers>()?;
    let specialized = world
        .get_resource::<SpecializedShadowMaterialPipelineCache>()?
        .get(&view.retained_view_entity)?;
    let layers = world.get::<RenderLayers>(entity)?;
    let materials = world.get_resource::<RenderMaterialInstances>()?;
    let queue = StockShadowQueue {
        meshes: instances,
        materials: world.get_resource()?,
        material_instances: materials,
        allocator,
        preprocessing: world.get_resource()?,
    };
    let candidate = |batch: &crate::ShadowBatchSetKey, bin: &crate::ShadowBinKey, main, input| {
        // The indirect stock tuple uses the shared slab and ordinary model rows.
        let StockShadowQueueResult::Ready(current_batch, current_bin, current_input, kind) =
            queue.classify(main, specialized, layers)
        else {
            return None;
        };
        if &current_batch != batch
            || &current_bin != bin
            || current_input != input
            || !matches!(
                kind,
                BinnedRenderPhaseType::MultidrawableMesh | BinnedRenderPhaseType::BatchableMesh
            )
            || groups.contains_group(main)
            || commands.direct(batch.draw_function).is_none()
            || materials.mesh_material(main)?.type_id() != TypeId::of::<StandardMaterial>()
        {
            return None;
        }
        let mesh = instances.mesh_asset_id(main)?;
        let geometry = meshes.get(mesh)?;
        let descriptor = pipelines.get_render_pipeline_descriptor(batch.pipeline);
        if !stock_rigid_depth_pipeline(descriptor, shader)
            || !uses_cooked_positions(descriptor, &geometry.layout.0)
        {
            return None;
        }
        let positions = meshes.uploaded_position_bounds(mesh, allocator)?;
        let row = uniforms.current_input_buffer.get(input.0)?;
        let vertices = allocator.mesh_vertex_slice(&mesh)?.range;
        if row.first_vertex_index != vertices.start
            || row.current_skin_index != u32::MAX
            || row.morph_descriptor_index != u32::MAX
            || geometry.vertex_count > vertices.end.checked_sub(vertices.start)?
        {
            return None;
        }
        match geometry.buffer_info {
            RenderMeshBufferInfo::Indexed { count, .. } => {
                let indices = allocator.mesh_index_slice(&mesh)?.range;
                if row.first_index_index != indices.start
                    || row.index_count != count
                    || count > indices.end.checked_sub(indices.start)?
                {
                    return None;
                }
            }
            RenderMeshBufferInfo::NonIndexed => {
                if row.index_count != geometry.vertex_count {
                    return None;
                }
            }
        }
        project(
            clip,
            Mat4::from(Affine3::from_transpose(row.world_from_local)),
            positions,
            size,
        )
    };
    let mut min = size;
    let mut max = UVec2::ZERO;
    let count = phase.visit_indirect_mesh_inputs(MAX_CANDIDATES, |batch, bin, main, input| {
        let Some((lo, hi)) = candidate(batch, bin, main, input) else {
            return false;
        };
        if lo.x < hi.x && lo.y < hi.y {
            min = min.min(lo);
            max = max.max(hi);
        }
        true
    })?;
    (count != 0 && min.x < max.x && min.y < max.y)
        .then(|| [min.x, min.y, max.x - min.x, max.y - min.y])
}

// Enclose shader dot products with f32 rounding at both transforms. The
// magnitude sum covers cancellation between world and light translations.
fn transform_box(matrix: DMat4, center: DVec3, half: DVec3) -> Option<(DVec4, DVec4)> {
    let magnitude = (center.abs() + half).extend(1.);
    let mut midpoint = DVec4::ZERO;
    let mut radius = DVec4::ZERO;
    for axis in 0..4 {
        let row = matrix.row(axis);
        let scale = row.abs().dot(magnitude);
        if !scale.is_finite() || scale >= f64::from(f32::MAX) * 0.5 {
            return None;
        }
        midpoint[axis] = row.dot(center.extend(1.));
        radius[axis] =
            row.truncate().abs().dot(half) + (1. + scale) * (8. * f64::from(f32::EPSILON));
    }
    Some((midpoint, radius))
}

fn project(clip: Mat4, model: Mat4, (lo, hi): (Vec3, Vec3), size: UVec2) -> Option<(UVec2, UVec2)> {
    if !lo.is_finite() || !hi.is_finite() || !lo.cmple(hi).all() {
        return None;
    }
    let lo = lo.as_dvec3();
    let hi = hi.as_dvec3();
    let (world, spread) = transform_box(model.as_dmat4(), (lo + hi) * 0.5, (hi - lo) * 0.5)?;
    let (center, radius) = transform_box(clip.as_dmat4(), world.truncate(), spread.truncate())?;
    let low = center - radius;
    let high = center + radius;
    // Perspective division and reverse-Z near clipping must be valid across the box.
    if low.w <= 0. || low.w <= high.z {
        return None;
    }
    let limits = |lo: f64, hi: f64| ((lo / low.w).min(lo / high.w), (hi / low.w).max(hi / high.w));
    let (left, right) = limits(low.x, high.x);
    let (bottom, top) = limits(low.y, high.y);
    let size = size.as_dvec2();
    let pixel = |ndc: DVec2| (DVec2::ONE + ndc) * (0.5 * size);
    // Round outward and cover subpixel rasterization at the primitive boundary.
    let a = (pixel(DVec2::new(left, -top)).floor() - DVec2::ONE).clamp(DVec2::ZERO, size);
    let b = (pixel(DVec2::new(right, -bottom)).ceil() + DVec2::ONE).clamp(DVec2::ZERO, size);
    Some((a.as_uvec2(), b.as_uvec2()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ShadowBatchSetKey, ShadowBinKey};
    use bevy_asset::AssetId;
    use bevy_mesh::Mesh;
    use bevy_render::{
        batching::gpu_preprocessing::GpuPreprocessingMode,
        render_phase::{
            BinnedRenderPhaseType, DrawFunctionId, InputUniformIndex, ViewBinnedRenderPhases,
        },
        render_resource::CachedRenderPipelineId,
        sync_world::MainEntity,
        view::RetainedViewEntity,
    };

    #[test]
    fn full_indirect_candidate_roster_survives_swap_removal_and_denies_partial_proof() {
        let mut world = World::new();
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        let retained = RetainedViewEntity::new(world.spawn_empty().id().into(), None, 4);
        phases.prepare_for_new_frame(retained, GpuPreprocessingMode::Culling);
        let phase = phases.get_mut(&retained).unwrap();
        let batch = ShadowBatchSetKey {
            pipeline: CachedRenderPipelineId::INVALID,
            draw_function: DrawFunctionId(0),
            material_bind_group_index: None,
            slabs: Default::default(),
        };
        let bin = ShadowBinKey {
            asset_id: AssetId::<Mesh>::default().untyped(),
        };
        let ids: [MainEntity; 5] = core::array::from_fn(|_| world.spawn_empty().id().into());
        for (i, &main) in ids.iter().enumerate() {
            phase.add(
                batch.clone(),
                bin.clone(),
                (Entity::PLACEHOLDER, main),
                InputUniformIndex(i as u32 + 14),
                BinnedRenderPhaseType::MultidrawableMesh,
            );
        }
        phase.remove(ids[1]);
        let mut seen = Vec::new();
        assert_eq!(
            phase.visit_indirect_mesh_inputs(4, |_, _, main, input| {
                seen.push((main, input.0));
                true
            }),
            Some(4)
        );
        assert_eq!(seen, [0, 4, 2, 3].map(|i| (ids[i], i as u32 + 14)));
        assert!(
            phase
                .visit_indirect_mesh_inputs(3, |_, _, _, _| unreachable!())
                .is_none()
        );
        assert!(
            phase
                .visit_indirect_mesh_inputs(4, |_, _, main, _| main != ids[3])
                .is_none()
        );
        phase.add(
            batch,
            bin,
            (Entity::PLACEHOLDER, ids[1]),
            InputUniformIndex(21),
            BinnedRenderPhaseType::UnbatchableMesh,
        );
        assert!(
            phase
                .visit_indirect_mesh_inputs(5, |_, _, _, _| unreachable!())
                .is_none()
        );
    }

    #[test]
    fn local_rect_contains_rasterized_extrema_after_translation_and_rotation() {
        use bevy_math::Quat;
        let size = UVec2::splat(2048);
        let bounds = (
            Vec3::new(-0.135, -0.165, -0.12),
            Vec3::new(0.135, 0.165, 0.12),
        );
        let offset = Vec3::new(9000., 700., 3561.);
        let clip =
            Mat4::perspective_infinite_reverse_rh(1.15, 1., 0.1) * Mat4::from_translation(-offset);
        let model = Mat4::from_scale_rotation_translation(
            Vec3::new(-1., 1.2, 1.1),
            Quat::from_rotation_y(0.6),
            offset + Vec3::new(1., -0.3, -5.),
        );
        let (min, max) = project(clip, model, bounds, size).unwrap();
        assert!(min.cmplt(max).all());
        assert!((max - min).max_element() < size.x / 4);
        for bits in 0..8 {
            let p = Vec3::from_array(core::array::from_fn(|i| {
                if bits & (1 << i) == 0 {
                    bounds.0[i]
                } else {
                    bounds.1[i]
                }
            }));
            let h = clip * (model * p.extend(1.));
            let px = (1. + h.x / h.w) * 0.5 * size.x as f32;
            let py = (1. - h.y / h.w) * 0.5 * size.y as f32;
            assert!((min.x as f32..max.x as f32).contains(&px));
            assert!((min.y as f32..max.y as f32).contains(&py));
        }
        let lens = Mat4::perspective_infinite_reverse_rh(1.15, 1., 0.1);
        assert!(
            project(
                lens,
                Mat4::from_translation(Vec3::new(0., 0., -0.11)),
                bounds,
                size
            )
            .is_none()
        );
        assert!(project(lens, Mat4::IDENTITY, (Vec3::NAN, Vec3::ONE), size).is_none());
    }
}
