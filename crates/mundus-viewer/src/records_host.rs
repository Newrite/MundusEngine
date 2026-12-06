//! Opens the records profile before the normal world and resource owners initialize.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use mundus_cook::{
    placement_input::EffectivePlacements,
    records::installation::{InstalledProfile, ModTarget, RecordsCheckpoint},
    resources,
};
use mundus_records::{
    PackageId, RecordKey, Registry,
    storage::{RecordStore, StorageError, WritablePackage},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    WorldIndex,
    records_native::{NativeCatalog, ResourceBindings},
};

use crate::{editor, game_definitions};

/// The accepted definitions generation remains resident independently of room and UI lifetime.
#[derive(bevy::prelude::Resource)]
pub(crate) struct SessionRecords(Arc<RecordStore>);

impl SessionRecords {
    /// A reader that spans a publication can retain a single complete generation.
    pub(crate) fn current(&self) -> Arc<RecordStore> {
        Arc::clone(&self.0)
    }

    pub(crate) fn publish(&mut self, store: Arc<RecordStore>) {
        self.0 = store;
    }
}
pub(super) struct Prepared {
    pub catalog: Arc<NativeCatalog>,
    pub header: Arc<WorldIndex>,
    pub assets: Arc<Vfs>,
    pub resources: Arc<resources::PreparedResources>,
    pub placements: Arc<EffectivePlacements>,
    pub editor: Option<editor::records::Workspace>,
    pub game: Option<game_definitions::Panel>,
    store: Arc<RecordStore>,
}

impl Prepared {
    pub(super) fn snapshot(&self) -> &mundus_records::Snapshot {
        self.store.snapshot()
    }

    pub(super) fn install_records(&self, app: &mut bevy::prelude::App) {
        app.insert_resource(SessionRecords(self.store.clone()));
    }

    pub fn inspect_objects(
        &self,
        header: &WorldIndex,
        keys: &[RecordKey],
    ) -> Result<(), Box<dyn Error>> {
        use mundus_records::Lookup;
        use mundus_world::{
            Primitive,
            records_native::{ObjectDefinition, ObjectGeometry},
        };
        use serde_json::json;

        for key in keys {
            let snapshot = self.store.snapshot();
            let receipt = match snapshot.outcome(key) {
                Lookup::Missing => json!({"key": key, "status": "missing"}),
                Lookup::Removed(winner) => json!({
                    "key": key, "status": "removed", "provider": snapshot.package(winner.provider)
                }),
                Lookup::Found(winner) => {
                    let view = self.store.view_winner(winner)?;
                    let object = ObjectDefinition::project(view)?;
                    let geometry = match object.geometry {
                        ObjectGeometry::Mesh { key } => json!({"kind": "mesh", "mesh": key}),
                        ObjectGeometry::Model { model } => {
                            json!({"kind": "model", "model": model.key()})
                        }
                        ObjectGeometry::Primitive { primitive } => match primitive {
                            Primitive::Box { size } => json!({"kind": "box", "sizeMeters": size}),
                            Primitive::Sphere { radius } => {
                                json!({"kind": "sphere", "radiusMeters": radius})
                            }
                            Primitive::Cylinder { radius, height } => {
                                json!({"kind": "cylinder", "radiusMeters": radius, "heightMeters": height})
                            }
                        },
                    };
                    let bindings: Vec<_> = self
                        .catalog
                        .base_slots(key)
                        .iter()
                        .map(|&slot| {
                            let binding = &header.record_bases[slot];
                            json!({"id": binding.id, "slot": slot, "origin": binding.origin})
                        })
                        .collect();
                    let base = self.catalog.base_slots(key).first();
                    let color = base
                        .and_then(|&slot| self.catalog.prepared_material(slot, 0))
                        .map(|material| material.surface().color);
                    let draw_parts = base.map(|&base| {
                        self.catalog.stock_draw_parts(base).iter().enumerate().map(|(index, part)| {
                            json!({
                                "slot": self.catalog.draw_slot_name(base, index),
                                "geometry": part.geometry,
                                "color": part.color,
                                "alpha": part.alpha,
                                "base_color_texture": part.base_color_texture,
                                "normal_texture": part.normal_texture,
                                "metallic_roughness_texture": part.metallic_roughness_texture,
                            })
                        }).collect::<Vec<_>>()
                    }).unwrap_or_default();
                    json!({"key": key, "provider": snapshot.package(winner.provider), "status": "found",
                        "geometry": geometry, "material": object.material.map(|material| material.key()), "bindings": bindings,
                        "surface_color": color, "draw_parts": draw_parts})
                }
            };
            println!("OBJECT_RECEIPT {receipt}");
        }
        Ok(())
    }
}

pub(crate) type Providers = BTreeMap<PackageId, Range<usize>>;

pub(super) fn inspect_resources(
    installed: Option<RecordStore>,
    installed_owners: Option<Providers>,
    mounts: &[Mount],
    overlay_paths: &[PathBuf],
    cache: &Path,
    memory: crate::memory::Settings,
    keys: &[RecordKey],
) -> Result<(), Box<dyn Error>> {
    use mundus_records::Lookup;
    use mundus_world::records_native::IMAGE_SCHEMA;
    use serde_json::json;

    let source = with_overlays(mounts, overlay_paths)?;
    let store = match installed {
        Some(store) => store,
        None => {
            let registry = mundus_cook::records::registry()?;
            RecordStore::open_for_editing(&source, &registry)?
                .ok_or("resource lookup needs an accepted Records profile")?
        }
    };
    let owners = installed_owners.unwrap_or_else(|| authored_owners(&store));
    let resources = prepare_resources(&source, &owners, &store, cache, memory)?;
    let snapshot = store.snapshot();
    for key in keys {
        let output = match snapshot.outcome(key) {
            Lookup::Found(winner) => match resources.selections().get(key) {
                Some(selection) => json!({
                    "key": key, "status": "found", "schema": winner.schema,
                    "record_provider": snapshot.package(winner.provider),
                    "file_provider": selection.source.provider,
                    "source": selection.source.path,
                    "source_bytes": selection.source.fingerprint.len,
                    "source_digest": blake3::Hash::from_bytes(selection.source.fingerprint.digest).to_hex().to_string(),
                    "prepared_payload": selection.prepared_payload,
                    "prepared_slots": selection.prepared_slots,
                }),
                None if winner.schema.as_str() == IMAGE_SCHEMA => {
                    let view = store.view_winner(winner)?;
                    let payload = view
                        .fields()
                        .get("payload")
                        .and_then(|field| field.as_str());
                    json!({
                        "key": key, "status": "precompiled", "schema": winner.schema,
                        "record_provider": snapshot.package(winner.provider), "prepared_payload": payload,
                    })
                }
                None => json!({
                    "key": key, "status": "unsupported_type", "schema": winner.schema,
                    "record_provider": snapshot.package(winner.provider),
                }),
            },
            Lookup::Removed(winner) => json!({
                "key": key, "status": "removed", "record_provider": snapshot.package(winner.provider),
            }),
            Lookup::Missing => json!({"key": key, "status": "missing"}),
        };
        println!("RESOURCE_RECEIPT {output}");
    }
    Ok(())
}

fn authored_owners(store: &RecordStore) -> Providers {
    store
        .authored_mounts()
        .iter()
        .map(|(id, &index)| (id.clone(), index..index + 1))
        .collect()
}

pub(super) struct Inputs<'a> {
    pub installed_records: Option<(RecordStore, u128)>,
    pub installed_owners: Option<&'a Providers>,
    pub mod_target: Option<(Arc<ModTarget>, WritablePackage)>,
    pub authoring_targets: Option<editor::records::InstalledTargets>,
    pub carry: Option<editor::records::Carry>,
    pub browse: bool,
    pub placements: EffectivePlacements,
    pub terrain_roots: BTreeSet<RecordKey>,
    pub portable_cache: Option<&'a Path>,
    pub assets: &'a Arc<Vfs>,
    pub base_mounts: &'a [Mount],
    pub overlay_paths: &'a [PathBuf],
    pub header: &'a Arc<WorldIndex>,
    pub authoring: bool,
    pub writable: Option<&'a Path>,
    pub weapon_queries: &'a [RecordKey],
    pub input_paths: &'a [&'a Path],
    pub cache_override: Option<&'a Path>,
    pub memory: crate::memory::Settings,
}

/// Check a selector draft through the installed Game's resource and native catalogue path.
pub(super) fn validate_installed_selection(profile: &InstalledProfile) -> io::Result<()> {
    validate_installed_continuation(profile, None)
}

pub(super) fn validate_installed_continuation(
    profile: &InstalledProfile,
    carry: Option<&RecordsCheckpoint>,
) -> io::Result<()> {
    let portable_cache = profile.root.checked_path(Path::new("Cache"))?;
    let config_path = profile
        .profile
        .config
        .as_deref()
        .map(|path| profile.root.checked_path(path))
        .transpose()?;
    let settings = crate::config::Overrides::default()
        .resolve(config_path.as_deref(), false, false)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let budget = crate::startup::host_budget(settings.memory);
    let started = Instant::now();
    let prepared = if carry.is_some() {
        profile.open_editor_with_budget(None, budget, false)?
    } else {
        profile.open_with_budget(None, budget)?
    };
    if let Some(carry) = carry {
        prepared.records_receipts.check_checkpoint(carry)?;
    }
    let catalog_open_us = started.elapsed().as_micros();
    let assets = Arc::new(Vfs::new(prepared.asset_mounts));
    let graph = mundus_cook::spatial_graph::project(
        &assets,
        &prepared.asset_owners,
        &prepared.records,
        &profile.profile.world,
        &prepared.placements,
        budget,
    )
    .map_err(io::Error::other)?;
    let terrain_roots = crate::terrain::package_material_roots(&prepared.terrain, Some(&graph));

    open(
        Inputs {
            installed_records: Some((prepared.records, catalog_open_us)),
            installed_owners: Some(&prepared.asset_owners),
            mod_target: None,
            authoring_targets: None,
            carry: None,
            browse: false,
            placements: prepared.placements,
            terrain_roots,
            portable_cache: Some(&portable_cache),
            assets: &assets,
            base_mounts: &[],
            overlay_paths: &[],
            header: &graph.header,
            authoring: false,
            writable: None,
            weapon_queries: &[],
            input_paths: &[],
            cache_override: None,
            memory: settings.memory,
        },
        || true,
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}

pub(super) fn open(
    inputs: Inputs<'_>,
    current: impl Fn() -> bool,
) -> Result<Option<Prepared>, Box<dyn Error>> {
    let Inputs {
        installed_records,
        installed_owners,
        mod_target,
        authoring_targets,
        carry,
        browse,
        placements,
        terrain_roots,
        portable_cache,
        assets,
        base_mounts,
        overlay_paths,
        header,
        authoring,
        writable,
        weapon_queries,
        input_paths,
        cache_override,
        memory,
    } = inputs;
    crate::startup::require_current(&current)?;
    let profile = installed_records
        .is_none()
        .then(|| with_overlays(base_mounts, overlay_paths))
        .transpose()?;
    let (catalog, catalog_open_us) = if let Some((store, elapsed)) = installed_records {
        (Some(store), elapsed)
    } else {
        let profile = profile.as_ref().expect("detached Records profile");
        let started = Instant::now();
        let catalog = if authoring {
            let seed = mundus_cook::records::registry()?;
            RecordStore::open_for_editing(profile, &seed)?
        } else {
            RecordStore::open_for_editing(profile, &Registry::default())?
        };
        (catalog, started.elapsed().as_micros())
    };
    let Some(base) = catalog else {
        if !header.record_bases.is_empty()
            || !overlay_paths.is_empty()
            || !weapon_queries.is_empty()
        {
            return Err("records profile is unavailable in the supplied mounts".into());
        }
        return Ok(None);
    };
    let registry = base.shared_registry();
    let cache = match cache_override {
        Some(path) => mundus_cook::hlod::dedicated_output(path, input_paths.iter().copied())?,
        None if portable_cache.is_some() => {
            portable_cache.expect("available").join("RecordsSurfaces")
        }
        None => crate::placement_startup::native_cache_root(input_paths)?.join("records-native-v4"),
    };
    let resource_cache = if cache_override.is_some() {
        cache.join("RegisteredResources")
    } else {
        cache.with_file_name("RegisteredResources")
    };
    let mut resource_source = Arc::clone(assets);
    if let Some(profile) = profile
        && !overlay_paths.is_empty()
    {
        resource_source = Arc::new(profile);
    }
    let mut owners = installed_owners
        .cloned()
        .unwrap_or_else(|| authored_owners(&base));
    let native_started = Instant::now();
    crate::startup::require_current(&current)?;
    if browse || writable.is_some() || mod_target.is_some() {
        let base = Arc::new(base);
        let mut editor = if let Some((target, editable)) = mod_target {
            editor::records::Workspace::installed(base.clone(), editable, target, assets.clone())
        } else if let Some(user_dir) = writable {
            let root = input_paths
                .first()
                .ok_or("missing authoring baseline")?
                .to_path_buf();
            let overlays = overlay_paths.to_vec();
            let seed = registry.clone();
            let id = "mundus.editor".parse()?;
            let editable = WritablePackage::open_vfs_overlay(user_dir, id, &registry)?;
            let visible = Arc::new(base.with_writable(editable.document(), &registry)?);
            let next = resource_source.authored_layers().count();
            resource_source =
                Arc::new(resource_source.with_authored_mount(Mount::loose(user_dir)?));
            owners.insert(editable.document().id.clone(), next..next + 1);
            editor::records::Workspace::new(
                base,
                visible,
                registry.clone(),
                editable,
                assets.clone(),
                move || {
                    let context = |error: io::Error| StorageError::Invalid(error.to_string());
                    let source = with_overlays(&[Mount::loose(&root).map_err(context)?], &overlays)
                        .map_err(context)?;
                    RecordStore::open_for_editing(&source, &seed)?
                        .map(Arc::new)
                        .ok_or_else(|| StorageError::Invalid("records profile was removed".into()))
                },
            )
        } else {
            editor::records::Workspace::viewing(base, assets.clone())
        };
        editor.configure_installed(authoring_targets);
        if let Some(carry) = carry {
            editor.restore(carry).map_err(io::Error::other)?;
        }
        let visible = editor.visible();
        let resources = Arc::new(prepare_resources(
            &resource_source,
            &owners,
            &visible,
            &resource_cache,
            memory,
        )?);
        let (effective_header, mut bindings) = resources.project(header)?;
        bindings.terrain_materials = terrain_roots;
        let effective_assets = Arc::new(resources.mount(assets)?);
        let catalog = prepare_catalog(
            &effective_assets,
            &effective_header,
            &visible,
            Some(&cache),
            &bindings,
        )?;
        crate::startup::require_current(&current)?;
        if !weapon_queries.is_empty() {
            game_definitions::Panel::open(
                &visible,
                weapon_queries,
                game_definitions::StartupReceipt {
                    catalog_open_us,
                    native_prepare_us: native_started.elapsed().as_micros(),
                },
                &current,
            )?;
        }
        editor.set_prepared_assets(effective_assets.clone());
        editor.set_resource_inputs(editor::records::ResourceInputs {
            header: Arc::clone(header),
            assets: resource_source,
            owners,
            cache: resource_cache,
            bindings: Arc::new(bindings),
            resources: resources.clone(),
            memory,
        });
        return Ok(Some(Prepared {
            catalog,
            header: effective_header,
            assets: effective_assets,
            resources,
            placements: Arc::new(placements),
            editor: Some(editor),
            game: None,
            store: visible,
        }));
    }

    let mut base = base;
    let resources = Arc::new(prepare_resources(
        &resource_source,
        &owners,
        &base,
        &resource_cache,
        memory,
    )?);
    let (effective_header, mut bindings) = resources.project(header)?;
    bindings.terrain_materials = terrain_roots;
    let effective_assets = Arc::new(resources.mount(assets)?);
    let catalog = prepare_catalog(
        &effective_assets,
        &effective_header,
        &base,
        Some(&cache),
        &bindings,
    )?;
    base.release_sources();
    let native_prepare_us = native_started.elapsed().as_micros();
    crate::startup::require_current(&current)?;
    let game = game_definitions::Panel::open(
        &base,
        weapon_queries,
        game_definitions::StartupReceipt {
            catalog_open_us,
            native_prepare_us,
        },
        &current,
    )?;
    crate::startup::require_current(&current)?;
    Ok(Some(Prepared {
        catalog,
        header: effective_header,
        assets: effective_assets,
        resources,
        placements: Arc::new(placements),
        editor: None,
        game,
        store: Arc::new(base),
    }))
}

fn prepare_resources(
    source: &Vfs,
    owners: &Providers,
    store: &RecordStore,
    cache: &Path,
    memory: crate::memory::Settings,
) -> io::Result<resources::PreparedResources> {
    let start = Instant::now();
    let resources = resources::prepare_with_budget(
        source,
        owners,
        store,
        cache,
        crate::startup::host_budget(memory),
    )?;
    let stats = resources.stats();
    eprintln!(
        "mundus_startup event=registered_resources model_metadata_built={} model_metadata_reused={} model_geometry_built={} model_geometry_reused={} image_mips_built={} image_mips_reused={} packed_payloads_written={} packed_bytes_written={} source_fingerprint_read_bytes={} source_decode_read_bytes={} cache_receipt_read_bytes={} elapsed_us={}",
        stats.model_metadata.built,
        stats.model_metadata.reused,
        stats.model_geometry.built,
        stats.model_geometry.reused,
        stats.image_mips.built,
        stats.image_mips.reused,
        stats.packed_payloads_written,
        stats.packed_bytes_written,
        stats.source_fingerprint_read_bytes,
        stats.source_decode_read_bytes,
        stats.cache_receipt_read_bytes,
        start.elapsed().as_micros(),
    );
    Ok(resources)
}

fn prepare_catalog(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    cache: Option<&Path>,
    bindings: &ResourceBindings,
) -> io::Result<Arc<NativeCatalog>> {
    let started = Instant::now();
    let prepared = mundus_cook::records::prepare_catalog_with_resources(
        assets, world, store, cache, bindings,
    )?;
    eprintln!(
        "mundus_records event=native_surfaces status={:?} record_bindings={} texture_dependencies={} elapsed_us={}",
        prepared.status,
        world.record_bases.len(),
        prepared.texture_count,
        started.elapsed().as_micros(),
    );
    Ok(prepared.catalog)
}

fn with_overlays(base: &[Mount], overlays: &[PathBuf]) -> io::Result<Vfs> {
    let mut mounts = base.to_vec();
    for path in overlays {
        let mount = match Mount::packed(path) {
            Ok(mount) => mount,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Mount::loose(path)?,
            Err(error) => return Err(error),
        };
        mounts.push(mount);
    }
    Ok(Vfs::new(mounts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_records::{
        Operation, mrec, parse_schema_file,
        storage::{OperationDocument, PackageDocument},
    };
    use mundus_world::WORLD_INDEX_KEY;

    fn data_only_store(amount: u32) -> (RecordStore, RecordKey) {
        let mut package = PackageDocument::empty("test.session".parse().unwrap());
        let schema_text = r#"
record "test.session.definition" 1 {
    field 1 "amount" "u32"
}
"#;
        let (schemas, imports) = parse_schema_file(&package.id, schema_text).unwrap();
        let mut registry = Registry::new();
        registry.register(schemas[0].clone()).unwrap();
        let key = package.allocate_key().unwrap();
        package.records.push(OperationDocument {
            key: key.clone(),
            schema: schemas[0].id.clone(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(serde_json::json!({ "amount": amount })),
        });
        let bytes = mrec::encode(&package, &schemas, &imports, &registry).unwrap();
        let source = vec![("Session.mrec".into(), bytes)];
        let accepted = RecordStore::from_packed(source).unwrap();
        (accepted, key)
    }

    #[test]
    fn bound_world_requires_definitions_in_standalone_and_installed_profiles() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
        let header =
            Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let directory = tempfile::tempdir().unwrap();
        let missing = header.record_bases.first().unwrap().definition.to_string();
        for (installed_records, diagnostic) in [
            (None, "records profile is unavailable"),
            (Some((data_only_store(10).0, 0)), missing.as_str()),
        ] {
            let error = open(
                Inputs {
                    installed_records,
                    installed_owners: None,
                    mod_target: None,
                    authoring_targets: None,
                    carry: None,
                    browse: false,
                    placements: Default::default(),
                    terrain_roots: Default::default(),
                    portable_cache: Some(directory.path()),
                    assets: &assets,
                    base_mounts: &[],
                    overlay_paths: &[],
                    header: &header,
                    authoring: false,
                    writable: None,
                    weapon_queries: &[],
                    input_paths: &[],
                    cache_override: None,
                    memory: Default::default(),
                },
                || true,
            )
            .err()
            .expect("world bindings require an accepted definition");
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }

    #[test]
    fn host_keeps_data_only_definitions_without_a_weapon_panel() {
        let (store, key) = data_only_store(10);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/alpha-lab");
        let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
        let directory = tempfile::tempdir().unwrap();
        let mut header = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        header.record_bases.clear();
        let header = Arc::new(header);
        let prepared = open(
            Inputs {
                installed_records: Some((store, 0)),
                installed_owners: None,
                mod_target: None,
                authoring_targets: None,
                carry: None,
                browse: false,
                placements: Default::default(),
                terrain_roots: Default::default(),
                portable_cache: Some(directory.path()),
                assets: &assets,
                base_mounts: &[],
                overlay_paths: &[],
                header: &header,
                authoring: false,
                writable: None,
                weapon_queries: &[],
                input_paths: &[],
                cache_override: None,
                memory: Default::default(),
            },
            || true,
        )
        .unwrap()
        .unwrap();
        assert!(prepared.game.is_none());
        let mut app = bevy::prelude::App::new();
        prepared.install_records(&mut app);
        drop(prepared);

        let previous = app.world().resource::<SessionRecords>().current();
        let old_fields = previous.view(&key).unwrap().fields();
        let amount = old_fields.field_handle("amount").unwrap();
        assert_eq!(
            old_fields.field(&amount).unwrap().unwrap().as_u32(),
            Some(10)
        );
        let (updated, same_key) = data_only_store(20);
        assert_eq!(key, same_key);
        app.world_mut()
            .resource_mut::<SessionRecords>()
            .publish(Arc::new(updated));
        let current = app.world().resource::<SessionRecords>().current();
        let new_fields = current.view(&key).unwrap().fields();
        assert_eq!(new_fields.get("amount").unwrap().as_u32(), Some(20));
        assert!(new_fields.field(&amount).is_err());
        assert_eq!(
            old_fields.field(&amount).unwrap().unwrap().as_u32(),
            Some(10)
        );
    }
    #[test]
    fn packed_world_opens_records_workspace_independently_of_world_authoring() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/alpha-lab");
        let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        let registry = mundus_game::registry().unwrap();
        let store = RecordStore::open_for_cooking(&source, &registry)
            .unwrap()
            .unwrap();
        let staged = tempfile::tempdir().unwrap();
        let write_file = |key: &str| mundus_cook::staged_file(staged.path(), key);
        mundus_world::CookOptions {
            placement_pages: true,
        }
        .cook_to_with_catalog(
            |key| source.read(key),
            |key, bytes| std::io::Write::write_all(&mut write_file(key)?, bytes),
            |key, len| source.copy_exact_to(key, len, &mut write_file(key)?),
            |header| {
                NativeCatalog::build(header, &store, &source, None)
                    .map(Arc::new)
                    .map_err(mundus_world::WorldError::Invalid)
            },
        )
        .unwrap();

        store.stage(store.registry(), staged.path()).unwrap();
        let packed = tempfile::tempdir().unwrap();
        mundus_vfs::publish(
            &Vfs::new(vec![Mount::loose(staged.path()).unwrap()]),
            packed.path(),
        )
        .unwrap();
        let assets = Arc::new(Vfs::new(vec![Mount::packed(packed.path()).unwrap()]));
        let error = mundus_world::WorldEditor::open_index_with_catalog(
            |key| assets.read(key),
            |header| {
                NativeCatalog::build(header, &store, &assets, None)
                    .map(Arc::new)
                    .map_err(mundus_world::WorldError::Invalid)
            },
        )
        .err()
        .expect("packed input must remain outside world authoring");
        assert!(error.to_string().contains("cooked world index"), "{error}");

        let writable = tempfile::tempdir().unwrap();
        let records = open(
            Inputs {
                installed_records: Some((store, 0)),
                installed_owners: None,
                mod_target: None,
                authoring_targets: None,
                carry: None,
                browse: false,
                placements: Default::default(),
                terrain_roots: Default::default(),
                portable_cache: Some(writable.path()),
                assets: &assets,
                base_mounts: &[],
                overlay_paths: &[],
                header: &Arc::new(
                    WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
                ),
                authoring: false,
                writable: Some(writable.path()),
                weapon_queries: &[],
                input_paths: &[packed.path()],
                cache_override: None,
                memory: Default::default(),
            },
            || true,
        )
        .unwrap()
        .unwrap();
        assert!(records.editor.is_some());
        assert!(records.game.is_none());
    }
}
