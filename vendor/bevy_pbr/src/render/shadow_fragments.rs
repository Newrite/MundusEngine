use crate::{
    CompactShadowGeometry, CompactShadowLayout, DrawPrepass, DrawShadowMesh, PairedShadowCards,
    PreparedMaterial, RenderMaterialInstances, Shadow, ShadowOverlayView, StandardMaterial,
};
use bevy_ecs::prelude::*;
use bevy_material::AlphaMode;
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    render_phase::{
        BinnedRenderPhase, BinnedRenderPhaseType, DrawFunctions, FragmentClasses, FragmentCounts,
    },
    render_resource::{CachedRenderPipelineId, PipelineCache, QuerySet},
    renderer::RenderContext,
};
use std::{any::TypeId, collections::HashMap};

/// Sparse, functional measurement. An absent or unmatched request does no phase inspection.
#[derive(Resource)]
pub struct ShadowFragmentProbe {
    pub frame: u32,
    pub eye: Entity,
    pub cascade: u32,
    pub begin: fn(
        &World,
        &ShadowOverlayView,
        [u32; 4],
        Option<u64>,
        bool,
        Option<&'static str>,
    ) -> Option<QuerySet>,
    pub finish: fn(&World, &ShadowOverlayView, FragmentCounts, bool, &mut RenderContext),
}

impl ShadowFragmentProbe {
    pub(super) fn matches(&self, view: &ShadowOverlayView) -> bool {
        self.frame == view.frame
            && self.cascade == view.retained.subview_index
            && view
                .retained
                .auxiliary_entity
                .is_some_and(|eye| eye.id() == self.eye)
    }
}

/// All members of any masked batch must agree on the material class. The actual
/// issued pipeline must be its stock pipeline or an independently prepared variant.
pub(super) fn classes(world: &World, phase: &BinnedRenderPhase<Shadow>) -> Option<FragmentClasses> {
    const MAX_INSPECTED: usize = 262144;
    let cache = world.get_resource::<PipelineCache>()?;
    let materials = world.get_resource::<RenderMaterialInstances>()?;
    let prepared = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?;
    let stock = world
        .get_resource::<DrawFunctions<Shadow>>()?
        .read()
        .get_id::<DrawPrepass<DrawShadowMesh>>()?;
    let mut keys: HashMap<CachedRenderPipelineId, bool> = HashMap::new();
    for (entity, key) in phase.queued_member_bins(MAX_INSPECTED)? {
        let id = key.batch_set_key.pipeline;
        let mask = keys.entry(id).or_insert(true);
        if !*mask {
            continue;
        }
        let desc = cache.get_render_pipeline_descriptor(id);
        if desc.fragment.is_none() {
            *mask = false;
            continue;
        }
        *mask = key.phase_type != BinnedRenderPhaseType::NonMesh
            && key.batch_set_key.draw_function == stock
            && materials
                .mesh_material(entity)
                .filter(|id| id.type_id() == TypeId::of::<StandardMaterial>())
                .and_then(|id| prepared.get(id))
                .is_some_and(|mat| {
                    matches!(mat.properties.alpha_mode, AlphaMode::Mask(_))
                        && key.batch_set_key.material_bind_group_index == Some(mat.binding.group.0)
                });
    }
    let cards = world.get_resource::<PairedShadowCards>();
    let compact = world.get_resource::<CompactShadowGeometry>();
    let mut classes = FragmentClasses::default();
    for (stock, mask) in keys {
        if let Some(opaque) = compact
            .and_then(|c| c.prepared_opaque_caster_variant(stock))
            .and_then(|id| cache.get_render_pipeline(id))
        {
            classes.certify(opaque.id(), false);
        }
        let candidates = [
            Some(stock),
            cards.and_then(|c| c.cached_variant(stock)),
            compact.and_then(|c| c.prepared_variant(stock, CompactShadowLayout::Position)),
            compact.and_then(|c| c.prepared_variant(stock, CompactShadowLayout::PositionUv)),
        ];
        for id in candidates.into_iter().flatten() {
            let Some(pipeline) = cache.get_render_pipeline(id) else {
                continue;
            };
            let desc = cache.get_render_pipeline_descriptor(id);
            if desc.fragment.is_none() {
                classes.certify(pipeline.id(), false);
            } else if mask
                && desc.fragment.as_ref().is_some_and(|f| {
                    f.targets.is_empty()
                        && f.shader
                            .path()
                            .is_some_and(|p| p.path().ends_with("bevy_pbr/render/pbr_prepass.wesl"))
                        && f.shader_defs.contains(&"MAY_DISCARD".into())
                        && !desc.multisample.alpha_to_coverage_enabled
                })
            {
                classes.certify(pipeline.id(), true);
            }
        }
    }
    Some(classes)
}
