//! Measures the production packed catalog and one typed game request with no world materialization.
#[path = "../../../tools/bench/heap_meter.rs"]
mod heap_meter;

use std::error::Error;
use std::mem::size_of;
use std::path::PathBuf;

use heap_meter::measure;
use mundus_game::{WeaponLookup, read_weapon, registry};
use mundus_records::{PackageId, PackedKey, RecordKey, SymbolId, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use serde_json::json;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let key: RecordKey = args
        .next()
        .ok_or("usage: record_cost KEY PACK [OVERLAY ...]")?
        .parse()?;
    let paths: Vec<_> = args.map(PathBuf::from).collect();
    if paths.is_empty() {
        return Err("supply at least one packed mount".into());
    }
    let registry = registry()?;
    let (vfs, mount_cost) = measure(|| {
        let mounts = paths
            .iter()
            .map(|path| Mount::packed(path))
            .collect::<Result<Vec<_>, _>>()?;
        Ok::<_, std::io::Error>(Vfs::new(mounts))
    });
    let vfs = vfs?;
    let (store, open_cost) = measure(|| RecordStore::open(&vfs, &registry));
    let store = store?.ok_or("records service unavailable")?;
    let ((card, bytes, payload), request_cost) = {
        let (result, cost) = measure(|| -> Result<_, Box<dyn Error>> {
            let WeaponLookup::Found(card, metrics) = read_weapon(&store, &registry, &key)? else {
                return Err("weapon is missing or removed".into());
            };
            Ok((card, metrics.body_bytes, metrics.payload_bytes_read))
        });
        (result?, cost)
    };
    let (base, base_cost) = measure(|| store.read_measured(&card.visual_base, &registry));
    let (base, base_metrics) = base?.ok_or("visual base unavailable")?;
    // Measure the wire format independently after the timed operations.
    let mut names_wire_bytes = 0;
    let mut row_keys_wire_bytes = 0;
    let mut refs_wire_bytes = 0;
    for layer in vfs.authored_layers() {
        let bytes = layer.read("records/packed/catalog.json")?;
        let catalog: serde_json::Value = serde_json::from_slice(&bytes)?;
        names_wire_bytes += serde_json::to_vec(&catalog["names"])?.len();
        for package in catalog["packages"].as_array().ok_or("missing packages")? {
            for record in package["records"].as_array().ok_or("missing records")? {
                row_keys_wire_bytes += serde_json::to_vec(&record["key"])?.len();
                refs_wire_bytes += serde_json::to_vec(&record["refs"])?.len();
            }
        }
    }
    let layout = store.layout_stats();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "key": card.key.to_string(), "visual_base": card.visual_base.to_string(),
            "damage": card.damage, "mass_grams": card.mass_grams, "legacy_id": base["legacyId"],
            "vfs_mount": mount_cost, "open": open_cost, "request": request_cost, "visual_reference_read": base_cost,
            "catalog_checked_bytes": store.catalog_bytes(), "body_bytes": bytes,
            "request_payload_bytes": payload, "base_payload_bytes": base_metrics.payload_bytes_read,
            "host_packed_key_bytes": size_of::<PackedKey>(), "host_symbol_bytes": size_of::<SymbolId>(),
            "host_stable_key_bytes": size_of::<RecordKey>(), "host_package_id_bytes": size_of::<PackageId>(),
            "active_package_count": layout.package_names, "active_package_name_bytes": layout.package_name_bytes,
            "catalog_rows": layout.records, "logical_body_bytes": layout.body_bytes,
            "name_table_wire_bytes": names_wire_bytes, "row_key_wire_bytes": row_keys_wire_bytes,
            "ref_lists_wire_bytes": refs_wire_bytes
        }))?
    );
    Ok(())
}
