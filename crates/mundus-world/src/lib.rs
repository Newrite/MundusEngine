//! Engine-independent world records and authoring.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

mod authoring;
mod portal;
mod records;
mod terrain;

pub use authoring::{WorldEditor, cook_to};
pub use portal::{Portal, PortalCrossing, PortalEndpoint, Pose};
pub use records::{Bounds, Placement, Primitive, Space, SpaceScene, SpawnPoint, WorldIndex};
pub use terrain::{Terrain, TerrainBrush, TerrainEdit, TerrainSample};

pub const WORLD_INDEX_KEY: &str = "world/portal-lab/index.json";
pub const USER_LAYER_KEY: &str = "world/portal-lab/edits.json";
pub const WORLD_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum WorldError {
    #[error("{key}: {source}")]
    Io {
        key: String,
        #[source]
        source: io::Error,
    },
    #[error("{key}: {source}")]
    Resource {
        key: String,
        #[source]
        source: Box<WorldError>,
    },
    #[error("invalid {record} JSON: {source}")]
    Json {
        record: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("unsupported {record} version {found}; expected {WORLD_FORMAT_VERSION}")]
    Version { record: &'static str, found: u32 },
    #[error("{0}")]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}

fn resource_io(key: &str, source: io::Error) -> WorldError {
    WorldError::Io {
        key: key.to_owned(),
        source,
    }
}

fn resource_validation(key: &str, source: WorldError) -> WorldError {
    WorldError::Resource {
        key: key.to_owned(),
        source: Box::new(source),
    }
}

trait Record: DeserializeOwned + Serialize {
    const NAME: &'static str;
    fn version(&self) -> u32;
}

fn decode<T: Record>(bytes: &[u8]) -> Result<T, WorldError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    let check_version = |found| {
        if found == WORLD_FORMAT_VERSION {
            return Ok(());
        }
        Err(WorldError::Version {
            record: T::NAME,
            found,
        })
    };
    match serde_json::from_slice::<T>(bytes) {
        Ok(record) => {
            check_version(record.version())?;
            Ok(record)
        }
        Err(source) => {
            // An older shape may fail to decode before its version can be checked.
            if let Ok(header) = serde_json::from_slice::<Header>(bytes) {
                check_version(header.version)?;
            }
            Err(WorldError::Json {
                record: T::NAME,
                source,
            })
        }
    }
}

fn encode<T: Record>(record: &T) -> Result<Vec<u8>, WorldError> {
    serde_json::to_vec(record).map_err(|source| WorldError::Json {
        record: T::NAME,
        source,
    })
}

fn validate_id(id: &str) -> Result<(), WorldError> {
    let mut bytes = id.bytes();
    if bytes.next().is_some_and(is_lower_alphanumeric)
        && bytes.all(|byte| is_lower_alphanumeric(byte) || matches!(byte, b'-' | b'_'))
    {
        return Ok(());
    }
    Err(invalid(format!("invalid record ID {id:?}")))
}

fn is_lower_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn validate_scene_key(key: &str) -> Result<(), WorldError> {
    // Logical names are also used as relative paths by loose mounts.
    let valid_component = |component: &str| {
        if component.is_empty()
            || component.len() > 255
            || component.ends_with('.')
            || !component
                .bytes()
                .all(|byte| is_lower_alphanumeric(byte) || matches!(byte, b'.' | b'-' | b'_'))
        {
            return false;
        }
        let stem = component.split('.').next().unwrap_or_default();
        !matches!(stem, "aux" | "con" | "nul" | "prn")
            && !matches!(
                stem.as_bytes(),
                [b'c', b'o', b'm', b'1'..=b'9'] | [b'l', b'p', b't', b'1'..=b'9']
            )
    };
    if key.len() <= 65535
        && key.ends_with(".json")
        && !matches!(key, WORLD_INDEX_KEY | USER_LAYER_KEY)
        && key.split('/').all(valid_component)
    {
        return Ok(());
    }
    Err(invalid(format!("invalid scene payload key {key:?}")))
}
