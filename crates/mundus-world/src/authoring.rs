use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};

use crate::placement_pages;
use crate::records::{GeometryLookup, present};
use crate::{
    BaseGeometry, PackedPlacementStartup, Placement, Portal, PortalEndpoint, Pose, Record, Space,
    SpaceScene, Sun, Terrain, TerrainBrush, TerrainLayout, TerrainLod, TerrainSample,
    TerrainSampleChange, TextureLayout, USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldError, WorldIndex, WorldRepresentation, decode,
    encode, invalid, resource_io, resource_validation,
};
use mundus_vfs::ResourceFingerprint;
use std::sync::Arc;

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
    CookOptions::default().cook_to(read, write, stage_payload)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CookOptions {
    /// Emit an independently readable placement page index and pages for each space.
    pub placement_pages: bool,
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
    cache: impl FnMut(
        CookProduct,
        [u8; 32],
        &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError>,
) -> Result<(), WorldError> {
    CookOptions::default().cook_cached_to(read, write, stage_payload, cache)
}

impl CookOptions {
    /// Stage world products as described in [`cook_to`].
    pub fn cook_to(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    ) -> Result<(), WorldError> {
        cook(read, write, stage_payload, None, self)
    }

    /// Stage world products while reusing verified cache entries as in [`cook_cached_to`].
    pub fn cook_cached_to(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        mut cache: impl FnMut(
            CookProduct,
            [u8; 32],
            &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
        ) -> Result<Vec<u8>, WorldError>,
    ) -> Result<(), WorldError> {
        cook(read, write, stage_payload, Some(&mut cache), self)
    }
}

fn cook(
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    mut write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    mut stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    mut cache: Option<&mut ProductCache<'_>>,
    options: CookOptions,
) -> Result<(), WorldError> {
    let (mut index, mut edits) = read_header(&mut read)?;
    if let Some((_, categories)) = crate::LodCategories::read_record(&index, &mut read)? {
        let key = crate::LodCategories::key(&index.id);
        write(&key, &categories).map_err(|error| resource_io(&key, error))?;
    }
    if options.placement_pages {
        placement_pages::check_namespace(&index)
            .map_err(|error| resource_validation(WORLD_INDEX_KEY, error))?;
        let key = PackedPlacementStartup::KEY;
        match read(key) {
            Ok(bytes) => {
                PackedPlacementStartup::from_bytes(&bytes)?;
                write(key, &bytes).map_err(|error| resource_io(key, error))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(resource_io(key, error)),
        }
    }
    edits
        .apply_portals(&mut index)
        .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
    let geometry = index.geometry_lookup();
    let mut base_hashes = HashMap::new();
    for space in &index.spaces {
        if let Some(lights) = crate::LocalLights::read(space, &mut read)? {
            let key = crate::LocalLights::key(&space.id);
            let bytes = encode(&lights).map_err(|error| resource_validation(&key, error))?;
            write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
        }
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
        drop(product);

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
        if options.placement_pages {
            placement_pages::write_pages(scene, &index, space, &geometry, &mut write)?;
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
    const SCENE_PRODUCT_REVISION: u32 = 2;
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
                BaseGeometry::Mesh { mesh } => geometry.mesh(index, mesh).map(|mesh| {
                    (
                        mesh.bounds,
                        mesh.skin
                            .map(|skin| (skin.joint_count, skin.palette_translation_bound)),
                    )
                }),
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
    Sun {
        space: String,
        sun: Sun,
    },
    Terrain {
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<TerrainSampleChange>,
    },
}

/// A checked index and sparse command journal. Only admitted scenes own full authoring arrays.
pub struct WorldEditor {
    index: Arc<WorldIndex>,
    world_source: ResourceFingerprint,
    geometry: Arc<GeometryLookup>,
    space_slots: HashMap<String, usize>,
    scenes: BTreeMap<String, ResidentScene>,
    portal_originals: BTreeMap<usize, Portal>,
    pending: BTreeMap<String, Arc<SceneEdits>>,
    journals: BTreeMap<String, SceneJournal>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    last_change: Option<EditorChange>,
}

struct ResidentScene {
    scene: SpaceScene,
    digest: blake3::Hash,
    raw_bytes: usize,
}

/// A snapshot of one room's overrides and the shared validation dependencies.
pub struct AuthoringSceneRequest {
    index: Arc<WorldIndex>,
    geometry: Arc<GeometryLookup>,
    space: usize,
    edits: Arc<SceneEdits>,
    revision: u64,
    baseline: Option<blake3::Hash>,
}

pub struct LoadedAuthoringScene {
    geometry: Arc<GeometryLookup>,
    revision: u64,
    resident: ResidentScene,
    changes: SceneChanges,
}

/// Current authored placement inputs for the editor's derived page owner.
pub struct EditorPlacementSource {
    pub world: ResourceFingerprint,
    pub scene: ResourceFingerprint,
    pub revision: u64,
    pub moves: Vec<Placement>,
    move_origins: BTreeMap<String, [i128; 2]>,
}

impl EditorPlacementSource {
    /// Include both sides of each net pose override in the canonical page grid.
    pub fn move_cells<'a>(
        &'a self,
        includes_base: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = [i128; 2]> + 'a {
        self.moves
            .iter()
            .filter(move |row| includes_base(&row.base))
            .filter_map(|row| {
                Some([
                    *self.move_origins.get(&row.id)?,
                    crate::placement_pages::placement_cell(row),
                ])
            })
            .flatten()
    }
}

impl LoadedAuthoringScene {
    pub fn scene(&self) -> &SpaceScene {
        &self.resident.scene
    }

    pub fn raw_bytes(&self) -> usize {
        self.resident.raw_bytes
    }

    fn inherited_journal(&self) -> SceneJournal {
        let mut journal = SceneJournal {
            revision: self.revision,
            ..SceneJournal::default()
        };
        for change in &self.changes.placements {
            if !same_pose(change.before, change.after) {
                let id = &self.scene().placements[change.index].id;
                journal.placements.insert(
                    id.clone(),
                    (change.index, SparseValue::new(change.before, change.after)),
                );
            }
        }
        for change in &self.changes.samples {
            if !change.before.same_source(change.after) {
                journal.samples.insert(
                    change.coordinate,
                    SparseValue::new(change.before, change.after),
                );
            }
        }
        if let Some(change) = self.changes.sun
            && change.before != change.after
        {
            journal.sun = Some(SparseValue::new(change.before, change.after));
        }
        journal.update_baseline(self.resident.digest);
        journal
    }
}

impl AuthoringSceneRequest {
    pub fn load(
        self,
        read: impl FnOnce(&str) -> io::Result<Vec<u8>>,
    ) -> Result<LoadedAuthoringScene, WorldError> {
        let space = &self.index.spaces[self.space];
        let key = &space.scene;
        let bytes = read(key).map_err(|error| resource_io(key, error))?;
        let digest = blake3::hash(&bytes);
        if self.baseline.is_some_and(|base| base != digest) {
            return Err(resource_validation(
                key,
                invalid(format!(
                    "authoring baseline changed for edited space {}",
                    space.id
                )),
            ));
        }
        let (scene, changes) =
            decode_scene(&bytes, space, &self.edits, &self.index, &self.geometry)?;
        Ok(LoadedAuthoringScene {
            geometry: self.geometry,
            revision: self.revision,
            resident: ResidentScene {
                scene,
                digest,
                raw_bytes: bytes.len(),
            },
            changes,
        })
    }
}

impl WorldEditor {
    /// Offline convenience that validates and retains every scene.
    pub fn open(mut read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> Result<Self, WorldError> {
        let mut editor = Self::open_index(&mut read)?;
        for space in &Arc::clone(&editor.index).spaces {
            let loaded = editor.begin_scene_load(&space.id)?.load(&mut read)?;
            editor.install_scene(loaded);
        }
        Ok(editor)
    }

    /// Read just the two header resources. Scene-local override validation is deferred.
    pub fn open_index(
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> Result<Self, WorldError> {
        let mut world_source = None;
        let (mut index, mut edits) = read_header(&mut |key| {
            let bytes = read(key)?;
            if key == WORLD_INDEX_KEY {
                world_source = Some(ResourceFingerprint {
                    len: bytes.len() as u64,
                    digest: *blake3::hash(&bytes).as_bytes(),
                });
            }
            Ok(bytes)
        })?;
        let portal_originals = edits
            .apply_portals(&mut index)
            .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
        Ok(Self {
            space_slots: index
                .spaces
                .iter()
                .enumerate()
                .map(|(slot, space)| (space.id.clone(), slot))
                .collect(),
            geometry: Arc::new(index.geometry_lookup()),
            index: Arc::new(index),
            world_source: world_source.ok_or_else(|| invalid("editor world source is missing"))?,
            scenes: BTreeMap::new(),
            portal_originals,
            pending: edits
                .scenes
                .into_iter()
                .map(|(space, edits)| (space, Arc::new(edits)))
                .collect(),
            journals: BTreeMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            last_change: None,
        })
    }

    pub fn begin_scene_load(&self, space: &str) -> Result<AuthoringSceneRequest, WorldError> {
        let &slot = self
            .space_slots
            .get(space)
            .ok_or_else(|| invalid(format!("unknown space {space:?}")))?;
        let journal = self.journals.get(space);
        let edits = self
            .pending
            .get(space)
            .cloned()
            .unwrap_or_else(|| Arc::new(journal.map(|j| j.edits(space)).unwrap_or_default()));
        Ok(AuthoringSceneRequest {
            index: Arc::clone(&self.index),
            geometry: Arc::clone(&self.geometry),
            space: slot,
            edits,
            revision: self.scene_revision(space),
            baseline: journal.and_then(|j| j.baseline),
        })
    }

    pub fn scene_revision(&self, space: &str) -> u64 {
        self.journals.get(space).map_or(0, |j| j.revision)
    }

    /// The caller additionally checks whether its streaming demand is still current.
    pub fn install_scene(&mut self, loaded: LoadedAuthoringScene) -> bool {
        let space = &loaded.scene().space;
        if !Arc::ptr_eq(&loaded.geometry, &self.geometry)
            || loaded.revision != self.scene_revision(space)
        {
            return false;
        }
        if let Some(digest) = self.journals.get(space).and_then(|j| j.baseline) {
            if loaded.resident.digest != digest {
                return false;
            }
        } else if !self.pending.contains_key(space) && loaded.changes.changes_source() {
            // A concurrent load installed another base and canonicalized all inherited
            // entries as redundant. The superseded overlay cannot win.
            return false;
        }
        if self.pending.remove(space).is_some() {
            self.journals
                .insert(space.clone(), loaded.inherited_journal());
        }
        self.scenes
            .insert(loaded.scene().space.clone(), loaded.resident);
        true
    }

    pub fn evict_scene(&mut self, space: &str) {
        self.scenes.remove(space);
    }

    pub fn resident_scene_count(&self) -> usize {
        self.scenes.len()
    }

    /// Heap capacity of the retained authoring terrain sample vectors.
    pub fn resident_terrain_sample_bytes(&self) -> usize {
        self.scenes
            .values()
            .filter_map(|entry| entry.scene.terrain.as_ref())
            .map(|terrain| terrain.samples.capacity() * size_of::<TerrainSample>())
            .sum()
    }

    pub fn index(&self) -> &WorldIndex {
        &self.index
    }

    pub fn scene(&self, space: &str) -> Option<&SpaceScene> {
        self.scenes.get(space).map(|r| &r.scene)
    }

    /// Read the already accepted resident baseline and exact sparse current
    /// pose edits. Terrain edits require their own current cooked product.
    pub fn placement_source(
        &self,
        space: &str,
        max_moves: usize,
    ) -> Result<Option<EditorPlacementSource>, WorldError> {
        let Some(resident) = self.scenes.get(space) else {
            return Ok(None);
        };
        let mut moves = Vec::new();
        let mut move_origins = BTreeMap::new();
        if let Some(journal) = self.journals.get(space) {
            if journal
                .samples
                .values()
                .any(|sample| !sample.current.same_source(sample.original))
            {
                return Err(invalid(
                    "editor HLOD needs current cooked terrain after a terrain edit",
                ));
            }
            for (id, (slot, pose)) in &journal.placements {
                if same_pose(pose.original, pose.current) {
                    continue;
                }
                if moves.len() == max_moves {
                    return Err(invalid("editor HLOD pose edits exceed their source grant"));
                }
                let row = resident
                    .scene
                    .placements
                    .get(*slot)
                    .filter(|row| &row.id == id && same_pose(row.pose, pose.current))
                    .ok_or_else(|| {
                        invalid("editor HLOD pose journal differs from the resident scene")
                    })?;
                moves.push(row.clone());
                move_origins.insert(id.clone(), crate::placement_pages::pose_cell(pose.original));
            }
        }
        Ok(Some(EditorPlacementSource {
            world: self.world_source,
            scene: ResourceFingerprint {
                len: resident.raw_bytes as u64,
                digest: *resident.digest.as_bytes(),
            },
            revision: self.scene_revision(space),
            moves,
            move_origins,
        }))
    }

    fn require_resident(&self, space: &str) -> Result<&SpaceScene, WorldError> {
        self.scene(space).ok_or_else(|| {
            invalid(format!(
                "authoring scene for space {space:?} is not resident"
            ))
        })
    }

    pub fn take_last_change(&mut self) -> Option<EditorChange> {
        self.last_change.take()
    }

    pub fn set_portal_half_size(
        &mut self,
        id: &str,
        half_size: [f32; 2],
    ) -> Result<bool, WorldError> {
        self.update_portal(id, |portal| portal.half_size = half_size)
    }

    /// Apply both sides and the aperture as one validated undoable change.
    pub fn set_portal(
        &mut self,
        id: &str,
        a: PortalEndpoint,
        b: PortalEndpoint,
        half_size: [f32; 2],
    ) -> Result<bool, WorldError> {
        self.update_portal(id, |portal| {
            portal.a = a;
            portal.b = b;
            portal.half_size = half_size;
        })
    }

    fn update_portal(
        &mut self,
        id: &str,
        update: impl FnOnce(&mut Portal),
    ) -> Result<bool, WorldError> {
        let (index, portal) = self
            .index
            .portals
            .iter()
            .enumerate()
            .find(|(_, p)| p.id == id)
            .ok_or_else(|| invalid(format!("unknown portal {id:?}")))?;
        let mut after = portal.clone();
        update(&mut after);
        WorldIndex::check_portal(&after, |id| self.index.space(id))?;
        if same_endpoint(&portal.a, &after.a)
            && same_endpoint(&portal.b, &after.b)
            && portal.half_size == after.half_size
        {
            return Ok(false);
        }
        self.portal_originals
            .entry(index)
            .or_insert_with(|| portal.clone());
        self.record(Edit::Portal(Box::new(ValueChange {
            index,
            before: portal.clone(),
            after,
        })));
        Ok(true)
    }

    pub fn set_placement_pose(
        &mut self,
        space: &str,
        id: &str,
        pose: Pose,
    ) -> Result<bool, WorldError> {
        let bounds = self.index.require_space(space)?;
        let (slot, placement) = self
            .require_resident(space)?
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
        let before = placement.pose;
        if same_pose(before, pose) {
            return Ok(false);
        }
        let journal = self.journals.entry(space.to_owned()).or_default();
        let (_, value) = journal
            .placements
            .entry(id.to_owned())
            .or_insert_with(|| (slot, SparseValue::new(before, before)));
        value.history += 1;
        journal.baseline = Some(self.scenes[space].digest);
        self.record(Edit::Placement {
            space: space.to_owned(),
            id: id.to_owned(),
            before,
            after: pose,
        });
        Ok(true)
    }

    /// Change the existing authored sun as one undoable operation.
    pub fn set_sun(
        &mut self,
        space: &str,
        direction: [f32; 3],
        illuminance: f32,
    ) -> Result<bool, WorldError> {
        let before = self
            .require_resident(space)?
            .sun
            .ok_or_else(|| invalid(format!("space {space} has no authored sun")))?;
        let after = Sun {
            direction,
            illuminance,
            ..before
        };
        after.validate(space)?;
        if before == after {
            return Ok(false);
        }
        let journal = self.journals.entry(space.to_owned()).or_default();
        journal
            .sun
            .get_or_insert_with(|| SparseValue::new(before, before))
            .history += 1;
        journal.baseline = Some(self.scenes[space].digest);
        self.record(Edit::Sun {
            space: space.to_owned(),
            change: SunChange { before, after },
        });
        Ok(true)
    }

    pub fn apply_terrain_brush(
        &mut self,
        space: &str,
        brush: TerrainBrush,
    ) -> Result<bool, WorldError> {
        let bounds = self.index.require_space(space)?;
        let terrain = self
            .require_resident(space)?
            .terrain
            .as_ref()
            .ok_or_else(|| invalid(format!("space {space} has no terrain")))?;
        let samples = terrain.brush_changes(bounds, brush)?;
        if samples.is_empty() {
            return Ok(false);
        }
        let pages = TerrainLayout::affected_pages(terrain, &samples);
        let journal = self.journals.entry(space.to_owned()).or_default();
        for change in &samples {
            journal
                .samples
                .entry(change.coordinate)
                .or_insert_with(|| SparseValue::new(change.before, change.before))
                .history += 1;
        }
        journal.baseline = Some(self.scenes[space].digest);
        self.record(Edit::Terrain {
            space: space.to_owned(),
            pages,
            samples,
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

    /// Check inherited entries in unopened rooms, releasing each temporary scene before the next.
    /// Cache sparse validation results after the caller successfully publishes the canonical layer.
    /// Validation errors skip publication. A publication error leaves all pending rooms unchecked.
    pub fn publish_validated_user_layer<E: From<WorldError>>(
        &mut self,
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        publish: impl FnOnce(&UserLayer) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.pending.is_empty() {
            return publish(&self.user_layer(&self.journals));
        }

        let mut staged = BTreeMap::new();
        for space in self.pending.keys() {
            let loaded = self.begin_scene_load(space)?.load(&mut read)?;
            let mut journal = loaded.inherited_journal();
            // An in-flight scene request still holds the pre-validation override set.
            journal.revision += 1;
            staged.insert(space.clone(), journal);
        }
        // Previously checked and pending rooms are disjoint. Merge references for canonical space order.
        let ordered: BTreeMap<_, _> = self.journals.iter().chain(&staged).collect();
        publish(&self.user_layer(ordered))?;
        self.journals.append(&mut staged);
        self.pending.clear();
        Ok(())
    }

    /// Write an already validated journal, preserving canonical source ordering.
    pub fn write_user_layer(&self, writer: impl io::Write) -> Result<(), WorldError> {
        if let Some((space, _)) = self.pending.first_key_value() {
            return Err(resource_validation(
                USER_LAYER_KEY,
                invalid(format!(
                    "unchecked overrides for {space}; use publish_validated_user_layer"
                )),
            ));
        }
        self.user_layer(&self.journals).write(writer)
    }

    fn user_layer<'a>(
        &self,
        journals: impl IntoIterator<Item = (&'a String, &'a SceneJournal)>,
    ) -> UserLayer {
        let mut layer = UserLayer {
            version: USER_LAYER_FORMAT_VERSION,
            world: self.index.id.clone(),
            portals: Vec::new(),
            placements: Vec::new(),
            terrain_samples: Vec::new(),
            suns: Vec::new(),
        };
        layer.portals.extend(
            self.portal_originals
                .iter()
                .filter_map(|(&index, original)| {
                    PortalOverride::between(original, &self.index.portals[index])
                }),
        );
        for (space, journal) in journals {
            layer.suns.extend(journal.sun_override(space));
            let mut placements: Vec<_> = journal
                .placements
                .iter()
                .filter(|(_, (_, v))| !same_pose(v.current, v.original))
                .collect();
            placements.sort_unstable_by_key(|(_, (slot, _))| *slot);
            layer.placements.extend(
                placements
                    .into_iter()
                    .map(|(id, (_, v))| PlacementOverride {
                        space: space.clone(),
                        id: id.clone(),
                        pose: v.current,
                    }),
            );
            let mut samples: Vec<_> = journal
                .samples
                .iter()
                .filter(|(_, v)| !v.current.same_source(v.original))
                .collect();
            samples.sort_unstable_by_key(|&(&[x, z], _)| [z, x]);
            layer
                .terrain_samples
                .extend(samples.into_iter().map(|(&coordinate, v)| TerrainOverride {
                    space: space.clone(),
                    coordinate,
                    sample: v.current,
                }));
        }
        layer
    }

    fn record(&mut self, edit: Edit) {
        self.apply(&edit, true);
        self.undo.push(edit);
        for dropped in self.redo.drain(..) {
            match dropped {
                Edit::Portal(_) => {}
                Edit::Sun { space, .. } => {
                    let journal = self
                        .journals
                        .get_mut(&space)
                        .expect("journal for discarded sun command");
                    let value = journal.sun.as_mut().expect("sun history");
                    value.history -= 1;
                    if value.history == 0 && value.original == value.current {
                        journal.sun = None;
                    }
                    journal.release_unused_baseline();
                }
                Edit::Placement { space, id, .. } => {
                    let journal = self
                        .journals
                        .get_mut(&space)
                        .expect("journal for discarded command");
                    let (_, value) = journal.placements.get_mut(&id).expect("placement history");
                    value.history -= 1;
                    if value.history == 0 && same_pose(value.original, value.current) {
                        journal.placements.remove(&id);
                    }
                    journal.release_unused_baseline();
                }
                Edit::Terrain { space, samples, .. } => {
                    let journal = self
                        .journals
                        .get_mut(&space)
                        .expect("journal for discarded command");
                    for change in samples {
                        let value = journal
                            .samples
                            .get_mut(&change.coordinate)
                            .expect("terrain history");
                        value.history -= 1;
                        if value.history == 0 && value.original.same_source(value.current) {
                            journal.samples.remove(&change.coordinate);
                        }
                    }
                    journal.release_unused_baseline();
                }
            }
        }
    }

    fn apply(&mut self, edit: &Edit, forward: bool) {
        self.last_change = Some(match edit {
            Edit::Portal(change) => {
                Arc::make_mut(&mut self.index).portals[change.index].clone_from(if forward {
                    &change.after
                } else {
                    &change.before
                });
                EditorChange::Portal
            }
            Edit::Sun { space, change } => {
                let sun = if forward { change.after } else { change.before };
                let journal = self.journals.get_mut(space).expect("sun journal");
                journal.sun.as_mut().expect("sun history").current = sun;
                if let Some(resident) = self.scenes.get_mut(space) {
                    resident.scene.sun = Some(sun);
                }
                journal.revision += 1;
                EditorChange::Sun {
                    space: space.clone(),
                    sun,
                }
            }
            Edit::Placement {
                space,
                id,
                before,
                after,
            } => {
                let journal = self.journals.get_mut(space).expect("placement history");
                let (slot, value) = journal.placements.get_mut(id).expect("placement history");
                value.current = if forward { *after } else { *before };
                if let Some(resident) = self.scenes.get_mut(space) {
                    resident.scene.placements[*slot].pose = value.current;
                }
                journal.revision += 1;
                EditorChange::Placement {
                    space: space.clone(),
                }
            }
            Edit::Terrain {
                space,
                pages,
                samples,
            } => {
                let journal = self.journals.get_mut(space).expect("terrain history");
                let mut terrain = self
                    .scenes
                    .get_mut(space)
                    .and_then(|r| r.scene.terrain.as_mut());
                let samples = samples
                    .iter()
                    .copied()
                    .map(|mut change| {
                        if !forward {
                            std::mem::swap(&mut change.before, &mut change.after);
                        }
                        journal
                            .samples
                            .get_mut(&change.coordinate)
                            .expect("terrain history")
                            .current = change.after;
                        if let Some(terrain) = terrain.as_deref_mut() {
                            let slot = terrain
                                .sample_index(change.coordinate)
                                .expect("checked sample");
                            terrain.samples[slot] = change.after;
                        }
                        change
                    })
                    .collect();
                journal.revision += 1;
                EditorChange::Terrain {
                    space: space.clone(),
                    pages: pages.clone(),
                    samples,
                }
            }
        });
    }
}

enum Edit {
    Portal(Box<ValueChange<Portal>>),
    Sun {
        space: String,
        change: SunChange,
    },
    Placement {
        space: String,
        id: String,
        before: Pose,
        after: Pose,
    },
    Terrain {
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<TerrainSampleChange>,
    },
}

fn same_endpoint(a: &PortalEndpoint, b: &PortalEndpoint) -> bool {
    a.space == b.space && same_pose(a.pose, b.pose)
}

fn same_pose(a: Pose, b: Pose) -> bool {
    a.translation.map(f32::to_bits) == b.translation.map(f32::to_bits)
        && a.rotation.map(f32::to_bits) == b.rotation.map(f32::to_bits)
}

struct SparseValue<T> {
    original: T,
    current: T,
    // A reverted key still binds its source while undo or redo can reference it.
    history: usize,
}

impl<T> SparseValue<T> {
    fn new(original: T, current: T) -> Self {
        Self {
            original,
            current,
            history: 0,
        }
    }
}

#[derive(Default)]
struct SceneJournal {
    revision: u64,
    baseline: Option<blake3::Hash>,
    sun: Option<SparseValue<Sun>>,
    placements: BTreeMap<String, (usize, SparseValue<Pose>)>,
    samples: BTreeMap<[u32; 2], SparseValue<TerrainSample>>,
}

impl SceneJournal {
    fn update_baseline(&mut self, digest: blake3::Hash) {
        self.baseline = Some(digest);
        self.release_unused_baseline();
    }

    fn release_unused_baseline(&mut self) {
        if self.sun.is_none() && self.placements.is_empty() && self.samples.is_empty() {
            self.baseline = None;
        }
    }

    fn sun_override(&self, space: &str) -> Option<SunOverride> {
        let sun = self.sun.as_ref()?;
        SunOverride::between(space, sun.original, sun.current)
    }

    fn edits(&self, space: &str) -> SceneEdits {
        SceneEdits {
            sun: self.sun_override(space),
            placements: self
                .placements
                .iter()
                .filter(|(_, (_, v))| !same_pose(v.current, v.original))
                .map(|(id, (_, v))| (id.clone(), v.current))
                .collect(),
            samples: self
                .samples
                .iter()
                .filter(|(_, v)| !v.current.same_source(v.original))
                .map(|(&coord, v)| (coord, v.current))
                .collect(),
        }
    }
}

struct ValueChange<T> {
    index: usize,
    before: T,
    after: T,
}

#[derive(Clone, Copy)]
struct SunChange {
    before: Sun,
    after: Sun,
}

#[derive(Default)]
struct SceneChanges {
    sun: Option<SunChange>,
    placements: Vec<ValueChange<Pose>>,
    samples: Vec<TerrainSampleChange>,
}

impl SceneChanges {
    fn changes_source(&self) -> bool {
        self.sun.is_some_and(|change| change.before != change.after)
            || self
                .placements
                .iter()
                .any(|change| !same_pose(change.before, change.after))
            || self
                .samples
                .iter()
                .any(|change| !change.before.same_source(change.after))
    }

    fn apply(&self, scene: &mut SpaceScene) {
        if let Some(change) = self.sun {
            scene.sun = Some(change.after);
        }
        for change in &self.placements {
            scene.placements[change.index].pose = change.after;
        }
        if let Some(terrain) = &mut scene.terrain {
            for change in &self.samples {
                let index = terrain
                    .sample_index(change.coordinate)
                    .expect("checked sample");
                terrain.samples[index] = change.after;
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserLayer {
    version: u32,
    world: String,
    portals: Vec<PortalOverride>,
    placements: Vec<PlacementOverride>,
    terrain_samples: Vec<TerrainOverride>,
    suns: Vec<SunOverride>,
}

impl UserLayer {
    /// Serialize the current sparse layer in canonical authoring order.
    pub fn write(&self, writer: impl io::Write) -> Result<(), WorldError> {
        serde_json::to_writer_pretty(writer, self).map_err(|source| WorldError::Json {
            record: Self::NAME,
            source,
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PortalOverride {
    id: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    a: Option<PortalEndpoint>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    b: Option<PortalEndpoint>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    half_size: Option<[f32; 2]>,
}

impl PortalOverride {
    fn between(original: &Portal, current: &Portal) -> Option<Self> {
        let a = (!same_endpoint(&original.a, &current.a)).then(|| current.a.clone());
        let b = (!same_endpoint(&original.b, &current.b)).then(|| current.b.clone());
        let half_size = (original.half_size != current.half_size).then_some(current.half_size);
        (a.is_some() || b.is_some() || half_size.is_some()).then(|| Self {
            id: current.id.clone(),
            a,
            b,
            half_size,
        })
    }

    fn merged(self, base: &Portal) -> Result<Portal, WorldError> {
        if self.a.is_none() && self.b.is_none() && self.half_size.is_none() {
            return Err(invalid(format!("empty portal override {}", self.id)));
        }
        Ok(Portal {
            id: self.id,
            a: self.a.unwrap_or_else(|| base.a.clone()),
            b: self.b.unwrap_or_else(|| base.b.clone()),
            frame_half_size: base.frame_half_size,
            half_size: self.half_size.unwrap_or(base.half_size),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SunOverride {
    space: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    direction: Option<[f32; 3]>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    illuminance: Option<f32>,
}

impl SunOverride {
    fn between(space: &str, before: Sun, after: Sun) -> Option<Self> {
        let direction = (before.direction != after.direction).then_some(after.direction);
        let illuminance = (before.illuminance != after.illuminance).then_some(after.illuminance);
        (direction.is_some() || illuminance.is_some()).then(|| Self {
            space: space.to_owned(),
            direction,
            illuminance,
        })
    }

    fn validated_change(&self, scene: &SpaceScene) -> Result<SunChange, WorldError> {
        let space = &self.space;
        if self.direction.is_none() && self.illuminance.is_none() {
            return Err(invalid(format!("empty sun override for space {space}")));
        }
        let before = scene
            .sun
            .ok_or_else(|| invalid(format!("space {space} has no authored sun")))?;
        let after = Sun {
            direction: self.direction.unwrap_or(before.direction),
            illuminance: self.illuminance.unwrap_or(before.illuminance),
            ..before
        };
        after.validate(space)?;
        Ok(SunChange { before, after })
    }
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
    const CURRENT_VERSION: u32 = USER_LAYER_FORMAT_VERSION;
    const NAME: &'static str = "user layer";

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Default)]
struct LayerEdits {
    portals: BTreeMap<String, PortalOverride>,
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
        for change in layer.portals {
            if let Some(duplicate) = edits.portals.insert(change.id.clone(), change) {
                let id = duplicate.id;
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
        for change in layer.suns {
            let scene = edits.scenes.entry(change.space.clone()).or_default();
            if let Some(duplicate) = scene.sun.replace(change) {
                return Err(invalid(format!(
                    "duplicate sun override for space {}",
                    duplicate.space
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

    fn apply_portals(
        &mut self,
        world: &mut WorldIndex,
    ) -> Result<BTreeMap<usize, Portal>, WorldError> {
        let mut originals = BTreeMap::new();
        if self.portals.is_empty() {
            return Ok(originals);
        }
        let spaces: BTreeMap<_, _> = world
            .spaces
            .iter()
            .map(|space| (space.id.as_str(), space))
            .collect();
        for (index, portal) in world.portals.iter_mut().enumerate() {
            if let Some(change) = self.portals.remove(&portal.id) {
                let after = change.merged(portal)?;
                WorldIndex::check_portal(&after, |id| spaces.get(id).copied())?;
                originals.insert(index, std::mem::replace(portal, after));
            }
        }
        if let Some(id) = self.portals.keys().next() {
            return Err(invalid(format!("override for unknown portal {id}")));
        }
        Ok(originals)
    }

    fn take_scene(&mut self, space: &str) -> SceneEdits {
        self.scenes.remove(space).unwrap_or_default()
    }
}

#[derive(Default)]
struct SceneEdits {
    sun: Option<SunOverride>,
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
        let mut changes = SceneChanges {
            sun: self
                .sun
                .as_ref()
                .map(|sun| sun.validated_change(scene))
                .transpose()?,
            ..SceneChanges::default()
        };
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
            changes.samples.push(TerrainSampleChange {
                coordinate,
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
    changes.apply(&mut scene);
    Ok((scene, changes))
}
