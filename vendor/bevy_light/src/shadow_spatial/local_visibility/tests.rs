use super::*;
use crate::{
    PointLight, SpotLight, check_point_light_mesh_visibility,
    cluster::ClusterVisibilityClass,
    shadow_spatial::{ShadowPageDomain, ShadowSpatialGeneration},
    update_point_light_frusta, update_spot_light_frusta,
};
use bevy_app::{App, PostUpdate, TaskPoolPlugin};
use bevy_camera::{
    primitives::CubemapFrusta,
    visibility::{CubemapVisibleEntities, VisibleEntities},
};
use bevy_math::{Vec3, Vec3A};
use core::any::TypeId;

#[test]
fn local_physical_maps_skip_rejected_members_and_keep_stock_casters() {
    let mut app = App::new();
    app.add_plugins(TaskPoolPlugin::default())
        .init_resource::<ShadowCasterCuts>();
    app.add_systems(
        PostUpdate,
        (
            update_point_light_frusta,
            update_spot_light_frusta,
            check_point_light_mesh_visibility,
        )
            .chain(),
    );
    let domain = app.world_mut().spawn(ShadowSpatialGeneration(1)).id();
    let roots = [0, 1, 2].map(|_| app.world_mut().spawn(ShadowPageDomain(domain)).id());
    let spawn = |w: &mut World, x: f32, z: f32| {
        w.spawn((
            Mesh3d::default(),
            InheritedVisibility::VISIBLE,
            ViewVisibility::HIDDEN,
            GlobalTransform::from_translation(Vec3::new(x, 0., z)),
            Aabb {
                center: Vec3A::ZERO,
                half_extents: Vec3A::splat(0.1),
            },
        ))
        .id()
    };
    let mut grouped = Vec::new();
    for ((x, z), page) in [(0., -8.), (8., 0.), (70., 0.)].into_iter().zip(roots) {
        let mesh = spawn(app.world_mut(), x, z);
        app.world_mut()
            .entity_mut(mesh)
            .insert(ShadowCasterPage(page));
        grouped.push(mesh);
    }
    let moving = spawn(app.world_mut(), 0., -6.);
    let unrestricted = spawn(app.world_mut(), 70., 0.);
    app.world_mut()
        .entity_mut(unrestricted)
        .insert((ShadowCasterPage(roots[2]), NoFrustumCulling));
    let unbounded = spawn(app.world_mut(), 70., 0.);
    app.world_mut()
        .entity_mut(unbounded)
        .remove::<Aabb>()
        .insert(ShadowCasterPage(roots[2]));
    let clipped = spawn(app.world_mut(), 18., -18.); // Cube frustum hit, outside the range sphere.
    let masked = spawn(app.world_mut(), 0., -8.);
    app.world_mut()
        .entity_mut(masked)
        .insert(RenderLayers::layer(2));
    let point = app
        .world_mut()
        .spawn((
            PointLight {
                range: 20.,
                shadow_maps_enabled: true,
                ..Default::default()
            },
            ViewVisibility::VISIBLE,
        ))
        .id();
    let spot = app
        .world_mut()
        .spawn((
            SpotLight {
                range: 20.,
                shadow_maps_enabled: true,
                ..Default::default()
            },
            ViewVisibility::VISIBLE,
        ))
        .id();
    for _ in 0..2 {
        // main and linked cameras see the same physical maps
        let mut lights = VisibleEntities::default();
        for light in [point, spot] {
            lights.push(light, TypeId::of::<ClusterVisibilityClass>());
        }
        app.world_mut().spawn(lights);
    }
    let snapshot = |w: &World| {
        let cube = w.get::<CubemapVisibleEntities>(point).unwrap();
        let mut lists = cube
            .iter()
            .map(|face| face.entities.clone())
            .collect::<Vec<_>>();
        lists.push(w.get::<VisibleMeshEntities>(spot).unwrap().entities.clone());
        lists
    };
    app.update();
    let stock = snapshot(app.world());
    assert!(
        stock[..6].iter().any(|list| list.contains(&grouped[1])) && !stock[6].contains(&grouped[1])
    );
    assert!(stock[6].contains(&grouped[0]) && stock[6].contains(&moving));
    assert!(
        stock
            .iter()
            .all(|list| list.contains(&unrestricted) && list.contains(&unbounded))
    );
    assert!(stock.iter().all(|list| !list.contains(&grouped[2])
        && !list.contains(&clipped)
        && !list.contains(&masked)));
    let point_frusta = app
        .world()
        .get::<CubemapFrusta>(point)
        .unwrap()
        .frusta
        .clone();
    let spot_frusta = [*app.world().get::<Frustum>(spot).unwrap()];
    let mut cube_hits = Vec::new();
    for (&page, mesh) in roots.iter().zip(&grouped) {
        let mask = stock[..6]
            .iter()
            .enumerate()
            .fold(0, |bits, (i, l)| bits | (u8::from(l.contains(mesh)) << i));
        if mask != 0 {
            cube_hits.push((page, mask));
        }
    }
    let sphere = Sphere {
        center: Vec3A::ZERO,
        radius: 20.,
    };
    let publish = |w: &mut World| {
        let mut cuts = w.resource_mut::<ShadowCasterCuts>();
        assert!(cuts.publish_local(
            LocalShadowMap::Point(point),
            &point_frusta,
            &sphere,
            domain,
            1,
            cube_hits.clone()
        ));
        assert!(cuts.publish_local(
            LocalShadowMap::Spot(spot),
            &spot_frusta,
            &sphere,
            domain,
            1,
            vec![(roots[0], 1)]
        ));
    };
    publish(app.world_mut());
    app.update();
    assert_eq!(snapshot(app.world()), stock);
    let cuts = app.world().resource::<ShadowCasterCuts>();
    for (map, expected) in [
        (LocalShadowMap::Point(point), 2),
        (LocalShadowMap::Spot(spot), 1),
    ] {
        let work = cuts.local_work(map).unwrap();
        assert_eq!(
            (work.hit_pages, work.member_visits, work.fallback_pages),
            (expected, expected, 0)
        );
        assert_eq!(work.stock_visits, 5);
    }
    // Old bounds generation cannot reject the third roster after an editor move.
    publish(app.world_mut());
    app.world_mut()
        .entity_mut(domain)
        .insert(ShadowSpatialGeneration(2));
    app.world_mut()
        .entity_mut(grouped[2])
        .insert(GlobalTransform::from_translation(Vec3::new(0., 0., -3.)));
    app.update();
    assert!(snapshot(app.world())[6].contains(&grouped[2]));
    assert_eq!(
        app.world()
            .resource::<ShadowCasterCuts>()
            .local_work(LocalShadowMap::Spot(spot))
            .unwrap()
            .fallback_pages,
        3
    );
    // Physical motion refits the spot cone before visibility and invalidates a
    // previously published frustum even if the room generation appears current.
    assert!(
        app.world_mut()
            .resource_mut::<ShadowCasterCuts>()
            .publish_local(
                LocalShadowMap::Spot(spot),
                &spot_frusta,
                &sphere,
                domain,
                2,
                vec![(roots[0], 1), (roots[2], 1)]
            )
    );
    app.world_mut()
        .entity_mut(spot)
        .insert(GlobalTransform::from_translation(Vec3::new(8., 0., 5.)));
    app.update();
    let moved = snapshot(app.world());
    assert!(moved[6].contains(&grouped[1]));
    assert_eq!(
        app.world()
            .resource::<ShadowCasterCuts>()
            .local_work(LocalShadowMap::Spot(spot))
            .unwrap()
            .member_visits,
        0
    );
    app.update(); // no authority
    assert_eq!(snapshot(app.world()), moved);
}
