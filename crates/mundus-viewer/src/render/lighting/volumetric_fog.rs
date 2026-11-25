use bevy::{
    camera::{
        Hdr, MainPassResolutionOverride,
        primitives::{Frustum, Sphere},
        visibility::RenderLayers,
    },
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
    config::lighting::{
        AppliedVolumetricFog, FogViewRequirement, LightingSettings, VolumetricFogCapabilities,
        VolumetricFogObservation, VolumetricFogResolution, VolumetricFogSettings,
        VolumetricLocalLight, VolumetricSunLight, VolumetricWaterPrefix,
    },
    environment::{AuthoredShadows, AuthoredVolumetricSpot},
    render::{MainEye, water::WaterBounds},
};

impl VolumetricFogCapabilities {
    fn supports(&self, resolution: VolumetricFogResolution) -> bool {
        match resolution {
            VolumetricFogResolution::Full => self.full_resolution,
            VolumetricFogResolution::Half | VolumetricFogResolution::Quarter => {
                self.half_resolution
            }
        }
    }
}

pub(in crate::render) fn initialize_support(app: &mut App) {
    let world = app.world();
    let supported = world
        .get_resource::<RenderDevice>()
        .zip(world.get_resource::<RenderAdapter>())
        .map_or_else(VolumetricFogCapabilities::default, |(device, adapter)| {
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
            let shadowed_spot = compare_shadows && limits.max_texture_array_layers > 0;
            let full_resolution = supports_render_texture(CORE_3D_DEPTH_FORMAT);
            let half_resolution = full_resolution
                && limits.max_color_attachments >= 2
                && limits.max_color_attachment_bytes_per_sample >= 12
                && supports_render_texture(wgpu::TextureFormat::Rgba16Float)
                && supports_render_texture(wgpu::TextureFormat::R32Float);
            let transparent_water = half_resolution
                && limits.max_color_attachments >= 3
                && limits.max_color_attachment_bytes_per_sample >= 24;
            VolumetricFogCapabilities {
                full_resolution,
                half_resolution,
                transparent_water,
                shadowed_sun,
                shadowed_spot,
            }
        });
    app.insert_resource(supported)
        .init_resource::<VolumetricFogObservation>();
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ActiveFog {
    camera: Entity,
    sun: Option<Entity>,
    spot: Option<Entity>,
    settings: VolumetricFogSettings,
    water_plane_height: Option<f32>,
}

impl ActiveFog {
    fn medium_matches(self, new: Self) -> bool {
        self.camera == new.camera
            && self.sun.is_some() == new.sun.is_some()
            && self.spot == new.spot
            && self.water_plane_height == new.water_plane_height
            && VolumetricFogSettings {
                steps: new.settings.steps,
                ..self.settings
            } == new.settings
    }
}

#[expect(
    clippy::type_complexity,
    reason = "Main view and authored light components"
)]
pub(crate) fn apply(
    mut commands: Commands,
    settings: Res<LightingSettings>,
    support: Res<VolumetricFogCapabilities>,
    shadow_policy: Option<Res<crate::render::local_spot_shadows::Policy>>,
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
                Option<&MainPassResolutionOverride>,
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
    mut previous: Local<Option<ActiveFog>>,
    mut observation: ResMut<VolumetricFogObservation>,
) {
    let requested = settings.volumetric_fog;
    let resolve = || {
        use AppliedVolumetricFog::*;
        if !requested.enabled {
            return Err(Disabled);
        }
        if requested.extinction_per_meter == 0.0 {
            return Err(ZeroExtinction);
        }
        let local_requested = requested.local_light_budget == 1;
        if !support.supports(requested.resolution)
            || !(support.shadowed_sun || (local_requested && support.shadowed_spot))
        {
            return Err(UnsupportedDevice);
        }
        let camera = camera.ok_or(UnsupportedView(FogViewRequirement::MainCamera))?;
        let (entity, camera, transform, projection, msaa, hdr, layers, resolution_override) =
            *camera;
        let unavailable = if !camera.is_active {
            Some(FogViewRequirement::Active)
        } else if !hdr {
            Some(FogViewRequirement::Hdr)
        } else if *msaa != Msaa::Off {
            Some(FogViewRequirement::SingleSample)
        } else if !matches!(projection, Projection::Perspective(_)) {
            Some(FogViewRequirement::Perspective)
        } else {
            None
        };
        if let Some(requirement) = unavailable {
            return Err(UnsupportedView(requirement));
        }
        let mut eligible = suns.iter().filter(|(_, authored, light, sun_layers)| {
            authored.0
                && light.shadow_maps_enabled
                && light.illuminance > 0.0
                && layers.intersects(sun_layers)
        });
        let (sun, sun_light) = if support.shadowed_sun {
            match (eligible.next(), eligible.next()) {
                (Some((sun, ..)), None) => (Some(sun), VolumetricSunLight::ShadowedSun),
                (Some(_), Some(_)) => (None, VolumetricSunLight::MultipleSuns),
                _ => (None, VolumetricSunLight::NoEligibleSun),
            }
        } else {
            (None, VolumetricSunLight::UnsupportedDevice)
        };
        let spot = (local_requested && support.shadowed_spot)
            .then(|| {
                select_spot(
                    projection,
                    transform,
                    layers,
                    requested.distance_meters,
                    spots.iter().filter(|(entity, ..)| {
                        shadow_policy
                            .as_ref()
                            .is_none_or(|policy| policy.spot_can_supply_fog(*entity))
                    }),
                )
            })
            .flatten();
        let local_light = match (local_requested, support.shadowed_spot, spot) {
            (false, _, _) => VolumetricLocalLight::Disabled,
            (true, false, _) => VolumetricLocalLight::UnsupportedDevice,
            (true, true, Some(_)) => VolumetricLocalLight::ShadowedSpot,
            (true, true, None) => VolumetricLocalLight::NoEligibleSpot,
        };
        if sun.is_none() && spot.is_none() {
            return Err(if local_requested {
                NoEligibleLight {
                    sun: sun_light,
                    local_light,
                }
            } else if sun_light == VolumetricSunLight::MultipleSuns {
                MultipleSuns
            } else {
                MissingSun
            });
        }
        let heights = water
            .iter()
            .filter(|(_, surface_layers)| surface_layers.intersects(layers))
            .map(|(surface, _)| surface.horizontal_height);
        let water = water_prefix(
            requested.transparent_water,
            support.transparent_water,
            heights,
            || {
                other_materials.iter().any(|(handle, mesh_layers)| {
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
            },
        );
        let extent = resolution_override
            .map(|override_size| override_size.0)
            .or_else(|| camera.physical_viewport_size())
            .filter(|extent| extent.min_element() > 0);
        let march_pixels = extent.map(|extent| {
            extent
                .to_array()
                .map(|side| side.div_ceil(requested.resolution.tile_width()))
        });
        let water_plane_height = water.plane_height();
        let settings = VolumetricFogSettings {
            transparent_water: water_plane_height.is_some(),
            local_light_budget: u8::from(spot.is_some()),
            ..requested
        };
        Ok((
            ActiveFog {
                camera: entity,
                sun,
                spot,
                settings,
                water_plane_height,
            },
            Active {
                settings,
                march_pixels,
                water,
                sun: sun_light,
                local_light,
            },
        ))
    };
    let (new, applied) = match resolve() {
        Ok((active, applied)) => (Some(active), applied),
        Err(applied) => (None, applied),
    };
    let observed = VolumetricFogObservation {
        capabilities: *support,
        applied,
    };
    let old = *previous;
    if old == new && *observation == observed {
        return;
    }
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
        let settings = new.settings;
        if old.is_none_or(|old| old.camera != new.camera || old.settings.steps != settings.steps) {
            commands.entity(new.camera).insert(VolumetricFog {
                step_count: settings.steps,
                ..default()
            });
        }
        if old.is_none_or(|old| !old.medium_matches(new)) {
            commands.entity(new.camera).insert(SunVolumetricFog {
                resolution: match settings.resolution {
                    VolumetricFogResolution::Full => SunVolumetricFogResolution::Full,
                    VolumetricFogResolution::Half => SunVolumetricFogResolution::Half,
                    VolumetricFogResolution::Quarter => SunVolumetricFogResolution::Quarter,
                },
                water_plane_height: new.water_plane_height,
                sun_shadows: new.sun.is_some(),
                local_spot: new.spot,
                distance_meters: settings.distance_meters,
                extinction_per_meter: settings.extinction_per_meter,
                scattering_albedo: settings.scattering_albedo,
                anisotropy: settings.anisotropy,
            });
        }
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
        effective = ?new,
        ?observed,
        "main view sun volumetric fog settings"
    );
    *previous = new;
    observation.set_if_neq(observed);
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
            if !light_layers.intersects(layers) || !light.shadow_maps_enabled {
                return None;
            }
            let score = spot_score(
                eye.translation,
                &frustum,
                fog_distance,
                light,
                transform.translation,
            )?;
            Some((entity, name.as_str(), score))
        })
        .max_by(|(_, left_name, left), (_, right_name, right)| {
            left.total_cmp(right)
                .then_with(|| right_name.cmp(left_name))
        })
        .map(|(entity, _, _)| entity)
}

pub(in crate::render) fn spot_score(
    eye: Vec3,
    frustum: &Frustum,
    fog_distance: f32,
    light: &SpotLight,
    position: Vec3,
) -> Option<f64> {
    let distance = eye.as_dvec3().distance(position.as_dvec3());
    if light.intensity <= 0.0
        || distance > f64::from(fog_distance) + f64::from(light.range)
        || !frustum.intersects_sphere(
            &Sphere {
                center: position.into(),
                radius: light.range,
            },
            true,
        )
    {
        return None;
    }
    let color = light.color.to_linear();
    let luminance = 0.2126 * color.red + 0.7152 * color.green + 0.0722 * color.blue;
    let score = f64::from(light.intensity) * f64::from(luminance) / distance.max(1.0).powi(2);
    (score.is_finite() && score > 0.0).then_some(score)
}

fn water_prefix(
    enabled: bool,
    supported: bool,
    mut heights: impl Iterator<Item = Option<f32>>,
    other_transparency: impl FnOnce() -> bool,
) -> VolumetricWaterPrefix {
    use VolumetricWaterPrefix::*;
    if !enabled {
        return Disabled;
    }
    if !supported {
        return UnsupportedDevice;
    }
    let Some(first) = heights.next() else {
        return NoWater;
    };
    let Some(height) = first.filter(|_| heights.all(|other| other == first)) else {
        return IncompatiblePlanes;
    };
    if other_transparency() {
        return OtherTransparentMaterials;
    }
    Active(height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ExteriorView, environment, render::PortalEye};
    use mundus_world::Sun;

    #[test]
    fn water_prefix_reports_why_the_plane_is_unavailable() {
        use VolumetricWaterPrefix::*;
        for (heights, expected) in [
            (vec![Some(2.0), Some(2.0)], Active(2.0)),
            (vec![Some(2.0), Some(3.0)], IncompatiblePlanes),
            (vec![Some(2.0), None], IncompatiblePlanes),
            (vec![], NoWater),
        ] {
            assert_eq!(
                water_prefix(true, true, heights.into_iter(), || false),
                expected
            );
        }
        assert_eq!(
            water_prefix(true, true, [Some(2.0)].into_iter(), || true),
            OtherTransparentMaterials
        );
        assert_eq!(
            water_prefix(true, false, [Some(2.0)].into_iter(), || false),
            UnsupportedDevice
        );
        assert_eq!(
            water_prefix(false, true, [Some(2.0)].into_iter(), || false),
            Disabled
        );
    }

    #[test]
    fn fog_follows_main_eye_and_transitions_between_joint_and_local_light() {
        let mut app = App::new();
        let settings = LightingSettings {
            volumetric_fog: VolumetricFogSettings {
                enabled: true,
                resolution: VolumetricFogResolution::Half,
                transparent_water: true,
                local_light_budget: 1,
                steps: 20,
                distance_meters: 250.0,
                ..default()
            },
            ..default()
        };
        app.insert_resource(settings)
            .init_resource::<Assets<StandardMaterial>>()
            .init_resource::<VolumetricFogObservation>()
            .insert_resource(VolumetricFogCapabilities {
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
                MainPassResolutionOverride(UVec2::new(1279, 719)),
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
        assert_eq!(
            app.world().resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::UnsupportedDevice
        );

        app.insert_resource(VolumetricFogCapabilities {
            full_resolution: true,
            half_resolution: true,
            transparent_water: false,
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
        assert!(matches!(
            world.resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::Active {
                march_pixels: Some([640, 360]),
                water: VolumetricWaterPrefix::UnsupportedDevice,
                sun: VolumetricSunLight::ShadowedSun,
                local_light: VolumetricLocalLight::ShadowedSpot,
                ..
            }
        ));
        let changed = |world: &World| {
            world
                .entity(main)
                .get_ref::<SunVolumetricFog>()
                .unwrap()
                .last_changed()
        };
        let medium_tick = changed(world);
        app.world_mut()
            .resource_mut::<LightingSettings>()
            .volumetric_fog
            .transparent_water = false;
        app.update();
        assert_eq!(changed(app.world()), medium_tick);
        assert!(matches!(
            app.world().resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::Active {
                water: VolumetricWaterPrefix::Disabled,
                ..
            }
        ));
        app.world_mut()
            .resource_mut::<LightingSettings>()
            .volumetric_fog
            .steps = 24;
        app.update();
        assert_eq!(changed(app.world()), medium_tick);
        assert_eq!(
            app.world().get::<VolumetricFog>(main).unwrap().step_count,
            24
        );

        app.world_mut()
            .resource_mut::<LightingSettings>()
            .volumetric_fog
            .resolution = VolumetricFogResolution::Quarter;
        app.update();
        let world = app.world();
        assert_eq!(
            world.get::<SunVolumetricFog>(main).unwrap().resolution,
            SunVolumetricFogResolution::Quarter
        );
        assert!(matches!(
            world.resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::Active {
                march_pixels: Some([320, 180]),
                ..
            }
        ));

        app.world_mut()
            .entity_mut(main)
            .insert(RenderLayers::layer(2));
        app.update();
        assert!(app.world().get::<VolumetricLight>(main_sun).is_none());
        assert!(app.world().get::<VolumetricLight>(portal_sun).is_some());
        assert!(app.world().get::<VolumetricLight>(brighter).is_none());
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_some());
        assert!(app.world().get::<VolumetricFog>(portal).is_none());

        for (sun_shadows, expected_sun) in [
            (false, VolumetricSunLight::NoEligibleSun),
            (true, VolumetricSunLight::ShadowedSun),
            (false, VolumetricSunLight::NoEligibleSun),
        ] {
            app.world_mut()
                .get_mut::<DirectionalLight>(portal_sun)
                .unwrap()
                .shadow_maps_enabled = sun_shadows;
            app.update();
            let world = app.world();
            let medium = world.get::<SunVolumetricFog>(main).unwrap();
            assert_eq!(medium.sun_shadows, sun_shadows);
            assert_eq!(medium.local_spot, Some(foreign_spot));
            assert_eq!(
                world.get::<VolumetricLight>(portal_sun).is_some(),
                sun_shadows
            );
            assert!(world.get::<VolumetricLight>(foreign_spot).is_some());
            assert!(matches!(
                world.resource::<VolumetricFogObservation>().applied,
                AppliedVolumetricFog::Active {
                    sun,
                    local_light: VolumetricLocalLight::ShadowedSpot,
                    ..
                } if sun == expected_sun
            ));
        }

        app.world_mut()
            .entity_mut(foreign_spot)
            .remove::<AuthoredVolumetricSpot>();
        app.update();
        assert!(app.world().get::<VolumetricLight>(foreign_spot).is_none());
        assert!(app.world().get::<VolumetricFog>(main).is_none());
        assert!(app.world().get::<SunVolumetricFog>(main).is_none());
        assert_eq!(
            app.world().resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::NoEligibleLight {
                sun: VolumetricSunLight::NoEligibleSun,
                local_light: VolumetricLocalLight::NoEligibleSpot,
            }
        );

        app.world_mut()
            .resource_mut::<LightingSettings>()
            .volumetric_fog
            .local_light_budget = 0;
        app.update();
        assert_eq!(
            app.world().resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::MissingSun
        );

        app.world_mut().entity_mut(main).remove::<Hdr>();
        app.update();
        assert_eq!(
            app.world().resource::<VolumetricFogObservation>().applied,
            AppliedVolumetricFog::UnsupportedView(FogViewRequirement::Hdr)
        );
    }
}
