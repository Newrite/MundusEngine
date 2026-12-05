//! Engine-independent world records and authoring.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

mod authoring;
mod environment;
mod grass_patch_index;
pub mod hlod;
mod keyed_placement_locator;
mod local_lights;
mod lod_categories;
mod mesh;
mod native_world;
pub mod placement_overrides;
mod placement_pages;
mod portal;
mod records;
pub mod records_native;
pub use native_world::{NativeWorld, RenderVariant};
pub mod shadow_atlas;
pub mod shadow_geometry;
mod skin;
mod spatial_graph;
pub mod sun_horizon;
mod terrain;
mod terrain_pages;
mod texture;

pub use authoring::{
    AuthoringSceneRequest, CookOptions, CookProduct, EditorChange, EditorPlacementSource,
    InstalledTerrain, LoadedAuthoringScene, TerrainEditBlockers, TerrainOverrides, UserLayer,
    WorldEditor, WorldProductBuild, WorldProductCache, cook_cached_to, cook_to,
};
pub use environment::{GrassPatch, Sun, WaterSurface};
pub use grass_patch_index::{GrassPatchIndex, GrassPatchOverlap, GrassPatchQuery};
pub use keyed_placement_locator::{
    KeyedPlacementBinding, KeyedPlacementLocator, KeyedPlacementLocatorBudget,
    KeyedPlacementLocatorStats, KeyedPlacementLookup, KeyedPlacementLookupBudget,
    KeyedPlacementLookupOutcome,
};
pub use local_lights::{AuthoredPointLight, AuthoredSpotLight, LOCAL_LIGHTS_PREFIX, LocalLights};
pub use lod_categories::{LodCategories, LodCategory};
pub use mesh::{MeshAsset, MeshGeometry, MeshLod, MeshVertex};
pub use placement_pages::{
    PackedPlacementSource, PackedPlacementStartup, PlacementGeometryDiscovery, PlacementLookup,
    PlacementLookupOutcome, PlacementLookupRequest, PlacementLookupResult, PlacementPage,
    PlacementPageChange, PlacementPageId, PlacementPagePublisher, PlacementPages,
    PlacementProjection, PlacementPublishBudget, PlacementResolveBudget, PlacementResolveReads,
    PlacementStartupBudget, ResolvedPlacements,
};
pub use portal::{Portal, PortalCrossing, PortalEndpoint, Pose};
pub use records::{
    BaseAlpha, BaseGeometry, BaseMaterial, BaseObject, Bounds, LodMaterial, Placement,
    PlacementMarker, Primitive, RecordBase, Space, SpaceScene, SpawnPoint, WorldIndex,
    WorldRepresentation,
};
pub use skin::{
    MeshSkin, PreparedSkinRig, RotationKey, RotationTrack, SkinJoint, SkinLayout, SkinPlayback,
    SkinRig, VertexInfluences,
};
pub use spatial_graph::{
    GraphPortal, GraphSceneSource, GraphSpace, SpatialGraphBindings, SpatialGraphInputs,
};
pub use terrain::{
    Terrain, TerrainBrush, TerrainEdit, TerrainSample, TerrainSampleChange, TerrainSurface,
};
pub use terrain_pages::{
    TerrainGeometrySnapshot, TerrainLayout, TerrainLod, TerrainPage, TerrainPageSnapshot,
    TerrainProduct, TerrainProductPlan, TerrainProductProof, TerrainTile, TerrainVertex,
};
pub use texture::{MipTail, TextureAsset, TextureFormat, TextureLayout};

pub const WORLD_INDEX_KEY: &str = "world/portal-lab/index.json";
pub const USER_LAYER_KEY: &str = "world/portal-lab/edits.json";
pub const WORLD_INDEX_FORMAT_VERSION: u32 = 10;
pub const WORLD_FORMAT_VERSION: u32 = 8;
pub const USER_LAYER_FORMAT_VERSION: u32 = 9;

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
    #[error("unsupported {record} version {found}; expected {expected}")]
    Version {
        record: &'static str,
        found: u32,
        expected: u32,
    },
    #[error("{key}: read needs {required_bytes} bytes, grant has {available_bytes} remaining")]
    ReadGrant {
        key: String,
        required_bytes: u64,
        available_bytes: u64,
    },
    #[error("{0}")]
    Invalid(String),
}

impl WorldError {
    /// Whether a failed read of a private derived product can be repaired from its source.
    fn is_damaged_cache_input(&self) -> bool {
        match self {
            Self::Io { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            ),
            Self::Resource { source, .. } => source.is_damaged_cache_input(),
            Self::Json { .. } | Self::Version { .. } | Self::Invalid(_) => true,
            Self::ReadGrant { .. } => false,
        }
    }

    /// The writer must reopen the store and derive from its current predecessor.
    pub fn is_publication_conflict(&self) -> bool {
        match self {
            Self::Io { source, .. } => source.kind() == io::ErrorKind::WouldBlock,
            Self::Resource { source, .. } => source.is_publication_conflict(),
            _ => false,
        }
    }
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
    const CURRENT_VERSION: u32 = WORLD_FORMAT_VERSION;
    const NAME: &'static str;
    fn version(&self) -> u32;
}

fn decode<T: Record>(bytes: &[u8]) -> Result<T, WorldError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    let check_version = |found| {
        if found == T::CURRENT_VERSION {
            return Ok(());
        }
        Err(WorldError::Version {
            record: T::NAME,
            found,
            expected: T::CURRENT_VERSION,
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

fn valid_color(color: [f32; 3]) -> bool {
    color.into_iter().all(|value| (0.0..=1.0).contains(&value))
}

fn validate_id(id: &str) -> Result<(), WorldError> {
    if is_valid_id(id) {
        return Ok(());
    }
    Err(invalid(format!("invalid record ID {id:?}")))
}

pub fn is_valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(is_lower_alphanumeric)
        && bytes.all(|byte| is_lower_alphanumeric(byte) || matches!(byte, b'-' | b'_'))
}

fn is_lower_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn validate_payload_key(key: &str, extension: &str) -> Result<(), WorldError> {
    if key.ends_with(extension) && mundus_vfs::validate_key(key).is_ok() {
        Ok(())
    } else {
        Err(invalid(format!("invalid {extension} payload key {key:?}")))
    }
}
