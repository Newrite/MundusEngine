//! Optional main C3 refinement for a bounded, current opaque caster roster.

use super::{Candidates, StaticMeshShadowLods};
use crate::config::NearReceiverShadowRefinement;
use bevy::{
    diagnostic::FrameCount,
    math::Affine3A,
    pbr::{ExtractedDirectionalLight, LightEntity, ShadowOverlayView, WarmOpaqueShadowDraw},
    platform::collections::HashSet,
    prelude::*,
    render::view::RetainedViewEntity,
};
use std::sync::Weak;

pub(in crate::render) struct NearCaster {
    pub(crate) main: Entity,
    pub(crate) render: Entity,
    pub(crate) mesh: AssetId<Mesh>,
    pub(crate) material: AssetId<StandardMaterial>,
    pub(crate) poses: Weak<[Affine3A]>,
    pub(crate) instances: u32,
    pub(crate) scale: f64,
}

#[derive(Resource)]
pub(in crate::render) struct NearReceiverRefinement {
    pub(crate) policy: NearReceiverShadowRefinement,
    pub(crate) frame: u32,
    pub(crate) view: Option<RetainedViewEntity>,
    pub(crate) clip: [u32; 16],
    pub(crate) size: u32,
    // Authored main-world bias, before Bevy's directional-light extraction.
    pub(crate) bias: [u32; 2],
    pub(crate) texel: f32,
    pub(crate) elevation: f32,
    pub(crate) ready_meshes: HashSet<AssetId<Mesh>>,
    pub(crate) casters: Vec<NearCaster>,
}

impl NearReceiverRefinement {
    pub(super) fn new(policy: NearReceiverShadowRefinement) -> Self {
        Self {
            policy,
            frame: 0,
            view: None,
            clip: [0; 16],
            size: 0,
            bias: [0; 2],
            texel: 0.,
            elevation: 0.,
            ready_meshes: HashSet::default(),
            casters: Vec::new(),
        }
    }

    fn mismatch(&self, view: &ShadowOverlayView) -> Option<&'static str> {
        let [depth, normal] = self.bias;
        // Bevy's extract_lights scales directional normal bias for the diagonal.
        let normal = f32::from_bits(normal) * std::f32::consts::SQRT_2;
        if self.view.is_none() {
            Some("missing_receiver_footprint")
        } else if self.frame != view.frame || self.view != Some(view.retained) {
            Some("receiver_frame_or_view_mismatch")
        } else if self.clip != view.clip_from_world || view.size != [self.size; 2] {
            Some("receiver_layout_mismatch")
        } else if [depth, normal.to_bits()] != [view.depth_bias, view.normal_bias] {
            Some("receiver_bias_mismatch")
        } else {
            None
        }
    }
}

pub(super) fn prepare(world: &mut World) {
    // Leave the current broad map installed during proof construction.
    let choices = world.resource::<StaticMeshShadowLods>();
    let refinement = world.resource::<NearReceiverRefinement>();
    let candidates = world.resource::<Candidates>();
    let stock_view = choices.prepared_view();
    let capture = candidates
        .capture_frame
        .map(|mesh_frame| (mesh_frame, world.resource::<FrameCount>().0));
    let mut counts = AdmissionCounts {
        nominated: refinement.casters.len(),
        ..default()
    };
    let report = |status: &str, counts: &AdmissionCounts| {
        if let Some((frame, app_frame)) = capture {
            info!(
                frame,
                nominated = counts.nominated,
                admitted = counts.admitted,
                added_index_references = counts.added_index_references,
                app_frame,
                view = ?stock_view,
                status = %status,
                fitting_groups = counts.fitting_groups,
                proved_groups = counts.proved_groups,
                "main C3 near receiver refinement"
            );
        }
    };
    let Some(view) = stock_view.and_then(|eye| ShadowOverlayView::current(world, eye)) else {
        return report("missing_stock_view", &counts);
    };
    if let Some(reason) = refinement.mismatch(&view) {
        return report(reason, &counts);
    }
    let Some(LightEntity::Directional {
        light_entity,
        cascade_index: 3,
    }) = world.get::<LightEntity>(view.view)
    else {
        return report("wrong_cascade", &counts);
    };
    if !world
        .get::<ExtractedDirectionalLight>(*light_entity)
        .is_some_and(|light| {
            light.shadow_maps_enabled
                && !light.occlusion_culling
                && light.soft_shadow_size.is_none()
        })
    {
        return report("unsupported_stock_light", &counts);
    }
    let mut proposals = Vec::new();
    for group in &refinement.casters {
        let Some(asset) = candidates
            .resident
            .iter()
            .find(|asset| asset.levels.iter().any(|(_, mesh, _)| *mesh == group.mesh))
        else {
            continue;
        };
        let fallback = choices.effective_candidate(group.mesh);
        let limit = f64::from(refinement.texel)
            * f64::from(refinement.elevation)
            * f64::from(candidates.policy.max_error_texels);
        let targets = fitting_refinements(&asset.levels, fallback, group.scale, limit)
            .filter(|&target| candidates.compatible_materials(group.mesh, target))
            .collect::<Vec<_>>();
        if targets.is_empty() {
            continue;
        }
        counts.fitting_groups += 1;
        let Some(proof) = WarmOpaqueShadowDraw::capture_entity(
            world,
            &view,
            group.main.into(),
            group.render,
            group.poses.clone(),
        ) else {
            continue;
        };
        let draw = proof.observed_draw();
        if draw.mesh != group.mesh
            || draw.material != group.material
            || draw.effective_mesh != fallback
            || draw.instances.len() != group.instances as usize
        {
            continue;
        }
        proposals.push((proof, targets));
    }
    counts.proved_groups = proposals.len();
    let mut group_allowance = refinement.policy.max_groups.get();
    let mut index_allowance = refinement.policy.max_added_index_references.get();
    let start = (group_allowance, index_allowance);
    world.resource_scope(|world, mut choices: Mut<StaticMeshShadowLods>| {
        let meshes = world
            .resource::<bevy::render::render_asset::RenderAssets<bevy::render::mesh::RenderMesh>>();
        let allocator = world.resource::<bevy::render::mesh::allocator::MeshAllocator>();
        for (proof, targets) in proposals {
            if group_allowance == 0 || index_allowance == 0 {
                break;
            }
            for target in targets {
                if let Some(cost) = choices.try_insert_opaque_group_refinement(
                    &proof,
                    target,
                    index_allowance,
                    meshes,
                    allocator,
                ) {
                    group_allowance -= 1;
                    index_allowance -= cost;
                    break;
                }
            }
        }
    });
    counts.admitted = start.0 - group_allowance;
    counts.added_index_references = start.1 - index_allowance;
    report("prepared", &counts);
}

#[derive(Default)]
struct AdmissionCounts {
    nominated: usize,
    fitting_groups: usize,
    proved_groups: usize,
    admitted: u32,
    added_index_references: u64,
}

fn fitting_refinements(
    levels: &[(usize, AssetId<Mesh>, f32)],
    fallback: AssetId<Mesh>,
    scale: f64,
    limit: f64,
) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
    let valid = scale.is_finite() && scale > 0. && limit.is_finite() && limit > 0.;
    let fits =
        move |error: f32| error.is_finite() && error >= 0. && f64::from(error) * scale <= limit;
    let refine = levels.iter().find_map(|&(level, mesh, error)| {
        (mesh == fallback && error.is_finite() && error >= 0. && valid && !fits(error))
            .then_some(level)
    });
    levels.iter().filter_map(move |&(level, mesh, error)| {
        (refine.is_some_and(|fallback| level < fallback) && fits(error)).then_some(mesh)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_footprint_requires_bevys_extracted_directional_bias() {
        let mut refinement = NearReceiverRefinement::new(NearReceiverShadowRefinement {
            receiver_depth_m: [950., 1200.],
            max_groups: std::num::NonZeroU32::MIN,
            max_added_index_references: std::num::NonZeroU64::MIN,
        });
        let retained = RetainedViewEntity::new(
            Entity::PLACEHOLDER.into(),
            Some(Entity::PLACEHOLDER.into()),
            3,
        );
        refinement.frame = 7;
        refinement.view = Some(retained);
        refinement.size = 2048;
        refinement.bias = [0.02_f32.to_bits(), 1.8_f32.to_bits()];
        let mut view = ShadowOverlayView {
            view: Entity::PLACEHOLDER,
            retained,
            frame: 7,
            stock_texture: bevy::render::render_resource::TextureId::new(),
            layer: 3,
            light_index: 0,
            size: [2048; 2],
            clip_from_world: [0; 16],
            depth_bias: 0.02_f32.to_bits(),
            normal_bias: 1.8_f32.to_bits(),
        };
        assert_eq!(refinement.mismatch(&view), Some("receiver_bias_mismatch"));
        view.normal_bias = (1.8_f32 * std::f32::consts::SQRT_2).to_bits();
        assert_eq!(refinement.mismatch(&view), None);
        view.depth_bias = 0.03_f32.to_bits();
        assert_eq!(refinement.mismatch(&view), Some("receiver_bias_mismatch"));
        view.frame = 8;
        assert_eq!(
            refinement.mismatch(&view),
            Some("receiver_frame_or_view_mismatch")
        );
    }

    #[test]
    fn an_unfit_ready_tier_does_not_replace_the_coarse_fallback() {
        let [coarse, middle] = [1, 2].map(|id| AssetId::Uuid {
            uuid: bevy::asset::uuid::Uuid::from_u128(id),
        });
        let levels = [(2, coarse, 2.), (1, middle, 0.75)];
        assert!(
            fitting_refinements(&levels, coarse, 2., 1.)
                .next()
                .is_none()
        );
        assert_eq!(
            fitting_refinements(&levels, coarse, 1., 1.).next(),
            Some(middle)
        );
        assert!(
            fitting_refinements(&levels, coarse, 1., 3.)
                .next()
                .is_none()
        );
        assert!(
            fitting_refinements(&levels, middle, 1., 0.5)
                .next()
                .is_none()
        );
    }
}
