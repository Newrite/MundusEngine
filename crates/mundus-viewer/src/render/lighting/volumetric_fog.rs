use bevy::{
    camera::{Hdr, primitives::Sphere, visibility::RenderLayers},
    core_pipeline::core_3d::CORE_3D_DEPTH_FORMAT,
    light::{VolumetricFog, VolumetricLight},
    pbr::{
        CORE_3D_SHADOW_MAP_FORMAT, MAX_CASCADES_PER_LIGHT, SunVolumetricFog,
        SunVolumetricFogResolution,
    },
    prelude::*,
    render::renderer::{RenderAdapter, RenderDevice},
};

use crate::{
    config::lighting::{LightingSettings, VolumetricFogResolution, VolumetricFogSettings},
    environment::{AuthoredShadows, AuthoredVolumetricSpot},
    render::{MainEye, water::WaterBounds},
};

#[derive(Debug, Default, Resource)]
pub(crate) struct VolumetricFogSupport {
    full_resolution: bool,
    half_resolution: bool,
    transparent_water: bool,
    shadowed_sun: bool,
    shadowed_spot: bool,
}

impl VolumetricFogSupport {
    fn supports(&self, resolution: VolumetricFogResolution) -> bool {
        match resolution {
            VolumetricFogResolution::Full => self.full_resolution,
            VolumetricFogResolution::Half => self.half_resolution,
        }
    }
}

pub(in crate::render) fn initialize_support(app: &mut App) {
    let world = app.world();
    let supported = world
        .get_resource::<RenderDevice>()
        .zip(world.get_resource::<RenderAdapter>())
        .map_or_else(VolumetricFogSupport::default, |(device, adapter)| {
            let limits = device.limits();
            let supports_render_texture = |format| {
                adapter
                    .get_texture_format_features(format)
                    .allowed_usages
                    .contains(
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                    )
            };
            let compare_shadows = adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::COMPARISON_SAMPLERS)
                && supports_render_texture(CORE_3D_SHADOW_MAP_FORMAT);
            let shadowed_sun =
                compare_shadows && limits.max_texture_array_layers >= MAX_CASCADES_PER_LIGHT as u32;
            let shadowed_spot = compare_shadows && limits.max_texture_array_layers >= 1;
            let full_resolution = supports_render_texture(CORE_3D_DEPTH_FORMAT);
            let half_resolution = full_resolution
                && limits.max_color_attachments >= 2
                && limits.max_color_attachment_bytes_per_sample >= 12
                && supports_render_texture(wgpu::TextureFormat::Rgba16Float)
                && supports_render_texture(wgpu::TextureFormat::R32Float);
            let transparent_water = half_resolution
                && limits.max_color_attachments >= 3
                && limits.max_color_attachment_bytes_per_sample >= 24;
            VolumetricFogSupport {
                full_resolution,
                half_resolution,
                transparent_water,
                shadowed_sun,
                shadowed_spot,
            }
        });
    info!(?supported, "main view participating fog capabilities");
    app.insert_resource(supported);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ActiveFog {
    camera: Entity,
    sun: Option<Entity>,
    spot: Option<Entity>,
    settings: VolumetricFogSettings,
    water_plane_height: Option<f32>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) enum EffectiveFog {
    #[default]
    Disabled,
    UnsupportedDevice,
    UnsupportedView,
    NoEligibleLight,
    Active(ActiveFog),
}

#[expect(
    clippy::type_complexity,
    reason = "Main view and authored light components"
)]
pub(crate) fn apply(
    mut commands: Commands,
    settings: Res<LightingSettings>,
    support: Res<VolumetricFogSupport>,
    camera: Option<
        Single<
            (
                Entity,
                &Camera,
                &Transform,
                &Projection,
                &Msaa,
                Has<Hdr>,
                &RenderLayers,
            ),
            With<MainEye>,
        >,
    >,
    suns: Query<(Entity, &AuthoredShadows, &DirectionalLight, &RenderLayers)>,
    spots: Query<
        (Entity, &Name, &SpotLight, &Transform, &RenderLayers),
        With<AuthoredVolumetricSpot>,
    >,
    water: Query<(&WaterBounds, &RenderLayers)>,
    other_materials: Query<(&MeshMaterial3d<StandardMaterial>, Option<&RenderLayers>)>,
    materials: Res<Assets<StandardMaterial>>,
    mut previous: Local<EffectiveFog>,
) {
    let requested = settings.volumetric_fog;
    let effective = if !requested.enabled || requested.extinction_per_meter == 0.0 {
        EffectiveFog::Disabled
    } else if !support.supports(requested.resolution)
        || !(support.shadowed_sun || (support.shadowed_spot && requested.local_light_budget == 1))
    {
        EffectiveFog::UnsupportedDevice
    } else if let Some(camera) = camera {
        let (entity, camera, transform, projection, msaa, hdr, layers) = *camera;
        if !camera.is_active
            || !hdr
            || *msaa != Msaa::Off
            || !matches!(projection, Projection::Perspective(_))
        {
            EffectiveFog::UnsupportedView
        } else {
            let mut eligible_suns = suns.iter().filter(|(_, authored, light, sun_layers)| {
                support.shadowed_sun
                    && authored.0
                    && light.shadow_maps_enabled
                    && light.illuminance > 0.0
                    && layers.intersects(sun_layers)
            });
            let sun = match (eligible_suns.next(), eligible_suns.next()) {
                (Some((sun, ..)), None) => Some(sun),
                _ => None,
            };
            let spot = if support.shadowed_spot && requested.local_light_budget == 1 {
                select_spot(
                    projection,
                    transform,
                    layers,
                    requested.distance_meters,
                    spots.iter(),
                )
            } else {
                None
            };
            if sun.is_none() && spot.is_none() {
                EffectiveFog::NoEligibleLight
            } else {
                EffectiveFog::Active(ActiveFog {
                    camera: entity,
                    sun,
                    spot,
                    settings: requested,
                    water_plane_height: if requested.transparent_water && support.transparent_water
                    {
                        let heights = water
                            .iter()
                            .filter(|(_, surface_layers)| surface_layers.intersects(layers))
                            .map(|(surface, _)| surface.horizontal_height);
                        coplanar_water(heights).filter(|_| {
                            !other_materials.iter().any(|(handle, mesh_layers)| {
                                mesh_layers.unwrap_or_default().intersects(layers)
                                    && materials.get(handle).is_some_and(|material| {
                                        matches!(
                                            material.alpha_mode,
                                            AlphaMode::Blend
                                                | AlphaMode::Premultiplied
                                                | AlphaMode::Add
                                                | AlphaMode::Multiply
                                        )
                                    })
                            })
                        })
                    } else {
                        None
                    },
                })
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
        if let Some(old_sun) = old.sun
            && new.and_then(|active| active.sun) != Some(old_sun)
            && let Ok(mut sun) = commands.get_entity(old_sun)
        {
            sun.remove::<VolumetricLight>();
        }
        if let Some(old_spot) = old.spot
            && new.and_then(|active| active.spot) != Some(old_spot)
            && let Ok(mut spot) = commands.get_entity(old_spot)
        {
            spot.remove::<VolumetricLight>();
        }
    }
    if let Some(new) = new {
        commands.entity(new.camera).insert((
            VolumetricFog {
                step_count: requested.steps,
                ..default()
            },
            SunVolumetricFog {
                resolution: match requested.resolution {
                    VolumetricFogResolution::Full => SunVolumetricFogResolution::Full,
                    VolumetricFogResolution::Half => SunVolumetricFogResolution::Half,
                },
                water_plane_height: new.water_plane_height,
                sun_shadows: new.sun.is_some(),
                local_spot: new.spot,
                distance_meters: requested.distance_meters,
                extinction_per_meter: requested.extinction_per_meter,
                scattering_albedo: requested.scattering_albedo,
                anisotropy: requested.anisotropy,
            },
        ));
        if let Some(sun) = new.sun
            && old.and_then(|active| active.sun) != Some(sun)
        {
            commands.entity(sun).insert(VolumetricLight);
        }
        if let Some(spot) = new.spot
            && old.and_then(|active| active.spot) != Some(spot)
        {
            commands.entity(spot).insert(VolumetricLight);
            if let Ok((_, name, ..)) = spots.get(spot) {
                info!(id = name.as_str(), ?spot, "main view volumetric spot");
            }
        }
    }
    info!(
        ?requested,
        ?effective,
        "main view sun volumetric fog settings"
    );
    *previous = effective;
}

fn select_spot<'a>(
    projection: &Projection,
    eye: &Transform,
    layers: &RenderLayers,
    fog_distance: f32,
    spots: impl Iterator<
        Item = (
            Entity,
            &'a Name,
            &'a SpotLight,
            &'a Transform,
            &'a RenderLayers,
        ),
    >,
) -> Option<Entity> {
    let frustum = projection.compute_frustum(&GlobalTransform::from(*eye));
    spots
        .filter_map(|(entity, name, light, transform, light_layers)| {
            if !light_layers.intersects(layers)
                || !light.shadow_maps_enabled
                || light.intensity <= 0.0
            {
                return None;
            }
            let distance = eye
                .translation
                .as_dvec3()
                .distance(transform.translation.as_dvec3());
            if distance > f64::from(fog_distance) + f64::from(light.range)
                || !frustum.intersects_sphere(
                    &Sphere {
                        center: transform.translation.into(),
                        radius: light.range,
                    },
                    true,
                )
            {
                return None;
            }
            let color = light.color.to_linear();
            let luminance = 0.2126 * color.red + 0.7152 * color.green + 0.0722 * color.blue;
            let score =
                f64::from(light.intensity) * f64::from(luminance) / distance.max(1.0).powi(2);
            (score.is_finite() && score > 0.0).then_some((entity, name.as_str(), score))
        })
        .max_by(|(_, left_name, left), (_, right_name, right)| {
            left.total_cmp(right)
                .then_with(|| right_name.cmp(left_name))
        })
        .map(|(entity, _, _)| entity)
}

fn coplanar_water(mut heights: impl Iterator<Item = Option<f32>>) -> Option<f32> {
    let height = heights.next().flatten()?;
    heights.all(|other| other == Some(height)).then_some(height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ExteriorView, environment, render::PortalEye};
    use mundus_world::Sun;

    #[test]
    fn planar_water_requires_one_authored_height() {
        assert_eq!(
            coplanar_water([Some(2.0), Some(2.0)].into_iter()),
            Some(2.0)
        );
        assert_eq!(coplanar_water([Some(2.0), Some(3.0)].into_iter()), None);
        assert_eq!(coplanar_water([Some(2.0), None].into_iter()), None);
        assert_eq!(coplanar_water([].into_iter()), None);
    }

    #[test]
    fn fog_follows_main_eye_and_keeps_eligible_local_light_without_sun() {
        let mut app = App::new();
        let settings = LightingSettings {
            volumetric_fog: VolumetricFogSettings {
                enabled: true,
                resolution: VolumetricFogResolution::Half,
                local_light_budget: 1,
                steps: 20,
                distance_meters: 250.0,
                ..default()
            },
            ..default()
        };
        app.insert_resource(settings)
            .init_resource::<Assets<StandardMaterial>>()
            .insert_resource(VolumetricFogSupport {
                full_resolution: true,
                half_resolution: false,
                transparent_water: false,
                shadowed_sun: true,
                shadowed_spot: true,
            })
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
        let mut local = |name, intensity, layer| {
            world
                .spawn((
                    Name::new(name),
                    AuthoredVolumetricSpot,
                    SpotLight {
                        intensity,
                        shadow_maps_enabled: true,
                        range: 8.0,
                        ..default()
                    },
                    Transform::from_xyz(0.0, 2.0, -6.0),
                    RenderLayers::layer(layer),
                ))
                .id()
        };
        let brighter = local("brighter", 20_000.0, 1);
        let dimmer = local("dimmer", 500.0, 1);
        let foreign_spot = local("foreign", 90_000.0, 2);

        app.update();
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());
        assert!(app.world().get::<VolumetricLight>(main_sun).is_none());

        app.insert_resource(VolumetricFogSupport {
            full_resolution: true,
            half_resolution: true,
            transparent_water: true,
            shadowed_sun: true,
            shadowed_spot: true,
        });
        app.update();
        let world = app.world();
        assert_eq!(world.get::<VolumetricFog>(main).unwrap().step_count, 20);
        let medium = world.get::<SunVolumetricFog>(main).unwrap();
        assert_eq!(medium.resolution, SunVolumetricFogResolution::Half);
        assert!(medium.sun_shadows);
        assert_eq!(medium.local_spot, Some(brighter));
        assert!(world.get::<VolumetricLight>(brighter).is_some());
        assert!(world.get::<VolumetricLight>(dimmer).is_none());
        assert!(world.get::<VolumetricLight>(foreign_spot).is_none());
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
        assert!(app.world().get::<VolumetricLight>(brighter).is_none());
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_some());
        assert!(app.world().get::<VolumetricFog>(portal).is_none());

        app.world_mut()
            .get_mut::<DirectionalLight>(portal_sun)
            .unwrap()
            .shadow_maps_enabled = false;
        app.update();
        assert!(app.world().get::<VolumetricLight>(portal_sun).is_none());
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_some());
        let medium = app.world().get::<SunVolumetricFog>(main).unwrap();
        assert!(!medium.sun_shadows);
        assert_eq!(medium.local_spot, Some(foreign_spot));
        assert!(app.world().get::<VolumetricFog>(portal).is_none());

        app.world_mut()
            .resource_mut::<VolumetricFogSupport>()
            .shadowed_spot = false;
        app.update();
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_none());
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());

        let mut support = app.world_mut().resource_mut::<VolumetricFogSupport>();
        support.shadowed_spot = true;
        support.shadowed_sun = false;
        app.update();
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_some());

        app.world_mut()
            .resource_mut::<LightingSettings>()
            .volumetric_fog
            .local_light_budget = 0;
        app.update();
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_none());
        assert!(app.world().get::<VolumetricFog>(main).is_none());
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());
    }
}
