//! Optional certified continuation of a near solar query beyond its terrain cell.
use super::{Settings, exterior::Input};
use bevy::prelude::info;
use mundus_vfs::Vfs;
use mundus_world::sun_horizon::{PREFIX, SunHorizon};
use std::{sync::OnceLock, time::Instant};

pub(super) fn read(
    vfs: &Vfs,
    stamp: &OnceLock<Option<[u8; 32]>>,
    space: &str,
    input: &Input,
    settings: &Settings,
    placement_read: u64,
) -> Vec<u8> {
    if !settings.far_sun || !input.legacy_index_matches {
        return Vec::new();
    }
    let (Some(coord), Some(layout), Some(sun), Some((terrain, _))) = (
        input.region.coord,
        input.source.terrain_layout(),
        input.source.sun(),
        &input.terrain,
    ) else {
        return Vec::new();
    };
    let load = || -> Result<Vec<u8>, String> {
        if terrain.edit_epoch != 0 {
            return Err("edited terrain".into());
        }
        let key = SunHorizon::key(space, coord);
        let len = vfs.resource_len(&key).map_err(|e| e.to_string())?;
        // Bound decoded JSON arrays, input bytes and packed upload table together.
        if len > settings.scene_read_bytes.saturating_sub(placement_read)
            || len.saturating_mul(8) > settings.geometry_bytes
        {
            return Err("certificate exceeds read or geometry budget".into());
        }
        let digest = stamp
            .get_or_init(|| {
                let start = Instant::now();
                let digest = vfs.packed_input_digest(PREFIX);
                info!(
                    "ray_irradiance packed_sun_stamp_us={} immutable={}",
                    start.elapsed().as_micros(),
                    digest.is_some()
                );
                digest
            })
            .as_ref()
            .ok_or("mutable source mount")?;
        let bytes = vfs
            .read_range_exact_measured(&key, 0..len, len)
            .map_err(|e| e.to_string())?;
        let record = SunHorizon::from_bytes(&bytes.bytes).map_err(|e| e.to_string())?;
        if !record.matches(digest, space, coord, *layout, input.region.domain, sun) {
            return Err("source, sun or outgoing cell changed".into());
        }
        let bins = record.heights[0].len();
        let mut table = Vec::with_capacity(8 * bins);
        for h in record.heights.into_iter().flatten() {
            table.extend_from_slice(&h.to_le_bytes());
        }
        info!(
            "ray_irradiance far_sun space={space} coord={coord:?} bins_per_face={bins} table_bytes={} source_bytes={} sun={:?}",
            table.len(),
            bytes.payload_bytes_read,
            sun.direction
        );
        Ok(table)
    };
    load().unwrap_or_else(|e| {
        info!("ray_irradiance far_sun_unknown space={space} coord={coord:?} reason={e}");
        Vec::new()
    })
}
