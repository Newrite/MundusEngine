use super::*;
use crate::render::{MainEye, PortalEye};
use bevy::{
    app::SubApp,
    ecs::entity::ContainsEntity,
    pbr::{OpaqueSnapshot, PlanarWaterCapture, PlanarWaterReceiver, SceneCubeFace},
    render::{
        Extract,
        camera::ExtractedCamera,
        diagnostic::{RawGpuSpan, RawGpuView},
        renderer::{CurrentView, RenderDevice},
        view::ExtractedView,
    },
};
use std::collections::HashMap;

#[derive(Resource, Default)]
struct Eyes {
    main: Option<Entity>,
    portal: Option<Entity>,
    scene_cubes: HashMap<Entity, (Entity, u64)>,
}
#[derive(Resource, Default)]
struct Recording(bool);

pub(crate) fn install(app: &mut SubApp) {
    app.init_resource::<Eyes>()
        .init_resource::<Recording>()
        .add_systems(ExtractSchedule, extract)
        .add_observer(start)
        .add_observer(finish);
}

fn extract(
    mut eyes: ResMut<Eyes>,
    main: Extract<Query<Entity, With<MainEye>>>,
    portal: Extract<Query<Entity, With<PortalEye>>>,
    cubes: Extract<Query<(Entity, &crate::render::scene_probe::CaptureOwner)>>,
) {
    eyes.main = main.single().ok();
    eyes.portal = portal.single().ok();
    eyes.scene_cubes.clear();
    eyes.scene_cubes.extend(
        cubes
            .iter()
            .map(|(camera, owner)| (camera, (owner.eye, owner.generation))),
    );
}

fn scene_cube_view(
    camera: Entity,
    face: Option<u8>,
    owner: Option<(Entity, u64)>,
) -> Option<RawGpuView> {
    let (eye, generation) = owner?;
    let role = *[
        "scene_cube_face_0",
        "scene_cube_face_1",
        "scene_cube_face_2",
        "scene_cube_face_3",
        "scene_cube_face_4",
        "scene_cube_face_5",
    ]
    .get(usize::from(face?))?;
    Some(RawGpuView {
        camera: camera.to_bits(),
        role,
        eye: Some(eye.to_bits()),
        generation: Some(generation),
    })
}

// These observers run synchronously in camera_driver on the resource entity.
// At replacement the preceding view schedule has already applied its deferred
// RenderContext buffers. Even schedules outside the stock Core3d sets are covered.
fn start(
    on: On<Insert<CurrentView>>,
    active: Query<&CurrentView>,
    views: Query<(
        &ExtractedCamera,
        &ExtractedView,
        Option<&PlanarWaterCapture>,
        Option<&PlanarWaterReceiver>,
        Option<&OpaqueSnapshot>,
        Option<&SceneCubeFace>,
    )>,
    eyes: Res<Eyes>,
    mut state: ResMut<Recording>,
    rec: Option<Res<DiagnosticsRecorder>>,
    device: Res<RenderDevice>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    let Some(rec) = rec else { return };
    let Ok(current) = active.get(on.entity) else {
        return;
    };
    let Ok((_, view, mirror, receiver, screen, cube)) = views.get(current.0) else {
        return;
    };
    let camera = view.retained_view_entity.main_entity.id();
    let mut stamp = RawGpuView {
        camera: camera.to_bits(),
        role: "camera",
        eye: None,
        generation: None,
    };
    if let Some(mirror) = mirror {
        stamp = mirror.diagnostic_view(camera);
    } else if let Some(receiver) = receiver {
        stamp.role = "reflection_receiver";
        stamp.eye = Some(receiver.0.eye.to_bits());
        stamp.generation = Some(receiver.0.revision);
    } else if let Some(owned) = scene_cube_view(
        camera,
        cube.map(|c| c.face),
        eyes.scene_cubes.get(&camera).copied(),
    ) {
        stamp = owned;
    } else if Some(camera) == eyes.main {
        stamp.role = "main_eye";
        stamp.eye = Some(camera.to_bits());
        stamp.generation = screen.map(|s| s.space_revision);
    } else if Some(camera) == eyes.portal {
        stamp.role = "portal_eye";
    }
    let mut encoder = device.create_command_encoder(&Default::default());
    rec.begin_camera(&mut encoder, stamp);
    pending.push_encoder(encoder, "begin measured camera");
    state.0 = true;
}

fn finish(
    _: On<Discard<CurrentView>>,
    mut state: ResMut<Recording>,
    rec: Option<Res<DiagnosticsRecorder>>,
    device: Res<RenderDevice>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    if !std::mem::take(&mut state.0) {
        return;
    }
    if let Some(rec) = rec {
        let mut encoder = device.create_command_encoder(&Default::default());
        rec.end_camera(&mut encoder);
        pending.push_encoder(encoder, "end measured camera");
    }
}

pub(super) fn header(csv: &mut impl Write) -> io::Result<()> {
    writeln!(
        csv,
        "flight_row,render_serial,role,camera,eye,generation,ordinal,kind,path,status,queue_id,submission_id,begin_tick,end_tick,period_ns"
    )
}

fn interval(s: &RawGpuSpan) -> Option<(u64, u64)> {
    s.begin
        .zip(s.end)
        .filter(|(b, e)| s.status == "ok" && *b > 0 && e > b)
}

pub(super) fn emit(csv: &mut impl Write, tag: Tag, frame: &RawGpuSpans) -> io::Result<()> {
    let mut envelopes = HashMap::new();
    for s in &frame.spans {
        if s.pending_owner == Some("camera_schedule")
            && let Some(view) = s.view
        {
            envelopes
                .entry(view)
                .and_modify(|value| *value = None)
                .or_insert_with(|| interval(s));
        }
    }
    for s in &frame.spans {
        let Some(view) = s.view else { continue };
        let ticks = interval(s);
        let status = if let Err(err) = tag.submission {
            err
        } else if frame.status != "mapped" {
            frame.status
        } else if frame.omitted != 0 {
            "omitted_spans"
        } else if !frame.period_ns.is_finite() || frame.period_ns <= 0. {
            "invalid_period"
        } else if ticks.is_none() {
            if s.status == "ok" {
                "invalid_ticks"
            } else {
                s.status
            }
        } else if s.pending_owner == Some("camera_job") {
            "confirmed_job"
        } else if envelopes
            .get(&view)
            .copied()
            .flatten()
            .zip(ticks)
            .is_some_and(|((start, end), (b, e))| start <= b && e <= end)
        {
            "confirmed_view"
        } else {
            "unconfirmed_view_bounds"
        };
        write!(
            csv,
            "{},{},{},{},{},{},{},{},\"{}\",{status},",
            tag.row,
            tag.serial,
            view.role,
            view.camera,
            view.eye.map(|x| x.to_string()).unwrap_or_default(),
            view.generation.map(|x| x.to_string()).unwrap_or_default(),
            s.ordinal,
            s.kind,
            s.path.replace('"', "\"\"")
        )?;
        if matches!(status, "confirmed_view" | "confirmed_job")
            && let (Ok(queue), Some((b, e))) = (tag.submission, ticks)
        {
            writeln!(
                csv,
                "{},{},{b},{e},{}",
                queue.queue_id, queue.submitted, frame.period_ns
            )?;
        } else {
            writeln!(csv, ",,,,")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_cube_faces_require_both_the_physical_face_and_generation_owner() {
        let camera = Entity::from_raw_u32(1).unwrap();
        let eye = Entity::from_raw_u32(2).unwrap();
        let owner = Some((eye, 34));
        assert!(scene_cube_view(camera, None, owner).is_none());
        assert!(scene_cube_view(camera, Some(1), None).is_none());
        assert!(scene_cube_view(camera, Some(6), owner).is_none());
        let face = scene_cube_view(camera, Some(3), owner).unwrap();
        assert_eq!(
            (face.role, face.camera, face.eye, face.generation),
            (
                "scene_cube_face_3",
                camera.to_bits(),
                Some(eye.to_bits()),
                Some(34)
            )
        );
    }

    #[test]
    fn confirmation_requires_the_same_owner_interval_and_native_submission() {
        let mirror = RawGpuView {
            role: "planar_mirror",
            camera: 2,
            eye: Some(1),
            generation: Some(7),
        };
        let span = |view, owner, b, e| RawGpuSpan {
            view: Some(view),
            job_id: None,
            pending_owner: owner,
            ordinal: 0,
            path: "shadow".into(),
            kind: "render",
            begin: Some(b),
            end: Some(e),
            status: "ok",
        };
        let frame = RawGpuSpans {
            period_ns: 0.5,
            status: "mapped",
            omitted: 0,
            spans: vec![
                span(mirror, Some("camera_schedule"), 20, 80),
                span(mirror, None, 30, 40),
                span(
                    RawGpuView {
                        generation: Some(8),
                        ..mirror
                    },
                    None,
                    30,
                    40,
                ),
                span(mirror, None, 15, 40),
                span(mirror, Some("camera_job"), 5, 9),
            ],
        };
        let mut tag = Tag {
            row: 1,
            serial: 4,
            app_frame: 9,
            environment_actions: ["reused"; 2],
            rtgi: Default::default(),
            luts: Default::default(),
            submission: Ok(QueueSubmitSnapshot {
                queue_id: 3,
                submitted: 5,
            }),
        };
        let rows = |tag| {
            let mut csv = Vec::new();
            emit(&mut csv, tag, &frame).unwrap();
            String::from_utf8(csv).unwrap()
        };
        let confirmed = rows(tag);
        assert_eq!(confirmed.matches(",confirmed_view,3,5,").count(), 2);
        assert_eq!(
            confirmed.matches(",unconfirmed_view_bounds,,,,,").count(),
            2
        );
        assert_eq!(confirmed.matches(",confirmed_job,3,5,").count(), 1);
        tag.submission = Err("unexpected_submit_count");
        assert_eq!(
            rows(tag).matches(",unexpected_submit_count,,,,,").count(),
            5
        );
    }
    #[test]
    fn resource_insert_discard_brackets_every_schedule_including_last_removal() {
        #[derive(Resource, Default)]
        struct Edges(Vec<(bool, Entity)>);
        let mut world = World::new();
        world.init_resource::<Edges>();
        world.add_observer(
            |e: On<Insert<CurrentView>>, q: Query<&CurrentView>, mut edges: ResMut<Edges>| {
                edges.0.push((true, q.get(e.entity).unwrap().0));
            },
        );
        world.add_observer(
            |e: On<Discard<CurrentView>>, q: Query<&CurrentView>, mut edges: ResMut<Edges>| {
                edges.0.push((false, q.get(e.entity).unwrap().0));
            },
        );
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        world.insert_resource(CurrentView(a));
        world.insert_resource(CurrentView(b));
        world.remove_resource::<CurrentView>();
        assert_eq!(
            world.resource::<Edges>().0,
            [(true, a), (false, a), (true, b), (false, b)]
        );
    }
}
