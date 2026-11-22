use super::*;
use crate::GrassStyle;
use bevy::asset::{AssetApp, AssetPlugin, Assets, Handle};
use bevy::image::Image;
use bevy::prelude::{GlobalTransform, Mesh, MinimalPlugins};
use bevy::render::MainWorld;

/// Run the production table schedule and extraction independently so the test
/// can inject mutations in the same gap as a late main-world system.
fn fixture(snapshot: bool) -> (App, World) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<GrassStyle>()
        .init_asset::<Mesh>()
        .init_asset::<Image>()
        .add_plugins(fields::plugin);
    if snapshot {
        fields::enable_owner_snapshot(&mut app);
    }
    let mut render = World::new();
    render.init_resource::<Submission>();
    render.insert_resource(OwnerJoin {
        budget: Duration::from_secs(5),
        snapshot,
    });
    let mut schedule = Schedule::new(ExtractSchedule);
    schedule.add_systems(begin);
    render.add_schedule(schedule);
    (app, render)
}

fn extract(app: &mut App, render: &mut World) -> Result<u64, GrassWitnessReason> {
    let mut main = MainWorld::default();
    std::mem::swap(app.world_mut(), &mut *main);
    render.insert_resource(main);
    render.run_schedule(ExtractSchedule);
    let mut main = render.remove_resource::<MainWorld>().unwrap();
    std::mem::swap(app.world_mut(), &mut *main);
    let frame = render.resource::<Submission>();
    frame.owners.ok_or_else(|| frame.owner_failure.unwrap())
}

fn spawn(app: &mut App, style: Handle<GrassStyle>, x: f32) -> Entity {
    app.world_mut()
        .spawn((
            GrassField {
                style,
                size: Vec2::splat(8.),
                ..Default::default()
            },
            GlobalTransform::from_xyz(x, 0., 0.),
        ))
        .id()
}

#[test]
fn two_built_owners_join_but_a_late_move_stays_unknown_until_the_new_envelope() {
    let (mut app, mut render) = fixture(true);
    let style = app
        .world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .add(GrassStyle::MEADOW);
    let a = spawn(&mut app, style.clone(), 50.);
    let b = spawn(&mut app, style, 100.);
    app.update();
    assert!(extract(&mut app, &mut render).is_ok());
    *app.world_mut().get_mut::<GlobalTransform>(a).unwrap() =
        GlobalTransform::from_xyz(60., 0., 0.);
    *app.world_mut().get_mut::<GlobalTransform>(b).unwrap() =
        GlobalTransform::from_xyz(90., 0., 0.);
    app.update();
    assert!(extract(&mut app, &mut render).is_ok());
    *app.world_mut().get_mut::<GlobalTransform>(b).unwrap() = GlobalTransform::IDENTITY;
    assert_eq!(
        extract(&mut app, &mut render),
        Err(GrassWitnessReason::ChangedOwner {
            owner: b,
            field: false,
            transform: true,
            overrides: false
        })
    );
    app.update();
    assert!(extract(&mut app, &mut render).is_ok());
    let table = app.world().resource::<FieldTables>();
    let slot = table.slots.iter().find(|s| s.entity == b).unwrap();
    let field = &table.fields[slot.first];
    assert!(!owner_apart(
        Vec2::ZERO,
        Vec2::ONE,
        field.min_corner.truncate().xz(),
        field.axis.truncate().truncate(),
        field.extent.truncate().truncate(),
        0.
    ));
    app.world_mut().despawn(b);
    assert_eq!(
        extract(&mut app, &mut render),
        Err(GrassWitnessReason::OwnerCountMismatch)
    );
}

#[test]
fn add_remove_and_readd_overrides_refresh_cpu_proof_without_uploading_equal_rows() {
    let (mut app, mut render) = fixture(true);
    let style = app
        .world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .add(GrassStyle::MEADOW);
    let a = spawn(&mut app, style, 20.);
    app.update();
    app.update();
    let version = extract(&mut app, &mut render).unwrap();
    let rows = app.world().resource::<FieldTables>().fields.clone();
    let late = Err(GrassWitnessReason::ChangedOwner {
        owner: a,
        field: false,
        transform: false,
        overrides: true,
    });
    app.world_mut()
        .entity_mut(a)
        .insert(GrassFieldOverrides::default());
    assert_eq!(extract(&mut app, &mut render), late);
    app.update();
    assert_eq!(extract(&mut app, &mut render), Ok(version));
    app.world_mut()
        .entity_mut(a)
        .remove::<GrassFieldOverrides>();
    assert_eq!(extract(&mut app, &mut render), late);
    app.world_mut()
        .entity_mut(a)
        .insert(GrassFieldOverrides::default());
    assert_eq!(extract(&mut app, &mut render), late);
    app.update();
    assert_eq!(extract(&mut app, &mut render), Ok(version));
    assert!(std::sync::Arc::ptr_eq(
        &rows,
        &app.world().resource::<FieldTables>().fields
    ));
}

#[test]
fn missing_style_mask_and_height_keep_old_snapshot_unavailable() {
    for missing in ["style", "mask", "height"] {
        let (mut app, mut render) = fixture(true);
        let style = app
            .world_mut()
            .resource_mut::<Assets<GrassStyle>>()
            .add(GrassStyle::MEADOW);
        let a = spawn(&mut app, style, 20.);
        app.update();
        let version = extract(&mut app, &mut render).unwrap();
        let mut f = app.world_mut().get_mut::<GrassField>(a).unwrap();
        match missing {
            "style" => f.style = Handle::default(),
            "mask" => f.density_map = Some(Handle::default()),
            _ => {
                f.ground = GrassGround::Heightmap {
                    image: Handle::default(),
                    height_scale: 1.,
                }
            }
        }
        assert!(extract(&mut app, &mut render).is_err());
        app.update();
        assert_eq!(app.world().resource::<FieldTables>().version, version);
        assert_eq!(
            extract(&mut app, &mut render),
            Err(GrassWitnessReason::OwnerTableDirty)
        );
    }
}

#[test]
fn legacy_change_gate_still_revokes_freshly_rebuilt_transform() {
    let (mut app, mut render) = fixture(false);
    let style = app
        .world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .add(GrassStyle::MEADOW);
    let a = spawn(&mut app, style, 20.);
    app.update();
    let _ = extract(&mut app, &mut render);
    *app.world_mut().get_mut::<GlobalTransform>(a).unwrap() = GlobalTransform::IDENTITY;
    app.update();
    assert_eq!(
        extract(&mut app, &mut render),
        Err(GrassWitnessReason::ChangedOwner {
            owner: a,
            field: false,
            transform: true,
            overrides: false
        })
    );
    assert!(!app.world().contains_resource::<OwnerSnapshot>());
}

#[test]
fn a_retained_bake_cannot_vouch_for_a_missing_replacement_mesh() {
    let (mut app, mut render) = fixture(true);
    let style = app
        .world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .add(GrassStyle::MEADOW);
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(crate::ground::tests::slope(Vec2::splat(8.), 2.));
    let a = spawn(&mut app, style, 0.);
    app.world_mut().get_mut::<GrassField>(a).unwrap().ground = GrassGround::mesh(mesh);
    app.update();
    assert!(extract(&mut app, &mut render).is_ok());
    app.world_mut().get_mut::<GrassField>(a).unwrap().ground = GrassGround::mesh(Handle::default());
    app.update();
    assert!(app.world().resource::<MeshGrounds>().image(a).is_some());
    assert_eq!(
        extract(&mut app, &mut render),
        Err(GrassWitnessReason::PendingGround(a))
    );
}

#[test]
fn asset_removal_after_the_builder_is_rejected_before_events_are_flushed() {
    let (mut app, mut render) = fixture(true);
    let style = app
        .world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .add(GrassStyle::MEADOW);
    let a = spawn(&mut app, style.clone(), 0.);
    app.update();
    assert!(extract(&mut app, &mut render).is_ok());
    app.world_mut()
        .resource_mut::<Assets<GrassStyle>>()
        .remove(style.id());
    assert_eq!(
        extract(&mut app, &mut render),
        Err(GrassWitnessReason::PendingOwnerAsset(a))
    );
}
