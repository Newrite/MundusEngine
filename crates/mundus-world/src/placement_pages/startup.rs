use std::{
    io,
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
};

use mundus_vfs::Vfs;
use serde::{Deserialize, Serialize};

use crate::{PlacementResolveBudget, Record, WorldError, decode, invalid, resource_validation};

impl super::PlacementPages {
    /// A reopened reader of the same immutable authored and effective page data.
    pub fn shares_packed_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.world, &other.world)
            && self.space_slot == other.space_slot
            && self.index_fingerprint == other.index_fingerprint
            && self.private_environment == other.private_environment
            && self.assets.shares_packed_snapshot(&other.assets)
            && self.bodies.shares_packed_snapshot(&other.bodies)
    }
}

/// Authored limits for resolving immutable packed placement authority.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackedPlacementStartup {
    version: u32,
    pub budget: PlacementStartupBudget,
}

impl Record for PackedPlacementStartup {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "packed placement startup record";

    fn version(&self) -> u32 {
        self.version
    }
}

impl PackedPlacementStartup {
    pub const KEY: &'static str = "settings/packed-placements.json";
    const MAX_BYTES: u64 = 64 << 10;

    /// Read the authored record within its size limit, preserving its original bytes.
    pub fn read_bytes(vfs: &Vfs) -> io::Result<Vec<u8>> {
        let length = vfs.resource_len(Self::KEY)?;
        if length > Self::MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "packed placement startup policy exceeds 64 KiB",
            ));
        }
        Ok(vfs
            .read_range_exact_measured(Self::KEY, 0..length, length)?
            .bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        if bytes.len() as u64 > Self::MAX_BYTES {
            return Err(invalid("packed placement startup policy exceeds 64 KiB"));
        }
        decode(bytes).map_err(|error| resource_validation(Self::KEY, error))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementStartupBudget {
    pub world_bytes: NonZeroU64,
    source_bytes: NonZeroU64,
    metadata_bytes: NonZeroU64,
    staged_bytes: NonZeroU64,
    published_bytes: NonZeroU64,
    pub max_placements: NonZeroUsize,
    pub max_override_ids: NonZeroUsize,
    pub max_rooms: NonZeroUsize,
}

impl PlacementStartupBudget {
    /// Mandatory installed content uses the startup memory grant. Page
    /// addressing and bounded sequential publication do not cap world size.
    pub fn from_host_grant(host_bytes: u64) -> Result<Self, WorldError> {
        let host = NonZeroU64::new(host_bytes)
            .ok_or_else(|| invalid("no host memory granted for placement preparation"))?;
        Ok(Self {
            world_bytes: host,
            source_bytes: host,
            metadata_bytes: host,
            staged_bytes: NonZeroU64::MAX,
            published_bytes: NonZeroU64::MAX,
            max_placements: NonZeroUsize::MAX,
            max_override_ids: NonZeroUsize::MAX,
            max_rooms: NonZeroUsize::MAX,
        })
    }

    pub fn per_room(self) -> PlacementResolveBudget {
        PlacementResolveBudget {
            source_bytes: self.source_bytes.get(),
            metadata_bytes: self.metadata_bytes.get(),
            staged_bytes: self.staged_bytes.get(),
            published_bytes: self.published_bytes.get(),
            max_placements: self.max_placements.get(),
            max_override_ids: self.max_override_ids.get(),
        }
    }
}
