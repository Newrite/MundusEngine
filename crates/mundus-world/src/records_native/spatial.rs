//! Decode accepted native spatial definitions from borrowed Records values.

use std::collections::BTreeMap;

use mundus_records::{
    Operation, PackageId, PortalKey, RecordKey, RecordType, RecordView, ReferenceView,
    SpaceEnvironmentKey, SpaceKey, StructView, ValueView, WorldKey, storage::RecordStore,
};

use crate::{
    Bounds, Portal, PortalEndpoint, Pose, Space, Sun, WorldError, WorldIndex, invalid, is_valid_id,
};

use super::projections::{optional, required};

pub const WORLD_SCHEMA: &str = "mundus.native.world";
pub const SPACE_SCHEMA: &str = "mundus.native.space";
pub const ENVIRONMENT_SCHEMA: &str = "mundus.native.space-environment";
pub const PORTAL_SCHEMA: &str = "mundus.native.portal";

#[derive(Clone, Debug)]
pub struct WorldDefinition {
    pub provider: PackageId,
    pub id: String,
    pub start_space: SpaceKey,
    pub start_pose: Pose,
    pub header: String,
}

#[derive(Clone, Debug)]
pub struct SpaceDefinition {
    pub provider: PackageId,
    pub world: WorldKey,
    pub id: String,
    pub bounds: Bounds,
    pub scene: Option<String>,
    pub environment: SpaceEnvironmentKey,
}

#[derive(Clone, Debug)]
pub struct EnvironmentDefinition {
    pub provider: PackageId,
    pub sun: Option<Sun>,
}

#[derive(Clone, Debug)]
pub struct PortalDefinition {
    pub provider: PackageId,
    pub id: String,
    pub a: PortalEnd,
    pub b: PortalEnd,
    pub frame_half_size: [f32; 2],
    pub half_size: [f32; 2],
    pub priority: u32,
}

#[derive(Clone, Debug)]
pub struct PortalEnd {
    pub space: SpaceKey,
    pub pose: Pose,
}

macro_rules! spatial_type {
    ($name:ident, $schema:ident) => {
        impl RecordType for $name {
            const SCHEMA: &'static str = $schema;
            const VERSION: u32 = 1;
            const OWNER: Option<&'static str> = Some("mundus.core");
        }
    };
}

spatial_type!(WorldDefinition, WORLD_SCHEMA);
spatial_type!(SpaceDefinition, SPACE_SCHEMA);
spatial_type!(EnvironmentDefinition, ENVIRONMENT_SCHEMA);
spatial_type!(PortalDefinition, PORTAL_SCHEMA);

#[derive(Default)]
pub struct SpatialDefinitions {
    pub worlds: BTreeMap<WorldKey, WorldDefinition>,
    pub spaces: BTreeMap<SpaceKey, SpaceDefinition>,
    pub environments: BTreeMap<SpaceEnvironmentKey, EnvironmentDefinition>,
    pub portals: BTreeMap<PortalKey, PortalDefinition>,
}

impl SpatialDefinitions {
    pub fn read(records: &RecordStore) -> Result<Self, WorldError> {
        let mut definitions = Self::default();
        let snapshot = records.snapshot();
        for winner in snapshot.entries() {
            if winner.op == Operation::Remove
                || !matches!(
                    winner.schema.as_str(),
                    WORLD_SCHEMA | SPACE_SCHEMA | ENVIRONMENT_SCHEMA | PORTAL_SCHEMA
                )
            {
                continue;
            }
            let key = snapshot
                .key(winner.key)
                .expect("accepted spatial record key");
            let provider = snapshot
                .package(winner.provider)
                .expect("accepted spatial record provider");
            let diagnose = |error: String| invalid(format!("{key} from {provider}: {error}"));
            let view = records
                .view_winner(winner)
                .map_err(|error| diagnose(error.to_string()))?;
            let field_provider = provider.clone();
            match winner.schema.as_str() {
                WORLD_SCHEMA => {
                    let world = WorldDefinition::read(view, field_provider).map_err(diagnose)?;
                    definitions.worlds.insert(key.into(), world);
                }
                SPACE_SCHEMA => {
                    let space = SpaceDefinition::read(view, field_provider).map_err(diagnose)?;
                    definitions.spaces.insert(key.into(), space);
                }
                ENVIRONMENT_SCHEMA => {
                    let environment =
                        EnvironmentDefinition::read(view, field_provider).map_err(diagnose)?;
                    definitions.environments.insert(key.into(), environment);
                }
                PORTAL_SCHEMA => {
                    let portal = PortalDefinition::read(view, field_provider).map_err(diagnose)?;
                    definitions.portals.insert(key.into(), portal);
                }
                _ => unreachable!("checked spatial record schema"),
            }
        }
        definitions.validate_graph()?;
        Ok(definitions)
    }

    fn validate_graph(&self) -> Result<(), WorldError> {
        for (key, world) in &self.worlds {
            let start = self.spaces.get(&world.start_space).ok_or_else(|| {
                invalid(format!(
                    "World {key} from {} references missing start Space {}",
                    world.provider, world.start_space
                ))
            })?;
            if &start.world != key || !start.bounds.contains(world.start_pose.translation) {
                return Err(invalid(format!(
                    "World {key} from {} starts outside its space {}",
                    world.provider, world.start_space
                )));
            }
        }
        for (key, space) in &self.spaces {
            if !self.worlds.contains_key(&space.world)
                || !self.environments.contains_key(&space.environment)
            {
                return Err(invalid(format!(
                    "Space {key} from {} requires a live World {} and SpaceEnvironment {}",
                    space.provider, space.world, space.environment
                )));
            }
        }
        for (key, portal) in &self.portals {
            let endpoint = |end: &PortalEnd| {
                self.spaces.get(&end.space).ok_or_else(|| {
                    invalid(format!(
                        "Portal {key} from {} references missing Space {}",
                        portal.provider, end.space
                    ))
                })
            };
            let a = endpoint(&portal.a)?;
            let b = endpoint(&portal.b)?;
            if portal.a.space == portal.b.space || a.world != b.world {
                return Err(invalid(format!(
                    "Portal {key} from {} requires two distinct spaces in the same world",
                    portal.provider
                )));
            }
            // Use stable keys inside this check so equal display IDs cannot
            // be mistaken for the same endpoint.
            let projection = |end: &PortalEnd, space: &SpaceDefinition| Space {
                id: end.space.to_string(),
                scene: String::new(),
                bounds: space.bounds,
            };
            let a = projection(&portal.a, a);
            let b = projection(&portal.b, b);
            let geometry = Portal {
                id: key.to_string(),
                a: PortalEndpoint {
                    space: a.id.clone(),
                    pose: portal.a.pose,
                },
                b: PortalEndpoint {
                    space: b.id.clone(),
                    pose: portal.b.pose,
                },
                frame_half_size: portal.frame_half_size,
                half_size: portal.half_size,
            };
            WorldIndex::check_portal(&geometry, |id| {
                [&a, &b].into_iter().find(|space| space.id == id)
            })
            .map_err(|error| invalid(format!("Portal {key} from {}: {error}", portal.provider)))?;
        }
        Ok(())
    }
}

impl WorldDefinition {
    fn read(view: RecordView<'_>, provider: PackageId) -> Result<Self, String> {
        binding::<Self>(view)?;
        let fields = view.fields();
        Ok(Self {
            provider,
            id: id(fields, 1, "id")?,
            start_space: reference(fields, 2, "startSpace")?.into(),
            start_pose: pose(required(fields, 3, "startPose", ValueView::as_struct)?)?,
            header: path(required(fields, 4, "header", ValueView::as_str)?)?,
        })
    }
}

impl SpaceDefinition {
    fn read(view: RecordView<'_>, provider: PackageId) -> Result<Self, String> {
        binding::<Self>(view)?;
        let fields = view.fields();
        let bounds = required(fields, 3, "bounds", ValueView::as_struct)?;
        let bounds = Bounds {
            min: array(bounds, 1, "min")?,
            max: array(bounds, 2, "max")?,
        };
        if !bounds.is_valid() {
            return Err("Space bounds must have positive extent on each axis".into());
        }
        Ok(Self {
            provider,
            world: reference(fields, 1, "world")?.into(),
            id: id(fields, 2, "id")?,
            bounds,
            scene: optional(fields, 4, "scene", ValueView::as_str)?
                .map(path)
                .transpose()?,
            environment: reference(fields, 5, "environment")?.into(),
        })
    }
}

impl EnvironmentDefinition {
    fn read(view: RecordView<'_>, provider: PackageId) -> Result<Self, String> {
        binding::<Self>(view)?;
        let sun = optional(view.fields(), 1, "sun", ValueView::as_struct)?
            .map(|fields| -> Result<_, String> {
                let sun = Sun {
                    direction: array(fields, 1, "direction")?,
                    color: array(fields, 2, "color")?,
                    illuminance: required(fields, 3, "illuminance", ValueView::as_f32)?,
                    shadows: required(fields, 4, "shadows", ValueView::as_bool)?,
                    shadow_distance: required(fields, 5, "shadowDistance", ValueView::as_f32)?,
                };
                sun.validate("SpaceEnvironment")
                    .map_err(|error| error.to_string())?;
                Ok(sun)
            })
            .transpose()?;
        Ok(Self { provider, sun })
    }
}

impl PortalDefinition {
    fn read(view: RecordView<'_>, provider: PackageId) -> Result<Self, String> {
        binding::<Self>(view)?;
        let fields = view.fields();
        let endpoint = |id, name| {
            let fields = required(fields, id, name, ValueView::as_struct)?;
            Ok::<_, String>(PortalEnd {
                space: reference(fields, 1, "space")?.into(),
                pose: pose(required(fields, 2, "pose", ValueView::as_struct)?)?,
            })
        };
        let frame_half_size = array(fields, 4, "frameHalfSize")?;
        let half_size = array(fields, 5, "halfSize")?;
        Ok(Self {
            provider,
            id: id(fields, 1, "id")?,
            a: endpoint(2, "a")?,
            b: endpoint(3, "b")?,
            frame_half_size,
            half_size,
            priority: optional(fields, 6, "priority", ValueView::as_u32)?.unwrap_or(0),
        })
    }
}

fn binding<T: RecordType>(view: RecordView<'_>) -> Result<(), String> {
    view.require_binding::<T>()
        .map_err(|error| error.to_string())
}

fn reference(fields: StructView<'_>, field: u16, name: &str) -> Result<RecordKey, String> {
    required(fields, field, name, ValueView::as_reference).map(ReferenceView::key)
}

fn id(fields: StructView<'_>, field: u16, name: &str) -> Result<String, String> {
    let value = required(fields, field, name, ValueView::as_str)?;
    if !is_valid_id(value) {
        return Err(format!("invalid {name} {value:?}"));
    }
    Ok(value.to_owned())
}

fn path(value: &str) -> Result<String, String> {
    mundus_vfs::validate_key(value)
        .map_err(|error| format!("invalid VFS key {value:?}: {error}"))?;
    Ok(value.to_owned())
}

fn pose(fields: StructView<'_>) -> Result<Pose, String> {
    let pose = Pose {
        translation: array(fields, 1, "translation")?,
        rotation: array(fields, 2, "rotation")?,
    };
    if !pose.is_valid() {
        return Err("pose requires finite translation and a unit quaternion".into());
    }
    Ok(pose)
}

fn array<const N: usize>(
    fields: StructView<'_>,
    field: u16,
    name: &str,
) -> Result<[f32; N], String> {
    let items = required(fields, field, name, ValueView::as_list)?;
    if items.len() != N {
        return Err(format!("field {name} requires exactly {N} finite numbers"));
    }
    let mut values = [0.0; N];
    for (dst, value) in values.iter_mut().zip(items.iter()) {
        *dst = value
            .as_f32()
            .filter(|value| value.is_finite())
            .ok_or_else(|| format!("field {name} requires finite numbers"))?;
    }
    Ok(values)
}
