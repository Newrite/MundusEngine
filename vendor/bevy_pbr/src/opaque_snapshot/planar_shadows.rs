use super::{
    PlanarBinding, PlanarWaterCapture, PlanarWaterReceiver,
    planar_shadow_bounds::{Footprint, ReceiverSlice},
};
use crate::{ExtractedDirectionalLight, LightEntity, ViewLightEntities, ViewShadowBindings};
use bevy_camera::MainPassResolutionOverride;
use bevy_ecs::{
    entity::{ContainsEntity, EntityHashMap},
    prelude::*,
};
use bevy_light::{ShadowFilteringMethod, TransmittedShadowReceiver, VolumetricFog};
use bevy_math::{UVec2, Vec4Swizzles};
use bevy_render::{
    Extract, RenderApp,
    camera::TemporalJitter,
    extract_component::ExtractComponent,
    occlusion_culling::OcclusionCulling,
    sync_world::MainEntity,
    view::{ExtractedView, NoIndirectDrawing},
};

/// Opt-in for mirror views whose directional shadow readers are stock surface
/// shaders. Custom shaders reading shadows at unrelated positions need full maps.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarSurfaceShadows;

#[derive(Resource, Default)]
pub struct PlanarShadowFootprints(EntityHashMap<Footprint>);

impl PlanarShadowFootprints {
    /// Count of this frame's independently prepared mirror maps with partial or empty raster coverage.
    pub fn reduced_maps(&self) -> usize {
        self.0.len()
    }
    pub(crate) fn get(&self, shadow: Entity) -> Footprint {
        self.0.get(&shadow).copied().unwrap_or(Footprint::Full)
    }
}

#[derive(Resource, Default)]
pub(super) struct TransmittedReaders(bool);

pub(super) fn extract_transmission(
    receivers: Extract<Query<(), With<TransmittedShadowReceiver>>>,
    mut state: ResMut<TransmittedReaders>,
) {
    state.0 = !receivers.is_empty();
}

pub(super) fn prepare(
    mut result: ResMut<PlanarShadowFootprints>,
    transmission: Res<TransmittedReaders>,
    eyes: Query<&PlanarWaterReceiver, With<PlanarBinding>>,
    mirrors: Query<
        (
            Entity,
            &PlanarWaterCapture,
            &ExtractedView,
            &ViewLightEntities,
            &ViewShadowBindings,
            Option<&ShadowFilteringMethod>,
        ),
        (
            With<PlanarSurfaceShadows>,
            With<NoIndirectDrawing>,
            Without<TemporalJitter>,
            Without<MainPassResolutionOverride>,
            Without<VolumetricFog>,
            Without<OcclusionCulling>,
        ),
    >,
    lights: Query<(&MainEntity, &ExtractedDirectionalLight)>,
    shadows: Query<(&LightEntity, &ExtractedView), Without<OcclusionCulling>>,
) {
    result.0.clear();
    if transmission.0 {
        return;
    }
    let Ok(receiver) = eyes.single() else {
        return;
    };
    let Ok((camera, capture, view, cascades, bindings, filter)) = mirrors.single() else {
        return;
    };
    if capture.0 != receiver.0
        || view.retained_view_entity.main_entity.id() != capture.0.mirror
        || view.clip_from_world.is_some()
        || matches!(filter, Some(ShadowFilteringMethod::Temporal))
    {
        return;
    }
    let texture = &bindings.directional_light_depth_texture;
    for &shadow in &cascades.lights {
        let Ok((
            LightEntity::Directional {
                light_entity,
                cascade_index,
            },
            shadow_view,
        )) = shadows.get(shadow)
        else {
            continue;
        };
        let Ok((main_light, light)) = lights.get(*light_entity) else {
            continue;
        };
        let owner = shadow_view.retained_view_entity;
        if owner.main_entity != *main_light
            || owner.auxiliary_entity != Some(view.retained_view_entity.main_entity)
            || owner.subview_index as usize != *cascade_index
            || light.occlusion_culling
            || light.soft_shadow_size.is_some_and(|r| r != 0.)
            || texture.width() != texture.height()
            || shadow_view.viewport.xy() != UVec2::ZERO
            || shadow_view.viewport.zw() != UVec2::splat(texture.width())
        {
            continue;
        }
        let Some(cascade) = light
            .cascades
            .get(&camera)
            .and_then(|c| c.get(*cascade_index))
        else {
            continue;
        };
        if Some(cascade.clip_from_world) != shadow_view.clip_from_world {
            continue;
        }
        let config = &light.cascade_shadow_config;
        let Some(&far) = config.bounds.get(*cascade_index) else {
            continue;
        };
        if !(0.0..=1.0).contains(&config.overlap_proportion) {
            continue;
        }
        let near = cascade_index
            .checked_sub(1)
            .map_or(0., |i| config.bounds[i] * (1. - config.overlap_proportion));
        let footprint = ReceiverSlice {
            projection: view.clip_from_view,
            world_from_view: view.world_from_view.to_matrix(),
            clip_from_world: cascade.clip_from_world,
            viewport: view.viewport.zw(),
            shadow_size: texture.width(),
            near,
            far,
            bias_distance: light.shadow_depth_bias.abs()
                + light.shadow_normal_bias.abs() * cascade.texel_size,
        }
        .footprint();
        if footprint != Footprint::Full {
            result.0.insert(shadow, footprint);
        }
    }
}
