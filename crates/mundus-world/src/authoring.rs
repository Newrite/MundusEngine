use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};

use crate::records::GeometryLookup;
use crate::terrain::SampleChange;
use crate::{
    BaseGeometry, Pose, Record, Space, SpaceScene, Terrain, TerrainBrush, TerrainLayout,
    TerrainLod, TerrainSample, TerrainSampleChange, TextureLayout, USER_LAYER_KEY,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldError, WorldIndex, WorldRepresentation, decode,
    encode, invalid, resource_io, resource_validation,
};

/// Emit checked scenes, terrain pages and overview tiles, stage declared payloads,
/// and emit the index last.
///
/// Stage writes and publish them after this function returns success. Source read
/// errors are fatal except for an absent optional user layer. The payload staging
/// callback must stream each complete resource and reject a mismatched length.
pub fn cook_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
) -> Result<(), WorldError> {
    cook(read, write, stage_payload, None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookProduct {
    Scene,
    TerrainPage { byte_len: u64 },
    TerrainTile { byte_len: u64 },
}

type ProductCache<'a> = dyn FnMut(
        CookProduct,
        [u8; 32],
        &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError>
    + 'a;

/// Cook with caller-managed reuse of previously checked products.
///
/// Return the verified product for a content key or invoke its compilation
/// callback on a miss. Continue to stage writes as in [`cook_to`].
pub fn cook_cached_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    mut cache: impl FnMut(
        CookProduct,
        [u8; 32],
        &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError>,
) -> Result<(), WorldError> {
    cook(read, write, stage_payload, Some(&mut cache))
}

fn cook(
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    mut write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    mut stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    mut cache: Option<&mut ProductCache<'_>>,
) -> Result<(), WorldError> {
    let (mut index, mut edits) = read_header(&mut read)?;
    let portal_changes = edits
        .take_portals(&index)
        .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
    for change in portal_changes {
        index.portals[change.index].half_size = change.after;
    }
    let geometry = index.geometry_lookup();
    let mut base_hashes = HashMap::new();
    for space in &index.spaces {
        let key = &space.scene;
        let source = read(key).map_err(|error| resource_io(key, error))?;
        let scene_edits = edits.take_scene(&space.id);
        let (mut scene, _) = decode_scene(&source, space, &scene_edits, &index, &geometry)?;
        drop(source);
        let terrain = scene.terrain.take();
        scene.terrain_pages = terrain.as_ref().map(TerrainLayout::from);

        let mut compile = || encode(&scene).map_err(|error| resource_validation(key, error));
        let product = if let Some(cache) = cache.as_deref_mut() {
            let hash = scene_product_key(&scene, space, &index, &geometry, &mut base_hashes)?;
            cache(CookProduct::Scene, hash, &mut compile)?
        } else {
            compile()?
        };
        write(key, &product).map_err(|error| resource_io(key, error))?;

        if let (Some(terrain), Some(layout)) = (&terrain, &scene.terrain_pages) {
            for coord in layout.pages() {
                for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
                    let key = TerrainLayout::key(&space.id, coord, lod);
                    let mut compile = || {
                        layout
                            .build_page(terrain, coord, lod)
                            .map(|page| page.encode())
                    };
                    let bytes = if let Some(cache) = cache.as_deref_mut() {
                        let byte_len = layout
                            .byte_len(coord, lod)
                            .expect("coordinate comes from layout");
                        let hash = layout
                            .source_hash(terrain, coord, lod)
                            .map_err(|error| resource_validation(&key, error))?;
                        cache(CookProduct::TerrainPage { byte_len }, hash, &mut compile)
                    } else {
                        compile()
                    }
                    .map_err(|error| resource_validation(&key, error))?;
                    write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
                }
            }
            for tile in layout.overview_tiles() {
                let key = TerrainLayout::tile_key(&space.id, tile);
                let mut compile = || {
                    layout
                        .build_tile(terrain, tile, 0)
                        .map(|tile| tile.encode())
                };
                let bytes = if let Some(cache) = cache.as_deref_mut() {
                    let hash = layout
                        .tile_source_hash(terrain, tile)
                        .map_err(|error| resource_validation(&key, error))?;
                    let byte_len = layout
                        .tile_byte_len(tile)
                        .expect("tile layout was checked by the source hash");
                    cache(CookProduct::TerrainTile { byte_len }, hash, &mut compile)
                } else {
                    compile()
                }
                .map_err(|error| resource_validation(&key, error))?;
                write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
            }
        }
    }
    for texture in &index.textures {
        let layout =
            TextureLayout::new(texture.width, texture.height).expect("validated texture layout");
        stage_payload(&texture.key, layout.byte_len())
            .map_err(|error| resource_io(&texture.key, error))?;
    }
    for mesh in &index.meshes {
        let len = mesh.byte_len().expect("validated mesh layout");
        stage_payload(&mesh.key, len).map_err(|error| resource_io(&mesh.key, error))?;
    }
    let key = WORLD_INDEX_KEY;
    index.representation = WorldRepresentation::Cooked;
    let bytes = encode(&index).map_err(|error| resource_validation(key, error))?;
    write(key, &bytes).map_err(|error| resource_io(key, error))
}

fn scene_product_key(
    scene: &SpaceScene,
    space: &Space,
    index: &WorldIndex,
    geometry: &GeometryLookup,
    base_hashes: &mut HashMap<String, blake3::Hash>,
) -> Result<[u8; 32], WorldError> {
    // Increment when scene validation or conversion changes independently of the record version.
    const SCENE_PRODUCT_REVISION: u32 = 1;
    let mut hash = blake3::Hasher::new();
    hash.update(b"mundus-world:scene-product\0");
    hash.update(&SCENE_PRODUCT_REVISION.to_le_bytes());
    hash.update(&WORLD_FORMAT_VERSION.to_le_bytes());
    serde_json::to_writer(&mut hash, &(space, scene)).map_err(|source| WorldError::Json {
        record: "scene product inputs",
        source,
    })?;

    let mut seen = HashSet::new();
    for placement in &scene.placements {
        let id = &placement.base;
        if !seen.insert(id) {
            continue;
        }
        let base = geometry.base(index, id).expect("checked scene base");
        let base_hash = if let Some(cached) = base_hashes.get(id) {
            *cached
        } else {
            let bounds = match &base.geometry {
                BaseGeometry::Primitive { .. } => None,
                BaseGeometry::Mesh { mesh } => geometry.mesh(index, mesh).map(|mesh| mesh.bounds),
            };
            let mut hasher = blake3::Hasher::new();
            serde_json::to_writer(&mut hasher, &(base, bounds)).map_err(|source| {
                WorldError::Json {
                    record: "scene base object inputs",
                    source,
                }
            })?;
            let base_hash = hasher.finalize();
            base_hashes.insert(id.clone(), base_hash);
            base_hash
        };
        hash.update(base_hash.as_bytes());
    }
    Ok(*hash.finalize().as_bytes())
}

/// World state affected by an editor command, including undo and redo.
#[derive(Debug, PartialEq)]
pub enum EditorChange {
    Portal,
    Placement {
        space: String,
    },
    Terrain {
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<TerrainSampleChange>,
    },
}

/// Editable world records with sparse overrides and in-session undo and redo.
pub struct WorldEditor {
    index: WorldIndex,
    geometry: GeometryLookup,
    scenes: BTreeMap<String, SpaceScene>,
    portal_originals: BTreeMap<usize, [f32; 2]>,
    scene_originals: BTreeMap<String, SceneOriginals>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    last_change: Option<EditorChange>,
}

impl WorldEditor {
    pub fn open(mut read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> Result<Self, WorldError> {
        let (index, mut edits) = read_header(&mut read)?;
        let portal_changes = edits
            .take_portals(&index)
            .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
        let mut editor = Self {
            geometry: index.geometry_lookup(),
            index,
            scenes: BTreeMap::new(),
            portal_originals: BTreeMap::new(),
            scene_originals: BTreeMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            last_change: None,
        };
        for change in portal_changes {
            editor.portal_originals.insert(change.index, change.before);
            editor.index.portals[change.index].half_size = change.after;
        }
        for space in &editor.index.spaces {
            let source = read(&space.scene).map_err(|error| resource_io(&space.scene, error))?;
            let scene_edits = edits.take_scene(&space.id);
            let (scene, changes) = decode_scene(
                &source,
                space,
                &scene_edits,
                &editor.index,
                &editor.geometry,
            )?;
            if !changes.is_empty() {
                editor
                    .scene_originals
                    .entry(space.id.clone())
                    .or_default()
                    .remember(&changes);
            }
            editor.scenes.insert(space.id.clone(), scene);
        }
        Ok(editor)
    }

    pub fn index(&self) -> &WorldIndex {
        &self.index
    }

    pub fn scene(&self, space: &str) -> Option<&SpaceScene> {
        self.scenes.get(space)
    }

    /// Consume the latest successful edit, undo, or redo.
    pub fn take_last_change(&mut self) -> Option<EditorChange> {
        self.last_change.take()
    }

    /// Return whether an edit changed the world and created an undo entry.
    pub fn set_portal_half_size(
        &mut self,
        id: &str,
        half_size: [f32; 2],
    ) -> Result<bool, WorldError> {
        let (index, portal) = self
            .index
            .portals
            .iter()
            .enumerate()
            .find(|(_, portal)| portal.id == id)
            .ok_or_else(|| invalid(format!("unknown portal {id:?}")))?;
        WorldIndex::check_portal(portal, half_size, |id| self.index.space(id))?;
        if portal.half_size == half_size {
            return Ok(false);
        }
        self.record(Edit::Portal(ValueChange {
            index,
            before: portal.half_size,
            after: half_size,
        }));
        Ok(true)
    }

    pub fn set_placement_pose(
        &mut self,
        space: &str,
        id: &str,
        pose: Pose,
    ) -> Result<bool, WorldError> {
        let bounds = self.index.require_space(space)?;
        let (index, placement) = self.scenes[space]
            .placements
            .iter()
            .enumerate()
            .find(|(_, placement)| placement.id == id)
            .ok_or_else(|| invalid(format!("unknown placement {space}/{id}")))?;
        placement.check_pose(
            pose,
            bounds,
            |id| self.geometry.base(&self.index, id),
            |id| self.geometry.mesh(&self.index, id),
        )?;
        if placement.pose == pose {
            return Ok(false);
        }
        self.record(Edit::Scene {
            space: space.to_owned(),
            changes: SceneChanges {
                placements: vec![ValueChange {
                    index,
                    before: placement.pose,
                    after: pose,
                }],
                samples: Vec::new(),
            },
        });
        Ok(true)
    }

    pub fn apply_terrain_brush(
        &mut self,
        space: &str,
        brush: TerrainBrush,
    ) -> Result<bool, WorldError> {
        let bounds = self.index.require_space(space)?;
        let terrain = self.scenes[space]
            .terrain
            .as_ref()
            .ok_or_else(|| invalid(format!("space {space} has no terrain")))?;
        let samples = terrain.brush_changes(bounds, brush)?;
        if samples.is_empty() {
            return Ok(false);
        }
        self.record(Edit::Scene {
            space: space.to_owned(),
            changes: SceneChanges {
                placements: Vec::new(),
                samples,
            },
        });
        Ok(true)
    }

    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        self.apply(&edit, false);
        self.redo.push(edit);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        self.apply(&edit, true);
        self.undo.push(edit);
        true
    }

    /// Write current overrides relative to the original authoring records.
    pub fn write_user_layer(&self, writer: impl io::Write) -> Result<(), WorldError> {
        let mut layer = UserLayer {
            version: WORLD_FORMAT_VERSION,
            world: self.index.id.clone(),
            portals: Vec::new(),
            placements: Vec::new(),
            terrain_samples: Vec::new(),
        };
        for (&index, &original) in &self.portal_originals {
            let portal = &self.index.portals[index];
            if portal.half_size != original {
                layer.portals.push(PortalOverride {
                    id: portal.id.clone(),
                    half_size: portal.half_size,
                });
            }
        }
        for (space, originals) in &self.scene_originals {
            let scene = &self.scenes[space];
            for (&index, &original) in &originals.placements {
                let placement = &scene.placements[index];
                if placement.pose != original {
                    layer.placements.push(PlacementOverride {
                        space: space.clone(),
                        id: placement.id.clone(),
                        pose: placement.pose,
                    });
                }
            }
            if let Some(terrain) = &scene.terrain {
                for (&index, &original) in &originals.samples {
                    let sample = terrain.samples[index];
                    if !sample.same_source(original) {
                        layer.terrain_samples.push(TerrainOverride {
                            space: space.clone(),
                            coordinate: terrain.coordinate(index),
                            sample,
                        });
                    }
                }
            }
        }
        serde_json::to_writer_pretty(writer, &layer).map_err(|source| WorldError::Json {
            record: UserLayer::NAME,
            source,
        })
    }

    fn record(&mut self, edit: Edit) {
        match &edit {
            Edit::Portal(change) => {
                self.portal_originals
                    .entry(change.index)
                    .or_insert(change.before);
            }
            Edit::Scene { space, changes } => {
                self.scene_originals
                    .entry(space.clone())
                    .or_default()
                    .remember(changes);
            }
        }
        self.apply(&edit, true);
        self.undo.push(edit);
        self.redo.clear();
    }

    fn apply(&mut self, edit: &Edit, forward: bool) {
        self.last_change = Some(match edit {
            Edit::Portal(change) => {
                self.index.portals[change.index].half_size = change.value(forward);
                EditorChange::Portal
            }
            Edit::Scene { space, changes } => {
                let scene = self
                    .scenes
                    .get_mut(space)
                    .expect("edit references loaded scene");
                changes.apply(scene, forward);
                if changes.samples.is_empty() {
                    EditorChange::Placement {
                        space: space.clone(),
                    }
                } else {
                    let terrain = scene.terrain.as_ref().expect("edit references terrain");
                    let samples: Vec<_> = changes
                        .samples
                        .iter()
                        .map(|change| {
                            let (before, after) = if forward {
                                (change.before, change.after)
                            } else {
                                (change.after, change.before)
                            };
                            TerrainSampleChange {
                                coordinate: terrain.coordinate(change.index),
                                before,
                                after,
                            }
                        })
                        .collect();
                    EditorChange::Terrain {
                        space: space.clone(),
                        pages: TerrainLayout::affected_pages(terrain, &samples),
                        samples,
                    }
                }
            }
        });
    }
}

enum Edit {
    Portal(ValueChange<[f32; 2]>),
    Scene {
        space: String,
        changes: SceneChanges,
    },
}

struct ValueChange<T> {
    index: usize,
    before: T,
    after: T,
}

impl<T: Copy> ValueChange<T> {
    fn value(&self, forward: bool) -> T {
        if forward { self.after } else { self.before }
    }
}

#[derive(Default)]
struct SceneChanges {
    placements: Vec<ValueChange<Pose>>,
    samples: Vec<SampleChange>,
}

impl SceneChanges {
    fn is_empty(&self) -> bool {
        self.placements.is_empty() && self.samples.is_empty()
    }

    fn apply(&self, scene: &mut SpaceScene, forward: bool) {
        for change in &self.placements {
            scene.placements[change.index].pose = change.value(forward);
        }
        if let Some(terrain) = &mut scene.terrain {
            for change in &self.samples {
                terrain.samples[change.index] = if forward { change.after } else { change.before };
            }
        }
    }
}

#[derive(Default)]
struct SceneOriginals {
    placements: BTreeMap<usize, Pose>,
    samples: BTreeMap<usize, TerrainSample>,
}

impl SceneOriginals {
    fn remember(&mut self, changes: &SceneChanges) {
        for change in &changes.placements {
            self.placements.entry(change.index).or_insert(change.before);
        }
        for change in &changes.samples {
            self.samples.entry(change.index).or_insert(change.before);
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UserLayer {
    version: u32,
    world: String,
    portals: Vec<PortalOverride>,
    placements: Vec<PlacementOverride>,
    terrain_samples: Vec<TerrainOverride>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PortalOverride {
    id: String,
    half_size: [f32; 2],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlacementOverride {
    space: String,
    id: String,
    pose: Pose,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerrainOverride {
    space: String,
    coordinate: [u32; 2],
    sample: TerrainSample,
}

impl Record for UserLayer {
    const NAME: &'static str = "user layer";

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Default)]
struct LayerEdits {
    portals: BTreeMap<String, [f32; 2]>,
    scenes: BTreeMap<String, SceneEdits>,
}

impl LayerEdits {
    fn from_record(layer: UserLayer, index: &WorldIndex) -> Result<Self, WorldError> {
        if layer.world != index.id {
            return Err(invalid(format!(
                "user layer belongs to {}, expected {}",
                layer.world, index.id
            )));
        }
        let mut edits = Self::default();
        for PortalOverride { id, half_size } in layer.portals {
            if edits.portals.insert(id.clone(), half_size).is_some() {
                return Err(invalid(format!("duplicate portal override {id}")));
            }
        }
        for PlacementOverride { space, id, pose } in layer.placements {
            let scene = edits.scenes.entry(space.clone()).or_default();
            if scene.placements.insert(id.clone(), pose).is_some() {
                return Err(invalid(format!(
                    "duplicate placement override {space}/{id}"
                )));
            }
        }
        for TerrainOverride {
            space,
            coordinate,
            sample,
        } in layer.terrain_samples
        {
            let scene = edits.scenes.entry(space.clone()).or_default();
            if scene.samples.insert(coordinate, sample).is_some() {
                return Err(invalid(format!(
                    "duplicate terrain override {space}/{coordinate:?}"
                )));
            }
        }
        let spaces: BTreeSet<_> = index.spaces.iter().map(|space| &space.id).collect();
        for space in edits.scenes.keys() {
            if !spaces.contains(space) {
                return Err(invalid(format!("override for unknown space {space}")));
            }
        }
        Ok(edits)
    }

    fn take_portals(
        &mut self,
        world: &WorldIndex,
    ) -> Result<Vec<ValueChange<[f32; 2]>>, WorldError> {
        let mut changes = Vec::new();
        if self.portals.is_empty() {
            return Ok(changes);
        }
        let spaces: BTreeMap<_, _> = world
            .spaces
            .iter()
            .map(|space| (space.id.as_str(), space))
            .collect();
        for (index, portal) in world.portals.iter().enumerate() {
            if let Some(after) = self.portals.remove(&portal.id) {
                WorldIndex::check_portal(portal, after, |id| spaces.get(id).copied())?;
                changes.push(ValueChange {
                    index,
                    before: portal.half_size,
                    after,
                });
            }
        }
        if let Some(id) = self.portals.keys().next() {
            return Err(invalid(format!("override for unknown portal {id}")));
        }
        Ok(changes)
    }

    fn take_scene(&mut self, space: &str) -> SceneEdits {
        self.scenes.remove(space).unwrap_or_default()
    }
}

#[derive(Default)]
struct SceneEdits {
    placements: BTreeMap<String, Pose>,
    samples: BTreeMap<[u32; 2], TerrainSample>,
}

impl SceneEdits {
    fn changes(
        &self,
        scene: &SpaceScene,
        space: &Space,
        index: &WorldIndex,
        geometry: &GeometryLookup,
    ) -> Result<SceneChanges, WorldError> {
        let mut changes = SceneChanges::default();
        if !self.placements.is_empty() {
            for (slot, placement) in scene.placements.iter().enumerate() {
                if let Some(&after) = self.placements.get(&placement.id) {
                    placement.check_pose(
                        after,
                        space,
                        |id| geometry.base(index, id),
                        |id| geometry.mesh(index, id),
                    )?;
                    changes.placements.push(ValueChange {
                        index: slot,
                        before: placement.pose,
                        after,
                    });
                }
            }
        }
        if changes.placements.len() != self.placements.len() {
            let known: BTreeSet<_> = scene
                .placements
                .iter()
                .map(|placement| placement.id.as_str())
                .collect();
            let id = self
                .placements
                .keys()
                .find(|id| !known.contains(id.as_str()))
                .expect("scene placement IDs are unique");
            return Err(invalid(format!(
                "override for unknown placement {}/{id}",
                space.id
            )));
        }
        for (&coordinate, &after) in &self.samples {
            let terrain = scene
                .terrain
                .as_ref()
                .ok_or_else(|| invalid(format!("space {} has no terrain", space.id)))?;
            let index = terrain.sample_index(coordinate).ok_or_else(|| {
                invalid(format!(
                    "unknown terrain sample {}/{coordinate:?}",
                    space.id
                ))
            })?;
            Terrain::check_height(after.height, space)?;
            changes.samples.push(SampleChange {
                index,
                before: terrain.samples[index],
                after,
            });
        }
        Ok(changes)
    }
}

fn read_header(
    read: &mut impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<(WorldIndex, LayerEdits), WorldError> {
    let key = WORLD_INDEX_KEY;
    let bytes = read(key).map_err(|error| resource_io(key, error))?;
    let index = WorldIndex::from_bytes(&bytes).map_err(|error| resource_validation(key, error))?;
    if index.representation == WorldRepresentation::Cooked {
        return Err(resource_validation(
            key,
            invalid("the authoring source has a cooked world index"),
        ));
    }
    drop(bytes);
    let key = USER_LAYER_KEY;
    let edits = match read(key) {
        Ok(bytes) => decode(&bytes)
            .and_then(|layer| LayerEdits::from_record(layer, &index))
            .map_err(|error| resource_validation(key, error))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => LayerEdits::default(),
        Err(error) => return Err(resource_io(key, error)),
    };
    Ok((index, edits))
}

fn decode_scene(
    bytes: &[u8],
    space: &Space,
    edits: &SceneEdits,
    index: &WorldIndex,
    geometry: &GeometryLookup,
) -> Result<(SpaceScene, SceneChanges), WorldError> {
    let key = &space.scene;
    let mut scene =
        SpaceScene::from_bytes(bytes).map_err(|error| resource_validation(key, error))?;
    scene
        .check_in_space(
            space,
            index.representation,
            |id| geometry.base(index, id),
            |id| geometry.mesh(index, id),
        )
        .map_err(|error| resource_validation(key, error))?;
    let changes = edits
        .changes(&scene, space, index, geometry)
        .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
    changes.apply(&mut scene, true);
    Ok((scene, changes))
}
