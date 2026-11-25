use bevy::{
    app::SubApp,
    core_pipeline::prepass::{DepthPrepass, NormalPrepass},
    light::ShadowFilteringMethod,
    pbr::{
        ContactShadows, DepthDerivedAmbientOcclusion, ScreenSpaceAmbientOcclusion,
        ScreenSpaceAmbientOcclusionPlugin, ScreenSpaceAmbientOcclusionQualityLevel,
        ScreenSpaceAmbientOcclusionResolution,
    },
    prelude::*,
    render::renderer::RenderDevice,
};

use super::MainEye;
use crate::config::ExteriorView;
use crate::config::lighting::{
    AmbientOcclusionQuality, AmbientOcclusionResolution,
    AppliedAmbientOcclusion as AmbientOcclusion, AppliedContactShadows, AppliedLighting,
    LightingSettings, RasterShadowFilter,
};

pub(crate) mod volumetric_fog;

#[derive(Clone, Copy, Resource)]
pub(crate) enum LightingSupport {
    Unavailable,
    Device { ambient_occlusion: bool },
}

#[derive(Resource)]
pub(crate) struct PreferDepthAoNormals;

pub(super) fn configure_screen_space_probes(render_app: &mut SubApp) {
    if std::env::var("MUNDUS_AO_TILED_RECONSTRUCTION").as_deref() == Ok("1") {
        render_app.insert_resource(bevy::pbr::TileDepthAoReconstructionGuides);
    }
    if std::env::var("MUNDUS_AO_INCLUSIVE_TIMING_PROBE").as_deref() == Ok("1") {
        render_app
            .insert_resource(bevy::pbr::ScreenSpaceTimingProbe::AmbientOcclusionAndNormalConsumers);
        info!("frozen ambient occlusion and normal consumer timing probe enabled");
    } else if std::env::var("MUNDUS_AO_SHADING_TIMING_PROBE").as_deref() == Ok("1") {
        render_app.insert_resource(bevy::pbr::ScreenSpaceTimingProbe::AmbientOcclusion);
        info!("frozen ambient occlusion shading timing probe enabled");
        if std::env::var("MUNDUS_AO_REPLAY_CONTROL").as_deref() == Ok("1") {
            render_app.insert_resource(bevy::pbr::AoReplayControl);
            info!("frozen ambient occlusion replay control enabled");
        }
    } else if std::env::var("MUNDUS_CONTACT_FORWARD_TIMING_PROBE").as_deref() == Ok("1") {
        render_app.insert_resource(bevy::pbr::ScreenSpaceTimingProbe::ContactShadows);
        info!("frozen forward and transparent contact timing probe enabled");
    } else if std::env::var("MUNDUS_CONTACT_TIMING_PROBE").as_deref() == Ok("1") {
        render_app.insert_resource(bevy::pbr::ScreenSpaceTimingProbe::DeferredContactTrace);
        info!("frozen deferred contact timing probe enabled");
    }
    if std::env::var("MUNDUS_AO_NORMAL_PREPASS_TIMING_PROBE").as_deref() == Ok("1") {
        bevy::pbr::install_normal_prepass_timing(render_app);
        info!("frozen normal prepass timing probe enabled");
    }
}

pub(super) fn initialize_support(app: &mut App) {
    let support =
        app.world()
            .get_resource::<RenderDevice>()
            .map_or(LightingSupport::Unavailable, |device| {
                LightingSupport::Device {
                    ambient_occlusion: ScreenSpaceAmbientOcclusionPlugin::is_supported(device),
                }
            });
    app.insert_resource(support);
    if std::env::var("MUNDUS_AO_DEPTH_NORMALS").as_deref() == Ok("1") {
        app.insert_resource(PreferDepthAoNormals);
    }
}

/// Effective settings for the main view after applying the renderer's requirements.
#[derive(Clone, Copy, Component, Debug, Default, PartialEq)]
pub(crate) struct EffectiveLighting {
    pub(crate) applied: AppliedLighting,
    added_normal_prepass: bool,
    depth_normals: bool,
}

impl From<RasterShadowFilter> for ShadowFilteringMethod {
    fn from(filter: RasterShadowFilter) -> Self {
        match filter {
            RasterShadowFilter::Gaussian => Self::Gaussian,
            RasterShadowFilter::Hardware2x2 => Self::Hardware2x2,
        }
    }
}

pub(crate) fn apply(
    mut commands: Commands,
    settings: Res<LightingSettings>,
    exterior: Option<Res<ExteriorView>>,
    support: Res<LightingSupport>,
    depth_candidate: Option<Res<PreferDepthAoNormals>>,
    camera: Single<
        (
            Entity,
            &Msaa,
            Option<&Projection>,
            Has<NormalPrepass>,
            Option<&EffectiveLighting>,
            Option<&ShadowFilteringMethod>,
        ),
        (With<MainEye>, With<DepthPrepass>),
    >,
) {
    let (entity, msaa, projection, has_normal_prepass, previous, camera_filter) = *camera;
    let raster_shadow_filter = settings.raster_shadow_filter.unwrap_or_else(|| {
        if exterior
            .as_deref()
            .and_then(|view| view.shadows)
            .is_some_and(|shadows| shadows.hardware_2x2_main_eye)
        {
            RasterShadowFilter::Hardware2x2
        } else {
            RasterShadowFilter::Gaussian
        }
    });
    let method: ShadowFilteringMethod = raster_shadow_filter.into();
    let ao_supported = matches!(
        *support,
        LightingSupport::Device {
            ambient_occlusion: true
        }
    );
    let ambient_occlusion = match (settings.ambient_occlusion.enabled, ao_supported, *msaa) {
        (false, _, _) => AmbientOcclusion::Disabled,
        (true, false, _) => AmbientOcclusion::UnsupportedDevice,
        (true, true, Msaa::Off) => AmbientOcclusion::Vbao(settings.ambient_occlusion),
        (true, true, _) => AmbientOcclusion::Multisampled,
    };
    let contact_shadows = match (settings.contact_shadows.enabled, *support) {
        (false, _) => AppliedContactShadows::Disabled,
        (true, LightingSupport::Unavailable) => AppliedContactShadows::UnsupportedDevice,
        (true, LightingSupport::Device { .. }) => {
            AppliedContactShadows::Enabled(settings.contact_shadows)
        }
    };

    let old = previous.copied().unwrap_or_default();
    let depth_normals = depth_candidate.is_some()
        && matches!(projection, Some(Projection::Perspective(_)))
        && matches!(ambient_occlusion, AmbientOcclusion::Vbao(ao) if ao.resolution == AmbientOcclusionResolution::Half)
        && (!has_normal_prepass || old.added_normal_prepass);
    let effective = EffectiveLighting {
        applied: AppliedLighting {
            raster_shadow_filter: Some(raster_shadow_filter),
            ambient_occlusion,
            contact_shadows,
        },
        added_normal_prepass: matches!(ambient_occlusion, AmbientOcclusion::Vbao(_))
            && !depth_normals
            && (old.added_normal_prepass || !has_normal_prepass),
        depth_normals,
    };
    let write_filter = camera_filter != Some(&method);
    if previous == Some(&effective) && !write_filter {
        return;
    }

    let mut camera = commands.entity(entity);
    if write_filter {
        // Extraction copies present filters, so reverting to Gaussian must
        // overwrite the old render-world value.
        camera.insert(method);
    }
    if effective.applied.ambient_occlusion != old.applied.ambient_occlusion
        || effective.depth_normals != old.depth_normals
    {
        if let AmbientOcclusion::Vbao(ao) = ambient_occlusion {
            let quality_level = match ao.quality {
                AmbientOcclusionQuality::Low => ScreenSpaceAmbientOcclusionQualityLevel::Low,
                AmbientOcclusionQuality::Medium => ScreenSpaceAmbientOcclusionQualityLevel::Medium,
                AmbientOcclusionQuality::High => ScreenSpaceAmbientOcclusionQualityLevel::High,
                AmbientOcclusionQuality::Ultra => ScreenSpaceAmbientOcclusionQualityLevel::Ultra,
            };
            let settings = ScreenSpaceAmbientOcclusion {
                quality_level,
                resolution: match ao.resolution {
                    AmbientOcclusionResolution::Full => ScreenSpaceAmbientOcclusionResolution::Full,
                    AmbientOcclusionResolution::Half => ScreenSpaceAmbientOcclusionResolution::Half,
                },
                radius: ao.radius_meters,
                constant_object_thickness: ao.thickness_meters,
            };
            if depth_normals {
                camera.remove::<ScreenSpaceAmbientOcclusion>();
                if old.added_normal_prepass {
                    camera.remove::<NormalPrepass>();
                }
                camera.insert(DepthDerivedAmbientOcclusion::half(settings));
            } else {
                camera.remove::<DepthDerivedAmbientOcclusion>();
                camera.insert(settings);
            }
        } else if matches!(old.applied.ambient_occlusion, AmbientOcclusion::Vbao(_)) {
            camera.remove::<(ScreenSpaceAmbientOcclusion, DepthDerivedAmbientOcclusion)>();
            if old.added_normal_prepass {
                camera.remove::<NormalPrepass>();
            }
        }
    }
    if effective.applied.contact_shadows != old.applied.contact_shadows {
        if let AppliedContactShadows::Enabled(contact) = contact_shadows {
            camera.insert(ContactShadows {
                linear_steps: contact.linear_steps,
                thickness: contact.thickness_meters,
                length: contact.length_meters,
            });
        } else if matches!(
            old.applied.contact_shadows,
            AppliedContactShadows::Enabled(_)
        ) {
            camera.remove::<ContactShadows>();
        }
    }
    camera.insert(effective);
    info!(?entity, ?effective, requested = ?*settings, "main view lighting settings");
}

#[cfg(test)]
mod tests;
