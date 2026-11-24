//! Observe the verified native valley hold. This observer never drives the pilot.
mod masks;

use crate::{
    geometry::MeshStream,
    render::{MainEye, shadow_lod::Candidates},
    route::{TerrainFlightRoute, record_terrain_flight},
};
use bevy::{
    diagnostic::FrameCount,
    prelude::*,
    render::{
        Extract, ExtractSchedule, MainWorld, RenderApp,
        view::screenshot::{Capturing, Screenshot, ScreenshotCaptured},
    },
    tasks::AsyncComputeTaskPool,
};
use std::path::PathBuf;

#[derive(Resource)]
struct StandingShot {
    path: PathBuf,
    requested_row: Option<u64>,
}

pub(super) fn install(app: &mut App, path: PathBuf) {
    app.insert_resource(StandingShot {
        path,
        requested_row: None,
    })
    .add_systems(
        Update,
        request
            .after(record_terrain_flight)
            .run_if(resource_exists::<TerrainFlightRoute>),
    );
    app.sub_app_mut(RenderApp)
        .init_resource::<super::witnesses::Snapshot>()
        .add_systems(
            ExtractSchedule,
            extract_standing.after(super::super::extract),
        );
    let receipt = std::env::var_os("MUNDUS_C3_MASK_RECEIPTS").map(PathBuf::from);
    let depth = std::env::var_os("MUNDUS_C3_MASK_D32").map(PathBuf::from);
    if depth.is_some()
        && std::env::var_os("MUNDUS_C3_MASK_D32_FIVE_DEGREES").as_deref() == Some("1".as_ref())
    {
        app.add_systems(Update, masks::five_degrees);
    }
    if receipt.is_some() || depth.is_some() {
        masks::install(app.sub_app_mut(RenderApp), receipt, depth);
    }
}

fn take_row(consumed: &mut Option<u64>, current: u64, target: Option<u64>) -> bool {
    if consumed.is_some() || current == 0 || target != Some(current) {
        return false;
    }
    *consumed = Some(current);
    true
}

fn take_requested(
    consumed: &mut Option<u64>,
    current: u64,
    target: Option<u64>,
    requested: Option<u64>,
) -> bool {
    target == requested && take_row(consumed, current, requested)
}

fn request(
    mut commands: Commands,
    mut shot: ResMut<StandingShot>,
    route: Res<TerrainFlightRoute>,
    frame: Res<FrameCount>,
    camera: Single<&Transform, With<MainEye>>,
    (meshes, textures, terrain, pilot): (
        Res<MeshStream>,
        Res<crate::texture::TextureStream>,
        Res<crate::terrain::TerrainStream>,
        Res<crate::Pilot>,
    ),
) {
    let row = route.recorded_rows();
    if route.valley_depth_row() != Some(row)
        || !meshes.settled()
        || !textures.settled()
        || !terrain.spawn_capture_ready(&pilot.space, camera.translation)
        || !take_row(&mut shot.requested_row, row, Some(row))
    {
        return;
    }
    let path = shot.path.clone();
    let pose = crate::pose(**camera);
    info!(
        "c3_still_request flight_row={row} app_frame={} actual_translation={:?} actual_rotation={:?}",
        frame.0, pose.translation, pose.rotation
    );
    commands
        .spawn(Screenshot::primary_window())
        .observe(move |_: On<Add<Capturing>>, frame: Res<FrameCount>| {
            info!(
                "c3_still_png_extract flight_row={row} app_frame={}",
                frame.0
            );
        })
        .observe(move |mut capture: On<ScreenshotCaptured>| {
            let image = std::mem::take(&mut capture.event_mut().image);
            let path = path.clone();
            AsyncComputeTaskPool::get()
                .spawn(async move {
                    let saved = image
                        .try_into_dynamic()
                        .map_err(|error| error.to_string())
                        .and_then(|image| {
                            image
                                .into_rgb8()
                                .save(&path)
                                .map_err(|error| error.to_string())
                        });
                    match saved {
                        Ok(()) => info!(
                            "c3_still_png_saved flight_row={row} path={}",
                            path.display()
                        ),
                        Err(error) => error!("c3_still_png_failed flight_row={row} {error}"),
                    }
                })
                .detach();
        });
}

type RigidInputs = (
    Entity,
    &'static GlobalTransform,
    Option<&'static bevy::pbr::StaticMeshInstances>,
    Option<&'static crate::stream::PlacementIdentity>,
    &'static Mesh3d,
    &'static MeshMaterial3d<StandardMaterial>,
);

type Undeformed = (
    Without<bevy::mesh::skinning::SkinnedMesh>,
    Without<bevy::mesh::morph::MorphWeights>,
);

fn extract_standing(
    main: Res<MainWorld>,
    mut c: ResMut<Candidates>,
    groups: Extract<Query<RigidInputs, Undeformed>>,
    globals: Extract<Query<&GlobalTransform>>,
    mut snapshot: ResMut<super::witnesses::Snapshot>,
    mut masks: Option<ResMut<masks::Capture>>,
    mut partition: Option<ResMut<super::cohort_partition::Partition>>,
    mut consumed: Local<Option<u64>>,
) {
    let Some(route) = main.get_resource::<TerrainFlightRoute>() else {
        return;
    };
    let row = route.recorded_rows();
    let requested = main.resource::<StandingShot>().requested_row;
    if !take_requested(&mut consumed, row, route.valley_depth_row(), requested) {
        return;
    }
    let meshes = main.resource::<MeshStream>();
    let mesh_frame = meshes.frame();
    c.capture_frame = Some(mesh_frame);
    snapshot.capture(
        row,
        main.resource::<StandingShot>()
            .path
            .with_extension("casters.json"),
        c.camera_sun,
        &main,
        groups.iter(),
        |entity| globals.get(entity).ok().copied(),
    );
    if let Some(partition) = partition.as_deref_mut() {
        snapshot.extract_partition(partition, &main, row);
    }
    if let Some(masks) = masks.as_deref_mut()
        && let Some(owner) = c.camera_sun
    {
        masks.extract(
            row,
            mesh_frame,
            owner,
            &main,
            c.paired.clone(),
            groups
                .iter()
                .filter_map(|(entity, _, group, _, mesh, _)| Some((entity, group?, mesh.id()))),
        );
    }
    info!(
        "c3_still_extract flight_row={row} mesh_frame={mesh_frame} app_frame={}",
        main.resource::<FrameCount>().0
    );
}

#[test]
fn extraction_requires_the_same_requested_and_recorded_hold() {
    let mut fired = None;
    for (current, first, request) in [
        (21, None, None),
        (22, Some(22), None),
        (22, None, Some(22)),
        (22, Some(22), Some(21)),
        (23, Some(22), Some(22)),
    ] {
        assert!(!take_requested(&mut fired, current, first, request));
        assert_eq!(fired, None);
    }
    assert!(take_requested(&mut fired, 24, Some(24), Some(24)));
    assert!(!take_requested(&mut fired, 24, Some(24), Some(24)));
}

#[test]
fn requested_steady_row_is_consumed_only_once() {
    let mut fired = None;
    for (row, accepted) in [(0, Some(0)), (2, None), (3, None), (6, Some(5))] {
        assert!(!take_row(&mut fired, row, accepted));
        assert_eq!(fired, None);
    }
    assert!(take_row(&mut fired, 7, Some(7)));
    assert_eq!(fired, Some(7));
    assert!(!take_row(&mut fired, 7, Some(7)));
    assert!(!take_row(&mut fired, 8, Some(8)));
}
