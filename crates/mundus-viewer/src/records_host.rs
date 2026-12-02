//! Opens the records profile before the normal world and resource owners initialize.

use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use mundus_records::{
    RecordKey, Registry,
    storage::{RecordStore, WritablePackage},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{WORLD_INDEX_KEY, WorldIndex, records_native::SurfaceTable};

use crate::{editor, game_definitions};

pub(super) struct Prepared {
    pub surfaces: Arc<SurfaceTable>,
    pub editor: Option<editor::records::Workspace>,
    pub game: Option<game_definitions::Panel>,
    store: Arc<RecordStore>,
    registry: Arc<Registry>,
    cache: Option<PathBuf>,
}

impl Prepared {
    /// Vegetation startup can supply or retire geometry tiers while preserving
    /// the layer authority. Recheck the surfaces against the final native inputs.
    pub fn reconcile(&mut self, world: &WorldIndex, assets: &Vfs) -> io::Result<()> {
        self.surfaces = Arc::new(prepare_surfaces(
            assets,
            world,
            &self.store,
            &self.registry,
            self.cache.as_deref(),
        )?);
        if let Some(game) = &mut self.game {
            game.replace_surfaces(self.surfaces.clone());
        }
        Ok(())
    }
}

pub(super) struct Inputs<'a> {
    pub assets: &'a Arc<Vfs>,
    pub base_mounts: &'a [Mount],
    pub overlay_paths: &'a [PathBuf],
    pub author: Option<(&'a WorldIndex, &'a Path)>,
    pub weapon_queries: &'a [RecordKey],
    pub input_paths: &'a [&'a Path],
    pub cache_override: Option<&'a Path>,
}

pub(super) fn open(
    inputs: Inputs<'_>,
    host_budget: impl FnOnce() -> u64,
    current: impl Fn() -> bool,
) -> Result<Option<Prepared>, Box<dyn Error>> {
    let Inputs {
        assets,
        base_mounts,
        overlay_paths,
        author,
        weapon_queries,
        input_paths,
        cache_override,
    } = inputs;
    crate::startup::require_current(&current)?;
    let profile = with_overlays(base_mounts, overlay_paths)?;
    let started = Instant::now();
    let catalog = if author.is_some() {
        let registry = mundus_cook::records::registry()?;
        RecordStore::open_for_editing(&profile, &registry)?.map(|store| (registry, store))
    } else {
        mundus_cook::records::open_catalog(&profile)?
    };
    let Some((registry, base)) = catalog else {
        if !overlay_paths.is_empty() || !weapon_queries.is_empty() {
            return Err("records profile is unavailable in the supplied mounts".into());
        }
        return Ok(None);
    };
    let catalog_open_us = started.elapsed().as_micros();
    let registry = Arc::new(registry);
    let base = Arc::new(base);
    let native_started = Instant::now();
    crate::startup::require_current(&current)?;
    if let Some((canonical, user_dir)) = author {
        let root = input_paths
            .first()
            .ok_or("missing authoring baseline")?
            .to_path_buf();
        let overlays = overlay_paths.to_vec();
        let open_profile = move || with_overlays(&[Mount::loose(&root)?], &overlays);
        let editable = WritablePackage::open(user_dir, "mundus.editor".parse()?)?;
        let visible = Arc::new(base.with_writable(editable.document(), &registry)?);
        let surfaces = Arc::new(prepare_surfaces(
            assets, canonical, &visible, &registry, None,
        )?);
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

    let canonical = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY)?)?;
    let cache = match cache_override {
        Some(path) => mundus_cook::hlod::dedicated_output(path, input_paths.iter().copied())?,
        None => {
            crate::placement_startup::native_cache_root(input_paths)?.join("records-surfaces-v1")
        }
    };
    let surfaces = Arc::new(prepare_surfaces(
        assets,
        &canonical,
        &base,
        &registry,
        Some(&cache),
    )?);
    let native_prepare_us = native_started.elapsed().as_micros();
    crate::startup::require_current(&current)?;
    let game = game_definitions::Panel::open(
        base.clone(),
        registry.clone(),
        surfaces.clone(),
        weapon_queries,
        game_definitions::StartupReceipt {
            catalog_open_us,
            native_prepare_us,
            host_budget_bytes: host_budget(),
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
        "mundus_records event=native_surfaces status={:?} texture_dependencies={} elapsed_us={}",
        prepared.status,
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
