use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use mundus_records::TerrainKey;
use mundus_vfs::ResourceFingerprint;
use serde::{Deserialize, Serialize};

use crate::{
    NativeWorld, Placement, Portal, PortalEndpoint, Pose, Record, Space, SpaceScene, Sun, Terrain,
    TerrainBrush, TerrainEdit, TerrainLayout, TerrainSample, TerrainSampleChange,
    USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldError, WorldIndex,
    WorldRepresentation, decode, invalid, resource_io, resource_validation,
};
use crate::{native_world::GeometryLookup, records::present, records_native::NativeCatalog};

mod cook;
mod terrain;

pub use cook::{
    CookOptions, CookProduct, WorldProductBuild, WorldProductCache, cook_cached_to, cook_to,
};
pub use terrain::TerrainOverrides;
use terrain::{Channels, Journal as TerrainJournal, Stroke as TerrainStroke};

/// World state affected by an editor command, including undo and redo.
#[derive(Debug, PartialEq)]
pub enum EditorChange {
    Portal,
    Placement {
        space: String,
        ordinal: usize,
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
    index: Arc<NativeWorld>,
    source: Source,
    geometry: Arc<GeometryLookup>,
    space_slots: HashMap<String, usize>,
    scenes: BTreeMap<String, ResidentScene>,
    portal_originals: BTreeMap<usize, Portal>,
    pending: BTreeMap<String, Arc<SceneEdits>>,
    journals: BTreeMap<String, SceneJournal>,
    undo: Vec<RecordedEdit>,
    redo: Vec<RecordedEdit>,
    next_revision: u64,
    last_change: Option<EditorChange>,
}

struct RecordedEdit {
    revision: u64,
    edit: Edit,
}

enum Source {
    Authoring(ResourceFingerprint),
    Installed(BTreeMap<String, InstalledField>),
}

struct InstalledField {
    key: TerrainKey,
    terrain: Terrain,
    palette: BTreeSet<u16>,
    blocked: TerrainEditBlockers,
}

/// One accepted terrain field and the explicit values owned by the writable
/// package. The effective grid already includes those values.
pub struct InstalledTerrain {
    pub space: String,
    pub key: TerrainKey,
    pub terrain: Terrain,
    pub palette: BTreeSet<u16>,
    pub local: TerrainOverrides,
    pub blocked: TerrainEditBlockers,
}

/// Grid-local addresses owned by later packages in the accepted profile.
#[derive(Default)]
pub struct TerrainEditBlockers {
    pub heights: BTreeSet<[u32; 2]>,
    pub paint: BTreeSet<[u32; 2]>,
}

impl TerrainEditBlockers {
    fn for_brush(&self, edit: TerrainEdit) -> &BTreeSet<[u32; 2]> {
        match edit {
            TerrainEdit::Height { .. } | TerrainEdit::Smooth { .. } => &self.heights,
            TerrainEdit::Paint { .. } => &self.paint,
        }
    }
}

struct ResidentScene {
    scene: SpaceScene,
    digest: blake3::Hash,
    raw_bytes: usize,
}

/// A snapshot of one room's overrides and the shared validation dependencies.
pub struct AuthoringSceneRequest {
    index: Arc<NativeWorld>,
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
        for &(change, local) in &self.changes.samples {
            journal
                .terrain
                .inherited(change.coordinate, change.before, local);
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
    pub fn open(read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> Result<Self, WorldError> {
        Self::open_with_catalog(read, empty_catalog)
    }

    /// Validate and retain every scene using the caller's checked native projection.
    pub fn open_with_catalog(
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        catalog: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError>,
    ) -> Result<Self, WorldError> {
        let mut editor = Self::open_index_with_catalog(&mut read, catalog)?;
        for space in &Arc::clone(&editor.index).spaces {
            let loaded = editor.begin_scene_load(&space.id)?.load(&mut read)?;
            editor.install_scene(loaded);
        }
        Ok(editor)
    }

    /// Read just the two header resources. Scene-local override validation is deferred.
    pub fn open_index(read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> Result<Self, WorldError> {
        Self::open_index_with_catalog(read, empty_catalog)
    }

    /// Open an authoring header and resolve its native bases before loading scenes.
    pub fn open_index_with_catalog(
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        catalog: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError>,
    ) -> Result<Self, WorldError> {
        Self::open_index_with_world(read, |index| {
            Ok(Arc::new(NativeWorld::new(index.clone(), catalog(index)?)?))
        })
    }

    /// Resolve file-backed definitions from the effective resource generation.
    pub fn open_index_with_world(
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        project: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, WorldError>,
    ) -> Result<Self, WorldError> {
        let mut world_source = None;
        let (mut index, mut edits) = read_header(&mut |key| {
            let bytes = read(key)?;
            if key == WORLD_INDEX_KEY {
                world_source = Some(ResourceFingerprint::from_bytes(&bytes));
            }
            Ok(bytes)
        })?;
        let portal_originals = edits
            .apply_portals(&mut index)
            .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
        let index = Arc::new(index);
        let index = project(&index)?;
        Ok(Self {
            space_slots: index
                .spaces
                .iter()
                .enumerate()
                .map(|(slot, space)| (space.id.clone(), slot))
                .collect(),
            geometry: index.geometry_lookup(),
            index,
            source: Source::Authoring(
                world_source.ok_or_else(|| invalid("editor world source is missing"))?,
            ),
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
            next_revision: 1,
            last_change: None,
        })
    }

    /// Open the accepted installed terrain cut for editing. A saved local
    /// value must agree with the effective snapshot unless a later package
    /// masks that channel at that address.
    pub fn open_installed_terrain(
        index: Arc<NativeWorld>,
        fields: impl IntoIterator<Item = InstalledTerrain>,
    ) -> Result<Self, WorldError> {
        let mut installed = BTreeMap::new();
        let mut journals = BTreeMap::new();
        let mut keys = BTreeSet::new();
        for InstalledTerrain {
            space,
            key,
            terrain,
            palette,
            local,
            blocked,
        } in fields
        {
            let bounds = index.require_space(&space)?;
            terrain.validate()?;
            terrain.check_bounds(bounds)?;
            let mut journal = SceneJournal::default();
            for coordinate in local.coordinates() {
                let expected = terrain.sample(coordinate).ok_or_else(|| {
                    invalid(format!(
                        "writable terrain coordinate {space}/{coordinate:?} is outside the grid"
                    ))
                })?;
                let owned = local.at(coordinate);
                let height_mismatch = owned.height.is_some_and(|height| {
                    !height.is_finite()
                        || (height.to_bits() != expected.height.to_bits()
                            && !blocked.heights.contains(&coordinate))
                });
                let paint_mismatch = owned.paint.is_some_and(|material| {
                    !palette.contains(&material)
                        || (material != expected.material && !blocked.paint.contains(&coordinate))
                });
                if height_mismatch || paint_mismatch {
                    return Err(invalid(format!(
                        "writable terrain value does not match the accepted sample {space}/{coordinate:?}"
                    )));
                }
                journal.terrain.inherited(coordinate, expected, owned);
            }
            if !keys.insert(key.clone())
                || installed
                    .insert(
                        space.clone(),
                        InstalledField {
                            key,
                            terrain,
                            palette,
                            blocked,
                        },
                    )
                    .is_some()
            {
                return Err(invalid(format!("duplicate installed terrain in {space}")));
            }
            journals.insert(space, journal);
        }
        Ok(Self {
            geometry: index.geometry_lookup(),
            index,
            source: Source::Installed(installed),
            space_slots: HashMap::new(),
            scenes: BTreeMap::new(),
            portal_originals: BTreeMap::new(),
            pending: BTreeMap::new(),
            journals,
            undo: Vec::new(),
            redo: Vec::new(),
            next_revision: 1,
            last_change: None,
        })
    }

    /// Complete locally authored H/P values. Coordinates are relative to the
    /// accepted field and paint uses its admitted one-hot palette.
    pub fn terrain_override(&self, space: &str) -> Option<(&TerrainKey, TerrainOverrides)> {
        let Source::Installed(fields) = &self.source else {
            return None;
        };
        let field = fields.get(space)?;
        Some((&field.key, self.journals[space].terrain.local_values()))
    }

    pub fn begin_scene_load(&self, space: &str) -> Result<AuthoringSceneRequest, WorldError> {
        self.require_authoring()?;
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
        let samples: usize = match &self.source {
            Source::Authoring(_) => self
                .scenes
                .values()
                .filter_map(|entry| entry.scene.terrain.as_ref())
                .map(|terrain| terrain.samples.capacity())
                .sum(),
            Source::Installed(fields) => fields
                .values()
                .map(|field| field.terrain.samples.capacity())
                .sum(),
        };
        samples * size_of::<TerrainSample>()
    }

    pub fn index(&self) -> &Arc<NativeWorld> {
        &self.index
    }

    pub fn scene(&self, space: &str) -> Option<&SpaceScene> {
        self.scenes.get(space).map(|r| &r.scene)
    }

    pub fn terrain(&self, space: &str) -> Option<&Terrain> {
        match &self.source {
            Source::Authoring(_) => self.scene(space)?.terrain.as_ref(),
            Source::Installed(fields) => Some(&fields.get(space)?.terrain),
        }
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
            if journal.terrain.has_effective_changes() {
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
            world: self.require_authoring()?,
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

    fn require_authoring(&self) -> Result<ResourceFingerprint, WorldError> {
        match self.source {
            Source::Authoring(fingerprint) => Ok(fingerprint),
            Source::Installed(_) => Err(invalid(
                "installed terrain editing uses its writable package section",
            )),
        }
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
        self.require_authoring()?;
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
        self.apply_terrain_stroke(space, &[brush.center], brush.radius, brush.edit)
    }

    /// Apply a continuous brush path against one terrain state and record one undo step.
    pub fn apply_terrain_stroke(
        &mut self,
        space: &str,
        centers: &[[f32; 2]],
        radius: f32,
        edit: TerrainEdit,
    ) -> Result<bool, WorldError> {
        let bounds = self.index.require_space(space)?;
        let installed = match &self.source {
            Source::Authoring(_) => None,
            Source::Installed(fields) => fields.get(space),
        };
        if let Some(field) = installed
            && let TerrainEdit::Paint { material } = edit
            && !field.palette.contains(&material)
        {
            return Err(invalid(format!(
                "terrain palette in {space} has no material slot {material}"
            )));
        }
        let terrain = self
            .terrain(space)
            .ok_or_else(|| invalid(format!("space {space} has no terrain")))?;
        let samples = terrain.brush_stroke_changes(bounds, centers, radius, edit)?;
        if samples.is_empty() {
            return Ok(false);
        }
        if let Some(field) = installed {
            let blocked = field.blocked.for_brush(edit);
            if let Some(change) = samples
                .iter()
                .find(|change| blocked.contains(&change.coordinate))
            {
                return Err(invalid(format!(
                    "a later package overrides the edited terrain channel at {space}/{:?}",
                    change.coordinate
                )));
            }
        }
        let pages = TerrainLayout::affected_pages(terrain, &samples);
        let journal = self.journals.entry(space.to_owned()).or_default();
        let stroke = journal.terrain.stroke(edit, samples);
        journal.baseline = self.scenes.get(space).map(|scene| scene.digest);
        self.record(Edit::Terrain {
            space: space.to_owned(),
            pages,
            stroke,
        });
        Ok(true)
    }

    /// Identify the current undo position across undo, redo, and new branches.
    pub fn history_revision(&self) -> u64 {
        self.undo.last().map_or(0, |edit| edit.revision)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        self.apply(&edit.edit, false);
        self.redo.push(edit);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        self.apply(&edit.edit, true);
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
        self.require_authoring()?;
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
        self.require_authoring()?;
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
            terrain_heights: Vec::new(),
            terrain_paint: Vec::new(),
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
            let terrain = journal.terrain.local_values();
            let mut heights: Vec<_> = terrain.heights.into_iter().collect();
            heights.sort_unstable_by_key(|&([x, z], _)| [z, x]);
            layer
                .terrain_heights
                .extend(
                    heights
                        .into_iter()
                        .map(|(coordinate, height)| HeightOverride {
                            space: space.clone(),
                            coordinate,
                            height,
                        }),
                );
            let mut paint: Vec<_> = terrain.paint.into_iter().collect();
            paint.sort_unstable_by_key(|&([x, z], _)| [z, x]);
            layer
                .terrain_paint
                .extend(
                    paint
                        .into_iter()
                        .map(|(coordinate, material)| PaintOverride {
                            space: space.clone(),
                            coordinate,
                            material,
                        }),
                );
        }
        layer
    }

    fn record(&mut self, edit: Edit) {
        self.apply(&edit, true);
        let revision = self.next_revision;
        self.next_revision += 1;
        self.undo.push(RecordedEdit { revision, edit });
        for dropped in self.redo.drain(..) {
            match dropped.edit {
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
                Edit::Terrain { space, stroke, .. } => {
                    let journal = self
                        .journals
                        .get_mut(&space)
                        .expect("journal for discarded command");
                    journal.terrain.discard(stroke);
                    journal.release_unused_baseline();
                }
            }
        }
    }

    fn apply(&mut self, edit: &Edit, forward: bool) {
        self.last_change = Some(match edit {
            Edit::Portal(change) => {
                Arc::make_mut(&mut self.index).replace_portal(
                    change.index,
                    if forward {
                        &change.after
                    } else {
                        &change.before
                    },
                );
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
                    ordinal: *slot,
                }
            }
            Edit::Terrain {
                space,
                pages,
                stroke,
            } => {
                let journal = self.journals.get_mut(space).expect("terrain history");
                let mut terrain = match &mut self.source {
                    Source::Authoring(_) => self
                        .scenes
                        .get_mut(space)
                        .and_then(|r| r.scene.terrain.as_mut()),
                    Source::Installed(fields) => {
                        fields.get_mut(space).map(|field| &mut field.terrain)
                    }
                };
                let samples = journal
                    .terrain
                    .apply(stroke, forward)
                    .inspect(|change| {
                        if let Some(terrain) = terrain.as_deref_mut() {
                            let slot = terrain
                                .sample_index(change.coordinate)
                                .expect("checked sample");
                            terrain.samples[slot] = change.after;
                        }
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
        stroke: TerrainStroke,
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
    terrain: TerrainJournal,
}

impl SceneJournal {
    fn update_baseline(&mut self, digest: blake3::Hash) {
        self.baseline = Some(digest);
        self.release_unused_baseline();
    }

    fn release_unused_baseline(&mut self) {
        if self.sun.is_none() && self.placements.is_empty() && self.terrain.is_empty() {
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
            terrain: self.terrain.local_values(),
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
    samples: Vec<(TerrainSampleChange, Channels)>,
}

impl SceneChanges {
    fn changes_source(&self) -> bool {
        self.sun.is_some_and(|change| change.before != change.after)
            || self
                .placements
                .iter()
                .any(|change| !same_pose(change.before, change.after))
            || !self.samples.is_empty()
    }

    fn apply(&self, scene: &mut SpaceScene) {
        if let Some(change) = self.sun {
            scene.sun = Some(change.after);
        }
        for change in &self.placements {
            scene.placements[change.index].pose = change.after;
        }
        if let Some(terrain) = &mut scene.terrain {
            for (change, _) in &self.samples {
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
    terrain_heights: Vec<HeightOverride>,
    terrain_paint: Vec<PaintOverride>,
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
struct HeightOverride {
    space: String,
    coordinate: [u32; 2],
    height: f32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PaintOverride {
    space: String,
    coordinate: [u32; 2],
    material: u16,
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
        for HeightOverride {
            space,
            coordinate,
            height,
        } in layer.terrain_heights
        {
            let scene = edits.scenes.entry(space.clone()).or_default();
            if scene.terrain.heights.insert(coordinate, height).is_some() {
                return Err(invalid(format!(
                    "duplicate terrain height override {space}/{coordinate:?}"
                )));
            }
        }
        for PaintOverride {
            space,
            coordinate,
            material,
        } in layer.terrain_paint
        {
            let scene = edits.scenes.entry(space.clone()).or_default();
            if scene.terrain.paint.insert(coordinate, material).is_some() {
                return Err(invalid(format!(
                    "duplicate terrain paint override {space}/{coordinate:?}"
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
    terrain: TerrainOverrides,
}

impl SceneEdits {
    fn changes(
        &self,
        scene: &SpaceScene,
        space: &Space,
        index: &NativeWorld,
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
        for coordinate in self.terrain.coordinates() {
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
            let before = terrain.samples[index];
            let channels = self.terrain.at(coordinate);
            let after = channels.apply(before);
            Terrain::check_height(after.height, space)?;
            changes.samples.push((
                TerrainSampleChange {
                    coordinate,
                    before,
                    after,
                },
                channels,
            ));
        }
        Ok(changes)
    }
}

fn empty_catalog(index: &Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError> {
    if !index.record_bases.is_empty() {
        return Err(invalid(format!(
            "world {} requires an accepted Records profile for record_bases",
            index.id
        )));
    }
    Ok(Arc::default())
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
    index: &NativeWorld,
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
