//! Observe the flight recorder's accepted westward motion. This observer never drives the pilot.
use crate::{
    geometry::MeshStream,
    render::{MainEye, shadow_lod::Candidates},
    route::{TerrainFlightRoute, record_terrain_flight},
};
use bevy::{
    diagnostic::FrameCount,
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        view::screenshot::{Capturing, Screenshot, ScreenshotCaptured},
    },
    tasks::AsyncComputeTaskPool,
};
use std::path::PathBuf;

#[derive(Resource)]
struct ReturnShot {
    path: PathBuf,
    requested_row: Option<u64>,
}

pub(super) fn install(app: &mut App, path: PathBuf) {
    app.insert_resource(ReturnShot {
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
        .add_systems(ExtractSchedule, extract_return.after(super::super::extract));
}

fn take_row(consumed: &mut Option<u64>, current: u64, first_return: Option<u64>) -> bool {
    if consumed.is_some() || current == 0 || first_return != Some(current) {
        return false;
    }
    *consumed = Some(current);
    true
}

fn take_requested(
    consumed: &mut Option<u64>,
    current: u64,
    first_return: Option<u64>,
    requested: Option<u64>,
) -> bool {
    first_return == requested && take_row(consumed, current, requested)
}

fn request(
    mut commands: Commands,
    mut shot: ResMut<ReturnShot>,
    route: Res<TerrainFlightRoute>,
    frame: Res<FrameCount>,
    camera: Single<&Transform, With<MainEye>>,
) {
    let row = route.recorded_rows();
    if !take_row(&mut shot.requested_row, row, route.first_return_row()) {
        return;
    }
    let path = shot.path.clone();
    let pose = crate::pose(**camera);
    info!(
        "c3_return_request flight_row={row} app_frame={} actual_translation={:?} actual_rotation={:?}",
        frame.0, pose.translation, pose.rotation
    );
    commands
        .spawn(Screenshot::primary_window())
        .observe(move |_: On<Add<Capturing>>, frame: Res<FrameCount>| {
            info!(
                "c3_return_png_extract flight_row={row} app_frame={}",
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
                            "c3_return_png_saved flight_row={row} path={}",
                            path.display()
                        ),
                        Err(error) => error!("c3_return_png_failed flight_row={row} {error}"),
                    }
                })
                .detach();
        });
}

fn extract_return(
    main: Res<MainWorld>,
    mut c: ResMut<Candidates>,
    mut consumed: Local<Option<u64>>,
) {
    let Some(route) = main.get_resource::<TerrainFlightRoute>() else {
        return;
    };
    let row = route.recorded_rows();
    let requested = main.resource::<ReturnShot>().requested_row;
    if !take_requested(&mut consumed, row, route.first_return_row(), requested) {
        return;
    }
    let mesh_frame = main.resource::<MeshStream>().frame();
    c.capture_frame = Some(mesh_frame);
    info!(
        "c3_return_extract flight_row={row} mesh_frame={mesh_frame} app_frame={}",
        main.resource::<FrameCount>().0
    );
}

#[test]
fn extraction_requires_the_same_requested_and_recorded_return() {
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
fn positive_accepted_return_row_is_consumed_only_once() {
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
