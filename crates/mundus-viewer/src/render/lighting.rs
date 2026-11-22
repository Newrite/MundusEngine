use bevy::{
    core_pipeline::prepass::{DepthPrepass, NormalPrepass},
    pbr::{
        ContactShadows, ScreenSpaceAmbientOcclusion, ScreenSpaceAmbientOcclusionPlugin,
        ScreenSpaceAmbientOcclusionQualityLevel, ScreenSpaceAmbientOcclusionResolution,
    },
    prelude::*,
    render::renderer::RenderDevice,
};

use super::MainEye;
use crate::config::lighting::{
    AmbientOcclusionQuality, AmbientOcclusionResolution, AppliedAmbientOcclusion as AmbientOcclusion,
    AppliedContactShadows, AppliedLighting, LightingSettings,
};

pub(crate) mod volumetric_fog;

#[derive(Clone, Copy, Resource)]
pub(crate) enum LightingSupport {
    Unavailable,
    Device { ambient_occlusion: bool },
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
}

/// Effective settings for the main view after applying the renderer's requirements.
#[derive(Clone, Copy, Component, Debug, Default, PartialEq)]
pub(crate) struct EffectiveLighting {
    pub(crate) applied: AppliedLighting,
    added_normal_prepass: bool,
}

pub(crate) fn apply(
    mut commands: Commands,
    settings: Res<LightingSettings>,
    support: Res<LightingSupport>,
    camera: Single<
        (
            Entity,
            &Msaa,
            Has<NormalPrepass>,
            Option<&EffectiveLighting>,
        ),
        (With<MainEye>, With<DepthPrepass>),
    >,
) {
    let (entity, msaa, has_normal_prepass, previous) = *camera;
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
    let effective = EffectiveLighting {
        applied: AppliedLighting {
            ambient_occlusion,
            contact_shadows,
        },
        added_normal_prepass: matches!(ambient_occlusion, AmbientOcclusion::Vbao(_))
            && (old.added_normal_prepass || !has_normal_prepass),
    };
    if previous == Some(&effective) {
        return;
    }

    let mut camera = commands.entity(entity);
    if effective.applied.ambient_occlusion != old.applied.ambient_occlusion {
        if let AmbientOcclusion::Vbao(ao) = ambient_occlusion {
            let quality_level = match ao.quality {
                AmbientOcclusionQuality::Low => ScreenSpaceAmbientOcclusionQualityLevel::Low,
                AmbientOcclusionQuality::Medium => ScreenSpaceAmbientOcclusionQualityLevel::Medium,
                AmbientOcclusionQuality::High => ScreenSpaceAmbientOcclusionQualityLevel::High,
                AmbientOcclusionQuality::Ultra => ScreenSpaceAmbientOcclusionQualityLevel::Ultra,
            };
            camera.insert(ScreenSpaceAmbientOcclusion {
                quality_level,
                resolution: match ao.resolution {
                    AmbientOcclusionResolution::Full => ScreenSpaceAmbientOcclusionResolution::Full,
                    AmbientOcclusionResolution::Half => ScreenSpaceAmbientOcclusionResolution::Half,
                },
                radius: ao.radius_meters,
                constant_object_thickness: ao.thickness_meters,
            });
        } else if matches!(old.applied.ambient_occlusion, AmbientOcclusion::Vbao(_)) {
            camera.remove::<ScreenSpaceAmbientOcclusion>();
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
