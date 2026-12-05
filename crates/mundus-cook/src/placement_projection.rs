//! Bind the winning package operations to physical rows of the accepted world.
use crate::placement_input::{EffectivePlacements, PlacementPut, ResolvedPlacement};
use mundus_records::{PlacementKey, SpaceKey};
use mundus_world::{
    KeyedPlacementBinding, NativeWorld, Placement, PlacementPageId, PlacementProjection,
    RecordBase, WorldError, WorldIndex, placement_overrides::PlacementOverride,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub struct ProjectedPlacements {
    pub pages: Arc<PlacementProjection>,
    pub bindings: BTreeMap<PlacementKey, KeyedPlacementBinding>,
}

/// Extend the base table for package objects used in this world. Canonical
/// aliases retain their ordinals and authored roles. New bindings use the
/// definition key so independent mods can share objects and display names.
pub fn extend_record_bases(
    header: &mut WorldIndex,
    placements: &EffectivePlacements,
    rooms: &BTreeMap<SpaceKey, String>,
) -> Result<(), WorldError> {
    let existing: BTreeSet<_> = header
        .record_bases
        .iter()
        .map(|base| &base.definition)
        .collect();
    let names: BTreeSet<_> = header
        .record_bases
        .iter()
        .map(|base| base.id.as_str())
        .collect();
    let mut additional = BTreeMap::new();
    for (key, row) in &placements.rows {
        let Some(put) = &row.put else { continue };
        if !rooms.contains_key(&row.space) || existing.contains(&put.definition) {
            continue;
        }
        if let Some(alias) = &put.base_alias {
            return Err(WorldError::Invalid(format!(
                "placement {key} requests undeclared base alias {alias:?} for {}",
                put.definition
            )));
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = additional.entry(&put.definition)
        {
            let id = format!(
                "base-{}-{:08x}",
                put.definition.origin().as_str().replace('.', "_"),
                put.definition.local().get()
            );
            if names.contains(id.as_str()) {
                return Err(WorldError::Invalid(format!(
                    "authored base {id} collides with generated binding for {}",
                    put.definition
                )));
            }
            slot.insert(RecordBase {
                id,
                definition: put.definition.clone(),
                origin: None,
            });
        }
    }
    header.record_bases.extend(additional.into_values());
    Ok(())
}

pub fn project(
    input: &EffectivePlacements,
    world: &NativeWorld,
) -> Result<ProjectedPlacements, WorldError> {
    let mut pages = PlacementProjection::new(world);
    let mut bindings = BTreeMap::new();
    for (key, resolved) in &input.rows {
        let binding = project_one(&mut pages, world, key, resolved).map_err(|error| {
            WorldError::Invalid(format!(
                "placement {key} from {}: {error}",
                resolved.provider
            ))
        })?;
        if let Some(binding) = binding {
            bindings.insert(key.clone(), binding);
        }
    }
    Ok(ProjectedPlacements {
        pages: Arc::new(pages),
        bindings,
    })
}

fn project_one(
    pages: &mut PlacementProjection,
    world: &NativeWorld,
    key: &PlacementKey,
    resolved: &ResolvedPlacement,
) -> Result<Option<KeyedPlacementBinding>, WorldError> {
    // Key types and liveness are checked at profile acceptance. Each world
    // publishes only its own physical pages, including removal of a moved anchor.
    let original = resolved.original.as_ref().and_then(|row| {
        world
            .space_id(&row.space)
            .map(|room| (room, row.id.as_str()))
    });
    let target = world.space_id(&resolved.space);
    let at_source =
        resolved.put.is_some() && original.is_some_and(|(room, _)| Some(room) == target);
    if let Some((room, id)) = original.filter(|_| !at_source) {
        pages.insert(world, room, id, true, PlacementOverride::Remove {})?;
    }
    let Some(target) = target else {
        return Ok(None);
    };
    let provider = resolved.provider.clone();
    let Some(put) = &resolved.put else {
        return Ok(Some(KeyedPlacementBinding::Removed { provider }));
    };
    let id = if let Some((_, id)) = original.filter(|_| at_source) {
        id.to_owned()
    } else {
        // Package names cannot contain underscores. This is a reversible address
        // for the existing per-room page writer, independent of the winning mod.
        format!(
            "placement-{}-{:08x}",
            key.origin().as_str().replace('.', "_"),
            key.local().get()
        )
    };
    let base = base_alias(world, put)?;
    let placement = Placement {
        id: id.clone(),
        base,
        pose: put.pose,
        marker: put.marker,
        origin: put.origin.clone(),
    };
    pages.insert(
        world,
        target,
        &id,
        at_source,
        PlacementOverride::Put { placement },
    )?;
    Ok(Some(KeyedPlacementBinding::Found {
        room: target.to_owned(),
        home: PlacementPageId::cell_for_pose(put.pose),
        id,
        provider,
    }))
}

fn base_alias(world: &NativeWorld, put: &PlacementPut) -> Result<String, WorldError> {
    if let Some(alias) = &put.base_alias {
        if world
            .base_slot(alias)
            .is_some_and(|slot| world.record_bases[slot].definition == put.definition)
        {
            return Ok(alias.clone());
        }
        return Err(WorldError::Invalid(format!(
            "base alias {alias:?} does not name {}",
            put.definition
        )));
    }
    match world.catalog().base_slots(&put.definition) {
        [slot] => Ok(world.record_bases[*slot].id.clone()),
        [] => Err(WorldError::Invalid(format!(
            "{} has no base in {}",
            put.definition, world.id
        ))),
        _ => Err(WorldError::Invalid(format!(
            "{} has several base aliases in {}; supply baseAlias",
            put.definition, world.id
        ))),
    }
}
