//! Native cook entry points shared by command-line and application owners.

use mundus_world::WorldError;
use serde::{Deserialize, de::DeserializeOwned};

pub mod cache;
pub mod hlod;
pub mod mesh;
pub mod records;
pub mod source_provenance;
pub mod texture;

/// Reject obsolete recipes before interpreting their fields as the current schema.
fn decode_versioned_json<T: DeserializeOwned>(
    bytes: &[u8],
    record: &'static str,
    expected: u32,
) -> Result<T, WorldError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    let json = |source| WorldError::Json { record, source };
    let Header { version: found } = serde_json::from_slice(bytes).map_err(json)?;
    if found != expected {
        return Err(WorldError::Version {
            record,
            found,
            expected,
        });
    }
    serde_json::from_slice(bytes).map_err(json)
}

#[doc(hidden)]
pub fn staged_file(directory: &std::path::Path, key: &str) -> std::io::Result<std::fs::File> {
    mundus_vfs::validate_key(key)?;
    let path = directory.join(key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}
