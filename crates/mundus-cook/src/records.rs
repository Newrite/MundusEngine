//! Shared preparation for the caller's pinned records profile.

use std::{io, sync::Arc};

use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::WorldIndex;

pub mod installation;
mod surfaces;

pub use surfaces::{
    PreparedSurfaces, SurfaceCacheStatus, prepare_surface_preview, prepare_surfaces,
};

/// Open the checked catalog before selecting or validating a native view.
pub fn open_catalog(records: &Vfs) -> io::Result<Option<(Registry, RecordStore)>> {
    let store = RecordStore::open(records, &Registry::default()).map_err(io::Error::other)?;
    Ok(store.map(|store| (store.registry().clone(), store)))
}

pub fn registry() -> io::Result<Registry> {
    mundus_game::registry().map_err(io::Error::other)
}

/// Read the native input for compilers whose source already contains all
/// active record packages. Placement owners retain the canonical index.
pub fn cooked_world_view(assets: &Vfs, world: &Arc<WorldIndex>) -> io::Result<Arc<WorldIndex>> {
    let Some((registry, store)) = open_catalog(assets)? else {
        return Ok(Arc::clone(world));
    };
    let surfaces = prepare_surfaces(assets, world, &store, &registry, None)?;
    Ok(surfaces.table.project_world(world))
}
