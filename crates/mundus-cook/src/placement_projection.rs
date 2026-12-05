//! Bind the winning package operations to physical rows of the accepted world.
use crate::placement_input::{EffectivePlacements, PlacementPut, ResolvedPlacement};
use mundus_records::PlacementKey;
use mundus_world::{
    KeyedPlacementBinding, NativeWorld, Placement, PlacementPageId, PlacementProjection,
    WorldError, placement_overrides::PlacementOverride,
};
use std::{collections::BTreeMap, sync::Arc};

pub struct ProjectedPlacements {
    pub pages: Arc<PlacementProjection>,
    pub bindings: BTreeMap<PlacementKey, KeyedPlacementBinding>,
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
        bindings.insert(key.clone(), binding);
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
) -> Result<KeyedPlacementBinding, WorldError> {
    let original = resolved.original.as_ref();
    let put = resolved.put.as_ref();
    let at_source = original
        .zip(put)
        .is_some_and(|(source, put)| source.space == put.space);
    if let Some(source) = original.filter(|_| !at_source) {
        pages.insert(
            world,
            &source.space,
            &source.id,
            true,
            PlacementOverride::Remove {},
        )?;
    }
    let provider = resolved.provider.clone();
    let Some(put) = put else {
        return Ok(KeyedPlacementBinding::Removed { provider });
    };
    let id = if let Some(source) = original.filter(|_| at_source) {
        source.id.clone()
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
        &put.space,
        &id,
        at_source,
        PlacementOverride::Put { placement },
    )?;
    Ok(KeyedPlacementBinding::Found {
        room: put.space.clone(),
        home: PlacementPageId::cell_for_pose(put.pose),
        id,
        provider,
    })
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
