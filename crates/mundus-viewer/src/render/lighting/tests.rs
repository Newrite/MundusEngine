use super::*;
use crate::{
    config::{ExteriorShadows, ExteriorView, Overrides, quality::QualityProfile},
    environment,
    render::PortalEye,
};
use bevy::{
    camera::visibility::RenderLayers, core_pipeline::prepass::DepthPrepass,
    light::CascadeShadowConfig,
};
use bevy_water::water::material::StandardWaterMaterial;
use mundus_world::Sun;

#[test]
fn depth_normals_only_remove_the_half_ao_owned_prepass() {
    let mut settings = LightingSettings::default();
    settings.ambient_occlusion.enabled = true;
    settings.ambient_occlusion.resolution = AmbientOcclusionResolution::Half;
    let mut app = App::new();
    app.insert_resource(settings)
        .insert_resource(PreferDepthAoNormals)
        .insert_resource(LightingSupport::Device {
            ambient_occlusion: true,
        })
        .add_systems(Update, apply);
    let main = app
        .world_mut()
        .spawn((
            MainEye,
            Camera3d::default(),
            Msaa::Off,
            Projection::Perspective(default()),
            DepthPrepass,
        ))
        .id();
    app.update();
    assert!(
        app.world()
            .get::<DepthDerivedAmbientOcclusion>(main)
            .is_some()
    );
    assert!(app.world().get::<NormalPrepass>(main).is_none());

    app.world_mut()
        .resource_mut::<LightingSettings>()
        .ambient_occlusion
        .resolution = AmbientOcclusionResolution::Full;
    app.update();
    assert!(
        app.world()
            .get::<ScreenSpaceAmbientOcclusion>(main)
            .is_some()
    );
    assert!(
        app.world()
            .get::<DepthDerivedAmbientOcclusion>(main)
            .is_none()
    );
    assert!(app.world().get::<NormalPrepass>(main).is_some());

    app.world_mut()
        .resource_mut::<LightingSettings>()
        .ambient_occlusion
        .resolution = AmbientOcclusionResolution::Half;
    app.update();
    assert!(
        app.world()
            .get::<DepthDerivedAmbientOcclusion>(main)
            .is_some()
    );
    assert!(app.world().get::<NormalPrepass>(main).is_none());

    app.world_mut().entity_mut(main).insert(NormalPrepass);
    app.update();
    assert!(
        app.world()
            .get::<ScreenSpaceAmbientOcclusion>(main)
            .is_some()
    );
    assert!(
        app.world()
            .get::<DepthDerivedAmbientOcclusion>(main)
            .is_none()
    );
    app.insert_resource(LightingSettings::default());
    app.update();
    assert!(
        app.world()
            .get::<ScreenSpaceAmbientOcclusion>(main)
            .is_none()
    );
    assert!(app.world().get::<NormalPrepass>(main).is_some());
}

#[test]
fn lighting_settings_reach_main_eye_and_authored_sun() {
    let settings = serde_json::from_str::<Overrides>(
        r#"{"lighting":{
            "ambient_occlusion":{"enabled":true,"quality":"medium","resolution":"half","radius_meters":0.6,"thickness_meters":0.2},
            "contact_shadows":{"enabled":true,"linear_steps":12,"length_meters":0.5,"thickness_meters":0.05}
        }}"#,
    )
    .unwrap()
    .resolve(None, false, false)
    .unwrap()
    .lighting;
    let mut app = App::new();
    app.insert_resource(settings)
        .insert_resource(LightingSupport::Device {
            ambient_occlusion: false,
        })
        .init_resource::<environment::EnvironmentControls>()
        .init_resource::<Assets<StandardWaterMaterial>>()
        .add_systems(Update, (apply, environment::update).chain());
    let world = app.world_mut();
    let main = world
        .spawn((MainEye, Camera3d::default(), Msaa::Off, DepthPrepass))
        .id();
    let portal = world
        .spawn((PortalEye, Camera3d::default(), Msaa::Off, DepthPrepass))
        .id();
    let authored = Sun {
        direction: [0.0, -1.0, 0.0],
        color: [0.7, 0.8, 0.9],
        illuminance: 123.0,
        shadows: true,
        shadow_distance: 40.0,
    };
    let sun = world
        .spawn((
            environment::sunlight(&authored, ExteriorView::default()),
            RenderLayers::layer(0),
        ))
        .id();
    let authored = Sun {
        shadows: false,
        ..authored
    };
    let unshadowed_sun = world
        .spawn(environment::sunlight(&authored, ExteriorView::default()))
        .id();
    let unrelated_light = world
        .spawn(DirectionalLight {
            contact_shadows_enabled: true,
            ..default()
        })
        .id();

    app.update();
    let world = app.world();
    assert_eq!(
        world
            .get::<EffectiveLighting>(main)
            .unwrap()
            .applied
            .ambient_occlusion,
        AmbientOcclusion::UnsupportedDevice,
    );
    assert!(world.get::<ScreenSpaceAmbientOcclusion>(main).is_none());
    assert!(world.get::<NormalPrepass>(main).is_none());
    let contact = world.get::<ContactShadows>(main).unwrap();
    assert_eq!(
        (contact.linear_steps, contact.length, contact.thickness),
        (12, 0.5, 0.05)
    );
    assert!(world.get::<ContactShadows>(portal).is_none());
    assert!(world.get::<ScreenSpaceAmbientOcclusion>(portal).is_none());
    assert!(world.get::<EffectiveLighting>(portal).is_none());
    let sunlight = world.get::<DirectionalLight>(sun).unwrap();
    assert!(sunlight.contact_shadows_enabled && sunlight.shadow_maps_enabled);
    assert_eq!(sunlight.illuminance, 123.0);
    assert_eq!(sunlight.color, Color::srgb(0.7, 0.8, 0.9));
    assert!(
        !world
            .get::<DirectionalLight>(unshadowed_sun)
            .unwrap()
            .contact_shadows_enabled
    );
    assert!(
        world
            .get::<DirectionalLight>(unrelated_light)
            .unwrap()
            .contact_shadows_enabled
    );

    app.insert_resource(LightingSupport::Device {
        ambient_occlusion: true,
    });
    app.update();
    let ao = app
        .world()
        .get::<ScreenSpaceAmbientOcclusion>(main)
        .unwrap();
    assert_eq!(
        ao.quality_level,
        ScreenSpaceAmbientOcclusionQualityLevel::Medium
    );
    assert_eq!(ao.resolution, ScreenSpaceAmbientOcclusionResolution::Half);
    assert_eq!((ao.radius, ao.constant_object_thickness), (0.6, 0.2));
    assert!(app.world().get::<NormalPrepass>(main).is_some());

    app.world_mut().entity_mut(main).insert(Msaa::Sample4);
    app.update();
    let world = app.world();
    assert_eq!(
        world
            .get::<EffectiveLighting>(main)
            .unwrap()
            .applied
            .ambient_occlusion,
        AmbientOcclusion::Multisampled,
    );
    assert!(world.get::<ScreenSpaceAmbientOcclusion>(main).is_none());
    assert!(world.get::<NormalPrepass>(main).is_none());
    assert!(world.get::<ContactShadows>(main).is_some());

    // A normal prepass supplied by another feature survives a VBAO toggle.
    app.world_mut()
        .entity_mut(main)
        .insert((Msaa::Off, NormalPrepass));
    app.update();
    assert!(
        app.world()
            .get::<ScreenSpaceAmbientOcclusion>(main)
            .is_some()
    );

    // Existing route controls disable all direct shadows, including the contact refinement.
    app.world_mut()
        .resource_mut::<environment::EnvironmentControls>()
        .shadow_override = Some(false);
    app.update();
    let light = app.world().get::<DirectionalLight>(sun).unwrap();
    assert!(!light.shadow_maps_enabled && !light.contact_shadows_enabled);

    app.insert_resource(LightingSettings::default());
    app.world_mut()
        .resource_mut::<environment::EnvironmentControls>()
        .shadow_override = None;
    app.update();
    let world = app.world();
    assert!(world.get::<ContactShadows>(main).is_none());
    assert!(world.get::<ScreenSpaceAmbientOcclusion>(main).is_none());
    assert!(world.get::<NormalPrepass>(main).is_some());
    assert!(world.get::<DepthPrepass>(main).is_some());
    let light = world.get::<DirectionalLight>(sun).unwrap();
    assert!(light.shadow_maps_enabled);
    assert!(!light.contact_shadows_enabled);
}

#[test]
fn raster_filter_changes_only_the_main_camera_and_resets_to_the_profile_default() {
    let (profile, baseline) =
        QualityProfile::open(&mundus_vfs::Vfs::new(vec![]), None, None).unwrap();
    let authored = Sun {
        direction: [0.2, -1.0, 0.1],
        color: [0.7, 0.8, 0.9],
        illuminance: 123.0,
        shadows: true,
        shadow_distance: 40.0,
    };
    for (legacy, inherited, custom) in [
        (
            None,
            RasterShadowFilter::Gaussian,
            RasterShadowFilter::Hardware2x2,
        ),
        (
            Some(ExteriorView {
                shadows: Some(ExteriorShadows {
                    hardware_2x2_main_eye: true,
                    ..default()
                }),
                ..default()
            }),
            RasterShadowFilter::Hardware2x2,
            RasterShadowFilter::Gaussian,
        ),
    ] {
        let mut app = App::new();
        app.insert_resource(baseline)
            .insert_resource(LightingSupport::Device {
                ambient_occlusion: false,
            })
            .init_resource::<Assets<StandardMaterial>>()
            .add_systems(Update, apply);
        if let Some(exterior) = legacy {
            app.insert_resource(exterior);
        }
        let world = app.world_mut();
        let main = world
            .spawn((MainEye, Camera3d::default(), Msaa::Off, DepthPrepass))
            .id();
        let portal = world
            .spawn((PortalEye, Camera3d::default(), Msaa::Off, DepthPrepass))
            .id();
        let root = world.spawn_empty().id();
        let sun = world
            .spawn((ChildOf(root), environment::sunlight(&authored, default())))
            .id();
        let material = world
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial::default());
        let draw = world
            .spawn((ChildOf(root), MeshMaterial3d(material.clone())))
            .id();
        let bounds = world
            .get::<CascadeShadowConfig>(sun)
            .unwrap()
            .bounds
            .clone();
        let transform = *world.get::<Transform>(sun).unwrap();

        for (settings, filter) in [
            (baseline, inherited),
            (
                LightingSettings {
                    raster_shadow_filter: Some(custom),
                    ..baseline
                },
                custom,
            ),
            (profile.baseline(), inherited),
        ] {
            app.insert_resource(settings);
            app.update();
            let world = app.world();
            assert_eq!(
                world.get::<ShadowFilteringMethod>(main),
                Some(&filter.into())
            );
            assert_eq!(
                world
                    .get::<EffectiveLighting>(main)
                    .unwrap()
                    .applied
                    .raster_shadow_filter,
                Some(filter)
            );
            assert!(world.get::<ShadowFilteringMethod>(portal).is_none());
            let light = world.get::<DirectionalLight>(sun).unwrap();
            assert!(light.shadow_maps_enabled);
            assert_eq!(light.illuminance, authored.illuminance);
            assert_eq!(light.color, Color::srgb(0.7, 0.8, 0.9));
            assert_eq!(world.get::<Transform>(sun), Some(&transform));
            assert_eq!(
                world.get::<CascadeShadowConfig>(sun).unwrap().bounds,
                bounds
            );
            assert_eq!(world.get::<ChildOf>(sun).unwrap().parent(), root);
            assert_eq!(world.get::<ChildOf>(draw).unwrap().parent(), root);
            assert_eq!(
                world
                    .get::<MeshMaterial3d<StandardMaterial>>(draw)
                    .unwrap()
                    .0,
                material
            );
        }
    }
}
