//! Opens the records profile before the normal world and resource owners initialize.

use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use mundus_cook::records::installation::InstalledProfile;
use mundus_records::{
    RecordKey, Registry,
    storage::{RecordStore, StorageError, WritablePackage},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{WorldIndex, records_native::SurfaceTable};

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
    pub surfaces: Arc<SurfaceTable>,
    pub editor: Option<editor::records::Workspace>,
    pub game: Option<game_definitions::Panel>,
    store: Arc<RecordStore>,
    registry: Arc<Registry>,
    cache: Option<PathBuf>,
}

impl Prepared {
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
                        .surfaces
                        .base_slots(key)
                        .iter()
                        .map(|&slot| {
                            let binding = &header.record_bases[slot - header.base_objects.len()];
                            json!({"id": binding.id, "slot": slot, "origin": binding.origin})
                        })
                        .collect();
                    let color = self
                        .surfaces
                        .base_slots(key)
                        .first()
                        .and_then(|&slot| self.surfaces.prepared_material(slot, 0))
                        .map(|material| material.surface().color);
                    json!({"key": key, "provider": snapshot.package(winner.provider), "status": "found",
                        "geometry": geometry, "material": object.material.key(), "bindings": bindings,
                        "surface_color": color})
                }
            };
            println!("OBJECT_RECEIPT {receipt}");
        }
        Ok(())
    }

    /// Vegetation startup can supply or retire geometry tiers while preserving
    /// the layer authority. Recheck the surfaces against the final native inputs.
    pub fn reconcile(&mut self, world: &WorldIndex, assets: &Arc<Vfs>) -> io::Result<()> {
        self.surfaces = Arc::new(prepare_surfaces(
            assets,
            world,
            &self.store,
            &self.registry,
            self.cache.as_deref(),
        )?);
        if let Some(editor) = &mut self.editor {
            editor.set_prepared_assets(assets.clone());
        }
        Ok(())
    }
}

pub(super) struct Inputs<'a> {
    pub installed: Option<&'a InstalledProfile>,
    pub installed_records: Option<(RecordStore, u128)>,
    pub portable_cache: Option<&'a Path>,
    pub assets: &'a Arc<Vfs>,
    pub base_mounts: &'a [Mount],
    pub overlay_paths: &'a [PathBuf],
    pub header: &'a WorldIndex,
    pub authoring: bool,
    pub writable: Option<&'a Path>,
    pub weapon_queries: &'a [RecordKey],
    pub input_paths: &'a [&'a Path],
    pub cache_override: Option<&'a Path>,
}

pub(super) fn open(
    inputs: Inputs<'_>,
    current: impl Fn() -> bool,
) -> Result<Option<Prepared>, Box<dyn Error>> {
    let Inputs {
        installed,
        installed_records,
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
    } = inputs;
    crate::startup::require_current(&current)?;
    let (catalog, catalog_open_us) = if let Some((store, elapsed)) = installed_records {
        (Some(store), elapsed)
    } else {
        let profile = with_overlays(base_mounts, overlay_paths)?;
        let started = Instant::now();
        let catalog = if authoring {
            let seed = mundus_cook::records::registry()?;
            RecordStore::open_for_editing(&profile, &seed)?
        } else {
            RecordStore::open(&profile, &Registry::default())?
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
    let base = Arc::new(base);
    let native_started = Instant::now();
    crate::startup::require_current(&current)?;
    if let Some(user_dir) = writable {
        let root = input_paths
            .first()
            .ok_or("missing authoring baseline")?
            .to_path_buf();
        let overlays = overlay_paths.to_vec();
        let installed = installed.map(|profile| (profile.root.clone(), profile.name.clone()));
        let writable = user_dir.to_path_buf();
        let seed = registry.clone();
        let open_profile = move || {
            let context = |error: io::Error| StorageError::Invalid(error.to_string());
            if let Some((root, name)) = &installed {
                let profile = root.read_profile(name).map_err(context)?;
                Ok(Arc::new(
                    profile.open(Some(&writable)).map_err(context)?.records,
                ))
            } else {
                let profile = with_overlays(&[Mount::loose(&root).map_err(context)?], &overlays)
                    .map_err(context)?;
                RecordStore::open_for_editing(&profile, &seed)?
                    .map(Arc::new)
                    .ok_or_else(|| StorageError::Invalid("records profile was removed".into()))
            }
        };
        let id = "mundus.editor".parse()?;
        let editable = if portable_cache.is_some() {
            WritablePackage::open_with_registry(user_dir, id, &registry)?
        } else {
            WritablePackage::open_vfs_overlay(user_dir, id, &registry)?
        };
        let visible = Arc::new(base.with_writable(editable.document(), &registry)?);
        let surfaces = Arc::new(prepare_surfaces(assets, header, &visible, &registry, None)?);
        crate::startup::require_current(&current)?;
        return Ok(Some(Prepared {
            surfaces,
            editor: Some(editor::records::Workspace::new(
                base,
                visible.clone(),
                registry.clone(),
                editable,
                assets.clone(),
                open_profile,
            )),
            game: None,
            store: visible,
            registry,
            cache: None,
        }));
    }

    let cache = match cache_override {
        Some(path) => mundus_cook::hlod::dedicated_output(path, input_paths.iter().copied())?,
        None if portable_cache.is_some() => {
            portable_cache.expect("available").join("RecordsSurfaces")
        }
        None => {
            crate::placement_startup::native_cache_root(input_paths)?.join("records-surfaces-v3")
        }
    };
    let surfaces = Arc::new(prepare_surfaces(
        assets,
        header,
        &base,
        &registry,
        Some(&cache),
    )?);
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
        surfaces,
        editor: None,
        game,
        store: base,
        registry,
        cache: Some(cache),
    }))
}

fn prepare_surfaces(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    registry: &Registry,
    cache: Option<&Path>,
) -> io::Result<SurfaceTable> {
    let started = Instant::now();
    let prepared = mundus_cook::records::prepare_surfaces(assets, world, store, registry, cache)?;
    eprintln!(
        "mundus_records event=native_surfaces status={:?} record_bindings={} texture_dependencies={} elapsed_us={}",
        prepared.status,
        world.record_bases.len(),
        prepared.texture_count,
        started.elapsed().as_micros(),
    );
    Ok(prepared.table)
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

    fn data_only_store(amount: u32, editing: bool) -> (RecordStore, RecordKey) {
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
        let accepted = if editing {
            RecordStore::from_packed_for_editing(source)
        } else {
            RecordStore::from_packed(source)
        }
        .unwrap();
        (accepted, key)
    }

    #[test]
    fn bound_world_requires_definitions_in_standalone_and_installed_profiles() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
        let header = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        for (installed_records, diagnostic) in [
            (None, "records profile is unavailable"),
            (Some((data_only_store(10, false).0, 0)), "mundus.base:0x10"),
        ] {
            let error = open(
                Inputs {
                    installed: None,
                    installed_records,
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
        let (store, key) = data_only_store(10, false);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/alpha-lab");
        let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
        let directory = tempfile::tempdir().unwrap();
        let prepared = open(
            Inputs {
                installed: None,
                installed_records: Some((store, 0)),
                portable_cache: Some(directory.path()),
                assets: &assets,
                base_mounts: &[],
                overlay_paths: &[],
                header: &WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
                authoring: false,
                writable: None,
                weapon_queries: &[],
                input_paths: &[],
                cache_override: None,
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
        let (updated, same_key) = data_only_store(20, false);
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
        let (store, _) = data_only_store(10, true);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/alpha-lab");
        let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        let staged = tempfile::tempdir().unwrap();
        let write_file = |key: &str| mundus_cook::staged_file(staged.path(), key);
        mundus_world::CookOptions {
            placement_pages: true,
        }
        .cook_to(
            |key| source.read(key),
            |key, bytes| std::io::Write::write_all(&mut write_file(key)?, bytes),
            |key, len| source.copy_exact_to(key, len, &mut write_file(key)?),
        )
        .unwrap();

        let packed = tempfile::tempdir().unwrap();
        mundus_vfs::publish(
            &Vfs::new(vec![Mount::loose(staged.path()).unwrap()]),
            packed.path(),
        )
        .unwrap();
        let assets = Arc::new(Vfs::new(vec![Mount::packed(packed.path()).unwrap()]));
        let error = mundus_world::WorldEditor::open_index(|key| assets.read(key))
            .err()
            .expect("packed input must remain outside world authoring");
        assert!(error.to_string().contains("cooked world index"), "{error}");

        let writable = tempfile::tempdir().unwrap();
        let records = open(
            Inputs {
                installed: None,
                installed_records: Some((store, 0)),
                portable_cache: Some(writable.path()),
                assets: &assets,
                base_mounts: &[],
                overlay_paths: &[],
                header: &WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
                authoring: false,
                writable: Some(writable.path()),
                weapon_queries: &[],
                input_paths: &[packed.path()],
                cache_override: None,
            },
            || true,
        )
        .unwrap()
        .unwrap();
        assert!(records.editor.is_some());
        assert!(records.game.is_none());
    }
}
