use std::sync::Arc;

use mundus_records::{Registry, parse_schemas, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::{
    WorldError, WorldIndex,
    records_native::{self, SurfaceTable},
};

pub fn project_portal_lab(
    world: &Arc<WorldIndex>,
    assets: &Vfs,
) -> Result<Arc<WorldIndex>, WorldError> {
    let mut registry = Registry::new();
    records_native::register(&mut registry).map_err(WorldError::Invalid)?;
    let owner = "mundus.base".parse().expect("Portal Lab package ID");
    let game_schema = include_str!("../../../../data/portal-lab/schemas/game.kdl");
    for schema in parse_schemas(&owner, game_schema)
        .map_err(|error| WorldError::Invalid(error.to_string()))?
    {
        registry
            .register(schema)
            .map_err(|error| WorldError::Invalid(error.to_string()))?;
    }
    let store = RecordStore::open_for_cooking(assets, &registry)
        .map_err(|error| WorldError::Invalid(error.to_string()))?
        .ok_or_else(|| WorldError::Invalid("Portal Lab has no authored Records".into()))?;
    let table = SurfaceTable::build(world, &store, store.registry(), assets, None)
        .map_err(WorldError::Invalid)?;
    Ok(table.project_world(world))
}
