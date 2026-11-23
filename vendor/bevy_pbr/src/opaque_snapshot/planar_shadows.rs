use super::{
    PlanarBinding, PlanarWaterCapture, PlanarWaterReceiver,
    planar_donors::{Coverage, DonorPhases, PlanarDonorBudget},
    planar_shadow_bounds::{Footprint, ReceiverSlice},
};
use crate::{ExtractedDirectionalLight, LightEntity, ViewLightEntities, ViewShadowBindings};
use bevy_camera::MainPassResolutionOverride;
use bevy_diagnostic::FrameCount;
use bevy_ecs::{
    entity::{ContainsEntity, EntityHashMap},
    prelude::*,
};
use bevy_light::{ShadowFilteringMethod, TransmittedShadowReceiver, VolumetricFog};
use bevy_math::{UVec2, UVec4, Vec4Swizzles};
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

/// Outcome of the last current-view donor proof. Counts only inspected live bins.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlanarDonorReport {
    pub status: &'static str,
    pub extracted: usize,
    pub queued: usize,
    pub bounded: usize,
    pub sealed_surfaces: usize,
    pub depth: Option<(f32, f32)>,
}

#[derive(Resource, Default)]
pub struct PlanarShadowFootprints {
    maps: EntityHashMap<Footprint>,
    frame: Option<u32>,
    no_donors: usize,
    pub donor_report: PlanarDonorReport,
}

impl PlanarShadowFootprints {
    /// Count of this frame's independently prepared mirror maps with partial or empty raster coverage.
    pub fn reduced_maps(&self) -> usize {
        self.maps.len()
    }
    /// Cascades for which this frame's actual mirror donor queues certify no receivers.
    pub fn no_donor_maps(&self) -> usize {
        self.no_donors
    }
    pub(crate) fn get(&self, shadow: Entity) -> Footprint {
        self.maps.get(&shadow).copied().unwrap_or(Footprint::Full)
    }

    /// The current nonempty reduced raster rectangle for this exact mirror view.
    pub fn scissor(&self, shadow: Entity, frame: u32) -> Option<UVec4> {
        if self.frame != Some(frame) {
            return None;
        }
        match self.get(shadow) {
            Footprint::Scissor(rect) => Some(rect),
            Footprint::Full | Footprint::ClearOnly => None,
        }
    }
}

#[test]
fn current_scissor_rejects_a_stale_frame_full_map_and_clear_only() {
    let mut world = World::new();
    let shadow = world.spawn_empty().id();
    let unrelated = world.spawn_empty().id();
    let area = UVec4::new(4, 8, 12, 16);
    let mut footprints = PlanarShadowFootprints {
        frame: Some(2),
        ..Default::default()
    };
    footprints.maps.insert(shadow, Footprint::Scissor(area));
    assert_eq!(footprints.scissor(shadow, 2), Some(area));
    assert_eq!(footprints.scissor(shadow, 1), None);
    assert_eq!(footprints.scissor(unrelated, 2), None);
    footprints.maps.insert(shadow, Footprint::ClearOnly);
    assert_eq!(footprints.scissor(shadow, 2), None);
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
    frame: Res<FrameCount>,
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
            Has<bevy_core_pipeline::prepass::DeferredPrepass>,
            Has<PlanarDonorBudget>,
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
    mut donors: DonorPhases,
) {
    result.maps.clear();
    result.frame = Some(frame.0);
    result.no_donors = 0;
    result.donor_report = PlanarDonorReport {
        status: "inactive",
        ..Default::default()
    };
    if transmission.0 {
        return;
    }
    let Ok(receiver) = eyes.single() else {
        return;
    };
    let Ok((camera, capture, view, cascades, bindings, filter, deferred, bound_donors)) =
        mirrors.single()
    else {
        return;
    };
    if capture.0 != receiver.0
        || view.retained_view_entity.main_entity.id() != capture.0.mirror
        || view.clip_from_world.is_some()
        || matches!(filter, Some(ShadowFilteringMethod::Temporal))
    {
        return;
    }
    let coverage = if bound_donors {
        donors.coverage(
            view.retained_view_entity,
            capture.0.revision,
            view.world_from_view.to_matrix(),
            view.clip_from_view,
            deferred,
            &mut result.donor_report,
        )
    } else {
        Coverage::Unknown
    };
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
        let Some((near, far)) = coverage.clip(near, far) else {
            result.maps.insert(shadow, Footprint::ClearOnly);
            result.no_donors += 1;
            continue;
        };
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
            result.maps.insert(shadow, footprint);
        }
    }
}
