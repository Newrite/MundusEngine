//! Placement authority for normal game startup, independent of render settings.
use crate::{
    SceneIndex,
    stream::{StartupPlacementCut, StartupPlacementRooms, Stream},
};
use bevy::prelude::*;
use mundus_vfs::Vfs;
use mundus_world::{PlacementPages, WORLD_INDEX_KEY, WorldIndex, placement_overrides};
use serde::{Deserialize, Deserializer};
use std::{
    error::Error,
    fs, io,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::Arc,
};

const POLICY_KEY: &str = "settings/packed-placements.json";
const POLICY_BYTES: u64 = 64 << 10;

pub(crate) struct Startup {
    pub(crate) world: Arc<WorldIndex>,
    pub(crate) cut: Option<StartupPlacementCut>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackedPlacementStartup {
    #[serde(rename = "version", deserialize_with = "packed_placement_version")]
    _version: u32,
    budget: PlacementStartupBudget,
}

fn packed_placement_version<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
    let version = u32::deserialize(de)?;
    if version != 1 {
        return Err(serde::de::Error::custom(format!(
            "unsupported packed placement startup record version {version}, expected 1"
        )));
    }
    Ok(version)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlacementStartupBudget {
    world_bytes: NonZeroU64,
    source_bytes: NonZeroU64,
    metadata_bytes: NonZeroU64,
    staged_bytes: NonZeroU64,
    published_bytes: NonZeroU64,
    max_placements: NonZeroUsize,
    max_override_ids: NonZeroUsize,
    max_rooms: NonZeroUsize,
}

impl PlacementStartupBudget {
    fn per_room(self) -> mundus_world::PlacementResolveBudget {
        mundus_world::PlacementResolveBudget {
            source_bytes: self.source_bytes.get(),
            metadata_bytes: self.metadata_bytes.get(),
            staged_bytes: self.staged_bytes.get(),
            published_bytes: self.published_bytes.get(),
            max_placements: self.max_placements.get(),
            max_override_ids: self.max_override_ids.get(),
        }
    }
}

impl Startup {
    pub(crate) fn prepare(
        vfs: Arc<Vfs>,
        base_pack: &Path,
        authored: &[&Path],
        cache_root: Option<&Path>,
    ) -> Result<Self, Box<dyn Error>> {
        let policy = read_policy(&vfs)?;
        let Some(policy) = policy else {
            let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
            selected_rooms(&world, &vfs, None)?;
            return Ok(Self { world, cut: None });
        };
        if !vfs.is_packed_snapshot() {
            return Err("packed placement startup requires an immutable packed mount list".into());
        }
        let root = match cache_root {
            Some(path) => cache_directory(path, authored)?,
            None => native_cache_root(authored)?,
        };
        let base = base_pack.canonicalize()?;
        let namespace = blake3::derive_key(
            "mundus.game-placement-cache/v1",
            base.as_os_str().as_encoded_bytes(),
        );
        let namespace = cache_directory(
            &root.join(blake3::Hash::from_bytes(namespace).to_hex().as_str()),
            authored,
        )?;
        let placement_store = cache_directory(&namespace.join("placements"), authored)?;
        let budget = policy.budget;
        let cut = StartupPlacementCut::resolve_scoped(
            vfs,
            &placement_store,
            budget.world_bytes.get(),
            budget.per_room(),
            |world, vfs| selected_rooms(world, vfs, Some(budget)).map_err(|e| e.to_string()),
        )?;
        Ok(Self {
            world: cut.world().clone(),
            cut: Some(cut),
        })
    }

    pub(crate) fn install(self, app: &mut App) -> Result<(), String> {
        let Some(mut cut) = self.cut else {
            return Ok(());
        };
        let world = app.world().resource::<SceneIndex>().0.clone();
        let receipts = std::mem::take(&mut cut.receipts);
        let placements = receipts.values().map(|room| room.placements).sum::<u64>();
        let authorities: Vec<_> = receipts
            .keys()
            .filter_map(|room| Some((room, blake3::Hash::from_bytes(cut.room(room)?.1).to_hex())))
            .collect();
        app.world_mut()
            .resource_mut::<Stream>()
            .install_effective_placements(&world, cut)?;
        info!(world = %world.id, placements, ?authorities, page_cache = ?receipts, "packed placement startup sealed");
        Ok(())
    }
}

fn read_policy(vfs: &Vfs) -> Result<Option<PackedPlacementStartup>, Box<dyn Error>> {
    let length = match vfs.resource_len(POLICY_KEY) {
        Ok(length) => length,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if length > POLICY_BYTES {
        return Err("packed placement startup policy exceeds 64 KiB".into());
    }
    let bytes = vfs
        .read_range_exact_measured(POLICY_KEY, 0..length, length)?
        .bytes;
    Ok(Some(
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid {POLICY_KEY}: {e}"))?,
    ))
}

fn selected_rooms(
    world: &WorldIndex,
    vfs: &Vfs,
    budget: Option<PlacementStartupBudget>,
) -> Result<StartupPlacementRooms, Box<dyn Error>> {
    let mut rooms = StartupPlacementRooms::new();
    let prefix = format!("placement-overrides/{}", world.id);
    for key in packed_candidates(vfs, &prefix, 0, budget.map(|b| b.max_override_ids.get()))? {
        let (room, file) = key[prefix.len() + 1..]
            .split_once('/')
            .ok_or("placement override key needs a space and placement ID")?;
        let id = file
            .strip_suffix(".json")
            .ok_or("placement override key must end in .json")?;
        if world.space(room).is_none() || placement_overrides::key(&world.id, room, id)? != key {
            return Err(format!("unknown room or noncanonical placement override {key}").into());
        }
        rooms.entry(room.to_owned()).or_default();
    }
    for room in &world.spaces {
        let index = PlacementPages::index_key(&world.id, &room.id);
        let directory = PlacementPages::directory_key(&world.id, &room.id);
        let Some(original_index) = vfs.first_packed_file_mount(&index)? else {
            if !packed_candidates(
                vfs,
                &directory,
                0,
                budget.map(|b| b.max_placements.get().saturating_add(2)),
            )?
            .is_empty()
            {
                return Err(format!("packed placement candidates at {directory} lack a parent page index; publish the canonical scene/pages or use per-ID overrides").into());
            }
            continue;
        };
        let scene = if vfs.is_packed_snapshot() {
            winner_mount(vfs, &room.scene)?
        } else {
            None
        };
        let index_winner = if vfs.is_packed_snapshot() {
            winner_mount(vfs, &index)?
        } else {
            None
        };
        let replaced_scene = if let Some(scene) = scene {
            scene > index_winner.unwrap_or(original_index)
                || vfs
                    .first_packed_file_mount(&room.scene)?
                    .is_some_and(|first| scene > first)
        } else {
            false
        };
        if replaced_scene {
            if budget.is_none() {
                return Err(missing_grant(&room.scene));
            }
            rooms.entry(room.id.clone()).or_default();
        }
        // Older acceleration is inherited from the previous scene. A cooked
        // candidate at or above the new canonical winner must describe it.
        let first_explicit = (original_index + 1).max(scene.unwrap_or(0));
        let keys = packed_candidates(
            vfs,
            &directory,
            first_explicit,
            budget.map(|b| b.max_placements.get().saturating_add(2)),
        )?;
        if !keys.is_empty() {
            rooms.entry(room.id.clone()).or_default().extend(keys);
        }
    }
    if let Some(budget) = budget
        && rooms.len() > budget.max_rooms.get()
    {
        return Err(format!(
            "{} selected rooms exceed {POLICY_KEY} max_rooms",
            rooms.len()
        )
        .into());
    }
    Ok(rooms)
}

fn packed_candidates(
    vfs: &Vfs,
    directory: &str,
    first: usize,
    limit: Option<usize>,
) -> Result<Vec<String>, Box<dyn Error>> {
    match vfs.packed_directory_keys_from(directory, first, limit.unwrap_or(0)) {
        Ok(keys) => Ok(keys),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput && limit.is_none() => {
            Err(missing_grant(directory))
        }
        Err(error) => Err(format!("packed placement inputs at {directory}: {error}").into()),
    }
}

fn missing_grant(key: &str) -> Box<dyn Error> {
    format!("packed placement inputs at {key} need authored startup grants in {POLICY_KEY}").into()
}

fn winner_mount(vfs: &Vfs, key: &str) -> io::Result<Option<usize>> {
    match vfs.resource_fingerprint(key, 0) {
        Ok(entry) => Ok(Some(entry.mount_index)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn cache_directory(path: &Path, authored: &[&Path]) -> io::Result<PathBuf> {
    let output = match path.canonicalize() {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let name = path.file_name().ok_or(error)?;
            let parent = path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            parent.canonicalize()?.join(name)
        }
        Err(error) => return Err(error),
    };
    check_cache_owner(&output, authored)?;
    fs::create_dir_all(&output)?;
    let output = output.canonicalize()?;
    check_cache_owner(&output, authored)?;
    Ok(output)
}

fn check_cache_owner(output: &Path, authored: &[&Path]) -> io::Result<()> {
    for input in authored {
        let input = input.canonicalize()?;
        if input.starts_with(output) || output.starts_with(&input) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "placement cache {} overlaps authored input {}",
                    output.display(),
                    input.display()
                ),
            ));
        }
    }
    Ok(())
}

fn native_cache_root(authored: &[&Path]) -> io::Result<PathBuf> {
    let absolute_env = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let missing = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot resolve a private placement cache root; supply --hlod-cache",
        )
    };
    #[cfg(windows)]
    let parent = absolute_env("LOCALAPPDATA").ok_or_else(missing)?;
    #[cfg(target_os = "macos")]
    let parent = absolute_env("HOME")
        .ok_or_else(missing)?
        .join("Library/Caches");
    #[cfg(not(any(windows, target_os = "macos")))]
    let parent = match absolute_env("XDG_CACHE_HOME") {
        Some(parent) if parent.is_dir() => parent,
        _ => cache_directory(
            &absolute_env("HOME").ok_or_else(missing)?.join(".cache"),
            authored,
        )?,
    };
    cache_directory(&parent.join("MundusEngine-HLOD"), authored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_vfs::Mount;

    #[test]
    fn placement_scope_is_independent_of_water_and_detects_explicit_later_pages() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let mut world =
            WorldIndex::from_bytes(&fs::read(fixture.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
        world.representation = mundus_world::WorldRepresentation::Cooked;
        let temp = tempfile::tempdir().unwrap();
        let budget: PlacementStartupBudget = serde_json::from_str(
            r#"{"world_bytes":65536,"source_bytes":65536,"metadata_bytes":65536,
              "staged_bytes":65536,"published_bytes":65536,"max_placements":100,
              "max_override_ids":2,"max_rooms":2}"#,
        )
        .unwrap();
        let scene = &world.space("observatory").unwrap().scene;
        let index = PlacementPages::index_key(&world.id, "observatory");
        let body = format!(
            "{}/0_0_0.json",
            PlacementPages::directory_key(&world.id, "observatory")
        );
        let overlay_key = placement_overrides::key(&world.id, "observatory", "actor").unwrap();
        let packed = |name: &str, entries: &[(&str, &str)]| {
            let input = temp.path().join(format!("{name}-loose"));
            for &(key, contents) in entries {
                let path = input.join(key);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
            let output = temp.path().join(name);
            mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&input).unwrap()]), &output).unwrap();
            Mount::packed(&output).unwrap()
        };
        let base = packed(
            "base",
            &[(scene, "scene"), (&index, "index"), (&body, "body")],
        );
        assert!(
            selected_rooms(&world, &Vfs::new(vec![base.clone()]), None)
                .unwrap()
                .is_empty()
        );
        let mod_only = packed("mod", &[(&overlay_key, "remove")]);
        let mounts = Vfs::new(vec![base.clone(), mod_only]);
        assert!(
            selected_rooms(&world, &mounts, None)
                .unwrap_err()
                .to_string()
                .contains(POLICY_KEY)
        );
        let selected = selected_rooms(&world, &mounts, Some(budget)).unwrap();
        assert!(selected["observatory"].is_empty());
        assert!(!selected.contains_key("courtyard"));
        let coincident = packed("coincident", &[(scene, "new scene"), (&index, "new index")]);
        let mounts = Vfs::new(vec![base.clone(), coincident]);
        assert!(
            selected_rooms(&world, &mounts, Some(budget)).unwrap()["observatory"].contains(&index)
        );
        let body_only = packed("body-only", &[(&body, "orphan")]);
        let mounts = Vfs::new(vec![base, body_only]);
        assert!(
            selected_rooms(&world, &mounts, Some(budget)).unwrap()["observatory"].contains(&body)
        );
    }
}
