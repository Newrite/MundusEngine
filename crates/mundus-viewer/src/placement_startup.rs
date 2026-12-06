//! Placement authority for normal game startup, independent of render settings.
use crate::{
    startup::{Stage, Timeline},
    stream::{StartupPlacementCut, StartupPlacementRooms, Stream},
};
use bevy::prelude::*;
pub(crate) use mundus_cook::hlod::forest_product_store;
use mundus_cook::hlod::{
    forest_products_in, forest_tiers::ForestTierPolicy, packed_game_cache_namespace,
};
use mundus_cook::mesh::forest_lods::ForestGeometryRepair;
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    NativeWorld, PackedPlacementSource, PackedPlacementStartup, PlacementPages,
    PlacementStartupBudget, WorldError, WorldIndex,
    hlod::forest_geometry::{FOREST_GEOMETRY_VERSION, FOREST_RECIPE_BYTES, ForestGeometryRecipe},
    placement_overrides,
};
use std::{
    collections::BTreeSet,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(test)]
use mundus_world::WORLD_INDEX_KEY;

const POLICY_KEY: &str = PackedPlacementStartup::KEY;

pub(crate) struct Startup {
    pub(crate) vfs: Arc<Vfs>,
    pub(crate) world: Arc<NativeWorld>,
    pub(crate) cut: Option<StartupPlacementCut>,
    pub(crate) products: Option<PathBuf>,
    pub(crate) forest_products: Option<PathBuf>,
    forest_geometry: Option<ForestGeometryReceipt>,
}

pub(crate) struct ForestStartupInputs<'a> {
    pub(crate) scope: (&'a str, &'a str),
    pub(crate) tiers: Option<&'a ForestTierPolicy>,
    pub(crate) mounts: &'a [Mount],
}

pub(crate) struct KeyedStartupInputs<'a> {
    pub(crate) projection: &'a mundus_cook::placement_projection::ProjectedPlacements,
    pub(crate) memory: crate::memory::Settings,
    pub(crate) retain_identities_by_id: bool,
}

struct ForestGeometryReceipt {
    world: String,
    space: String,
    profile: String,
    state: ForestGeometryState,
}

enum ForestGeometryState {
    Authored(ResourceFingerprint),
    Private(ForestGeometryRepair, Duration),
    Unavailable(String),
}

impl ForestGeometryReceipt {
    fn log(self) {
        let Self {
            world,
            space,
            profile,
            state,
        } = self;
        match state {
            ForestGeometryState::Authored(manifest) => {
                info!(%world, %space, %profile, ?manifest, "authored forest geometry selected for packed startup");
            }
            ForestGeometryState::Private(repair, elapsed) => {
                info!(%world, %space, %profile, manifest = ?repair.manifest,
                    reused_assets = repair.reused_assets, rebuilt_assets = ?repair.rebuilt_assets,
                    source_payload_bytes = repair.source_payload_bytes, publication = ?repair.publication,
                    ?elapsed, "private forest geometry selected for packed startup");
            }
            ForestGeometryState::Unavailable(error) => {
                warn!(%world, %space, %profile, %error, "forest geometry startup unavailable; using stock draws");
            }
        }
    }
}

impl Startup {
    #[cfg(test)]
    pub(crate) fn prepare(
        vfs: Arc<Vfs>,
        base_pack: &Path,
        authored: &[&Path],
        cache_root: Option<&Path>,
        donor_room: Option<(&str, &str)>,
        forest_room: Option<(&str, &str)>,
    ) -> Result<Self, Box<dyn Error>> {
        let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
        let world = crate::test_content::world(&vfs, world);
        let world = mundus_cook::mesh::vegetation::open(&vfs, &world)?
            .ok_or("invalid vegetation products")?;
        Self::prepare_game(
            vfs,
            world,
            base_pack,
            authored,
            cache_root,
            donor_room,
            forest_room.map(|scope| ForestStartupInputs {
                scope,
                tiers: None,
                mounts: &[],
            }),
            None,
            || true,
        )
    }

    #[cfg(test)]
    pub(crate) fn prepare_game(
        vfs: Arc<Vfs>,
        projected: Arc<NativeWorld>,
        base_pack: &Path,
        authored: &[&Path],
        cache_root: Option<&Path>,
        donor_room: Option<(&str, &str)>,
        forest: Option<ForestStartupInputs<'_>>,
        timeline: Option<&Timeline>,
        current: impl Fn() -> bool,
    ) -> Result<Self, Box<dyn Error>> {
        Self::prepare_game_with_keys(
            vfs,
            projected,
            base_pack,
            authored,
            cache_root,
            donor_room,
            forest,
            None,
            Default::default(),
            timeline,
            current,
        )
    }

    pub(crate) fn prepare_game_with_keys(
        vfs: Arc<Vfs>,
        projected: Arc<NativeWorld>,
        base_pack: &Path,
        authored: &[&Path],
        cache_root: Option<&Path>,
        donor_room: Option<(&str, &str)>,
        forest: Option<ForestStartupInputs<'_>>,
        keyed: Option<KeyedStartupInputs<'_>>,
        memory: crate::memory::Settings,
        timeline: Option<&Timeline>,
        current: impl Fn() -> bool,
    ) -> Result<Self, Box<dyn Error>> {
        crate::startup::require_current(&current)?;
        let required = [
            donor_room.map(|room| ("compact HLOD", room)),
            forest
                .as_ref()
                .map(|forest| ("forest node packets", forest.scope)),
        ];
        let policy = read_policy(&vfs)?;
        let keyed_read_per_room = policy.as_ref().map(|policy| {
            let grants = policy.budget.per_room();
            grants.source_bytes.saturating_add(grants.metadata_bytes)
        });
        let budget = match policy {
            Some(policy) => Some(policy.budget),
            None if keyed.is_some() || projected.graph().is_some() => Some(
                PlacementStartupBudget::from_host_grant(crate::startup::host_budget(memory))?,
            ),
            None => None,
        };
        let Some(budget) = budget else {
            if let Some(timeline) = timeline {
                timeline.enter(Stage::FarGeometryPreparation);
                timeline.enter(Stage::PlacementPreparation);
            }
            let changed = if vfs.is_packed_snapshot() {
                let mut source =
                    PackedPlacementSource::load_prepared(&vfs, u64::MAX, projected.clone())?;
                source
                    .discover_geometry_changes(u64::MAX, &current)?
                    .changed_rooms
            } else {
                if projected.representation == mundus_world::WorldRepresentation::Cooked
                    && !projected.record_bases.is_empty()
                {
                    for space in &projected.spaces {
                        PlacementPages::read(&vfs, projected.clone(), &space.id)?;
                    }
                }
                BTreeSet::new()
            };
            selected_rooms(&projected, &vfs, None, &required, changed)?;
            return Ok(Self {
                vfs,
                world: projected,
                cut: None,
                products: None,
                forest_products: None,
                forest_geometry: None,
            });
        };
        if !vfs.is_packed_snapshot() {
            return Err("packed placement startup requires an immutable packed mount list".into());
        }
        let root = match cache_root {
            Some(path) => cache_directory(path, authored)?,
            None => native_cache_root(authored)?,
        };
        let namespace = match projected.graph() {
            Some(graph) => {
                let key = blake3::derive_key(
                    "mundus.game-world-cache/v1",
                    graph.world_key().to_string().as_bytes(),
                );
                let name = blake3::Hash::from_bytes(key).to_hex();
                cache_directory(&root.join(name.as_str()), authored)?
            }
            None => packed_game_cache_namespace(&root, base_pack, authored)?,
        };
        let placement_store = cache_directory(&namespace.join("placements"), authored)?;
        let products = donor_room
            .map(|_| {
                mundus_cook::hlod::dedicated_output(
                    &namespace.join("products"),
                    authored.iter().copied(),
                )
            })
            .transpose()?;
        let forest_products = forest
            .as_ref()
            .map(|_| forest_products_in(&namespace, authored))
            .transpose()?;
        if let Some(timeline) = timeline {
            timeline.enter(Stage::FarGeometryPreparation);
        }
        let (vfs, forest_geometry) = if let Some((policy, mounts)) = forest
            .as_ref()
            .and_then(|forest| forest.tiers.map(|policy| (policy, forest.mounts)))
        {
            let (effective, state) = prepare_forest_geometry(
                &vfs,
                policy,
                mounts,
                &namespace,
                authored,
                budget.world_bytes.get(),
                &projected,
                &current,
            )
            .unwrap_or_else(|error| (vfs, ForestGeometryState::Unavailable(error.to_string())));
            let (world, space) = policy.scope();
            let receipt = ForestGeometryReceipt {
                world: world.into(),
                space: space.into(),
                profile: policy.geometry_source().0.into(),
                state,
            };
            (effective, Some(receipt))
        } else {
            (vfs, None)
        };
        crate::startup::require_current(&current)?;
        if let Some(timeline) = timeline {
            timeline.enter(Stage::PlacementPreparation);
        }
        let projected_rooms = keyed
            .as_ref()
            .map(|keyed| Arc::clone(&keyed.projection.pages));
        let cut = StartupPlacementCut::resolve_with_keys(
            vfs.clone(),
            projected,
            &placement_store,
            budget.world_bytes.get(),
            budget.per_room(),
            keyed,
            keyed_read_per_room,
            |world, vfs, mut changed| {
                if let Some(projected) = &projected_rooms {
                    changed.extend(projected.spaces().map(str::to_owned));
                }
                if let Some(graph) = world.graph() {
                    changed.extend(graph.rooms_with_projected_metadata().map(str::to_owned));
                }
                selected_rooms(world, vfs, Some(budget), &required, changed)
                    .map_err(|e| e.to_string())
            },
            &current,
        )?;
        crate::startup::require_current(&current)?;
        Ok(Self {
            vfs,
            world: cut.world().clone(),
            cut: Some(cut),
            products,
            forest_products,
            forest_geometry,
        })
    }

    pub(crate) fn forest_geometry_ready(&self) -> bool {
        self.forest_geometry
            .as_ref()
            .is_some_and(|receipt| !matches!(receipt.state, ForestGeometryState::Unavailable(_)))
    }

    pub(crate) fn lookup_receipts(&self) -> impl Iterator<Item = serde_json::Value> + '_ {
        self.cut
            .iter()
            .flat_map(|cut| cut.receipts.iter())
            .map(|(space, room)| {
                let hex = |digest| blake3::Hash::from_bytes(digest).to_hex().to_string();
                let published_payload_bytes = room.publication.as_ref().map_or(0, |p| p.entries.written_bytes);
                let published_catalog_bytes = room.publication.as_ref().map_or(0, |p| p.catalog_bytes);
                serde_json::json!({
                    "space": space,
                    "space_key": self.world.space_key(space),
                    "projected_source": self.world.prepared_scene_fingerprint(space).is_some(),
                    "geometry_key": hex(room.geometry_key),
                    "page_backing": hex(room.page_backing),
                    "locator_backing": hex(room.locator_backing),
                    "regenerated": room.reads.canonical_scene_bytes != 0,
                    "published": room.publication.is_some(),
                    "canonical_scene_bytes": room.reads.canonical_scene_bytes,
                    "metadata_bytes": room.reads.metadata_bytes,
                    "override_bytes": room.reads.override_bytes,
                    "canonical_page_bytes": room.reads.canonical_page_bytes,
                    "effective_page_bytes": room.reads.effective_page_bytes,
                    "published_bytes": published_payload_bytes.saturating_add(published_catalog_bytes),
                    "published_payload_bytes": published_payload_bytes,
                    "published_catalog_bytes": published_catalog_bytes,
                    "publisher_source_read_bytes": room.publication.as_ref().map_or(0, |p| p.entries.source_payload_bytes_read),
                    "publisher_retained_read_bytes": room.publication.as_ref().map_or(0, |p| p.entries.retained_payload_bytes_read),
                    "placement_count": room.placements,
                    "effective_pack": room.effective_pack,
                    "effective_index": room.effective_index,
                    "page_changes": room.page_changes,
                })
            })
    }

    pub(crate) fn install(self, app: &mut App, world: &Arc<NativeWorld>) -> Result<(), String> {
        let Some(mut cut) = self.cut else {
            return Ok(());
        };
        let receipts = std::mem::take(&mut cut.receipts);
        if let Some(keyed) = cut.keyed_receipts() {
            eprintln!("PLACEMENT_KEYED_STARTUP {keyed}");
        }
        let placements = receipts.values().map(|room| room.placements).sum::<u64>();
        let authorities: Vec<_> = receipts
            .keys()
            .filter_map(|room| Some((room, blake3::Hash::from_bytes(cut.room(room)?.1).to_hex())))
            .collect();
        app.world_mut()
            .resource_mut::<Stream>()
            .install_effective_placements(world, cut)?;
        info!(world = %world.id, placements, ?authorities, page_cache = ?receipts, "packed placement startup sealed");
        if let Some(receipt) = self.forest_geometry {
            receipt.log();
        }
        Ok(())
    }
}

fn prepare_forest_geometry(
    source: &Arc<Vfs>,
    policy: &ForestTierPolicy,
    mounts: &[Mount],
    namespace: &Path,
    authored: &[&Path],
    world_bytes: u64,
    projected: &Arc<NativeWorld>,
    current: impl Fn() -> bool,
) -> Result<(Arc<Vfs>, ForestGeometryState), Box<dyn Error>> {
    if !source.matches_authored_mounts(mounts) {
        return Err("forest geometry repair requires the exact authored startup mounts".into());
    }
    let world = PackedPlacementSource::load_prepared(source, world_bytes, projected.clone())?
        .world()
        .clone();
    let (expected_world, room) = policy.scope();
    if world.id != expected_world || world.space(room).is_none() {
        return Err("forest geometry policy names a different world or an unknown room".into());
    }
    let (profile, recipe_key, record_bytes) = policy.geometry_source();
    match policy.open_geometry(source.clone(), world.clone()) {
        Ok(Some(geometry)) => {
            return Ok((
                source.clone(),
                ForestGeometryState::Authored(geometry.fingerprint()),
            ));
        }
        Ok(None) | Err(WorldError::Invalid(_) | WorldError::Version { .. }) => {}
        Err(WorldError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    // A missing, stale, or superseded manifest can be rebuilt under the authored grant.
    // An incompatible recipe or a denied grant cannot be repaired by retrying.
    let recipe_len = source.resource_len(recipe_key)?;
    let grant = record_bytes.min(FOREST_RECIPE_BYTES);
    if recipe_len > grant {
        return Err(WorldError::ReadGrant {
            key: recipe_key.into(),
            required_bytes: recipe_len,
            available_bytes: grant,
        }
        .into());
    }
    let read = source.read_range_exact_measured(recipe_key, 0..recipe_len, recipe_len)?;
    let recipe = ForestGeometryRecipe::decode(&read.bytes)?;
    if recipe.world != expected_world || recipe.profile != profile {
        return Err("forest geometry recipe and tier policy select different profiles".into());
    }
    let geometry = cache_directory(
        &namespace.join(format!("forest-geometry-v{FOREST_GEOMETRY_VERSION}")),
        authored,
    )?;
    let world_cache = cache_directory(&geometry.join(expected_world), authored)?;
    let output =
        mundus_cook::hlod::dedicated_output(&world_cache.join(profile), authored.iter().copied())?;
    let started = Instant::now();
    let repair = crate::startup::retry_cache_publication(|| {
        mundus_cook::mesh::forest_lods::reconcile_with_world(
            mounts,
            recipe_key,
            &output,
            record_bytes,
            Some(projected),
            &current,
        )
    })?;
    if policy
        .open_geometry(repair.vfs.clone(), world)?
        .is_none_or(|geometry| geometry.fingerprint() != repair.manifest)
    {
        return Err("repaired forest geometry does not match the selected tier policy".into());
    }
    Ok((
        repair.vfs.clone(),
        ForestGeometryState::Private(repair, started.elapsed()),
    ))
}

fn read_policy(vfs: &Vfs) -> Result<Option<PackedPlacementStartup>, Box<dyn Error>> {
    let bytes = match PackedPlacementStartup::read_bytes(vfs) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(PackedPlacementStartup::from_bytes(&bytes)?))
}

fn selected_rooms(
    world: &WorldIndex,
    vfs: &Vfs,
    budget: Option<PlacementStartupBudget>,
    required: &[Option<(&str, (&str, &str))>],
    changed_geometry: BTreeSet<String>,
) -> Result<StartupPlacementRooms, Box<dyn Error>> {
    if budget.is_none() && !changed_geometry.is_empty() {
        return Err(format!(
            "changed Record geometry needs placement startup grants in {POLICY_KEY}"
        )
        .into());
    }
    let mut rooms = changed_geometry
        .into_iter()
        .map(|room| (room, BTreeSet::new()))
        .collect::<StartupPlacementRooms>();
    for &(consumer, (world_id, room)) in required.iter().flatten() {
        if world.id != world_id || world.space(room).is_none() {
            return Err(
                format!("{consumer} recipe names a different world or an unknown room").into(),
            );
        }
        if budget.is_none() {
            return Err(format!(
                "{consumer} needs authored placement startup grants in {POLICY_KEY}"
            )
            .into());
        }
        rooms.entry(room.to_owned()).or_default();
    }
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
        let original_scene = vfs.first_packed_file_mount(&room.scene)?;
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
                || original_scene.is_some_and(|first| scene > first)
        } else {
            false
        };
        if replaced_scene {
            if budget.is_none() {
                return Err(missing_grant(&room.scene));
            }
            rooms.entry(room.id.clone()).or_default();
        }
        // A later first index is explicit when the original scene was unpaged.
        // Older acceleration below a replacement scene remains inherited.
        let original_authority =
            original_scene.map_or(original_index, |rank| rank.min(original_index));
        let first_explicit = (original_authority + 1).max(scene.unwrap_or(0));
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
    use mundus_cook::hlod::{check_disjoint_authored_roots, resolve_output_path};

    let output = resolve_output_path(path)?;
    check_disjoint_authored_roots(&output, authored.iter().copied(), "placement cache")?;
    fs::create_dir_all(&output)?;
    let output = output.canonicalize()?;
    check_disjoint_authored_roots(&output, authored.iter().copied(), "placement cache")?;
    Ok(output)
}

pub(crate) fn native_cache_root(authored: &[&Path]) -> io::Result<PathBuf> {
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
    use mundus_world::{CookOptions, SpaceScene};

    #[test]
    #[ignore = "requires the ordinary packed Coastal forest world"]
    fn private_forest_repair_keeps_the_authored_placement_authority() {
        use std::io::Write;

        let base = PathBuf::from(
            std::env::var_os("MUNDUS_COASTAL_FOREST_PACK")
                .expect("ordinary cooked Coastal forest pack"),
        );
        let baseline_mount = Mount::packed(&base).unwrap();
        let baseline_mounts = [baseline_mount.clone()];
        let baseline = Arc::new(Vfs::new(baseline_mounts.to_vec()));
        let tiers = ForestTierPolicy::read_optional(&baseline).unwrap().unwrap();
        let scope = tiers.scope();
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let start = |vfs: Arc<Vfs>, mounts: &[Mount], authored: &[&Path]| {
            let world =
                Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
            let world = mundus_cook::records::cooked_world_view(&vfs, &world).unwrap();
            Startup::prepare_game(
                vfs,
                world,
                &base,
                authored,
                Some(&cache),
                None,
                Some(ForestStartupInputs {
                    scope,
                    tiers: Some(&tiers),
                    mounts,
                }),
                None,
                || true,
            )
            .unwrap()
        };
        let clean = start(baseline.clone(), &baseline_mounts, &[&base]);
        assert!(Arc::ptr_eq(&clean.vfs, &baseline));
        let stock = tiers
            .open_geometry(clean.vfs.clone(), clean.world.clone())
            .unwrap()
            .unwrap();
        let donor = stock
            .assets()
            .iter()
            .filter(|donor| matches!(donor.alpha, mundus_world::BaseAlpha::Opaque {}))
            .find_map(|donor| {
                donor
                    .texture
                    .as_ref()
                    .filter(|texture| {
                        clean
                            .world
                            .header()
                            .textures
                            .iter()
                            .any(|entry| entry.key == texture.asset.key)
                    })
                    .map(|texture| (donor, texture))
            })
            .unwrap();
        let mut texture = baseline.read(&donor.1.asset.key).unwrap();
        *texture.last_mut().unwrap() ^= 1;
        let loose = temp.path().join("mod-loose");
        mundus_cook::staged_file(&loose, &donor.1.asset.key)
            .unwrap()
            .write_all(&texture)
            .unwrap();
        let mod_pack = temp.path().join("mod-pack");
        mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &mod_pack).unwrap();
        let mounts = [baseline_mount, Mount::packed(&mod_pack).unwrap()];
        let modified = Arc::new(Vfs::new(mounts.to_vec()));
        let authored = [base.as_path(), mod_pack.as_path()];
        let control = Startup::prepare(
            modified.clone(),
            &base,
            &authored,
            Some(&cache),
            None,
            Some(scope),
        )
        .unwrap();
        let control_cut = control.cut.as_ref().unwrap();
        let (control_pages, control_authority) = control_cut.room(scope.1).unwrap();
        assert!(
            tiers
                .open_geometry(modified.clone(), control.world.clone())
                .is_err()
        );

        let changed = start(modified.clone(), &mounts, &authored);
        let warm = start(modified.clone(), &mounts, &authored);
        let ForestGeometryState::Private(repair, _) =
            &changed.forest_geometry.as_ref().unwrap().state
        else {
            panic!("stale authored geometry should be repaired")
        };
        assert_eq!(repair.rebuilt_assets, [donor.0.base.clone()]);
        assert!(repair.publication.is_some());
        let ForestGeometryState::Private(reused, _) = &warm.forest_geometry.as_ref().unwrap().state
        else {
            panic!("startup should reopen the private repair")
        };
        assert_eq!(repair.manifest, reused.manifest);
        assert_eq!(reused.source_payload_bytes, 0);
        assert!(reused.rebuilt_assets.is_empty() && reused.publication.is_none());
        for startup in [&changed, &warm] {
            assert!(startup.forest_geometry_ready());
            assert!(startup.vfs.matches_authored_mounts(&mounts));
            let cut = startup.cut.as_ref().unwrap();
            let (pages, authority) = cut.room(scope.1).unwrap();
            assert_eq!(authority, control_authority);
            assert_eq!(pages.index_fingerprint(), control_pages.index_fingerprint());
            assert!(cut.receipts[scope.1].publication.is_none());
            let geometry = tiers
                .open_geometry(startup.vfs.clone(), startup.world.clone())
                .unwrap()
                .unwrap();
            let worker = tiers
                .open_geometry(Arc::new(pages.source().0.clone()), pages.source().1.clone())
                .unwrap()
                .unwrap();
            assert_eq!(worker.fingerprint(), geometry.fingerprint());
            assert_ne!(geometry.fingerprint(), stock.fingerprint());
            assert_eq!(startup.vfs.read(&donor.1.asset.key).unwrap(), texture);
        }
        let mut denied: serde_json::Value = serde_json::from_slice(
            &modified
                .read(mundus_cook::hlod::forest_tiers::POLICY_KEY)
                .unwrap(),
        )
        .unwrap();
        denied["limits"]["geometry_record_bytes"] = serde_json::json!(1);
        let denied = ForestTierPolicy::from_bytes(&serde_json::to_vec(&denied).unwrap()).unwrap();
        let blocked = Startup::prepare_game(
            modified.clone(),
            control.world.clone(),
            &base,
            &authored,
            Some(&cache),
            None,
            Some(ForestStartupInputs {
                scope,
                tiers: Some(&denied),
                mounts: &mounts,
            }),
            None,
            || true,
        )
        .unwrap();
        assert!(!blocked.forest_geometry_ready());
        assert!(Arc::ptr_eq(&blocked.vfs, &modified));
        assert_eq!(
            blocked.cut.as_ref().unwrap().room(scope.1).unwrap().1,
            control_authority
        );
        let restored = start(baseline.clone(), &baseline_mounts, &[&base]);
        assert!(Arc::ptr_eq(&restored.vfs, &baseline));
        assert_eq!(
            restored.cut.as_ref().unwrap().room(scope.1).unwrap().1,
            clean.cut.as_ref().unwrap().room(scope.1).unwrap().1
        );
        assert_eq!(
            tiers
                .open_geometry(restored.vfs, restored.world)
                .unwrap()
                .unwrap()
                .fingerprint(),
            stock.fingerprint()
        );

        let (profile, _, _) = tiers.geometry_source();
        let marker = format!("forest-geometry/{}/{profile}/index.json", scope.0);
        let loose = temp.path().join("foreign-loose");
        mundus_cook::staged_file(&loose, &marker)
            .unwrap()
            .write_all(&changed.vfs.read(&marker).unwrap())
            .unwrap();
        mundus_cook::staged_file(&loose, WORLD_INDEX_KEY)
            .unwrap()
            .write_all(b"foreign source")
            .unwrap();
        let foreign_pack = temp.path().join("foreign-pack");
        mundus_vfs::publish(
            &Vfs::new(vec![Mount::loose(&loose).unwrap()]),
            &foreign_pack,
        )
        .unwrap();
        assert!(
            modified
                .with_private_forest_geometry(
                    Mount::packed(&foreign_pack).unwrap(),
                    scope.0,
                    profile
                )
                .is_err()
        );
    }

    #[test]
    fn replacement_packed_page_index_requires_canonical_authority() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let world = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let store = mundus_records::storage::RecordStore::open_for_cooking(
            &source,
            &mundus_game::registry().unwrap(),
        )
        .unwrap()
        .unwrap();
        let room = &world.spawn.space;
        let scene_key = &world.space(room).unwrap().scene;
        let original = SpaceScene::from_bytes(&source.read(scene_key).unwrap()).unwrap();
        let mut different = original.clone();
        different.placements.pop().expect("fixture has placements");
        let different = serde_json::to_vec(&different).unwrap();
        let directory = format!("{}/", PlacementPages::directory_key(&world.id, room));
        let temp = tempfile::tempdir().unwrap();
        let stage = |name: &str| temp.path().join(format!("{name}-stage"));
        let write = |root: &Path, key: &str, contents: &[u8]| -> io::Result<()> {
            let path = root.join(key);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, contents)
        };
        let pack = |name: &str| {
            let path = temp.path().join(name);
            let loose = Vfs::new(vec![Mount::loose(&stage(name)).unwrap()]);
            mundus_vfs::publish(&loose, &path).unwrap();
            path
        };
        for name in ["ordinary", "equivalent", "wrong"] {
            CookOptions {
                placement_pages: true,
            }
            .cook_to_with_catalog(
                |key| {
                    if name == "wrong" && key == scene_key.as_str() {
                        Ok(different.clone())
                    } else {
                        source.read(key)
                    }
                },
                |key, bytes| {
                    if name == "ordinary" || key.starts_with(&directory) {
                        write(&stage(name), key, bytes)?;
                    }
                    Ok(())
                },
                |key, len| {
                    if name == "ordinary" {
                        source.copy_exact_to(
                            key,
                            len,
                            &mut mundus_cook::staged_file(&stage(name), key)?,
                        )?;
                    }
                    Ok(())
                },
                |header| {
                    mundus_world::records_native::NativeCatalog::build(
                        header, &store, &source, None,
                    )
                    .map(Arc::new)
                    .map_err(WorldError::Invalid)
                },
            )
            .unwrap();
        }
        store.stage(store.registry(), &stage("ordinary")).unwrap();
        write(
            &stage("policy"),
            POLICY_KEY,
            br#"{"version":1,"budget":{"world_bytes":4194304,"source_bytes":4194304,
                 "metadata_bytes":4194304,"staged_bytes":4194304,"published_bytes":4194304,
                 "max_placements":1024,"max_override_ids":4,"max_rooms":2}}"#,
        )
        .unwrap();
        let base = pack("ordinary");
        let policy = pack("policy");
        let cache = temp.path().join("private");
        let mounts = |paths: &[&Path]| {
            Arc::new(Vfs::new(
                paths
                    .iter()
                    .map(|path| Mount::packed(path).unwrap())
                    .collect(),
            ))
        };
        let ordinary =
            Startup::prepare(mounts(&[&base]), &base, &[&base], None, None, None).unwrap();
        assert!(ordinary.cut.is_none());
        assert!(
            mounts(&[&base])
                .first_packed_file_mount(&PlacementPages::index_key(&world.id, room))
                .unwrap()
                .is_some()
        );
        let wrong = pack("wrong");
        let inputs = mounts(&[&base, &wrong]);
        let pages = PlacementPages::read(&inputs, ordinary.world, room).unwrap();
        let count = pages
            .pages()
            .iter()
            .map(|page| pages.read_page(page.id).unwrap().len())
            .sum::<usize>();
        assert_eq!(count, original.placements.len() - 1);
        let error = Startup::prepare(inputs, &base, &[&base, &wrong], None, None, None)
            .err()
            .expect("later first page index needs an authored grant");
        assert!(error.to_string().contains(POLICY_KEY));
        let paths = [&*base, &*wrong, &*policy];
        let error = Startup::prepare(mounts(&paths), &base, &paths, Some(&cache), None, None)
            .err()
            .expect("a compatible index and its shards must describe the canonical scene");
        assert!(
            error
                .to_string()
                .contains("disagrees with the canonical scene")
        );
        let equivalent = pack("equivalent");
        let paths = [&*base, &*equivalent, &*policy];
        let prepare =
            || Startup::prepare(mounts(&paths), &base, &paths, Some(&cache), None, None).unwrap();
        let resolved = prepare();
        let cut = resolved.cut.as_ref().unwrap();
        assert!(cut.receipts[room].legacy_index_matches);
        assert_eq!(
            cut.room(room).unwrap().0.placement_count(),
            original.placements.len() as u64
        );
        verify_cold_placement_lookup(&original.placements[0], room, resolved, prepare);
    }

    fn verify_cold_placement_lookup(
        expected: &mundus_world::Placement,
        room: &str,
        startup: Startup,
        prepare: impl FnOnce() -> Startup,
    ) {
        use crate::{memory, stream::placement_lookup::PlacementLookupError};
        use bevy::tasks::{IoTaskPool, TaskPool};
        use std::{num::NonZeroU64, thread};

        IoTaskPool::get_or_init(TaskPool::new);
        let world = startup.world.clone();
        let authority = startup.cut.as_ref().unwrap().room(room).unwrap().1;
        let vfs = startup.vfs.clone();
        let mut app = App::new();
        memory::install(&mut app, memory::Settings::default());
        let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
        stream.placement_page_jobs = 1;
        app.insert_resource(stream);
        startup.install(&mut app, &world).unwrap();
        let memory = app.world().resource::<memory::Memory>();
        let stream = app.world().resource::<Stream>();
        let request = |stream: &Stream| {
            stream.request_placement_lookup(memory, &world.id, room, &expected.id, u64::MAX)
        };
        let wait_until_finished =
            |task: &crate::stream::placement_lookup::PlacementLookupTicket| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !task.is_finished() {
                    assert!(Instant::now() < deadline, "placement read did not finish");
                    thread::sleep(Duration::from_millis(1));
                }
            };
        let mut old = request(stream).unwrap();
        wait_until_finished(&old);
        let (gpu, host) = memory.allocation_snapshots();
        assert!(host.reserved > 0);
        assert_eq!((gpu.reserved, gpu.mesh, gpu.texture), (0, 0, 0));
        assert!(matches!(
            request(stream),
            Err(PlacementLookupError::JobsFull)
        ));
        let other = Stream::new(vfs, Duration::ZERO);
        assert!(matches!(
            request(&other),
            Err(PlacementLookupError::IndexUnavailable)
        ));

        let replacement = prepare();
        assert_eq!(
            authority,
            replacement.cut.as_ref().unwrap().room(room).unwrap().1
        );
        let world = replacement.world.clone();
        let mut next = App::new();
        next.insert_resource(Stream::new(replacement.vfs.clone(), Duration::ZERO));
        replacement.install(&mut next, &world).unwrap();
        let next_stream = next.world().resource::<Stream>();
        assert!(matches!(
            old.poll(next_stream),
            Some(Err(PlacementLookupError::StaleSnapshot))
        ));
        assert_eq!(memory.allocation_snapshots().1.reserved, 0);

        let entities_before = next.world().entities().len();
        let mut current = request(next_stream).unwrap();
        wait_until_finished(&current);
        let reply = current.poll(next_stream).unwrap().unwrap();
        assert_eq!(reply.authority, authority);
        assert!(
            matches!(reply.result.outcome, mundus_world::PlacementLookupOutcome::Found(row) if row == *expected)
        );
        assert_eq!(reply.result.resources_read, 2);
        assert_eq!(next_stream.requested, 0);
        assert_eq!(next_stream.resident_names().count(), 0);
        assert_eq!(next.world().entities().len(), entities_before);

        let mut limited = App::new();
        memory::install(
            &mut limited,
            memory::Settings {
                host_limit_bytes: Some(NonZeroU64::MIN),
                ..Default::default()
            },
        );
        assert!(matches!(
            next_stream.request_placement_lookup(
                limited.world().resource::<memory::Memory>(),
                &world.id,
                room,
                &expected.id,
                u64::MAX
            ),
            Err(PlacementLookupError::HostBudget { .. })
        ));
    }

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
            selected_rooms(
                &world,
                &Vfs::new(vec![base.clone()]),
                None,
                &[],
                BTreeSet::new()
            )
            .unwrap()
            .is_empty()
        );
        let packed_base = Vfs::new(vec![base.clone()]);
        let room = (world.id.as_str(), "observatory");
        let forest = [Some(("forest node packets", room))];
        assert!(selected_rooms(&world, &packed_base, None, &forest, BTreeSet::new()).is_err());
        let both = [Some(("compact HLOD", room)), forest[0]];
        let selected =
            selected_rooms(&world, &packed_base, Some(budget), &both, BTreeSet::new()).unwrap();
        assert!(selected.keys().map(String::as_str).eq(["observatory"]));
        let mod_only = packed("mod", &[(&overlay_key, "remove")]);
        let mounts = Vfs::new(vec![base.clone(), mod_only]);
        assert!(
            selected_rooms(&world, &mounts, None, &[], BTreeSet::new())
                .unwrap_err()
                .to_string()
                .contains(POLICY_KEY)
        );
        let selected = selected_rooms(&world, &mounts, Some(budget), &[], BTreeSet::new()).unwrap();
        assert!(selected["observatory"].is_empty());
        assert!(!selected.contains_key("courtyard"));
        let coincident = packed("coincident", &[(scene, "new scene"), (&index, "new index")]);
        let mounts = Vfs::new(vec![base.clone(), coincident]);
        assert!(
            selected_rooms(&world, &mounts, Some(budget), &[], BTreeSet::new()).unwrap()["observatory"]
                .contains(&index)
        );
        let body_only = packed("body-only", &[(&body, "orphan")]);
        let mounts = Vfs::new(vec![base, body_only]);
        assert!(
            selected_rooms(&world, &mounts, Some(budget), &[], BTreeSet::new()).unwrap()["observatory"]
                .contains(&body)
        );
    }
}
