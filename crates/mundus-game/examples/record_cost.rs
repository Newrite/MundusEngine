//! Allocator payload and time for a complete packed profile and resident lookups.
#[path = "../../../tools/bench/heap_meter.rs"]
mod heap_meter;

use std::{error::Error, fs, hint::black_box, path::PathBuf};

use heap_meter::measure;
use mundus_game::{WeaponLookup, read_weapon};
use mundus_records::{Operation, RecordKey, SchemaKind, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{WORLD_INDEX_KEY, WorldIndex, records_native::SurfaceTable};
use serde_json::{Value, json};

fn string_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(a) => a.iter().map(string_bytes).sum(),
        Value::Object(o) => o.iter().map(|(k, v)| k.len() + string_bytes(v)).sum(),
        _ => 0,
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let key: RecordKey = args
        .next()
        .ok_or("usage: record_cost KEY [--assets VFS_PACK] MREC...")?
        .to_str()
        .ok_or("invalid key")?
        .parse()?;
    let mut paths = Vec::new();
    let mut assets = None;
    while let Some(arg) = args.next() {
        if arg == "--assets" {
            assets = Some(PathBuf::from(
                args.next().ok_or("missing VFS pack directory")?,
            ));
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if paths.is_empty() {
        return Err("supply the MREC files in profile order".into());
    }
    let (opened, open) = measure(|| -> Result<_, Box<dyn Error>> {
        let start = std::time::Instant::now();
        let inputs = paths
            .iter()
            .map(|p| Ok((p.display().to_string(), fs::read(p)?)))
            .collect::<std::io::Result<Vec<_>>>()?;
        let io_ns = start.elapsed().as_nanos() as u64;
        Ok((RecordStore::from_packed(inputs)?, io_ns))
    });
    let (store, io_ns) = opened?;
    let timings = store.open_timings();
    let layout = store.layout_stats();
    let snapshot = store.snapshot().clone();
    let registry = store.shared_registry();
    let checked = store.catalog_bytes();
    let (typed, request) = measure(|| read_weapon(&store, &registry, &key));
    let WeaponLookup::Found(card, metrics) = typed? else {
        return Err("missing weapon".into());
    };
    let base = store
        .value(&card.visual_base)
        .ok_or("missing visual base")?;
    let base_id = base["legacyId"]
        .as_str()
        .ok_or("missing legacyId")?
        .to_owned();
    let count = 100_000;
    let ((), repeated) = measure(|| {
        for _ in 0..count {
            black_box(store.value(black_box(&key)).unwrap());
        }
    });
    let mut logical_strings = 0;
    let mut inline_components = 0;
    let mut references = 0;
    for winner in snapshot.entries().filter(|w| w.op == Operation::Put) {
        let value = store.body(winner)?;
        logical_strings += string_bytes(value);
        inline_components += value
            .get("$components")
            .and_then(Value::as_object)
            .map_or(0, |c| c.len());
        references += winner.references.len();
    }
    let native_cost = if let Some(path) = assets {
        let vfs = Vfs::new(vec![Mount::packed(&path)?]);
        let world = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?;
        let (table, cost) = measure(|| SurfaceTable::build(&world, &store, &registry, &vfs, None));
        black_box(table?);
        Some(cost)
    } else {
        None
    };
    let schemas = registry.descriptors().count();
    let component_types = registry
        .descriptors()
        .filter(|s| matches!(s.kind, SchemaKind::Component { .. }))
        .count();
    // Other retained owners keep shared allocations live until the last release.
    let (_, bodies_drop) = measure(|| drop(store));
    let (_, snapshot_drop) = measure(|| drop(snapshot));
    let (_, schema_drop) = measure(|| drop(registry));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "key": card.key, "damage": card.damage, "visual_base": card.visual_base, "legacy_id": base_id,
            "package_count": paths.len(), "mrec_bytes": checked,
            "schemas": schemas, "component_types": component_types, "inline_components": inline_components,
            "references": references, "records": layout.records, "logical_body_bytes": layout.body_bytes,
            "logical_field_and_string_bytes_in_winners": logical_strings,
            "open": open, "file_io_ns": io_ns,
            "decode_ns": timings.open_and_decode.as_nanos() as u64,
            "resolve_validate_ns": timings.resolve_and_validate.as_nanos() as u64,
            "prepare_resident_ns": timings.prepare_resident_store.as_nanos() as u64,
            "request": request, "request_payload_bytes": metrics.payload_bytes_read,
            "repeated_borrowed_reads": count, "repeated": repeated, "native_projection": native_cost,
            "store_released_bytes": bodies_drop.live_before - bodies_drop.live_after,
            "snapshot_released_bytes": snapshot_drop.live_before - snapshot_drop.live_after,
            "descriptors_released_bytes": schema_drop.live_before - schema_drop.live_after,
            "host_packed_key_bytes": size_of::<mundus_records::PackedKey>()
        }))?
    );
    Ok(())
}
