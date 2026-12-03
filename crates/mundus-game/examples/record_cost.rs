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

const READS: usize = 100_000;

fn measure_reads<T>(keys: &[RecordKey], mut read: impl FnMut(&RecordKey) -> T) -> heap_meter::Cost {
    let (_, cost) = measure(|| {
        for key in keys.iter().cycle().take(READS) {
            black_box(read(black_box(key)));
        }
    });
    cost
}

// Use a fixed shuffle so both binaries touch the same keys in the same order.
// The setup happens outside the measured lookup loops.
fn shuffle(keys: &mut [RecordKey]) {
    let mut state = 0x94d0_49bb_1331_11ebu64;
    for i in (1..keys.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        keys.swap(i, (state % (i as u64 + 1)) as usize);
    }
}

// BEGIN STORE ADAPTER
fn borrow_base_id<'a>(store: &'a RecordStore, key: &RecordKey) -> Option<&'a str> {
    store.view(key)?.fields().get("legacyId")?.as_str()
}

fn borrowed_record<'a>(store: &'a RecordStore, key: &RecordKey) -> impl Sized + use<'a> {
    store.view(key).unwrap()
}

fn borrowed_damage(store: &RecordStore) -> impl Fn(&RecordKey) -> u16 + '_ {
    let prepared = store
        .snapshot()
        .entries()
        .find(|winner| {
            winner.op == Operation::Put && winner.schema.as_str() == mundus_game::WEAPON_SCHEMA
        })
        .and_then(|winner| store.view_winner(winner).ok())
        .and_then(|view| view.fields().field_handle("damage"))
        .expect("weapon schema declares damage");
    move |key| {
        store
            .view(key)
            .unwrap()
            .fields()
            .field(&prepared)
            .unwrap()
            .unwrap()
            .as_u16()
            .unwrap()
    }
}

fn owned_weapon(store: &RecordStore, key: &RecordKey) -> impl Sized + use<> {
    store.view(key).unwrap().to_document()
}

fn resident_representation_stats(store: &RecordStore) -> Value {
    let layout = store.layout_stats();
    let stats = layout.resident;
    json!({
        "field_cells": stats.field_cells,
        "list_cells": stats.list_cells,
        "component_values": stats.component_values,
        "unique_authored_text_values": stats.text_values,
        "authored_utf8_bytes": stats.text_bytes,
        "arena_data_bytes_excluding_roots": stats.value_bytes,
    })
}
// END STORE ADAPTER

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
    let base_id = borrow_base_id(&store, &card.visual_base)
        .ok_or("missing legacyId")?
        .to_owned();
    let mut keys = Vec::new();
    let mut weapon_keys = Vec::new();
    for winner in snapshot.entries().filter(|w| w.op == Operation::Put) {
        let key = snapshot.key(winner.key).ok_or("invalid winner key")?;
        if winner.schema.as_str() == mundus_game::WEAPON_SCHEMA {
            weapon_keys.push(key.clone());
        }
        keys.push(key);
    }
    shuffle(&mut keys);
    shuffle(&mut weapon_keys);
    let repeated = measure_reads(&keys, |key| borrowed_record(&store, key));
    let (damage_total, scalar) = {
        let read = borrowed_damage(&store);
        measure(|| {
            weapon_keys
                .iter()
                .cycle()
                .take(READS)
                .map(|key| u64::from(black_box(read(black_box(key)))))
                .sum::<u64>()
        })
    };
    let typed_weapons = measure_reads(&weapon_keys, |key| {
        let WeaponLookup::Found(weapon, _) = read_weapon(&store, &registry, key).unwrap() else {
            panic!("expected a weapon definition");
        };
        weapon
    });
    let owned_weapons = measure_reads(&weapon_keys, |key| owned_weapon(&store, key));
    let layout_details = resident_representation_stats(&store);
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
            "schemas": schemas, "component_types": component_types, "inline_components": layout.component_values,
            "references": layout.record_references, "records": layout.records, "logical_body_bytes": layout.body_bytes,
            "runtime_layout": layout_details,
            "open": open, "file_io_ns": io_ns,
            "decode_ns": timings.open_and_decode.as_nanos() as u64,
            "resolve_validate_ns": timings.resolve_and_validate.as_nanos() as u64,
            "prepare_resident_ns": timings.prepare_resident_store.as_nanos() as u64,
            "request": request, "request_payload_bytes": metrics.payload_bytes_read,
            "repeated_borrowed_reads": READS, "repeated": repeated, "native_projection": native_cost,
            "distinct_keys": keys.len(), "distinct_weapon_keys": weapon_keys.len(),
            "borrowed_scalar": scalar, "damage_total": damage_total,
            "typed_weapons": typed_weapons, "owned_weapons": owned_weapons,
            "store_released_bytes": bodies_drop.live_before - bodies_drop.live_after,
            "snapshot_released_bytes": snapshot_drop.live_before - snapshot_drop.live_after,
            "descriptors_released_bytes": schema_drop.live_before - schema_drop.live_after,
            "host_packed_key_bytes": size_of::<mundus_records::PackedKey>()
        }))?
    );
    Ok(())
}
