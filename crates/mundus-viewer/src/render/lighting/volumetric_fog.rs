use bevy::{
    camera::{Hdr, visibility::RenderLayers},
    core_pipeline::core_3d::CORE_3D_DEPTH_FORMAT,
    light::{VolumetricFog, VolumetricLight},
    pbr::{MAX_CASCADES_PER_LIGHT, SunVolumetricFog},
    prelude::*,
    render::renderer::{RenderAdapter, RenderDevice},
};

use crate::{
    config::lighting::{LightingSettings, VolumetricFogSettings},
    environment::AuthoredShadows,
    render::MainEye,
};

#[derive(Resource)]
pub(crate) struct VolumetricFogSupport(bool);

pub(in crate::render) fn initialize_support(app: &mut App) {
    let world = app.world();
    let supported = world
        .get_resource::<RenderDevice>()
        .zip(world.get_resource::<RenderAdapter>())
        .is_some_and(|(device, adapter)| {
            device.limits().max_texture_array_layers >= MAX_CASCADES_PER_LIGHT as u32
                && adapter
                    .get_downlevel_capabilities()
                    .flags
                    .contains(wgpu::DownlevelFlags::COMPARISON_SAMPLERS)
                && adapter
                    .get_texture_format_features(CORE_3D_DEPTH_FORMAT)
                    .allowed_usages
                    .contains(
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                    )
        });
    app.insert_resource(VolumetricFogSupport(supported));
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ActiveFog {
    camera: Entity,
    sun: Entity,
    settings: VolumetricFogSettings,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) enum EffectiveFog {
    #[default]
    Disabled,
    UnsupportedDevice,
    UnsupportedView,
    MissingSun,
    Active(ActiveFog),
}

#[expect(
    clippy::type_complexity,
    reason = "Main view and authored sun components"
)]
pub(crate) fn apply(
    mut commands: Commands,
    settings: Res<LightingSettings>,
    support: Res<VolumetricFogSupport>,
    camera: Option<
        Single<(Entity, &Camera, &Projection, &Msaa, Has<Hdr>, &RenderLayers), With<MainEye>>,
    >,
    suns: Query<(Entity, &AuthoredShadows, &DirectionalLight, &RenderLayers)>,
    mut previous: Local<EffectiveFog>,
) {
    let requested = settings.volumetric_fog;
    let effective = if !requested.enabled || requested.extinction_per_meter == 0.0 {
        EffectiveFog::Disabled
    } else if !support.0 {
        EffectiveFog::UnsupportedDevice
    } else if let Some(camera) = camera {
        let (entity, camera, projection, msaa, hdr, layers) = *camera;
        if !camera.is_active
            || !hdr
            || *msaa != Msaa::Off
            || !matches!(projection, Projection::Perspective(_))
        {
            EffectiveFog::UnsupportedView
        } else {
            let mut eligible = suns.iter().filter(|(_, authored, light, sun_layers)| {
                authored.0
                    && light.shadow_maps_enabled
                    && light.illuminance > 0.0
                    && layers.intersects(sun_layers)
            });
            match (eligible.next(), eligible.next()) {
                (Some((sun, ..)), None) => EffectiveFog::Active(ActiveFog {
                    camera: entity,
                    sun,
                    settings: requested,
                }),
                _ => EffectiveFog::MissingSun,
            }
        }
    } else {
        EffectiveFog::UnsupportedView
    };

    if *previous == effective {
        return;
    }
    let old = match *previous {
        EffectiveFog::Active(active) => Some(active),
        _ => None,
    };
    let new = match effective {
        EffectiveFog::Active(active) => Some(active),
        _ => None,
    };
    if let Some(old) = old {
        if new.is_none_or(|new| new.camera != old.camera)
            && let Ok(mut camera) = commands.get_entity(old.camera)
        {
            camera.remove::<(VolumetricFog, SunVolumetricFog)>();
        }
        if new.is_none_or(|new| new.sun != old.sun)
            && let Ok(mut sun) = commands.get_entity(old.sun)
        {
            sun.remove::<VolumetricLight>();
        }
    }
    if let Some(new) = new {
        commands.entity(new.camera).insert((
            VolumetricFog {
                step_count: requested.steps,
                ..default()
            },
            SunVolumetricFog {
                distance_meters: requested.distance_meters,
                extinction_per_meter: requested.extinction_per_meter,
                scattering_albedo: requested.scattering_albedo,
                anisotropy: requested.anisotropy,
            },
        ));
        if old.is_none_or(|old| old.sun != new.sun) {
            commands.entity(new.sun).insert(VolumetricLight);
        }
    }
    info!(
        ?requested,
        ?effective,
        "main view sun volumetric fog settings"
    );
    *previous = effective;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ExteriorView, environment, render::PortalEye};
    use mundus_world::Sun;

    #[test]
    fn sun_fog_follows_main_eye_and_removes_previous_space_light() {
        let mut app = App::new();
        let settings = LightingSettings {
            volumetric_fog: VolumetricFogSettings {
                enabled: true,
                steps: 20,
                distance_meters: 250.0,
                ..default()
            },
            ..default()
        };
        app.insert_resource(settings)
            .insert_resource(VolumetricFogSupport(false))
            .add_systems(Update, apply);
        let world = app.world_mut();
        let main = world
            .spawn((
                MainEye,
                Camera3d::default(),
                Hdr,
                Msaa::Off,
                RenderLayers::layer(1),
            ))
            .id();
        let portal = world
            .spawn((
                PortalEye,
                Camera3d::default(),
                Hdr,
                Msaa::Off,
                RenderLayers::layer(2),
            ))
            .id();
        let authored = Sun {
            direction: [0.2, -1.0, 0.0],
            color: [1.0; 3],
            illuminance: 100.0,
            shadows: true,
            shadow_distance: 500.0,
        };
        let main_sun = world
            .spawn((
                environment::sunlight(&authored, ExteriorView::default()),
                RenderLayers::layer(1),
            ))
            .id();
        let portal_sun = world
            .spawn((
                environment::sunlight(&authored, ExteriorView::default()),
                RenderLayers::layer(2),
            ))
            .id();
        let unauthored = world
            .spawn((
                DirectionalLight {
                    shadow_maps_enabled: true,
                    ..default()
                },
                RenderLayers::layer(1),
            ))
            .id();

        app.update();
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());
        assert!(app.world().get::<VolumetricLight>(main_sun).is_none());

        app.insert_resource(VolumetricFogSupport(true));
        app.update();
        let world = app.world();
        assert_eq!(world.get::<VolumetricFog>(main).unwrap().step_count, 20);
        let medium = world.get::<SunVolumetricFog>(main).unwrap();
        assert_eq!(medium.distance_meters, 250.0);
        assert_eq!(
            medium.extinction_per_meter,
            settings.volumetric_fog.extinction_per_meter
        );
        assert!(world.get::<VolumetricFog>(portal).is_none());
        assert!(world.get::<VolumetricLight>(main_sun).is_some());
        assert!(world.get::<VolumetricLight>(portal_sun).is_none());
        assert!(world.get::<VolumetricLight>(unauthored).is_none());

        app.world_mut()
            .entity_mut(main)
            .insert(RenderLayers::layer(2));
        app.update();
        assert!(app.world().get::<VolumetricLight>(main_sun).is_none());
        assert!(app.world().get::<VolumetricLight>(portal_sun).is_some());
        assert!(app.world().get::<VolumetricFog>(portal).is_none());

        app.world_mut()
            .get_mut::<DirectionalLight>(portal_sun)
            .unwrap()
            .shadow_maps_enabled = false;
        app.update();
        assert!(app.world().get::<VolumetricLight>(portal_sun).is_none());
        assert!(app.world().get::<VolumetricFog>(main).is_none());
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());
    }
}
