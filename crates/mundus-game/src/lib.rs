//! The Portal Lab game module projects accepted records into gameplay definitions.

use mundus_records::{
    Lookup, Operation, RecordKey, RecordRef, RecordType, RecordView, Registry, ValueView,
    parse_schemas,
    storage::{ReadMetrics, RecordStore},
};
use mundus_world::records_native::{self, BaseObjectExport};

pub const WEAPON_SCHEMA: &str = "mundus.game.weapon-definition";

pub struct WeaponDefinition {
    pub visual_base: RecordRef<BaseObjectExport<'static>>,
    pub damage: u16,
    pub mass_grams: u32,
}

impl WeaponDefinition {
    fn project(store: &RecordStore, view: RecordView<'_>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let visual_base = fields
            .field_by_id_with_default(1)
            .and_then(ValueView::as_reference)
            .ok_or("visualBase must be a BaseObject reference")?;
        store
            .view_reference(visual_base)
            .ok_or("visualBase refers to a missing BaseObject")?
            .require_binding::<BaseObjectExport>()
            .map_err(|error| error.to_string())?;
        let damage = fields
            .field_by_id_with_default(2)
            .and_then(ValueView::as_u16)
            .ok_or("damage must be a u16")?;
        let mass_grams = fields
            .field_by_id_with_default(3)
            .and_then(ValueView::as_u32)
            .filter(|&mass| mass != 0)
            .ok_or("massGrams must be a positive u32")?;
        Ok(Self {
            visual_base: RecordRef::new(visual_base.key()),
            damage,
            mass_grams,
        })
    }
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
    _registry: &Registry,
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
    if winner.op == Operation::Remove {
        store
            .registry()
            .require_binding::<WeaponDefinition>()
            .map_err(|error| error.to_string())?;
        return Ok(WeaponLookup::Removed);
    }
    let (view, fingerprint) = store
        .view_winner_with_fingerprint(winner)
        .map_err(|error| error.to_string())?;
    let weapon =
        WeaponDefinition::project(store, view).map_err(|error| format!("{key}: {error}"))?;
    Ok(WeaponLookup::Found(
        WeaponCard {
            key: key.clone(),
            visual_base: weapon.visual_base.key().clone(),
            damage: weapon.damage,
            mass_grams: weapon.mass_grams,
        },
        ReadMetrics {
            body_bytes: fingerprint.len,
            payload_bytes_read: 0,
        },
    ))
}
