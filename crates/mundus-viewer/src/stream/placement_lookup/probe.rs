use super::{PlacementLookupError, PlacementLookupReply, Stream};
use crate::{memory, placement_startup};
use bevy::{
    app::{App, AppExit},
    tasks::{IoTaskPool, TaskPool},
};
use mundus_world::{NativeWorld, PlacementLookupOutcome, PlacementLookupResult, WorldError};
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
) -> Result<AppExit, Box<dyn std::error::Error>> {
    let world: Arc<NativeWorld> = startup.world.clone();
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
            "result": result.map_or_else(error_record, reply_record),
        });
        println!("{}", serde_json::to_string(&record)?);
    }
    Ok(if failed {
        AppExit::error()
    } else {
        AppExit::Success
    })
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

fn error_record(error: PlacementLookupError) -> Value {
    match error {
        PlacementLookupError::IndexUnavailable => json!({ "status": "index_unavailable" }),
        PlacementLookupError::WrongWorld => json!({ "status": "wrong_world" }),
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
