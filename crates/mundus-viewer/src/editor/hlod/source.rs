//! Verified cooked baseline and the editor's current net pose overrides.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bevy::log::info;
use mundus_cook::hlod::forest_tiers::ForestTierPolicy;
use mundus_cook::hlod::{self, EditorSourceGrant};
use mundus_cook::source_provenance::AuthoringProvenance;
use mundus_vfs::{Mount, PublicationGuard, ResourceFingerprint, Vfs};
use mundus_world::hlod::service::HlodProductTarget;
use mundus_world::placement_overrides::{self, PlacementOverride};
use mundus_world::records_native::{mesh_version, texture_version};
use mundus_world::{
    EditorPlacementSource, NativeWorld, PackedPlacementSource, ResolvedPlacements, WORLD_INDEX_KEY,
    WorldError,
};

use super::RebuildError;

fn verify_managed_backing(pack: &Vfs, world: &NativeWorld) -> Result<(), WorldError> {
    let source = world.source_header();
    let header = world.header();
    let catalog = world.catalog();
    for (slot, expected) in catalog.mesh_versions() {
        if slot >= source.meshes.len()
            && mesh_version(header, pack, slot).map_err(WorldError::Invalid)? != expected
        {
            return Err(WorldError::Invalid(format!(
                "managed mesh differs from the packed HLOD baseline: {}",
                header.meshes[slot].key
            )));
        }
    }
    for (slot, expected) in catalog.texture_versions() {
        if slot >= source.textures.len()
            && texture_version(header, pack, slot).map_err(WorldError::Invalid)? != expected
        {
            return Err(WorldError::Invalid(format!(
                "managed texture differs from the packed HLOD baseline: {}",
                header.textures[slot].key
            )));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Source {
    pack: PathBuf,
    root: PathBuf,
    loose: Arc<Vfs>,
    scene_key: String,
    scene_file: (PathBuf, FileStamp),
    grant: EditorSourceGrant,
    forest: bool,
}

pub(super) struct Verified {
    baseline: PackedPlacementSource,
    unmodified: Vfs,
    world: ResourceFingerprint,
    scene: ResourceFingerprint,
    files: Vec<(PathBuf, FileStamp)>,
    pub(super) forest_tiers: Option<Arc<ForestTierPolicy>>,
}

#[derive(Clone, Eq, PartialEq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        let canonical = path.canonicalize()?;
        let metadata = fs::symlink_metadata(&canonical)?;
        if canonical != path || !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "editor source is no longer a regular canonical resource",
            ));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
        })
    }
}

impl Source {
    pub(super) fn new(
        pack: &Path,
        root: &Path,
        loose: Arc<Vfs>,
        scene_key: &str,
        output: &Path,
        grant: EditorSourceGrant,
        forest: bool,
    ) -> Result<Self, String> {
        hlod::dedicated_output(output, [pack]).map_err(|error| error.to_string())?;
        let root = root.canonicalize().map_err(|error| error.to_string())?;
        mundus_vfs::validate_key(scene_key).map_err(|error| error.to_string())?;
        let scene_path = root.join(scene_key);
        // This precedes loading the resident scene. Its existing loader hashes
        // the exact bytes it consumed. The witness covers replacement across
        // that read without opening the potentially large raw scene again.
        let scene_file =
            FileStamp::read(&scene_path).map_err(|error| format!("{scene_key}: {error}"))?;
        Ok(Self {
            pack: pack.canonicalize().map_err(|error| error.to_string())?,
            root,
            loose,
            scene_key: scene_key.into(),
            scene_file: (scene_path, scene_file),
            grant,
            forest,
        })
    }

    pub(super) fn max_moves(&self) -> usize {
        self.grant.move_records.get()
    }

    fn verify(
        &self,
        target: &HlodProductTarget,
        snapshot: &EditorPlacementSource,
        native: &Arc<NativeWorld>,
        current: impl Fn() -> bool,
    ) -> Result<Verified, String> {
        let pack =
            Mount::packed_if_current(&self.pack, &current).map_err(|error| error.to_string())?;
        let pack = Vfs::new(vec![pack]);
        let provenance = AuthoringProvenance::read(&pack, self.grant.provenance_bytes.get())
            .map_err(|error| error.to_string())?;
        let world_grant = self.grant.world_bytes.get();
        if snapshot.world.len > world_grant {
            return Err("editor header exceeds its source grant".into());
        }
        let baseline = PackedPlacementSource::load_with_native(&pack, world_grant, |packed| {
            let source = native.source_header();
            if packed.record_bases != source.record_bases
                || packed.meshes != source.meshes
                || packed.textures != source.textures
            {
                return Err(WorldError::Invalid(
                    "editor bindings or resources differ from the packed HLOD baseline".into(),
                ));
            }
            let mut projected = packed.as_ref().clone();
            projected
                .meshes
                .extend_from_slice(&native.header().meshes[source.meshes.len()..]);
            projected
                .textures
                .extend_from_slice(&native.header().textures[source.textures.len()..]);
            let stock = Arc::new(NativeWorld::new_with_source(
                Arc::new(projected),
                packed.clone(),
                native.catalog().clone(),
            )?);
            verify_managed_backing(&pack, &stock)?;
            let cooked = mundus_cook::mesh::vegetation::open(&pack, &stock)
                .map_err(|error| WorldError::Invalid(error.to_string()))?
                .ok_or_else(|| WorldError::Invalid("packed vegetation needs preparation".into()))?;
            if cooked.meshes() != native.meshes()
                || cooked.textures() != native.textures()
                || cooked.render_bases() != native.render_bases()
            {
                return Err(WorldError::Invalid(
                    "effective editor render bindings differ from the packed HLOD baseline".into(),
                ));
            }
            Ok(cooked)
        })
        .map_err(|error| error.to_string())?;
        let world = baseline.world();
        let scene = &world
            .space(&target.space)
            .ok_or("ordinary cooked baseline does not contain the editor space")?
            .scene;
        if world.id != target.world
            || scene != &self.scene_key
            || provenance.record(WORLD_INDEX_KEY) != Some(snapshot.world)
            || provenance.record(scene) != Some(snapshot.scene)
            || self.scene_file.1.len != snapshot.scene.len
            || !file_current(&self.scene_file)
        {
            return Err("editor world or scene differs from the ordinary cooked baseline".into());
        }
        let override_directory = format!("placement-overrides/{}/{}", target.world, target.space);
        pack.packed_directory_keys(&override_directory, 0)
            .map_err(|error| {
                format!("ordinary cooked baseline contains placement overrides: {error}")
            })?;
        let assets: BTreeSet<_> = world
            .source_header()
            .meshes
            .iter()
            .map(|mesh| mesh.key.as_str())
            .chain(
                world
                    .source_header()
                    .textures
                    .iter()
                    .map(|texture| texture.key.as_str()),
            )
            .collect();
        let declared: BTreeSet<_> = provenance.assets().map(|(key, _)| key).collect();
        if assets.len() > self.grant.asset_resources.get() || assets != declared {
            return Err("editor baseline asset coverage differs or exceeds its grant".into());
        }
        let derived: BTreeSet<_> = provenance.derived_assets().map(|(key, _)| key).collect();
        for key in world.meshes()[world.header().meshes.len()..]
            .iter()
            .map(|mesh| mesh.key.as_str())
            .chain(
                world.textures()[world.header().textures.len()..]
                    .iter()
                    .map(|texture| texture.key.as_str()),
            )
        {
            if !derived.contains(key)
                || !derived.contains(mundus_cook::mesh::vegetation::CATALOG_KEY)
            {
                return Err(format!(
                    "editor HLOD render asset lacks cooker provenance: {key}"
                ));
            }
        }
        for (key, expected) in provenance.derived_assets() {
            if !current()
                || pack
                    .resource_fingerprint(key, 0)
                    .map_err(|error| error.to_string())?
                    .fingerprint
                    != expected
            {
                return Err(format!(
                    "cooked editor derived asset differs from its provenance: {key}"
                ));
            }
        }

        let mut remaining = self.grant.raw_input_bytes.get();
        let mut files = Vec::with_capacity(assets.len() + 2);
        files.push(self.scene_file.clone());
        let inputs = std::iter::once((WORLD_INDEX_KEY, snapshot.world)).chain(provenance.assets());
        for (key, expected) in inputs {
            if !current() {
                return Err(
                    "editor placement request changed while verifying cooked inputs".into(),
                );
            }
            if key != WORLD_INDEX_KEY
                && pack
                    .resource_fingerprint(key, 0)
                    .map_err(|error| format!("{key}: {error}"))?
                    .fingerprint
                    != expected
            {
                return Err(format!(
                    "cooked editor asset differs from its provenance: {key}"
                ));
            }
            let path = self.root.join(key);
            let before = FileStamp::read(&path).map_err(|error| format!("{key}: {error}"))?;
            let read = self
                .loose
                .resource_fingerprint(key, remaining)
                .map_err(|error| format!("{key}: {error}"))?;
            let after = FileStamp::read(&path).map_err(|error| format!("{key}: {error}"))?;
            if read.fingerprint != expected || before != after {
                return Err(format!(
                    "editor input {key} differs from the ordinary cooked baseline"
                ));
            }
            remaining -= read.payload_bytes_read;
            files.push((path, after));
        }
        info!(
            assets = assets.len(),
            raw_input_bytes = self.grant.raw_input_bytes.get() - remaining,
            resident_scene_bytes = snapshot.scene.len,
            "editor verified ordinary cooked HLOD baseline"
        );
        let forest_tiers = if self.forest {
            ForestTierPolicy::read_optional(&pack)
                .map_err(|error| error.to_string())?
                .map(Arc::new)
        } else {
            None
        };
        Ok(Verified {
            baseline,
            unmodified: pack,
            world: snapshot.world,
            scene: snapshot.scene,
            files,
            forest_tiers,
        })
    }

    pub(super) fn resolve(
        &self,
        known: Option<Arc<Verified>>,
        target: &HlodProductTarget,
        output: &Path,
        snapshot: EditorPlacementSource,
        native: &Arc<NativeWorld>,
        current: impl Fn() -> bool,
    ) -> Result<(ResolvedPlacements, Arc<Verified>), RebuildError> {
        let verified = match known {
            Some(verified) => verified,
            None => Arc::new(self.verify(target, &snapshot, native, &current)?),
        };
        if verified.world != snapshot.world
            || verified.scene != snapshot.scene
            || !verified.current()
        {
            return Err("editor raw source changed since the cooked baseline was verified".into());
        }

        // A live records preview can rebind surfaces to the same authenticated
        // spatial source. Keep prior readers pinned to the original snapshot.
        let previous = verified.baseline.world();
        let rebound = if Arc::ptr_eq(previous.catalog(), native.catalog()) {
            None
        } else {
            if previous.header().record_bases != native.header().record_bases
                || !previous
                    .catalog()
                    .changed_geometry_base_slots(native.catalog())
                    .is_empty()
                || previous.meshes() != native.meshes()
                || previous.textures() != native.textures()
                || previous
                    .render_bases()
                    .iter()
                    .map(|base| &base.geometry)
                    .ne(native.render_bases().iter().map(|base| &base.geometry))
            {
                return Err("editor preview changed spatial bindings or derived resources".into());
            }
            let cooked = Arc::new(
                native.with_headers(previous.header().clone(), previous.source_header().clone())?,
            );
            Some(PackedPlacementSource::load_prepared(
                &verified.unmodified,
                self.grant.world_bytes.get(),
                cooked,
            )?)
        };
        let baseline = rebound.as_ref().unwrap_or(&verified.baseline);

        let staged = override_pack(
            target,
            snapshot.moves,
            self.grant.placement_staged_bytes.get(),
        )?;
        let overrides = match &staged {
            Some(directory) => Vfs::new(vec![
                Mount::packed_if_current(&directory.path().join("pack"), &current)
                    .map_err(|error| error.to_string())?,
            ]),
            None => verified.unmodified.clone(),
        };
        let verify_source = || verified.current();
        let pages = baseline.resolve_guarded(
            &target.space,
            &overrides,
            &output.join("editor-placement-source"),
            self.grant.placement(),
            PublicationGuard::new(&current, &verify_source),
        )?;
        if !verified.current() {
            return Err("editor raw source changed during placement resolution".into());
        }
        Ok((pages, verified))
    }
}

impl Verified {
    /// The exact bytes were verified once against their producer receipts.
    /// Any observed replacement closes this owner until a new session.
    pub(super) fn current(&self) -> bool {
        self.files.iter().all(file_current)
    }

    pub(super) fn file_current(&self, slot: usize) -> Option<bool> {
        self.files.get(slot).map(file_current)
    }
}

fn file_current((path, stamp): &(PathBuf, FileStamp)) -> bool {
    FileStamp::read(path).is_ok_and(|current| current == *stamp)
}

fn override_pack(
    target: &HlodProductTarget,
    moves: Vec<mundus_world::Placement>,
    mut remaining: u64,
) -> Result<Option<tempfile::TempDir>, String> {
    if moves.is_empty() {
        return Ok(None);
    }
    let stage = tempfile::tempdir().map_err(|error| error.to_string())?;
    let loose = stage.path().join("loose");
    for placement in moves {
        let id = placement.id.clone();
        let key = placement_overrides::key(&target.world, &target.space, &id)
            .map_err(|error| error.to_string())?;
        let bytes = PlacementOverride::Put { placement }
            .into_bytes(&target.world, &target.space, &id)
            .map_err(|error| error.to_string())?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or("editor pose override pack exceeds its staging grant")?;
        let path = loose.join(key);
        fs::create_dir_all(
            path.parent()
                .expect("validated override key has a directory"),
        )
        .map_err(|error| error.to_string())?;
        fs::write(&path, bytes).map_err(|error| error.to_string())?;
    }
    let staged = Vfs::new(vec![
        Mount::loose(&loose).map_err(|error| error.to_string())?,
    ]);
    mundus_vfs::publish(&staged, &stage.path().join("pack")).map_err(|error| error.to_string())?;
    Ok(Some(stage))
}
