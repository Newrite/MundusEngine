//! Verify keyed lookup around actual room admission and retirement.

use super::{KeyedPlacementLookupTicket, Stream, probe::keyed_reply_record};
use crate::{
    Pilot, SceneIndex, memory::Memory, portal, records_host::SessionRecords, startup, transform,
};
use bevy::{
    prelude::*,
    tasks::{IoTaskPool, TaskPool},
};
use mundus_records::PlacementKey;
use mundus_world::KeyedPlacementLookupOutcome;
use serde_json::json;
use std::{
    io,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Resource)]
struct Lifecycle {
    key: PlacementKey,
    room: String,
    expected: KeyedPlacementLookupOutcome,
    max_read_bytes: u64,
    deadline: Instant,
    stage: Stage,
    entry_portal: Option<String>,
}

enum Stage {
    Enter,
    Depart(Entity),
    Evict(Entity),
    Lookup {
        root: Entity,
        room_requests: u32,
        ticket: KeyedPlacementLookupTicket,
    },
    Finished,
}

pub(crate) fn install(app: &mut App, key: PlacementKey, max_read_bytes: u64) -> io::Result<()> {
    IoTaskPool::get_or_init(TaskPool::new);
    let stream = app.world().resource::<Stream>();
    let memory = app.world().resource::<Memory>();
    if stream.requested != 0 || stream.resident_names().next().is_some() {
        return Err(io::Error::other(
            "placement lifecycle must start before room demand",
        ));
    }

    let deadline = Instant::now() + TIMEOUT;
    let records = app
        .world()
        .get_resource::<SessionRecords>()
        .map(SessionRecords::current);
    let mut ticket = stream
        .request_placement_key_lookup(
            memory,
            &key,
            max_read_bytes,
            records.as_ref().map(|records| records.snapshot()),
        )
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let first = loop {
        if let Some(result) = ticket.poll(stream) {
            break result.map_err(|error| io::Error::other(format!("{error:?}")))?;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("initial placement lookup timed out"));
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let KeyedPlacementLookupOutcome::Found { room, .. } = &first.outcome else {
        return Err(io::Error::other("placement lifecycle requires a found key"));
    };
    let index = app.world().resource::<SceneIndex>();
    println!(
        "PLACEMENT_LIFECYCLE {}",
        json!({
            "phase": "before_admission",
            "key": key,
            "room": room,
            "space_key": index.0.space_key(room),
            "room_requests": stream.requested,
            "room_resident": false,
            "result": keyed_reply_record(&first),
        })
    );
    app.insert_resource(Lifecycle {
        key,
        room: room.clone(),
        expected: first.outcome,
        max_read_bytes,
        deadline: Instant::now() + TIMEOUT,
        stage: Stage::Enter,
        entry_portal: None,
    })
    .add_systems(
        Update,
        drive
            .after(portal::fly)
            .before(portal::advance)
            .run_if(startup::gameplay),
    );
    Ok(())
}

#[derive(bevy::ecs::system::SystemParam)]
struct Scene<'w, 's> {
    index: Res<'w, SceneIndex>,
    stream: Res<'w, Stream>,
    memory: Res<'w, Memory>,
    records: Option<Res<'w, SessionRecords>>,
    entities: Query<'w, 's, ()>,
    suns: Query<'w, 's, (&'static DirectionalLight, &'static Transform)>,
    pilot: ResMut<'w, Pilot>,
    motion: ResMut<'w, portal::Motion>,
}

fn drive(mut lifecycle: ResMut<Lifecycle>, mut scene: Scene, mut exit: MessageWriter<AppExit>) {
    if matches!(lifecycle.stage, Stage::Finished) {
        return;
    }
    scene.motion.0 = None;
    let result = if Instant::now() >= lifecycle.deadline {
        Err("timed out waiting for placement room lifecycle".into())
    } else {
        step(&mut lifecycle, &mut scene)
    };
    match result {
        Ok(false) => {}
        Ok(true) => {
            lifecycle.stage = Stage::Finished;
            exit.write(AppExit::Success);
        }
        Err(error) => {
            error!("{error}");
            lifecycle.stage = Stage::Finished;
            exit.write(AppExit::error());
        }
    }
}

fn step(lifecycle: &mut Lifecycle, scene: &mut Scene) -> Result<bool, String> {
    let room = lifecycle.room.as_str();
    let next = match &mut lifecycle.stage {
        Stage::Enter => {
            if scene.pilot.space != room {
                let edge =
                    aim_through_portal(scene, Some(room), lifecycle.entry_portal.as_deref())?;
                if lifecycle.entry_portal.is_none() {
                    lifecycle.entry_portal = Some(edge.to_owned());
                }
                return Ok(false);
            }
            if !scene.stream.ready(room) {
                return Ok(false);
            }
            let root = scene.stream.resident[room].root;
            if scene.entities.get(root).is_err() {
                return Err("ready placement room has no live root".into());
            }
            println!(
                "PLACEMENT_LIFECYCLE {}",
                json!({
                    "phase": "resident",
                    "key": lifecycle.key,
                    "room": room,
                    "room_resident": true,
                    "room_root": root.to_bits(),
                    "crossings": scene.pilot.crossings,
                    "portal_key": lifecycle.entry_portal.as_deref()
                        .and_then(|id| scene.index.0.portal_key(id)),
                    "space_key": scene.index.0.space_key(room),
                    "active_sun": scene.stream.resident_sun(room).and_then(|sun| {
                        let (light, transform) = scene.suns.get(sun.light).ok()?;
                        let color = light.color.to_srgba();
                        Some(json!({
                            "owner": sun.root.to_bits(),
                            "illuminance": light.illuminance,
                            "color_srgb": [color.red, color.green, color.blue],
                            "direction": transform.forward().to_array(),
                            "shadows": light.shadow_maps_enabled,
                        }))
                    }),
                })
            );
            Stage::Depart(root)
        }
        Stage::Depart(root) => {
            if scene.pilot.space == room {
                aim_through_portal(scene, None, lifecycle.entry_portal.as_deref())?;
                return Ok(false);
            }
            scene.pilot.open = false;
            Stage::Evict(*root)
        }
        Stage::Evict(root) => {
            if scene.stream.resident.contains_key(room) || scene.entities.get(*root).is_ok() {
                return Ok(false);
            }
            let records = scene.records.as_deref().map(SessionRecords::current);
            let ticket = scene
                .stream
                .request_placement_key_lookup(
                    &scene.memory,
                    &lifecycle.key,
                    lifecycle.max_read_bytes,
                    records.as_ref().map(|records| records.snapshot()),
                )
                .map_err(|error| format!("lookup after room eviction: {error:?}"))?;
            Stage::Lookup {
                root: *root,
                room_requests: scene.stream.requested,
                ticket,
            }
        }
        Stage::Lookup {
            root,
            room_requests,
            ticket,
        } => {
            let Some(result) = ticket.poll(&scene.stream) else {
                return Ok(false);
            };
            let result =
                result.map_err(|error| format!("lookup after room eviction: {error:?}"))?;
            if result.outcome != lifecycle.expected {
                return Err(format!(
                    "placement lookup changed across eviction: {:?}",
                    result.outcome
                ));
            }
            if scene.stream.requested != *room_requests
                || scene.stream.resident.contains_key(room)
                || scene.entities.get(*root).is_ok()
            {
                return Err("room streaming changed during placement lookup".into());
            }
            println!(
                "PLACEMENT_LIFECYCLE {}",
                json!({
                    "phase": "after_eviction",
                    "key": lifecycle.key,
                    "room": room,
                    "space_key": scene.index.0.space_key(room),
                    "room_requests": scene.stream.requested,
                    "room_resident": false,
                    "evicted_root": root.to_bits(),
                    "live_room": scene.pilot.space,
                    "crossings": scene.pilot.crossings,
                    "same_result": true,
                    "result": keyed_reply_record(&result),
                })
            );
            return Ok(true);
        }
        Stage::Finished => return Ok(false),
    };
    lifecycle.stage = next;
    Ok(false)
}

fn aim_through_portal<'a>(
    scene: &'a mut Scene,
    destination: Option<&str>,
    portal_id: Option<&str>,
) -> Result<&'a str, String> {
    let room = &scene.pilot.space;
    let (portal, frame) = scene
        .index
        .portals(room)
        .filter(|portal| portal_id.is_none_or(|id| portal.id == id))
        .filter_map(|portal| {
            let (source, target) = portal.endpoints(room)?;
            destination
                .is_none_or(|room| target.space == room)
                .then_some((portal, transform(source.pose)))
        })
        .min_by(|(a, _), (b, _)| portal::compare_portal_order(&scene.index, a, b))
        .ok_or_else(|| format!("no portal from {room} to {destination:?} through {portal_id:?}"))?;
    let eye = Vec3::from_array(scene.pilot.pose.translation);
    let local = frame.rotation.inverse() * (eye - frame.translation);
    // Let ordinary crossing hold the camera at the frame until the destination is ready.
    let centered = local.truncate().length_squared() < 0.0001 && (0.0..=1.1).contains(&local.z);
    let direction = if centered { Vec3::NEG_Z } else { Vec3::Z };
    scene.pilot.open = true;
    scene.motion.0 = Some(
        Transform::from_translation(frame.transform_point(direction)).with_rotation(frame.rotation),
    );
    Ok(&portal.id)
}
