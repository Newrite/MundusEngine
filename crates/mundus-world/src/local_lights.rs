use std::{collections::HashSet, io};

use serde::{Deserialize, Serialize};

use crate::{
    Record, Space, WorldError, decode, invalid, resource_io, resource_validation, valid_color,
    validate_id,
};

/// VFS namespace for optional per-space punctual light records.
pub const LOCAL_LIGHTS_PREFIX: &str = "local-lights/";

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
    pub spot_lights: Vec<AuthoredSpotLight>,
}

impl Record for LocalLights {
    const CURRENT_VERSION: u32 = 1;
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
        let mut ids = HashSet::with_capacity(self.spot_lights.len());
        for light in &self.spot_lights {
            validate_id(&light.id)?;
            if !ids.insert(&light.id)
                || !space.bounds.contains(light.position)
                || !light.direction.into_iter().all(f32::is_finite)
                || light.direction == [0.0; 3]
                || !valid_color(light.color)
                || !(light.lumens.is_finite() && light.lumens > 0.0)
                || !(light.range_meters >= 0.01
                    && (light.range_meters * light.range_meters).is_finite())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WORLD_INDEX_KEY, WorldIndex, cook_to};
    use std::{cell::RefCell, collections::BTreeMap};

    #[test]
    fn cooked_room_retains_the_validated_local_lights_record() {
        let scene_key = "world/volumetric-spot-lab/spaces/witness.json";
        let lights_key = "local-lights/witness.json";
        let source = BTreeMap::from([
            (WORLD_INDEX_KEY, include_bytes!("../../../data/volumetric-spot-lab/world/portal-lab/index.json").as_slice()),
            (scene_key, include_bytes!("../../../data/volumetric-spot-lab/world/volumetric-spot-lab/spaces/witness.json").as_slice()),
            (lights_key, include_bytes!("../../../data/volumetric-spot-lab/local-lights/witness.json").as_slice()),
        ]);
        let read = |key: &str| {
            source
                .get(key)
                .map(|bytes| bytes.to_vec())
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        };
        let cooked = RefCell::new(BTreeMap::new());
        cook_to(
            read,
            |key, bytes| {
                cooked.borrow_mut().insert(key.to_owned(), bytes.to_vec());
                Ok(())
            },
            |_, _| Ok(()),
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

        let mut obsolete = authored;
        obsolete.version = 0;
        assert!(LocalLights::read(space, |_| Ok(serde_json::to_vec(&obsolete).unwrap())).is_err());
    }
}
