//! Shared preparation for the caller's pinned records profile.

use std::{io, sync::Arc};

use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::{NativeWorld, PackedPlacementSource, WORLD_INDEX_KEY, WorldError, WorldIndex};

pub mod allocate;
pub mod installation;
mod surfaces;

pub use surfaces::{
    CatalogCacheStatus, PreparedCatalog, prepare_catalog, prepare_catalog_preview,
    prepare_catalog_preview_with_resources, prepare_catalog_with_resources,
};

/// Open the checked catalog before selecting or validating a native view.
pub fn open_catalog(records: &Vfs) -> io::Result<Option<(Registry, RecordStore)>> {
    let store = RecordStore::open(records, &Registry::default()).map_err(io::Error::other)?;
    Ok(store.map(|store| (store.registry().clone(), store)))
}

pub fn registry() -> io::Result<Registry> {
    mundus_game::registry().map_err(io::Error::other)
}

fn native_world(
    assets: &Vfs,
    world: &Arc<WorldIndex>,
    store: Option<RecordStore>,
) -> io::Result<Arc<NativeWorld>> {
    if world.record_bases.is_empty() {
        return NativeWorld::new(world.clone(), Arc::default())
            .map(Arc::new)
            .map_err(io::Error::other);
    }
    let Some(store) = store else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "world {} requires an accepted Records profile for record_bases",
                world.id
            ),
        ));
    };
    let prepared = prepare_catalog(assets, world, &store, None)?;
    NativeWorld::new(world.clone(), prepared.catalog)
        .map(Arc::new)
        .map_err(io::Error::other)
}

/// Compile the current authoring packages and use their accepted geometry.
pub fn authoring_world_view(assets: &Vfs, world: &Arc<WorldIndex>) -> io::Result<Arc<NativeWorld>> {
    let store = RecordStore::open_for_cooking(assets, &registry()?).map_err(io::Error::other)?;
    native_world(assets, world, store)
}

/// Open the exact checked authored and derived inputs for a standalone compiler.
pub fn cooked_world_view(assets: &Vfs, world: &Arc<WorldIndex>) -> io::Result<Arc<NativeWorld>> {
    let store = open_catalog(assets)?.map(|(_, store)| store);
    let world = native_world(assets, world, store)?;
    crate::mesh::vegetation::open(assets, &world)
        .map_err(|error| io::Error::other(error.to_string()))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "vegetation products need preparation for these inputs",
            )
        })
}

/// Open the effective native world before accepting page geometry or spatial bounds.
pub fn packed_placement_source(
    assets: &Vfs,
    max_world_bytes: u64,
) -> Result<PackedPlacementSource, WorldError> {
    PackedPlacementSource::load_with_native(assets, max_world_bytes, |canonical| {
        cooked_world_view(assets, canonical).map_err(|source| WorldError::Io {
            key: WORLD_INDEX_KEY.to_owned(),
            source,
        })
    })
}

#[cfg(test)]
pub(crate) fn stage_authored_fixture(source: &Vfs, destination: &std::path::Path) {
    let registry = registry().unwrap();
    let store = RecordStore::open_for_cooking(source, &registry)
        .unwrap()
        .unwrap();
    store.stage(store.registry(), destination).unwrap();
}
