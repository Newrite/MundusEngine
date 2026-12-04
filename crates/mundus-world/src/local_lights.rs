use std::{collections::HashSet, io};

use serde::{Deserialize, Serialize};

use crate::{
    Record, Space, WorldError, decode, invalid, resource_io, resource_validation, valid_color,
    validate_id,
};

/// VFS namespace for optional per-space punctual light records.
pub const LOCAL_LIGHTS_PREFIX: &str = "local-lights/";

/// An omnidirectional space-local light. Color is sRGB and intensity is in lumens.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredPointLight {
    pub id: String,
    pub position: [f32; 3],
    pub color: [f32; 3],
    pub lumens: f32,
    pub range_meters: f32,
    pub shadows: bool,
}

/// A space-local spotlight. Color is sRGB and intensity is in lumens.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredSpotLight {
    pub id: String,
    pub position: [f32; 3],
    pub direction: [f32; 3],
    pub color: [f32; 3],
    pub lumens: f32,
    pub range_meters: f32,
    pub inner_angle_degrees: f32,
    pub outer_angle_degrees: f32,
    pub shadows: bool,
    pub volumetric: bool,
}

/// The source and cooked record for a space's local lights.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalLights {
    version: u32,
    space: String,
    pub point_lights: Vec<AuthoredPointLight>,
    pub spot_lights: Vec<AuthoredSpotLight>,
}

impl Record for LocalLights {
    const CURRENT_VERSION: u32 = 2;
    const NAME: &'static str = "local lights";

    fn version(&self) -> u32 {
        self.version
    }
}

impl LocalLights {
    pub fn key(space: &str) -> String {
        format!("{LOCAL_LIGHTS_PREFIX}{space}.json")
    }

    pub fn read(
        space: &Space,
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> Result<Option<Self>, WorldError> {
        let key = Self::key(&space.id);
        let bytes = match read(&key) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(resource_io(&key, error)),
        };
        let lights: Self = decode(&bytes).map_err(|error| resource_validation(&key, error))?;
        lights
            .validate(space)
            .map_err(|error| resource_validation(&key, error))?;
        Ok(Some(lights))
    }

    fn validate(&self, space: &Space) -> Result<(), WorldError> {
        if self.space != space.id {
            return Err(invalid(format!(
                "expected local lights in space {}",
                space.id
            )));
        }
        let mut ids = HashSet::with_capacity(self.point_lights.len() + self.spot_lights.len());
        for light in &self.point_lights {
            validate_id(&light.id)?;
            if !ids.insert(&light.id)
                || !valid_light(
                    space,
                    light.position,
                    light.color,
                    light.lumens,
                    light.range_meters,
                )
            {
                return Err(invalid(format!(
                    "invalid or duplicate point light {}",
                    light.id
                )));
            }
        }
        for light in &self.spot_lights {
            validate_id(&light.id)?;
            if !ids.insert(&light.id)
                || !valid_light(
                    space,
                    light.position,
                    light.color,
                    light.lumens,
                    light.range_meters,
                )
                || !light.direction.into_iter().all(f32::is_finite)
                || light.direction == [0.0; 3]
                || !(0.0..light.outer_angle_degrees).contains(&light.inner_angle_degrees)
                || !(0.0..90.0).contains(&light.outer_angle_degrees)
            {
                return Err(invalid(format!(
                    "invalid or duplicate spot light {}",
                    light.id
                )));
            }
        }
        Ok(())
    }
}

fn valid_light(
    space: &Space,
    position: [f32; 3],
    color: [f32; 3],
    lumens: f32,
    range: f32,
) -> bool {
    space.bounds.contains(position)
        && valid_color(color)
        && lumens.is_finite()
        && lumens > 0.0
        && range >= 0.01
        && (range * range).is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CookOptions, WORLD_INDEX_KEY, WorldIndex,
        records_native::{self, NativeCatalog},
    };
    use mundus_records::{Registry, storage::RecordStore};
    use mundus_vfs::{Mount, Vfs};
    use std::{cell::RefCell, collections::BTreeMap, path::Path, sync::Arc};

    #[test]
    fn cooked_room_retains_the_validated_local_lights_record() {
        let scene_key = "world/volumetric-spot-lab/spaces/witness.json";
        let lights_key = "local-lights/witness.json";
        let mut lights: LocalLights = serde_json::from_slice(include_bytes!(
            "../../../data/volumetric-spot-lab/local-lights/witness.json"
        ))
        .unwrap();
        lights.point_lights.push(AuthoredPointLight {
            id: "point-control".into(),
            position: lights.spot_lights[0].position,
            color: [0.6, 0.8, 1.0],
            lumens: 800.0,
            range_meters: 4.0,
            shadows: true,
        });
        let lights_bytes = serde_json::to_vec(&lights).unwrap();
        let source = BTreeMap::from([
            (WORLD_INDEX_KEY, include_bytes!("../../../data/volumetric-spot-lab/world/portal-lab/index.json").as_slice()),
            (scene_key, include_bytes!("../../../data/volumetric-spot-lab/world/volumetric-spot-lab/spaces/witness.json").as_slice()),
            (lights_key, lights_bytes.as_slice()),
        ]);
        let read = |key: &str| {
            source
                .get(key)
                .map(|bytes| bytes.to_vec())
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        };
        let cooked = RefCell::new(BTreeMap::new());
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/volumetric-spot-lab");
        let assets = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let mut registry = Registry::new();
        records_native::register(&mut registry).unwrap();
        let store = RecordStore::open_for_cooking(&assets, &registry)
            .unwrap()
            .unwrap();
        CookOptions::default()
            .cook_to_with_catalog(
                read,
                |key, bytes| {
                    cooked.borrow_mut().insert(key.to_owned(), bytes.to_vec());
                    Ok(())
                },
                |_, _| Ok(()),
                |header| {
                    NativeCatalog::build(header, &store, &assets, None)
                        .map(Arc::new)
                        .map_err(invalid)
                },
            )
            .unwrap();
        let cooked = cooked.into_inner();
        let index = WorldIndex::from_bytes(&cooked[WORLD_INDEX_KEY]).unwrap();
        let space = index.space("witness").unwrap();
        let authored = LocalLights::read(space, read).unwrap().unwrap();
        assert_eq!(
            LocalLights::read(space, |key| Ok(cooked[key].clone())).unwrap(),
            Some(authored.clone())
        );

        let old = br#"{"version":1,"space":"witness","spot_lights":[]}"#;
        let Err(WorldError::Resource { source, .. }) =
            LocalLights::read(space, |_| Ok(old.to_vec()))
        else {
            panic!("the prior local lights record must be rejected");
        };
        assert!(matches!(
            *source,
            WorldError::Version {
                found: 1,
                expected: 2,
                ..
            }
        ));

        let mut invalid = authored;
        invalid.point_lights[0].range_meters = 0.0;
        assert!(invalid.validate(space).is_err());
        invalid.point_lights[0].range_meters = 4.0;
        invalid.point_lights[0].id = invalid.spot_lights[0].id.clone();
        assert!(
            invalid.validate(space).is_err(),
            "point and spot IDs share one namespace"
        );
    }
}
