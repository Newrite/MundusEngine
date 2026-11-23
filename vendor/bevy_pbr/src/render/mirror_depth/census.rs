use super::*;
use crate::{PreparedMaterial, RenderMaterialInstances};
use bevy_material::AlphaMode;
use bevy_render::erased_render_asset::ErasedRenderAssets;

/// Classify prepared items only on an explicitly requested observation. A timed-out prefix
/// remains useful evidence of that prefix and cannot certify the remainder.
pub(super) fn observe(
    world: &World,
    owner: &PlanarDepthRetention,
    slot: usize,
    view: &ShadowOverlayView,
    phase: &BinnedRenderPhase<Shadow>,
    revision: u64,
) {
    let Some((after, budget)) = owner.census else {
        return;
    };
    let start = Instant::now();
    if start < after || std::mem::replace(&mut owner.bank.lock().unwrap().census_done[slot], true) {
        return;
    }
    let materials = world.get_resource::<RenderMaterialInstances>();
    let prepared = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>();
    let (mut opaque, mut mask, mut other, mut non_mesh, mut missing) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut qualified, mut index_work) = (0u64, 0u128);
    let complete = phase
        .visit_prepared::<core::convert::Infallible>(world, |item, kind| {
            if start.elapsed() >= budget {
                return Ok(false);
            }
            if kind == PreparedBinnedItemKind::NonMesh {
                non_mesh += 1;
            } else {
                let mode = materials
                    .and_then(|m| m.mesh_material(item.main_entity()))
                    .and_then(|m| prepared?.get(m))
                    .map(|m| &m.properties.alpha_mode);
                match mode {
                    Some(AlphaMode::Opaque) => {
                        opaque += 1;
                        if let Some(draw) = qualified_draw(world, view, &item, kind) {
                            qualified += 1;
                            index_work += draw.indices.len() as u128 * draw.instances.len() as u128;
                        }
                    }
                    Some(AlphaMode::Mask(_) | AlphaMode::AlphaToCoverage) => mask += 1,
                    Some(_) => other += 1,
                    None => missing += 1,
                }
            }
            Ok(true)
        })
        .unwrap();
    tracing::info!(frame=view.frame, camera=?view.retained.auxiliary_entity, cascade=view.retained.subview_index,
        revision, complete, opaque, mask, non_mesh, other, missing, qualified, index_work=?index_work,
        batch_bins=phase.batchable_meshes.len(), unbatchable_bins=phase.unbatchable_meshes.len(),
        custom_bins=phase.non_mesh_items.len(), multi_sets=phase.multidrawable_meshes.len(),
        elapsed_us=start.elapsed().as_micros() as u64, "mirror_depth_census");
}
