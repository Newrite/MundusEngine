use super::{PlacementLookupError, PlacementLookupReply, Stream};
use crate::{memory, placement_startup};
use bevy::{
    app::{App, AppExit},
    tasks::{IoTaskPool, TaskPool},
};
use mundus_records::{PlacementKey, Snapshot};
use mundus_world::{
    KeyedPlacementLookup, KeyedPlacementLookupOutcome, NativeWorld, PlacementLookupOutcome,
    PlacementLookupResult, WorldError,
};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) fn run(
    startup: placement_startup::Startup,
    memory: memory::Settings,
    max_read_bytes: u64,
    queries: &[(String, String)],
    keyed: &[PlacementKey],
    records: Option<&Snapshot>,
    print_world: bool,
) -> Result<AppExit, Box<dyn std::error::Error>> {
    let world: Arc<NativeWorld> = startup.world.clone();
    if print_world {
        let graph = world
            .graph()
            .ok_or("no installed World graph was accepted")?;
        let source_spaces: std::collections::BTreeMap<_, _> = world
            .spaces
            .iter()
            .map(|space| (space.id.as_str(), space))
            .collect();
        let source_portals: std::collections::BTreeMap<_, _> = world
            .portals
            .iter()
            .map(|portal| (portal.id.as_str(), portal))
            .collect();
        let spaces: Vec<_> = graph
            .spaces()
            .map(|space| {
                let header = source_spaces[space.room.as_str()];
                let pages = startup.cut.as_ref().and_then(|cut| cut.room(&space.room));
                let sun = pages
                    .and_then(|(pages, _)| pages.sun())
                    .or_else(|| graph.effective_sun(&space.room, None));
                json!({
                    "key": space.key, "room": space.room, "label": space.label,
                    "provider": space.provider, "environment": space.environment,
                    "environment_provider": space.environment_provider,
                    "scene": header.scene, "bounds": header.bounds, "sun": sun,
                })
            })
            .collect();
        let portals: Vec<_> = graph.portals().map(|portal| {
            let runtime = source_portals[portal.id.as_str()];
            json!({
                "key": portal.key, "id": portal.id, "label": portal.label, "provider": portal.provider,
                "ends": portal.ends, "priority": portal.priority, "a": runtime.a, "b": runtime.b,
                "frame_half_size": runtime.frame_half_size, "half_size": runtime.half_size,
            })
        }).collect();
        let receipt = json!({
            "world_key": graph.world_key(), "provider": graph.provider(), "world": world.id,
            "source_key": graph.source_key(), "spawn": world.spawn,
            "spawn_space_key": graph.space_key(&world.spawn.space), "spaces": spaces, "portals": portals,
        });
        println!("SPATIAL_GRAPH_RECEIPT {receipt}");
    }
    for receipt in startup.lookup_receipts() {
        println!(
            "PLACEMENT_STARTUP_ROOM {}",
            serde_json::to_string(&receipt)?
        );
    }
    let mut app = App::new();
    let _accounts = memory::install(&mut app, memory);
    app.insert_resource(Stream::new(startup.vfs.clone(), Duration::ZERO));
    startup.install(&mut app, &world)?;
    IoTaskPool::get_or_init(TaskPool::new);
    let stream = app.world().resource::<Stream>();
    let memory = app.world().resource::<memory::Memory>();
    let mut failed = false;
    for (space, id) in queries {
        let started = Instant::now();
        let result =
            match stream.request_placement_lookup(memory, &world.id, space, id, max_read_bytes) {
                Ok(mut ticket) => loop {
                    if let Some(result) = ticket.poll(stream) {
                        break result;
                    }
                    std::thread::sleep(Duration::from_micros(100));
                },
                Err(error) => Err(error),
            };
        let elapsed_us = started.elapsed().as_micros() as u64;
        failed |= result.is_err();
        let record = json!({
            "world": world.id,
            "space": space,
            "id": id,
            "elapsed_us": elapsed_us,
            "room_resident": stream.resident.contains_key(space),
            "room_requests": stream.requested,
            "result": result.map_or_else(|error| error_record(&error), reply_record),
        });
        println!("{}", serde_json::to_string(&record)?);
    }
    for key in keyed {
        let started = Instant::now();
        let result = match stream.request_placement_key_lookup(memory, key, max_read_bytes, records)
        {
            Ok(mut ticket) => loop {
                if let Some(result) = ticket.poll(stream) {
                    break result;
                }
                std::thread::sleep(Duration::from_micros(100));
            },
            Err(error) => Err(error),
        };
        let (result, room_resident) = match result {
            Ok(reply) => {
                let resident = match &reply.outcome {
                    KeyedPlacementLookupOutcome::Found { room, .. } => {
                        stream.resident.contains_key(room)
                    }
                    _ => false,
                };
                let mut record = keyed_reply_record(&reply);
                if let KeyedPlacementLookupOutcome::Found { room, .. } = &reply.outcome
                    && let Some(graph) = world.graph()
                {
                    record["space_key"] = json!(graph.space_key(room));
                    record["world_key"] = json!(graph.world_key());
                }
                (record, resident)
            }
            Err(error) => {
                failed |= !matches!(error, PlacementLookupError::WrongType { .. });
                (error_record(&error), false)
            }
        };
        let receipt = json!({
            "key": key,
            "origin": key.origin(),
            "world": world.id,
            "elapsed_us": started.elapsed().as_micros(),
            "room_resident": room_resident,
            "room_requests": stream.requested,
            "result": result,
        });
        println!("PLACEMENT_KEY_RECEIPT {receipt}");
    }
    Ok(if failed {
        AppExit::error()
    } else {
        AppExit::Success
    })
}

pub(crate) fn keyed_reply_record(reply: &KeyedPlacementLookup) -> Value {
    let mut result = match &reply.outcome {
        KeyedPlacementLookupOutcome::Found {
            world,
            room,
            provider,
            placement,
            bounds,
            page,
            row,
        } => json!({
            "status": "found", "world": world, "room": room, "provider": provider,
            "placement": placement, "bounds": bounds, "page": page, "row": row,
        }),
        KeyedPlacementLookupOutcome::Removed { provider } => {
            json!({ "status": "removed", "provider": provider })
        }
        KeyedPlacementLookupOutcome::Missing => json!({ "status": "missing" }),
    };
    result["bucket_bytes"] = json!(reply.bucket_bytes);
    result["page_bytes"] = json!(reply.page_bytes);
    result["read_bytes"] = json!(reply.read_bytes());
    result
}

fn reply_record(reply: PlacementLookupReply) -> Value {
    let PlacementLookupResult {
        outcome,
        bounds,
        read_bytes,
        bucket_bytes,
        page_bytes,
        override_bytes,
        resources_read,
    } = reply.result;
    let (status, placement) = match outcome {
        PlacementLookupOutcome::Found(placement) => ("found", Some(placement)),
        PlacementLookupOutcome::Removed => ("removed", None),
        PlacementLookupOutcome::Missing => ("missing", None),
    };
    json!({
        "status": status,
        "authority": blake3::Hash::from_bytes(reply.authority).to_hex().to_string(),
        "placement": placement,
        "bounds": bounds,
        "read_bound": reply.read_bound,
        "host_grant": reply.host_grant,
        "read_bytes": read_bytes,
        "bucket_bytes": bucket_bytes,
        "page_bytes": page_bytes,
        "override_bytes": override_bytes,
        "resources_read": resources_read,
    })
}

pub(crate) fn error_record(error: &PlacementLookupError) -> Value {
    match error {
        PlacementLookupError::IndexUnavailable => json!({ "status": "index_unavailable" }),
        PlacementLookupError::WrongWorld => json!({ "status": "wrong_world" }),
        PlacementLookupError::WrongType { schema } => json!({
            "status": "wrong_type", "schema": schema, "read_bytes": 0, "bucket_bytes": 0, "page_bytes": 0,
        }),
        PlacementLookupError::JobsFull => json!({ "status": "job_window_full" }),
        PlacementLookupError::Preparation(error) => world_error_record("preparation_error", &error),
        PlacementLookupError::HostBudget { required_bytes } => json!({
            "status": "host_budget_denied",
            "required_bytes": required_bytes,
        }),
        PlacementLookupError::Read(error) => world_error_record("read_error", &error),
        PlacementLookupError::StaleSnapshot => json!({ "status": "stale_snapshot" }),
    }
}

fn world_error_record(status: &str, error: &WorldError) -> Value {
    match error {
        WorldError::ReadGrant {
            key,
            required_bytes,
            available_bytes,
        } => json!({
            "status": "read_budget_denied",
            "key": key,
            "required_bytes": required_bytes,
            "available_bytes": available_bytes,
        }),
        WorldError::Resource { source, .. } => world_error_record(status, source),
        _ => json!({ "status": status, "message": error.to_string() }),
    }
}
