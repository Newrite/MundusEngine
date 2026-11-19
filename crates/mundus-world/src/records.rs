use std::collections::{BTreeMap, BTreeSet};

use glam::{Quat, Vec3};
use serde::{Deserialize, Serialize};

use crate::{
    GrassPatch, Portal, Pose, Record, Sun, Terrain, TextureAsset, TextureLayout, USER_LAYER_KEY,
    WORLD_INDEX_KEY, WaterSurface, WorldError, decode, invalid, valid_color, validate_id,
    validate_payload_key,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorldIndex {
    pub version: u32,
    pub representation: WorldRepresentation,
    pub id: String,
    pub spawn: SpawnPoint,
    pub spaces: Vec<Space>,
    pub portals: Vec<Portal>,
    pub textures: Vec<TextureAsset>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldRepresentation {
    Authoring,
    Cooked,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnPoint {
    pub space: String,
    pub pose: Pose,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Space {
    pub id: String,
    pub scene: String,
    pub bounds: Bounds,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceScene {
    pub version: u32,
    pub space: String,
    pub placements: Vec<Placement>,
    pub terrain: Option<Terrain>,
    pub sun: Option<Sun>,
    pub water_surfaces: Vec<WaterSurface>,
    pub grass_patches: Vec<GrassPatch>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub id: String,
    pub pose: Pose,
    pub primitive: Primitive,
    pub color: [f32; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_color_texture: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum Primitive {
    Box { size: [f32; 3] },
    Sphere { radius: f32 },
    Cylinder { radius: f32, height: f32 },
}

impl Record for WorldIndex {
    const NAME: &'static str = "world index";

    fn version(&self) -> u32 {
        self.version
    }
}

impl Record for SpaceScene {
    const NAME: &'static str = "space scene";

    fn version(&self) -> u32 {
        self.version
    }
}

impl WorldIndex {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let index: Self = decode(bytes)?;
        index.validate()?;
        Ok(index)
    }

    pub fn space(&self, id: &str) -> Option<&Space> {
        self.spaces.iter().find(|space| space.id == id)
    }

    /// Check references and geometry bounds for a decoded scene.
    pub fn check_scene(&self, scene: &SpaceScene) -> Result<(), WorldError> {
        let texture_ids = self.texture_ids();
        self.check_scene_with_textures(scene, |id| texture_ids.contains(id))
    }

    /// Check a scene using a caller-provided lookup built from this index's textures.
    pub fn check_scene_with_textures(
        &self,
        scene: &SpaceScene,
        has_texture: impl Fn(&str) -> bool,
    ) -> Result<(), WorldError> {
        scene.check_bounds(self.require_space(&scene.space)?)?;
        scene.check_texture_references(has_texture)
    }

    pub(crate) fn texture_ids(&self) -> BTreeSet<&str> {
        self.textures
            .iter()
            .map(|texture| texture.id.as_str())
            .collect()
    }

    pub(crate) fn require_space(&self, id: &str) -> Result<&Space, WorldError> {
        self.space(id)
            .ok_or_else(|| invalid(format!("unknown space {id:?}")))
    }

    pub(crate) fn check_portal<'a>(
        portal: &Portal,
        half_size: [f32; 2],
        find_space: impl Fn(&str) -> Option<&'a Space>,
    ) -> Result<(), WorldError> {
        portal.validate_half_size(half_size)?;
        if portal.a.space == portal.b.space {
            return Err(invalid(format!(
                "portal {} must connect two different spaces",
                portal.id
            )));
        }
        for endpoint in [&portal.a, &portal.b] {
            let space = find_space(&endpoint.space)
                .ok_or_else(|| invalid(format!("unknown space {:?}", endpoint.space)))?;
            if !endpoint.pose.is_valid() || !space.bounds.contains(endpoint.pose.translation) {
                return Err(invalid(format!(
                    "portal {} has an invalid pose in {}",
                    portal.id, space.id
                )));
            }
            let [width, height] = portal.frame_half_size;
            for (x, y) in [
                (-width, -height),
                (width, -height),
                (width, height),
                (-width, height),
            ] {
                let corner = endpoint.pose.space_position(Vec3::new(x, y, 0.0));
                if !space.bounds.contains(corner.to_array()) {
                    return Err(invalid(format!(
                        "portal {} frame extends outside space {}",
                        portal.id, space.id
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.id)?;
        let mut spaces_by_id = BTreeMap::new();
        let mut resource_keys = BTreeSet::from([WORLD_INDEX_KEY, USER_LAYER_KEY]);
        for space in &self.spaces {
            validate_id(&space.id)?;
            validate_payload_key(&space.scene, ".json")?;
            if spaces_by_id.insert(space.id.as_str(), space).is_some()
                || !resource_keys.insert(space.scene.as_str())
            {
                return Err(invalid(format!(
                    "duplicate space ID {} or scene payload {}",
                    space.id, space.scene
                )));
            }
            if !space.bounds.is_valid() {
                return Err(invalid(format!("invalid bounds in {}", space.id)));
            }
        }
        let mut texture_ids = BTreeSet::new();
        for texture in &self.textures {
            validate_id(&texture.id)?;
            validate_payload_key(&texture.key, ".rgba8")?;
            if !texture_ids.insert(texture.id.as_str()) || !resource_keys.insert(&texture.key) {
                return Err(invalid(format!(
                    "duplicate texture ID {} or payload {}",
                    texture.id, texture.key
                )));
            }
            if TextureLayout::new(texture.width, texture.height).is_none() {
                return Err(invalid(format!(
                    "invalid dimensions for texture {}: {}×{}",
                    texture.id, texture.width, texture.height
                )));
            }
        }
        for key in &resource_keys {
            for (slash, _) in key.match_indices('/') {
                let prefix = &key[..slash];
                if resource_keys.contains(prefix) {
                    return Err(invalid(format!(
                        "resource {prefix:?} is both a file and a directory for {key:?}"
                    )));
                }
            }
        }
        let spawn_space = self.require_space(&self.spawn.space)?;
        if !self.spawn.pose.is_valid() || !spawn_space.bounds.contains(self.spawn.pose.translation)
        {
            return Err(invalid(format!("invalid spawn pose in {}", spawn_space.id)));
        }
        let mut portal_ids = BTreeSet::new();
        for portal in &self.portals {
            validate_id(&portal.id)?;
            if !portal_ids.insert(&portal.id) {
                return Err(invalid(format!("duplicate portal ID {}", portal.id)));
            }
            Self::check_portal(portal, portal.half_size, |id| spaces_by_id.get(id).copied())?;
        }
        Ok(())
    }
}

impl Bounds {
    fn is_valid(&self) -> bool {
        self.min
            .into_iter()
            .zip(self.max)
            .all(|(min, max)| min.is_finite() && max.is_finite() && min < max)
    }

    pub fn contains(&self, point: [f32; 3]) -> bool {
        point
            .into_iter()
            .zip(self.min)
            .zip(self.max)
            .all(|((value, min), max)| value >= min && value <= max)
    }
}

impl SpaceScene {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let scene: Self = decode(bytes)?;
        scene.validate()?;
        Ok(scene)
    }

    fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.space)?;
        let mut placement_ids = BTreeSet::new();
        for placement in &self.placements {
            validate_id(&placement.id)?;
            if let Some(texture_id) = &placement.base_color_texture {
                validate_id(texture_id)?;
            }
            if !placement_ids.insert(&placement.id) {
                return Err(invalid(format!(
                    "duplicate placement ID {}/{}",
                    self.space, placement.id
                )));
            }
            if !placement.pose.is_valid()
                || !placement.primitive.is_valid()
                || !valid_color(placement.color)
            {
                return Err(invalid(format!(
                    "invalid placement {}/{}",
                    self.space, placement.id
                )));
            }
        }
        if let Some(terrain) = &self.terrain {
            terrain.validate()?;
        }
        if let Some(sun) = self.sun {
            sun.validate(&self.space)?;
        }
        let mut water_ids = BTreeSet::new();
        for water in &self.water_surfaces {
            validate_id(&water.id)?;
            if !water_ids.insert(&water.id) {
                return Err(invalid(format!(
                    "duplicate water surface ID {}/{}",
                    self.space, water.id
                )));
            }
            water.validate()?;
        }
        let mut grass_ids = BTreeSet::new();
        for patch in &self.grass_patches {
            validate_id(&patch.id)?;
            if !grass_ids.insert(&patch.id) {
                return Err(invalid(format!(
                    "duplicate grass patch ID {}/{}",
                    self.space, patch.id
                )));
            }
            patch.validate()?;
        }
        Ok(())
    }

    pub(crate) fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        if self.space != space.id {
            return Err(invalid(format!(
                "scene payload {} belongs to {}, expected {}",
                space.scene, self.space, space.id
            )));
        }
        for placement in &self.placements {
            placement.check_pose(placement.pose, space)?;
        }
        if let Some(terrain) = &self.terrain {
            terrain.check_bounds(space)?;
        }
        for water in &self.water_surfaces {
            water.check_bounds(space)?;
        }
        for patch in &self.grass_patches {
            patch.check_bounds(space)?;
        }
        Ok(())
    }

    pub(crate) fn check_texture_references(
        &self,
        has_texture: impl Fn(&str) -> bool,
    ) -> Result<(), WorldError> {
        for placement in &self.placements {
            if let Some(id) = &placement.base_color_texture
                && !has_texture(id)
            {
                return Err(invalid(format!(
                    "placement {}/{} references unknown texture {id:?}",
                    self.space, placement.id
                )));
            }
        }
        Ok(())
    }
}

impl Placement {
    pub(crate) fn check_pose(&self, pose: Pose, space: &Space) -> Result<(), WorldError> {
        if !pose.is_valid() {
            return Err(invalid(format!(
                "invalid pose for {}/{}",
                space.id, self.id
            )));
        }
        let half_extents = self.primitive.half_extents(pose.orientation());
        let min = pose.position() - half_extents;
        let max = pose.position() + half_extents;
        if !space.bounds.contains(min.to_array()) || !space.bounds.contains(max.to_array()) {
            return Err(invalid(format!(
                "placement {}/{} extends outside its space",
                space.id, self.id
            )));
        }
        Ok(())
    }
}

impl Primitive {
    fn is_valid(self) -> bool {
        let positive = |value: f32| value.is_finite() && value > 0.0;
        match self {
            Self::Box { size } => size.into_iter().all(positive),
            Self::Sphere { radius } => positive(radius),
            Self::Cylinder { radius, height } => positive(radius) && positive(height),
        }
    }

    fn half_extents(self, rotation: Quat) -> Vec3 {
        match self {
            Self::Box { size } => {
                let [width, height, depth] = size.map(|extent| extent * 0.5);
                (rotation * Vec3::X).abs() * width
                    + (rotation * Vec3::Y).abs() * height
                    + (rotation * Vec3::Z).abs() * depth
            }
            Self::Sphere { radius } => Vec3::splat(radius),
            Self::Cylinder { radius, height } => {
                let axis = (rotation * Vec3::Y).abs();
                let radial = (Vec3::ONE - axis * axis).max(Vec3::ZERO);
                let radial_extent = radial.to_array().map(|component| component.sqrt() * radius);
                axis * (height * 0.5) + Vec3::from_array(radial_extent)
            }
        }
    }
}
