//! Observe the verified native valley hold. This observer never drives the pilot.
mod masks;
mod planar;

use crate::{
    geometry::MeshStream,
    render::{
        MainEye,
        shadow_lod::Candidates,
        viewport_depth::{self, ViewportDepth},
    },
    route::{RECEIVER_FIXTURE_ENV, TerrainFlightRoute, record_terrain_flight},
};
use bevy::{
    camera::Camera,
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
    scoped_receiver: bool,
    export_only: bool,
    wait_reported: bool,
}

pub(super) fn install(app: &mut App, path: PathBuf) {
    let has_fixture = std::env::var_os(RECEIVER_FIXTURE_ENV).is_some();
    if has_fixture {
        viewport_depth::install(app);
        planar::install(app);
    }
    app.insert_resource(StandingShot {
        path,
        requested_row: None,
        export_only: std::env::var_os("MUNDUS_C3_PLANAR_OPTICS").is_some()
            && [
                "MUNDUS_C3_DEPTH_PROBE",
                "MUNDUS_C2_PAIRED_DEPTH_PROBE",
                "MUNDUS_MIRROR_C3_FINAL_DEPTH_PROBE",
            ]
            .iter()
            .all(|key| std::env::var_os(key).is_none()),
        wait_reported: false,
        scoped_receiver: has_fixture
            && std::env::var_os("MUNDUS_C3_RECEIVER_SCOPED_CAPTURE").as_deref()
                == Some("1".as_ref()),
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
    if (depth.is_some() || std::env::var_os("MUNDUS_C3_PLANAR_OPTICS").is_some())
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
    camera: Single<(Entity, &Camera, &GlobalTransform, &Transform), With<MainEye>>,
    mut viewport: Option<ResMut<ViewportDepth>>,
    (meshes, textures, terrain, pilot, stream): (
        Res<MeshStream>,
        Res<crate::texture::TextureStream>,
        Res<crate::terrain::TerrainStream>,
        Res<crate::Pilot>,
        Res<crate::stream::Stream>,
    ),
    coverage: Option<Res<crate::startup_coverage::StartupCoverage>>,
) {
    let row = route.recorded_rows();
    let (eye, optics, global, transform) = camera.into_inner();
    if route.valley_depth_row() != Some(row) || shot.requested_row.is_some() {
        return;
    }
    // After the startup material shot, its retained generation is historical.
    // Only a live witness can relax the ordinary material streaming gate.
    let live_material = coverage
        .as_deref()
        .filter(|p| p.is_material_witness() && !p.witness_captured());
    let scoped =
        shot.scoped_receiver && (route.material_witness().is_none() || live_material.is_some());
    // Request evidence for this eye while other assets stream. The rendered
    // receiver/control depths, HDR colors and physical C3 write establish the result.
    if scoped {
        let room = stream.ready_forest_room(&pilot.space, eye);
        let coverage = terrain.startup_coverage(&pilot.space, transform.translation);
        let material_ready = live_material.is_none_or(|p| p.target_generation().is_some());
        if route.receiver_fixture().is_none()
            || !optics.is_active
            || room.is_none()
            || !coverage.ready
            || !material_ready
        {
            if !shot.wait_reported {
                shot.wait_reported = true;
                info!(
                    flight_row = row,
                    ?eye,
                    active = optics.is_active,
                    ?room,
                    ?coverage,
                    material_ready,
                    "scoped C3 receiver awaiting coverage"
                );
            }
            return;
        }
    } else if !meshes.settled()
        || !textures.settled()
        || !terrain.spawn_capture_ready(&pilot.space, transform.translation)
    {
        return;
    }
    if let Some(fixture) = route.receiver_fixture() {
        let result = viewport
            .as_deref_mut()
            .ok_or("missing HDR viewport reader")
            .and_then(|viewport| {
                viewport.submit_world_pair(eye, optics, global, [fixture.receiver, fixture.control])
            });
        match result {
            Ok(id) => info!(
                "c3_receiver_hdr_request flight_row={row} app_frame={} id={id}",
                frame.0
            ),
            Err(reason) => {
                error!("c3_receiver_hdr_request failed flight_row={row} {reason}");
                return;
            }
        }
    }
    // A transiently unavailable projection has consumed no sample. Retry at
    // the next eligible row of this same standing hold.
    shot.requested_row = Some(row);
    if scoped {
        info!(
            flight_row = row, app_frame = frame.0,
            meshes_settled = meshes.settled(), textures_settled = textures.settled(),
            material_generation = ?live_material.and_then(|p| p.target_generation()),
            "scoped C3 receiver capture requested"
        );
    }
    let path = shot.path.clone();
    let pose = crate::pose(*transform);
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
    mut planar: Option<ResMut<planar::Capture>>,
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
    if let Some(planar) = planar.as_deref_mut()
        && let Some(fixture) = route.receiver_fixture()
    {
        planar.request(
            main.resource::<FrameCount>().0,
            row,
            mesh_frame,
            fixture.receiver,
            fixture.control,
        );
    }
    if main.resource::<StandingShot>().export_only {
        return;
    }
    c.capture_frame = Some(mesh_frame);
    if main.resource::<StandingShot>().scoped_receiver
        && let Some((eye, sun)) = c.camera_sun
        && let Some(light) = main.get::<GlobalTransform>(sun)
    {
        let rays = light.rotation() * Vec3::NEG_Z;
        info!(
            flight_row = row, app_frame = main.resource::<FrameCount>().0,
            ?eye, ?sun, rays = ?rays.to_array(), elevation_degrees = (-rays.y).asin().to_degrees(),
            "scoped C3 receiver light extracted"
        );
    }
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
        let paired = c.paired.and_then(|id| {
            let certificate = c.paired_sources.get(&id)?.certificate;
            Some((
                id,
                certificate.count,
                blake3::Hash::from_bytes(certificate.digest),
            ))
        });
        masks.extract(
            row,
            mesh_frame,
            owner,
            &main,
            paired,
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
