//! Exact raw inputs consumed by an ordinary unedited authoring cook.

use std::collections::BTreeMap;
use std::io;

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::WorldError;
use serde::{Deserialize, Serialize};

pub const KEY: &str = "cook-provenance/authoring.json";
const VERSION: u32 = 1;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Stamp {
    fn from(fingerprint: ResourceFingerprint) -> Self {
        Self {
            len: fingerprint.len,
            digest: fingerprint.digest,
        }
    }
}

impl From<Stamp> for ResourceFingerprint {
    fn from(stamp: Stamp) -> Self {
        Self {
            len: stamp.len,
            digest: stamp.digest,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoringProvenance {
    version: u32,
    records: BTreeMap<String, Stamp>,
    assets: BTreeMap<String, Stamp>,
}

impl AuthoringProvenance {
    pub fn new() -> Self {
        Self {
            version: VERSION,
            records: BTreeMap::new(),
            assets: BTreeMap::new(),
        }
    }

    pub fn observe_record(&mut self, key: &str, bytes: &[u8]) {
        let fingerprint = ResourceFingerprint {
            len: bytes.len() as u64,
            digest: *blake3::hash(bytes).as_bytes(),
        };
        self.records.insert(key.to_owned(), fingerprint.into());
    }

    pub fn observe_asset(&mut self, key: &str, fingerprint: ResourceFingerprint) {
        self.assets.insert(key.to_owned(), fingerprint.into());
    }

    pub fn record(&self, key: &str) -> Option<ResourceFingerprint> {
        self.records.get(key).copied().map(Into::into)
    }

    pub fn assets(&self) -> impl Iterator<Item = (&str, ResourceFingerprint)> {
        self.assets
            .iter()
            .map(|(key, stamp)| (key.as_str(), (*stamp).into()))
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// The caller opens an exact immutable ordinary cooker package separately
    /// from the mutable editor source.
    pub fn read(pack: &Vfs, max_bytes: u64) -> Result<Self, WorldError> {
        if !pack.is_packed_snapshot() {
            return Err(WorldError::Invalid(
                "authoring provenance requires a packed cook".into(),
            ));
        }
        let error = |source: io::Error| WorldError::Io {
            key: KEY.into(),
            source,
        };
        let len = pack.resource_len(KEY).map_err(error)?;
        if len > max_bytes {
            return Err(WorldError::ReadGrant {
                key: KEY.into(),
                required_bytes: len,
                available_bytes: max_bytes,
            });
        }
        let read = pack
            .read_range_exact_measured(KEY, 0..len, len)
            .map_err(error)?;
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let parse = |source| WorldError::Json {
            record: "authoring cook provenance",
            source,
        };
        let found = serde_json::from_slice::<Header>(&read.bytes)
            .map_err(parse)?
            .version;
        if found != VERSION {
            return Err(WorldError::Version {
                record: "authoring cook provenance",
                found,
                expected: VERSION,
            });
        }
        let record: Self = serde_json::from_slice(&read.bytes).map_err(parse)?;
        for key in record.records.keys().chain(record.assets.keys()) {
            mundus_vfs::validate_key(key).map_err(error)?;
        }
        Ok(record)
    }
}
