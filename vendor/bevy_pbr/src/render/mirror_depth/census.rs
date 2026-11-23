use super::*;
use crate::{
    PreparedMaterial, RenderMaterialInstances, StandardMaterial,
    opaque_snapshot::planar_donors::observe_receiver_queue,
};
use bevy_material::AlphaMode;
use bevy_render::erased_render_asset::ErasedRenderAssets;
use std::any::TypeId;

/// Classify prepared items only on an explicitly requested observation. A timed-out prefix
/// remains useful evidence of that prefix and cannot certify the remainder.
pub(in crate::render) fn observe_stock(
    world: &World,
    entity: Entity,
    mirror: MirrorView<'_>,
    subview: u32,
    phase: &BinnedRenderPhase<Shadow>,
) -> Option<(ShadowOverlayView, u64)> {
    let (render_camera, capture, owner, bindings, camera, ..) = mirror;
    let Census {
        after,
        mut budget,
        receiver_material: (material_type, material_name),
    } = owner.census?;
    let start = Instant::now();
    if start < after || !matches!(subview, 2 | 3) {
        return None;
    }
    let slot = (subview - 2) as usize;
    let mut bank = owner.bank.lock().unwrap();
    if bank.census_done[slot] {
        return None;
    }
    let view = ShadowOverlayView::current(world, entity)?;
    if view.retained.subview_index != subview
        || view.retained.auxiliary_entity != Some(camera.retained_view_entity.main_entity)
        || camera.retained_view_entity.main_entity.id() != capture.0.mirror
        || bindings.directional_light_depth_texture.id() != view.stock_texture
    {
        return None;
    }
    bank.census_done[slot] = true;
    drop(bank);
    if slot == 0 {
        let result = observe_receiver_queue(
            world,
            render_camera,
            camera,
            capture.0.revision,
            material_type,
            |extraction_elapsed| start.elapsed() < budget.saturating_sub(extraction_elapsed),
        );
        budget = budget.saturating_sub(result.extraction_elapsed);
        tracing::info!(
            frame = view.frame,
            camera = capture.0.mirror.to_bits(),
            revision = capture.0.revision,
            complete = result.complete,
            material_name,
            selected = result.selected,
            standard = result.standard,
            other = result.other,
            missing = result.missing,
            advisory_bounded = result.advisory_bounded,
            advisory_authored_bounds = ?result.advisory_authored_bounds,
            extraction_us = result.extraction_elapsed.as_micros() as u64,
            elapsed_us = start.elapsed().as_micros() as u64,
            "mirror_receiver_census"
        );
    }
    let materials = world.get_resource::<RenderMaterialInstances>();
    let prepared = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>();
    let (mut opaque, mut mask, mut other, mut non_mesh, mut missing) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut standard_opaque, mut standard_mask) = (0u64, 0u64);
    let (mut batchable_items, mut unbatchable_items) = (0u64, 0u64);
    let (mut qualified, mut index_work) = (0u64, 0u128);
    let complete = phase
        .visit_prepared::<core::convert::Infallible>(world, |item, kind| {
            if start.elapsed() >= budget {
                return Ok(false);
            }
            match kind {
                PreparedBinnedItemKind::Batchable => batchable_items += 1,
                PreparedBinnedItemKind::Unbatchable => unbatchable_items += 1,
                PreparedBinnedItemKind::NonMesh => non_mesh += 1,
            }
            if kind == PreparedBinnedItemKind::NonMesh {
                return Ok(true);
            }
            let mode = materials
                .and_then(|m| m.mesh_material(item.main_entity()))
                .and_then(|id| {
                    let standard = id.type_id() == TypeId::of::<StandardMaterial>();
                    Some((standard, &prepared?.get(id)?.properties.alpha_mode))
                });
            match mode {
                Some((standard, AlphaMode::Opaque)) => {
                    opaque += 1;
                    standard_opaque += u64::from(standard);
                    if standard && let Some(draw) = qualified_draw(world, &view, &item, kind) {
                        qualified += 1;
                        index_work += draw.indices.len() as u128 * draw.instances.len() as u128;
                    }
                }
                Some((standard, AlphaMode::Mask(_) | AlphaMode::AlphaToCoverage)) => {
                    mask += 1;
                    standard_mask += u64::from(standard);
                }
                Some(_) => other += 1,
                None => missing += 1,
            }
            Ok(true)
        })
        .unwrap();
    let donors = world
        .get_resource::<crate::PlanarShadowFootprints>()
        .map(|footprints| footprints.donor_report);
    tracing::info!(frame=view.frame, shadow_view=view.view.to_bits(), camera=capture.0.mirror.to_bits(),
        cascade=view.retained.subview_index, revision=capture.0.revision,
        complete, opaque, standard_opaque, mask, standard_mask, other, missing, qualified, index_work=?index_work,
        batchable_items, unbatchable_items, non_mesh,
        batch_bins=phase.batchable_meshes.len(), unbatchable_bins=phase.unbatchable_meshes.len(),
        custom_bins=phase.non_mesh_items.len(), multi_sets=phase.multidrawable_meshes.len(),
        donors=?donors,
        elapsed_us=start.elapsed().as_micros() as u64, "mirror_depth_census");
    Some((view, capture.0.revision))
}
