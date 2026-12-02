//! The Portal Lab game module and the headless registration profile shared by its hosts.
use mundus_records::{
    Field, FieldKind, Lookup, RecordKey, RecordRef, RecordType, Registry, Schema,
    storage::{ReadMetrics, RecordStore},
};
use mundus_world::records_native::{self, BaseObjectExport};
use serde::Deserialize;
use serde_json::Value;

pub const WEAPON_SCHEMA: &str = "mundus.game.weapon-definition";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WeaponDefinition {
    pub visual_base: RecordRef<BaseObjectExport>,
    pub damage: u16,
    pub mass_grams: u32,
}

impl RecordType for WeaponDefinition {
    const SCHEMA: &'static str = WEAPON_SCHEMA;
}

const WEAPON_FIELDS: &[Field] = &[
    Field {
        id: 1,
        name: "visualBase",
        kind: FieldKind::Reference(BaseObjectExport::SCHEMA),
        optional: false,
    },
    Field {
        id: 2,
        name: "damage",
        kind: FieldKind::U16,
        optional: false,
    },
    Field {
        id: 3,
        name: "massGrams",
        kind: FieldKind::U32,
        optional: false,
    },
];

fn validate_weapon(body: &Value) -> Result<(), String> {
    if body.get("massGrams").and_then(Value::as_u64) == Some(0) {
        return Err("massGrams must be positive".into());
    }
    Ok(())
}

pub fn registry() -> Result<Registry, String> {
    let mut registry = Registry::new();
    records_native::register(&mut registry)?;
    registry
        .register(Schema {
            id: WEAPON_SCHEMA,
            version: 1,
            fields: WEAPON_FIELDS,
            validate: validate_weapon,
        })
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

impl WeaponCard {
    /// Called after the catalog has validated the schema and linked the visual base export.
    pub fn from_body(key: RecordKey, body: Value) -> Result<Self, String> {
        let weapon: WeaponDefinition =
            serde_json::from_value(body).map_err(|error| format!("weapon {key}: {error}"))?;
        Ok(Self {
            key,
            visual_base: weapon.visual_base.key().clone(),
            damage: weapon.damage,
            mass_grams: weapon.mass_grams,
        })
    }
}

pub enum WeaponLookup {
    Found(WeaponCard, ReadMetrics),
    Removed,
    Missing,
}

/// Read one definition from a single pinned snapshot; callers control I/O admission.
pub fn read_weapon(
    store: &RecordStore,
    registry: &Registry,
    key: &RecordKey,
) -> Result<WeaponLookup, String> {
    let winner = match store.snapshot().outcome(key) {
        Lookup::Found(winner) | Lookup::Removed(winner) => winner,
        Lookup::Missing => return Ok(WeaponLookup::Missing),
    };
    if winner.schema.as_str() != WeaponDefinition::SCHEMA {
        return Err(format!(
            "{key} has type {}, expected {WEAPON_SCHEMA}",
            winner.schema
        ));
    }
    if winner.op == mundus_records::Operation::Remove {
        return Ok(WeaponLookup::Removed);
    }
    let (body, metrics) = store
        .read_measured(key, registry)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{key}: winner body unavailable"))?;
    Ok(WeaponLookup::Found(
        WeaponCard::from_body(key.clone(), body)?,
        metrics,
    ))
}
