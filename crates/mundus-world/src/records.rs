use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use glam::{Quat, Vec3};
use mundus_records::RecordKey;
use serde::{Deserialize, Deserializer, Serialize};

use crate::terrain_pages::TERRAIN_PAGE_PREFIX;
use crate::{
    GrassPatch, MeshAsset, Portal, Pose, Record, Sun, Terrain, TerrainLayout, TerrainLod,
    TextureAsset, TextureFormat, USER_LAYER_KEY, WORLD_INDEX_FORMAT_VERSION, WORLD_INDEX_KEY,
    WaterSurface, WorldError, decode, invalid, valid_color, validate_id, validate_payload_key,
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
    pub base_objects: Vec<BaseObject>,
    pub record_bases: Vec<RecordBase>,
    pub meshes: Vec<MeshAsset>,
}

/// A spatial name bound to a definition from the accepted Records profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordBase {
    pub id: String,
    pub definition: RecordKey,
    /// Optional provenance of the spatial binding, independent of the definition provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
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
#[serde(try_from = "SceneRecord")]
pub struct SpaceScene {
    pub version: u32,
    pub space: String,
    pub placements: Vec<Placement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terrain: Option<Terrain>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terrain_pages: Option<TerrainLayout>,
    pub sun: Option<Sun>,
    pub water_surfaces: Vec<WaterSurface>,
    pub grass_patches: Vec<GrassPatch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneRecord {
    version: u32,
    space: String,
    placements: Vec<Placement>,
    #[serde(default, deserialize_with = "present")]
    terrain: Option<Option<Terrain>>,
    #[serde(default, deserialize_with = "present")]
    terrain_pages: Option<Option<TerrainLayout>>,
    sun: Option<Sun>,
    water_surfaces: Vec<WaterSurface>,
    grass_patches: Vec<GrassPatch>,
}

// Distinguish an omitted optional field from one explicitly set to null.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<SceneRecord> for SpaceScene {
    type Error = WorldError;

    fn try_from(record: SceneRecord) -> Result<Self, WorldError> {
        if record.terrain.is_some() && record.terrain_pages.is_some() {
            return Err(invalid(format!(
                "space {} contains both terrain and terrain_pages",
                record.space
            )));
        }
        Ok(Self {
            version: record.version,
            space: record.space,
            placements: record.placements,
            terrain: record.terrain.flatten(),
            terrain_pages: record.terrain_pages.flatten(),
            sun: record.sun,
            water_surfaces: record.water_surfaces,
            grass_patches: record.grass_patches,
        })
    }
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub id: String,
    pub pose: Pose,
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker: Option<PlacementMarker>,
    /// Optional provenance for this instance, independent of its base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementMarker {
    Inspectable,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BaseObject {
    pub id: String,
    pub geometry: BaseGeometry,
    pub color: [f32; 3],
    #[serde(default, skip_serializing_if = "BaseAlpha::is_opaque")]
    pub alpha: BaseAlpha,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_color_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metallic_roughness_texture: Option<String>,
    /// Complete surface replacements indexed by mesh LOD. LOD 0 uses the base surface.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lod_materials: BTreeMap<usize, LodMaterial>,
    /// Optional provenance for the shared definition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LodMaterial {
    pub color: [f32; 3],
    #[serde(default, skip_serializing_if = "BaseAlpha::is_opaque")]
    pub alpha: BaseAlpha,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_color_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metallic_roughness_texture: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct BaseMaterial<'a> {
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub base_color_texture: Option<&'a str>,
    pub normal_texture: Option<&'a str>,
    pub metallic_roughness_texture: Option<&'a str>,
}

impl BaseObject {
    pub fn material_at(&self, level: usize) -> BaseMaterial<'_> {
        self.lod_materials.get(&level).map_or_else(
            || BaseMaterial {
                color: self.color,
                alpha: self.alpha,
                base_color_texture: self.base_color_texture.as_deref(),
                normal_texture: self.normal_texture.as_deref(),
                metallic_roughness_texture: self.metallic_roughness_texture.as_deref(),
            },
            |material| BaseMaterial {
                color: material.color,
                alpha: material.alpha,
                base_color_texture: material.base_color_texture.as_deref(),
                normal_texture: material.normal_texture.as_deref(),
                metallic_roughness_texture: material.metallic_roughness_texture.as_deref(),
            },
        )
    }
}

/// How authored RGB and the base texture's straight alpha are rendered.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum BaseAlpha {
    Opaque {},
    Mask { cutoff: f32 },
    Blend { opacity: f32 },
}

impl Default for BaseAlpha {
    fn default() -> Self {
        Self::Opaque {}
    }
}

impl BaseAlpha {
    pub fn is_opaque(&self) -> bool {
        matches!(self, Self::Opaque {})
    }

    pub(crate) fn is_valid(self) -> bool {
        match self {
            Self::Opaque {} => true,
            Self::Mask { cutoff: value } | Self::Blend { opacity: value } => {
                (0.0..=1.0).contains(&value)
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BaseGeometry {
    Primitive { primitive: Primitive },
    Mesh { mesh: String },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum Primitive {
    Box { size: [f32; 3] },
    Sphere { radius: f32 },
    Cylinder { radius: f32, height: f32 },
}

impl Record for WorldIndex {
    const CURRENT_VERSION: u32 = WORLD_INDEX_FORMAT_VERSION;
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

    /// Check references and geometry bounds for a scene against this validated index.
    pub fn check_scene(&self, scene: &SpaceScene) -> Result<(), WorldError> {
        let geometry = self.geometry_lookup();
        scene.check_in_space(
            self.require_space(&scene.space)?,
            self.representation,
            |id| geometry.base(self, id),
            |id| geometry.mesh(self, id),
        )
    }

    pub(crate) fn geometry_lookup(&self) -> GeometryLookup {
        GeometryLookup {
            bases: self
                .base_objects
                .iter()
                .enumerate()
                .map(|(slot, base)| (base.id.clone(), slot))
                .collect(),
            meshes: self
                .meshes
                .iter()
                .enumerate()
                .map(|(slot, mesh)| (mesh.id.clone(), slot))
                .collect(),
        }
    }

    pub(crate) fn require_space(&self, id: &str) -> Result<&Space, WorldError> {
        self.space(id)
            .ok_or_else(|| invalid(format!("unknown space {id:?}")))
    }

    pub(crate) fn check_portal<'a>(
        portal: &Portal,
        find_space: impl Fn(&str) -> Option<&'a Space>,
    ) -> Result<(), WorldError> {
        portal.validate_half_size(portal.half_size)?;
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
        let mut texture_ids = BTreeMap::new();
        for texture in &self.textures {
            validate_id(&texture.id)?;
            validate_payload_key(&texture.key, texture.format.extension())?;
            if texture_ids
                .insert(texture.id.as_str(), texture.format)
                .is_some()
                || !resource_keys.insert(texture.key.as_str())
            {
                return Err(invalid(format!(
                    "duplicate texture ID {} or payload {}",
                    texture.id, texture.key
                )));
            }
            if texture.layout().is_none() {
                return Err(invalid(format!(
                    "invalid dimensions for texture {}: {}×{}",
                    texture.id, texture.width, texture.height
                )));
            }
        }
        let mut mesh_ids = BTreeMap::new();
        for mesh in &self.meshes {
            mesh.validate()?;
            if mesh_ids.insert(mesh.id.as_str(), mesh).is_some()
                || !resource_keys.insert(mesh.key.as_str())
            {
                return Err(invalid(format!(
                    "duplicate mesh ID {} or payload {}",
                    mesh.id, mesh.key
                )));
            }
        }
        let mut base_ids = HashSet::new();
        for base in &self.base_objects {
            validate_id(&base.id)?;
            if !base_ids.insert(base.id.as_str()) {
                return Err(invalid(format!("duplicate base object ID {}", base.id)));
            }
            let mesh = match &base.geometry {
                BaseGeometry::Primitive { primitive } => {
                    if !primitive.is_valid() {
                        return Err(invalid(format!(
                            "invalid primitive for base object {}",
                            base.id
                        )));
                    }
                    None
                }
                BaseGeometry::Mesh { mesh } => Some(
                    *mesh_ids
                        .get(mesh.as_str())
                        .ok_or_else(|| unknown_mesh(base, mesh))?,
                ),
            };
            validate_base_materials(base, mesh, &texture_ids)?;
        }
        for base in &self.record_bases {
            validate_id(&base.id)?;
            if !base_ids.insert(base.id.as_str()) {
                return Err(invalid(format!("duplicate base object ID {}", base.id)));
            }
        }
        for key in &resource_keys {
            if key.starts_with(crate::LOCAL_LIGHTS_PREFIX) {
                return Err(invalid(format!(
                    "resource {key:?} uses the reserved local light namespace"
                )));
            }
            if key.starts_with(TERRAIN_PAGE_PREFIX) {
                return Err(invalid(format!(
                    "resource {key:?} uses the reserved terrain page namespace"
                )));
            }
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
            Self::check_portal(portal, |id| spaces_by_id.get(id).copied())?;
        }
        Ok(())
    }
}

pub(crate) fn validate_base_materials(
    base: &BaseObject,
    mesh: Option<&MeshAsset>,
    textures: &BTreeMap<&str, TextureFormat>,
) -> Result<(), WorldError> {
    for (&level, material) in &base.lod_materials {
        if level == 0
            || mesh.is_none_or(|mesh| mesh.skin.is_some() || level >= mesh.lods.len())
            || matches!(base.alpha, BaseAlpha::Blend { .. })
            || matches!(material.alpha, BaseAlpha::Blend { .. })
        {
            return Err(invalid(format!(
                "invalid material LOD {level} for base object {}",
                base.id
            )));
        }
    }
    for level in std::iter::once(0).chain(base.lod_materials.keys().copied()) {
        validate_material(base, level, mesh, textures)?;
    }
    Ok(())
}

fn validate_material(
    base: &BaseObject,
    level: usize,
    mesh: Option<&MeshAsset>,
    textures: &BTreeMap<&str, TextureFormat>,
) -> Result<(), WorldError> {
    let material = base.material_at(level);
    let id = &base.id;
    if !valid_color(material.color) || !material.alpha.is_valid() {
        return Err(invalid(format!(
            "invalid material for base object {id} LOD {level}"
        )));
    }
    for (texture, format) in [
        (material.base_color_texture, TextureFormat::BaseColorSrgb),
        (material.normal_texture, TextureFormat::NormalXy),
        (
            material.metallic_roughness_texture,
            TextureFormat::MetallicRoughness,
        ),
    ] {
        let Some(texture) = texture else { continue };
        validate_id(texture)?;
        match textures.get(texture) {
            None => {
                return Err(invalid(format!(
                    "base object {id} references unknown texture {texture:?}"
                )));
            }
            Some(actual) if *actual != format => {
                return Err(invalid(format!(
                    "base object {id} needs a {format:?} texture at {texture}"
                )));
            }
            _ => {}
        }
    }
    if material.normal_texture.is_some()
        && let Some(mesh) = mesh
        && !mesh.tangents
    {
        return Err(invalid(format!(
            "normal-mapped mesh {} requires tangents",
            mesh.id
        )));
    }
    Ok(())
}

pub(crate) struct GeometryLookup {
    bases: HashMap<String, usize>,
    meshes: HashMap<String, usize>,
}

impl GeometryLookup {
    pub(crate) fn base<'a>(&self, index: &'a WorldIndex, id: &str) -> Option<&'a BaseObject> {
        self.bases.get(id).map(|&slot| &index.base_objects[slot])
    }

    pub(crate) fn mesh<'a>(&self, index: &'a WorldIndex, id: &str) -> Option<&'a MeshAsset> {
        self.meshes.get(id).map(|&slot| &index.meshes[slot])
    }
}

fn unknown_mesh(base: &BaseObject, mesh: &str) -> WorldError {
    invalid(format!(
        "base object {} references unknown mesh {mesh:?}",
        base.id
    ))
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

    /// Enclose both bounds by taking the minimum and maximum on each axis.
    #[inline]
    pub fn union(self, other: Self) -> Self {
        Self {
            min: std::array::from_fn(|axis| self.min[axis].min(other.min[axis])),
            max: std::array::from_fn(|axis| self.max[axis].max(other.max[axis])),
        }
    }
}

impl SpaceScene {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let scene: Self = decode(bytes)?;
        scene.validate()?;
        Ok(scene)
    }

    pub(crate) fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.space)?;
        let mut placement_ids = HashSet::new();
        for placement in &self.placements {
            validate_id(&placement.id)?;
            validate_id(&placement.base)?;
            if !placement_ids.insert(placement.id.as_str()) {
                return Err(invalid(format!(
                    "duplicate placement ID {}/{}",
                    self.space, placement.id
                )));
            }
            if !placement.pose.is_valid() {
                return Err(invalid(format!(
                    "invalid placement {}/{}",
                    self.space, placement.id
                )));
            }
        }
        if let Some(terrain) = &self.terrain {
            terrain.validate()?;
        }
        if let Some(layout) = &self.terrain_pages {
            layout.validate()?;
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

    /// Check a decoded scene against the requested space and lookups from its validated index.
    pub fn check_in_space<'a>(
        &self,
        space: &Space,
        representation: WorldRepresentation,
        find_base: impl Fn(&str) -> Option<&'a BaseObject>,
        find_mesh: impl Fn(&str) -> Option<&'a MeshAsset>,
    ) -> Result<(), WorldError> {
        if self.space != space.id {
            return Err(invalid(format!(
                "scene payload {} belongs to {}, expected {}",
                space.scene, self.space, space.id
            )));
        }
        let terrain_matches = match representation {
            WorldRepresentation::Authoring => self.terrain_pages.is_none(),
            WorldRepresentation::Cooked => self.terrain.is_none(),
        };
        if !terrain_matches {
            return Err(invalid(format!(
                "terrain representation for {} does not match its {:?} world index",
                self.space, representation
            )));
        }
        for placement in &self.placements {
            placement.check_pose(placement.pose, space, &find_base, &find_mesh)?;
        }
        if self.terrain.is_some() || self.terrain_pages.is_some() {
            let key = TerrainLayout::key(&space.id, [0, 0], TerrainLod::Coarse);
            validate_payload_key(&key, ".terrain")?;
        }
        if let Some(terrain) = &self.terrain {
            terrain.check_bounds(space)?;
        }
        if let Some(layout) = &self.terrain_pages {
            layout.check_bounds(space)?;
        }
        for water in &self.water_surfaces {
            water.check_bounds(space)?;
        }
        for patch in &self.grass_patches {
            patch.check_bounds(space)?;
        }
        Ok(())
    }
}

impl Placement {
    pub(crate) fn check_pose<'a>(
        &self,
        pose: Pose,
        space: &Space,
        find_base: impl Fn(&str) -> Option<&'a BaseObject>,
        find_mesh: impl Fn(&str) -> Option<&'a MeshAsset>,
    ) -> Result<(), WorldError> {
        let base = self.base_at(pose, space, find_base)?;
        let fits = match &base.geometry {
            BaseGeometry::Primitive { primitive } => {
                let bounds = primitive.bounds_at(pose);
                space.bounds.contains(bounds.min) && space.bounds.contains(bounds.max)
            }
            BaseGeometry::Mesh { mesh } => find_mesh(mesh)
                .ok_or_else(|| unknown_mesh(base, mesh))?
                .fits(space.bounds, pose)?,
        };
        if !fits {
            return Err(self.outside_space(space));
        }
        Ok(())
    }

    /// Conservative world-space bounds, checked against the containing space.
    pub fn bounds_in_space<'a>(
        &self,
        space: &Space,
        find_base: impl Fn(&str) -> Option<&'a BaseObject>,
        find_mesh: impl Fn(&str) -> Option<&'a MeshAsset>,
    ) -> Result<Bounds, WorldError> {
        let pose = self.pose;
        let base = self.base_at(pose, space, find_base)?;
        match &base.geometry {
            BaseGeometry::Primitive { primitive } => {
                let bounds = primitive.bounds_at(pose);
                if space.bounds.contains(bounds.min) && space.bounds.contains(bounds.max) {
                    Ok(bounds)
                } else {
                    Err(self.outside_space(space))
                }
            }
            BaseGeometry::Mesh { mesh } => {
                let mut min = Vec3::splat(f32::INFINITY);
                let mut max = Vec3::splat(f32::NEG_INFINITY);
                for corner in find_mesh(mesh)
                    .ok_or_else(|| unknown_mesh(base, mesh))?
                    .placement_corners(pose)?
                {
                    if !space.bounds.contains(corner.to_array()) {
                        return Err(self.outside_space(space));
                    }
                    min = min.min(corner);
                    max = max.max(corner);
                }
                Ok(Bounds {
                    min: min.to_array(),
                    max: max.to_array(),
                })
            }
        }
    }

    fn base_at<'a>(
        &self,
        pose: Pose,
        space: &Space,
        find_base: impl Fn(&str) -> Option<&'a BaseObject>,
    ) -> Result<&'a BaseObject, WorldError> {
        if !pose.is_valid() {
            return Err(invalid(format!(
                "invalid pose for {}/{}",
                space.id, self.id
            )));
        }
        find_base(&self.base).ok_or_else(|| {
            invalid(format!(
                "placement {}/{} references unknown base object {:?}",
                space.id, self.id, self.base
            ))
        })
    }

    fn outside_space(&self, space: &Space) -> WorldError {
        invalid(format!(
            "placement {}/{} extends outside its space",
            space.id, self.id
        ))
    }
}

impl Primitive {
    fn bounds_at(self, pose: Pose) -> Bounds {
        let position = pose.position();
        let half_extents = self.half_extents(pose.orientation());
        Bounds {
            min: (position - half_extents).to_array(),
            max: (position + half_extents).to_array(),
        }
    }

    pub(crate) fn is_valid(self) -> bool {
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
