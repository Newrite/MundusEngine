//! The Portal Lab game module projects accepted records into gameplay definitions.

use mundus_records::{
    Lookup, RecordKey, RecordRef, RecordType, Registry, parse_schemas,
    storage::{ReadMetrics, RecordStore},
};
use mundus_world::records_native::{self, BaseObjectExport};
use serde::Deserialize;

pub const WEAPON_SCHEMA: &str = "mundus.game.weapon-definition";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeaponDefinition {
    pub visual_base: RecordRef<BaseObjectExport>,
    pub damage: u16,
    pub mass_grams: u32,
}

impl RecordType for WeaponDefinition {
    const SCHEMA: &'static str = WEAPON_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.base");
}

/// Schema sources for tools importing an old single-package Portal Lab project.
pub fn registry() -> Result<Registry, String> {
    let mut registry = Registry::new();
    records_native::register(&mut registry)?;
    let owner = "mundus.base"
        .parse()
        .map_err(|error: mundus_records::Error| error.to_string())?;
    for schema in parse_schemas(
        &owner,
        include_str!("../../../data/portal-lab/schemas/game.kdl"),
    )
    .map_err(|error| error.to_string())?
    {
        registry
            .register(schema)
            .map_err(|error| error.to_string())?;
    }
    registry
        .validate_links()
        .map_err(|error| error.to_string())?;
    Ok(registry)
}

/// Resident information displayed by the game. Reading it does not acquire a scene or mesh.
#[derive(Clone, Debug)]
pub struct WeaponCard {
    pub key: RecordKey,
    pub visual_base: RecordKey,
    pub damage: u16,
    pub mass_grams: u32,
}

pub enum WeaponLookup {
    Found(WeaponCard, ReadMetrics),
    Removed,
    Missing,
}

/// Project one definition from the accepted resident store.
pub fn read_weapon(
    store: &RecordStore,
    registry: &Registry,
    key: &RecordKey,
) -> Result<WeaponLookup, String> {
    let winner = match store.snapshot().outcome(key) {
        Lookup::Found(winner) | Lookup::Removed(winner) => winner,
        Lookup::Missing => return Ok(WeaponLookup::Missing),
    };
    if winner.schema.as_str() != WeaponDefinition::SCHEMA
        || winner.version != WeaponDefinition::VERSION
    {
        return Err(format!(
            "{key} has type {} version {}, expected {WEAPON_SCHEMA} version {}",
            winner.schema,
            winner.version,
            WeaponDefinition::VERSION,
        ));
    }
    store
        .registry()
        .require_binding::<WeaponDefinition>()
        .map_err(|error| error.to_string())?;
    if winner.op == mundus_records::Operation::Remove {
        return Ok(WeaponLookup::Removed);
    }
    let weapon: WeaponDefinition = store
        .read_typed(key, registry)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{key}: winner body unavailable"))?;
    if weapon.mass_grams == 0 {
        return Err(format!("weapon {key} must have positive massGrams"));
    }
    Ok(WeaponLookup::Found(
        WeaponCard {
            key: key.clone(),
            visual_base: weapon.visual_base.key().clone(),
            damage: weapon.damage,
            mass_grams: weapon.mass_grams,
        },
        ReadMetrics {
            body_bytes: store
                .body_fingerprint(winner)
                .map_err(|error| error.to_string())?
                .len,
            payload_bytes_read: 0,
        },
    ))
}
