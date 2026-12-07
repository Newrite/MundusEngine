mod config;
#[cfg(feature = "dlaa")]
mod dlaa;
mod editor;
mod environment;
mod forest_discovery;
mod forest_spatial;
mod forest_startup;
mod forest_tier_startup;
mod forest_view;
mod frame_budget;
mod game_definitions;
mod geometry;
mod grass;
mod launch;
mod local_shadow_motion;
mod main_view;
mod memory;
mod placement_startup;
mod portal;
mod records_host;
mod render;
mod residency;
mod route;
mod rtgi;
mod skin;
mod spawn_capture;
mod startup;
mod startup_coverage;
mod stream;
mod terrain;
#[cfg(test)]
mod test_content;
mod texture;

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::CameraUpdateSystems,
    prelude::*,
    transform::TransformSystems,
    window::ExitCondition,
    winit::WinitPlugin,
};
use bevy_egui::{EguiPlugin, EguiPostUpdateSet, EguiPrimaryContextPass};
use launch::{DEFAULT_PACK, LaunchOptions, Source};
use mundus_world::{NativeWorld, Portal, Pose, Space, WorldIndex};
use std::{
    collections::HashMap,
    error::Error,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[cfg(feature = "allocator-mimalloc")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Resource)]
struct SceneIndex(
    Arc<NativeWorld>,
    HashMap<String, IndexedSpace>,
    Arc<ModelSlots>,
    /// Geometry generation retained by the active placement pages.
    Arc<NativeWorld>,
);

struct ModelSlots {
    textures: HashMap<String, usize>,
    bases: HashMap<String, usize>,
    meshes: HashMap<String, usize>,
    lod_material_profiles: HashMap<(usize, usize), usize>,
}

struct IndexedSpace {
    position: usize,
    portals: Vec<usize>,
}

impl SceneIndex {
    fn new(index: Arc<NativeWorld>) -> Self {
        let mut spaces = HashMap::with_capacity(index.spaces.len());
        for (position, space) in index.spaces.iter().enumerate() {
            spaces.insert(
                space.id.clone(),
                IndexedSpace {
                    position,
                    portals: Vec::new(),
                },
            );
        }
        // Append in world order so candidate and crossing ties keep their original priority.
        for (position, portal) in index.portals.iter().enumerate() {
            for endpoint in [&portal.a, &portal.b] {
                spaces
                    .get_mut(&endpoint.space)
                    .expect("validated portal endpoint")
                    .portals
                    .push(position);
            }
        }
        let mut slots = ModelSlots {
            textures: index
                .textures()
                .iter()
                .enumerate()
                .map(|(i, t)| (t.id.clone(), i))
                .collect(),
            bases: index
                .render_bases()
                .iter()
                .enumerate()
                .map(|(i, b)| (b.id.clone(), i))
                .collect(),
            meshes: index
                .meshes()
                .iter()
                .enumerate()
                .map(|(i, m)| (m.id.clone(), i))
                .collect(),
            lod_material_profiles: HashMap::new(),
        };
        slots.lod_material_profiles = stream::lod_material_profile_ids(&index, &slots);
        Self(index.clone(), spaces, Arc::new(slots), index)
    }

    fn space(&self, id: &str) -> Option<&Space> {
        self.1.get(id).map(|space| &self.0.spaces[space.position])
    }

    fn portals(&self, space: &str) -> impl Iterator<Item = &Portal> {
        self.1
            .get(space)
            .into_iter()
            .flat_map(|space| &space.portals)
            .map(|&position| &self.0.portals[position])
    }
}

#[derive(Resource)]
struct Pilot {
    space: String,
    pose: Pose,
    open: bool,
    crossings: u32,
    blocked: u32,
}

fn transform(pose: Pose) -> Transform {
    Transform::from_translation(Vec3::from_array(pose.translation))
        .with_rotation(Quat::from_array(pose.rotation))
}

fn pose(transform: Transform) -> Pose {
    Pose {
        translation: transform.translation.to_array(),
        rotation: transform.rotation.to_array(),
    }
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == editor::profiles::SELECTOR_PROCESS)
    {
        args.next();
        return editor::profiles::run_selector_process(args);
    }
    let continuation = if args
        .peek()
        .is_some_and(|arg| arg == editor::mod_target::CONTINUE_PROCESS)
    {
        args.next();
        Some(serde_json::from_reader(std::io::stdin().lock())?)
    } else {
        None
    };
    run(args.collect(), continuation)
}

fn run(
    args: Vec<OsString>,
    continuation: Option<editor::mod_target::Continuation>,
) -> Result<AppExit, Box<dyn Error>> {
    let launch_started = Instant::now();
    let Some(mut options) = launch::parse_args(args.iter().cloned())? else {
        launch::print_usage();
        return Ok(AppExit::Success);
    };
    let selected = if let Some(continuation) = &continuation {
        if !options.editor_browse {
            return Err("An Editor continuation requires --editor-browse".into());
        }
        let mut selected = continuation.draft.clone();
        for folder in &continuation.records.folders {
            if !selected.profile.packages.contains(folder) {
                selected.profile.packages.push(folder.clone());
            }
        }
        if let Some(folder) = &continuation.folder
            && !selected.profile.packages.contains(folder)
        {
            selected.profile.packages.push(folder.clone());
        }
        Some(selected)
    } else if options.editor_profile_proof.is_some()
        || (options.editor_browse && !options.headless && options.profile.is_none())
    {
        let root =
            mundus_cook::records::installation::GameRoot::resolve(options.game_root.as_deref())?;
        let Some(selected) =
            editor::profiles::choose(&root, options.editor_profile_proof.as_deref())?
        else {
            return Ok(AppExit::Success);
        };
        Some(selected)
    } else {
        None
    };
    let started = if selected.is_some() {
        Instant::now()
    } else {
        launch_started
    };
    let selected_draft = continuation
        .as_ref()
        .map(|session| session.draft.clone())
        .or_else(|| selected.clone());
    let mut installed = options.installed(selected)?;
    use mundus_cook::records::installation::{ModTarget, ProfileDraft};
    let disk_profile = installed
        .as_ref()
        .filter(|_| options.editor_browse || options.user_dir.is_some())
        .map(|profile| ProfileDraft::open(&profile.root, &profile.name))
        .transpose()?;
    if let Some((selected, disk)) = selected_draft.as_ref().zip(disk_profile.as_ref()) {
        selected.check_disk(disk)?;
    } else if let Some(disk) = &disk_profile {
        installed = Some(disk.installed().clone());
    }
    let browse_draft = selected_draft.or_else(|| {
        installed
            .as_ref()
            .zip(disk_profile.as_ref())
            .map(|(profile, disk)| {
                let mut profile = profile.clone();
                profile
                    .profile
                    .packages
                    .clone_from(&disk.installed().profile.packages);
                editor::profiles::Selection::from_opened(profile, disk)
            })
    });
    let target_directory = continuation
        .as_ref()
        .and_then(|session| session.folder.clone())
        .or_else(|| options.user_dir.clone().filter(|_| installed.is_some()));
    let portable_cache = installed
        .as_ref()
        .map(|profile| profile.root.checked_path(Path::new("Cache")))
        .transpose()?;
    let LaunchOptions {
        headless,
        #[cfg(feature = "render-debug")]
        render_debug,
        pick_pixels,
        game_root: _,
        profile: _,
        mut sources,
        placement_lookups,
        placement_key_lookups,
        placement_lifecycle,
        world_lookup,
        records_overlays,
        object_lookups,
        resource_lookups,
        weapon_lookups,
        records_editor_proof,
        records_cache,
        user_dir,
        editor_browse,
        editor_profile_proof: _,
        editor_mod_proof,
        evidence,
        capture_spawn,
        capture_spawn_fixture,
        capture_spawn_ao,
        capture_spawn_wait_terrain,
        capture_spawn_wait_ray,
        capture_spawn_wait_sun_fog,
        capture_spawn_fixed_environment,
        edit_evidence,
        flight_evidence,
        shadow_atlas_export,
        shadow_atlas_export_staging_bytes,
        shadow_atlas_export_storage_bytes,
        shadow_atlas_export_resident_layers,
        large_edit_evidence,
        authoring_evidence,
        ray_editor_evidence,
        ray_sun_evidence,
        ray_sun_cost,
        lighting_profile_evidence,
        local_shadow_motion_evidence,
        local_shadow_motion_fixture,
        lighting_profile_edit,
        authored_sun_edit,
        authoring_reopen,
        large_edit_mode,
        flight_laps,
        flight_speed,
        flight_span_meters,
        flight_sun_degrees_per_second,
        flight_pitch,
        flight_profile,
        flight_altitude,
        flight_sweep_rise,
        flight_west_hold,
        flight_coverage_control,
        expect_terrain_edit_hold,
        config_path,
        hlod_cache,
        hlod_editor_base,
        hlod_recipe_root,
        overrides,
    } = options;
    let editor_baseline = match (installed.as_ref(), user_dir.as_deref()) {
        (None, Some(directory)) => Some((launch::world_editor_source(&sources)?, directory)),
        _ => None,
    };
    let loose_editor = editor_baseline.is_some();
    let lookup_only =
        world_lookup || !placement_lookups.is_empty() || !placement_key_lookups.is_empty();
    if world_lookup && installed.is_none() {
        return Err(
            "--lookup-world requires an installed profile with a selected World key".into(),
        );
    }
    if records_editor_proof.is_some() && user_dir.is_none() {
        return Err("--records-editor-proof requires --editor".into());
    }
    if records_cache.is_some() && user_dir.is_some() {
        return Err("--records-cache is for packed or loose Game startup".into());
    }
    if !weapon_lookups.is_empty() && (user_dir.is_some() || lookup_only) {
        return Err("--lookup-weapon requires Game startup".into());
    }
    let flight_startup_turn = flight_profile == Some(route::FlightProfile::StartupTurn);
    let timeline = startup::Timeline::new(started, flight_startup_turn);
    if hlod_editor_base.is_some() && (user_dir.is_none() || hlod_cache.is_none()) {
        return Err("--hlod-editor-base requires --editor and --hlod-cache".into());
    }
    if user_dir.is_some()
        && hlod_editor_base.is_none()
        && (hlod_recipe_root.is_some() || hlod_cache.is_some())
    {
        return Err("editor HLOD cache and recipe options require --hlod-editor-base".into());
    }
    if authoring_evidence.is_some() && user_dir.is_none() {
        return Err("--authoring-residency-route requires --editor".into());
    }
    if authoring_reopen && authoring_evidence.is_none() {
        return Err("--authoring-residency-reopen requires --authoring-residency-route".into());
    }
    let package_terrain_route = installed.is_some()
        && edit_evidence
            .as_ref()
            .is_some_and(|dir| dir.join("terrain-steps.json").is_file());
    if edit_evidence.is_some() && user_dir.is_none() && !package_terrain_route {
        return Err("--terrain-edit-route requires --editor".into());
    }
    if expect_terrain_edit_hold && edit_evidence.is_none() {
        return Err("--expect-terrain-edit-hold requires --terrain-edit-route".into());
    }
    if flight_evidence.is_none() && (flight_laps.is_some() || flight_speed.is_some()) {
        return Err("--flight-laps and --flight-speed require --terrain-flight-route".into());
    }
    if large_edit_evidence.is_some() != large_edit_mode.is_some() {
        return Err(
            "--large-terrain-edit-route and --large-terrain-edit-mode must be used together".into(),
        );
    }
    let large_edit_input = if let Some(mode) = large_edit_mode {
        use route::{LargeTerrainEditInput::*, LargeTerrainEditMode::Capture};
        Some(match (sources.as_slice(), user_dir.is_some()) {
            ([Source::Loose(_)], true) => Authoring,
            ([Source::Loose(_)], false) if mode == Capture => CookedLoose,
            ([Source::Packed(_)], false) if mode == Capture => CookedPack,
            _ => {
                return Err(
                    "large terrain edit requires one source and live/held require --editor".into(),
                );
            }
        })
    } else {
        None
    };
    let output = evidence
        .as_deref()
        .or(edit_evidence.as_deref())
        .or(flight_evidence.as_deref())
        .or(large_edit_evidence.as_deref())
        .or(authoring_evidence.as_deref())
        .or(ray_editor_evidence.as_deref());
    let alpha_evidence = output
        .or_else(|| capture_spawn.as_deref().and_then(Path::parent))
        .map(Path::to_path_buf);
    let streaming_evidence = alpha_evidence.as_deref();
    let mut settings = overrides.resolve(
        config_path.as_deref(),
        edit_evidence.is_some() && !package_terrain_route,
        flight_evidence.is_some(),
    )?;
    if capture_spawn_wait_ray.is_some() && settings.ray_irradiance.is_none() {
        return Err("--capture-spawn-wait-ray requires ray_irradiance in the viewer config".into());
    }
    let size = settings.resolution.physical_size();
    if let Some(pixel) = pick_pixels.iter().find(|pixel| !pixel.cmplt(size).all()) {
        return Err(format!("--pick-pixel {pixel} is outside the {size} viewport").into());
    }
    let replay_fixture = continuation
        .as_ref()
        .is_none_or(|entry| !entry.placement_refresh);
    let fixture = capture_spawn_fixture
        .as_deref()
        .filter(|_| replay_fixture)
        .map(spawn_capture::Fixture::read)
        .transpose()?;
    timeline.enter(startup::Stage::EffectiveContent);
    let mut installed_records = None;
    let mut installed_owners = None;
    let mut installed_writable = None;
    let mut installed_record_targets = None;
    let mut editor_target = None;
    let mut installed_placements = Default::default();
    let mut placement_history = None;
    let mut installed_terrain = mundus_cook::terrain_input::EffectiveTerrain::default();
    let mut installed_terrain_editor = None;
    let (mut vfs, mut authored_mounts) = if let Some(profile) = &installed {
        let start = Instant::now();
        let open_profile = |alive: &std::sync::atomic::AtomicBool| {
            let current = || alive.load(std::sync::atomic::Ordering::Acquire);
            startup::require_current(current)?;
            let budget = startup::host_budget(settings.memory);
            let prepared = if editor_browse {
                profile.open_editor_with_budget(target_directory.as_deref(), budget, true)?
            } else {
                profile.open_with_budget(target_directory.as_deref(), budget)?
            };
            startup::require_current(current)?;
            Ok(prepared)
        };
        let prepared = if lookup_only || !object_lookups.is_empty() || !resource_lookups.is_empty()
        {
            open_profile(&std::sync::atomic::AtomicBool::new(true))?
        } else {
            startup::prepare(&timeline, headless, open_profile)?
        };
        if let Some(directory) = target_directory.as_deref() {
            let disk = disk_profile.clone().expect("installed editor disk profile");
            let (target, writable) = ModTarget::open(disk, profile.clone(), directory, &prepared)?;
            editor_target = Some(Arc::new(target));
            installed_writable = Some(writable);
        }
        sources = prepared
            .asset_paths
            .into_iter()
            .map(Source::Packed)
            .collect();
        installed_records = Some((prepared.records, start.elapsed().as_micros()));
        installed_owners = Some(prepared.asset_owners);
        if let Some(continuation) = &continuation {
            prepared
                .records_receipts
                .check_checkpoint(&continuation.records.checkpoint)?;
        }
        if let Some(disk) = disk_profile.as_ref() {
            installed_record_targets = Some(editor::records::InstalledTargets::new(
                disk.clone(),
                profile.clone(),
                prepared.record_targets,
                prepared.records_receipts,
            ));
        }
        installed_placements = prepared.placements;
        placement_history = prepared.placement_history;
        installed_terrain = prepared.terrain;
        installed_terrain_editor = prepared.terrain_editor;
        let mounts = prepared.asset_mounts;
        (Arc::new(mundus_vfs::Vfs::new(mounts.clone())), mounts)
    } else if let Some((source, directory)) = editor_baseline {
        let inputs = launch::open_inputs(&sources)?;
        launch::prepare_world_editor_baseline(source, directory, &inputs.0)?;
        inputs
    } else {
        launch::open_inputs(&sources)?
    };
    if !resource_lookups.is_empty() {
        let inputs = sources
            .iter()
            .map(Source::path)
            .chain(sources.is_empty().then_some(Path::new(DEFAULT_PACK)))
            .chain(records_overlays.iter().map(PathBuf::as_path))
            .collect::<Vec<_>>();
        let cache = match records_cache {
            Some(path) => mundus_cook::hlod::dedicated_output(&path, inputs.iter().copied())?,
            None => portable_cache
                .clone()
                .map(Ok)
                .unwrap_or_else(|| placement_startup::native_cache_root(&inputs))?,
        };
        records_host::inspect_resources(
            installed_records.map(|(records, _)| records),
            installed_owners,
            &authored_mounts,
            &records_overlays,
            &cache.join("RegisteredResources"),
            settings.memory,
            &resource_lookups,
        )?;
        return Ok(AppExit::Success);
    }
    if flight_startup_turn
        && (user_dir.is_some()
            || !vfs.is_packed_snapshot()
            || flight_coverage_control
            || shadow_atlas_export.is_some()
            || settings.startup_coverage
            || settings.flight_settled_startup_capture
            || flight_sun_degrees_per_second.is_some())
    {
        return Err(
            "startup-turn requires a packed game flight without capture, atlas export, or sun controls".into(),
        );
    }
    let (quality, lighting) = config::quality::QualityProfile::open(
        &vfs,
        user_dir.as_deref(),
        settings.lighting_from_config.then_some(settings.lighting),
    )?;
    if capture_spawn_ao && !lighting.ambient_occlusion.enabled {
        return Err("--capture-spawn-ao requires lighting.ambient_occlusion.enabled".into());
    }
    if capture_spawn_wait_sun_fog
        && (!lighting.volumetric_fog.enabled || lighting.volumetric_fog.extinction_per_meter == 0.0)
    {
        return Err(
            "--capture-spawn-wait-sun-fog requires enabled fog with positive extinction".into(),
        );
    }
    let spatial_graph = if let Some(profile) = &installed {
        let project = |alive: &std::sync::atomic::AtomicBool| {
            let current = || alive.load(std::sync::atomic::Ordering::Acquire);
            startup::require_current(current)?;
            let graph = mundus_cook::spatial_graph::project_with_placement_history(
                &vfs,
                installed_owners.as_ref().expect("installed asset owners"),
                &installed_records.as_ref().expect("installed Records").0,
                &profile.profile.world,
                &installed_placements,
                startup::host_budget(settings.memory),
                placement_history.as_ref(),
            )?;
            startup::require_current(current)?;
            Ok(graph)
        };
        Some(if lookup_only || !object_lookups.is_empty() {
            project(&std::sync::atomic::AtomicBool::new(true))?
        } else {
            startup::prepare(&timeline, headless, project)?
        })
    } else {
        None
    };
    let source_header = if let Some(graph) = &spatial_graph {
        Arc::clone(&graph.source_header)
    } else {
        Arc::new(WorldIndex::from_bytes(
            &vfs.read(mundus_world::WORLD_INDEX_KEY)?,
        )?)
    };
    let spatial_header = spatial_graph
        .as_ref()
        .map_or(&source_header, |graph| &graph.header);
    let terrain_roots = terrain::package_material_roots(&installed_terrain, spatial_graph.as_ref());
    let records_input_paths: Vec<_> = sources
        .iter()
        .map(Source::path)
        .chain((installed.is_none() && sources.is_empty()).then_some(Path::new(DEFAULT_PACK)))
        .chain(records_overlays.iter().map(PathBuf::as_path))
        .chain(user_dir.as_deref())
        .collect();
    let prepare_records = |alive: &std::sync::atomic::AtomicBool| {
        records_host::open(
            records_host::Inputs {
                installed_records,
                installed_owners: installed_owners.as_ref(),
                mod_target: editor_target.clone().zip(installed_writable),
                authoring_targets: installed_record_targets,
                carry: continuation
                    .as_ref()
                    .map(|continuation| continuation.records.clone()),
                browse: editor_browse,
                placements: installed_placements,
                terrain_roots,
                portable_cache: portable_cache.as_deref(),
                assets: &vfs,
                base_mounts: &authored_mounts,
                overlay_paths: &records_overlays,
                header: spatial_header,
                authoring: installed.is_none()
                    && sources
                        .iter()
                        .any(|source| matches!(source, Source::Loose(_)))
                    && source_header.representation == mundus_world::WorldRepresentation::Authoring,
                writable: user_dir.as_deref().filter(|_| installed.is_none()),
                weapon_queries: &weapon_lookups,
                input_paths: &records_input_paths,
                cache_override: records_cache.as_deref(),
                memory: settings.memory,
            },
            || alive.load(std::sync::atomic::Ordering::Acquire),
        )
    };
    let mut prepared_records = if !lookup_only
        && object_lookups.is_empty()
        && (installed.is_some()
            || mundus_records::storage::advertised(&vfs)?
            || !records_overlays.is_empty())
    {
        startup::prepare(&timeline, headless, prepare_records)?
    } else {
        prepare_records(&std::sync::atomic::AtomicBool::new(true))?
    };
    if records_editor_proof.is_some()
        && prepared_records
            .as_ref()
            .and_then(|records| records.editor.as_ref())
            .is_none()
    {
        return Err("--records-editor-proof requires an active records profile".into());
    }
    if !object_lookups.is_empty() {
        let records = prepared_records
            .as_ref()
            .ok_or("object lookup requires a Records profile")?;
        records.inspect_objects(&records.header, &object_lookups)?;
        if !lookup_only {
            return Ok(AppExit::Success);
        }
    }
    let catalog = prepared_records
        .as_ref()
        .map(|records| records.catalog.clone())
        .unwrap_or_default();
    let header = if let Some(records) = &prepared_records {
        vfs = Arc::clone(&records.assets);
        Arc::clone(&records.header)
    } else {
        Arc::clone(spatial_header)
    };
    let stock_world = Arc::new(match spatial_graph {
        Some(graph) => {
            NativeWorld::new_with_graph(header, source_header, catalog.clone(), graph.bindings)?
        }
        None => NativeWorld::new_with_source(header, source_header, catalog.clone())?,
    });
    timeline.enter(startup::Stage::TerrainPreparation);
    let (package_terrain_rooms, package_editor) = if installed_terrain.claimed_spaces.is_empty() {
        (Default::default(), None)
    } else {
        let terrain_started = Instant::now();
        let prepare = |alive: &std::sync::atomic::AtomicBool| {
            let current = || alive.load(std::sync::atomic::Ordering::Acquire);
            startup::require_current(current)?;
            let cache = portable_cache
                .as_deref()
                .ok_or("installed terrain cache missing")?;
            let prepared = startup::retry_cache_publication(|| {
                mundus_cook::terrain_prepare::prepare(&vfs, &stock_world, &installed_terrain, cache)
            })?;
            startup::require_current(current)?;
            Ok(prepared)
        };
        let prepared = if lookup_only {
            prepare(&std::sync::atomic::AtomicBool::new(true))?
        } else {
            startup::prepare(&timeline, headless, prepare)?
        };
        vfs = Arc::new(prepared.vfs);
        terrain::report_package_preparation(
            &prepared.stats,
            prepared.pack_path.as_deref(),
            terrain_started.elapsed(),
        );
        terrain::install_package_content(
            &stock_world,
            installed_terrain,
            prepared.layouts,
            editor_target.zip(installed_terrain_editor),
            package_terrain_route,
        )?
    };
    let vegetation_cache = portable_cache.as_deref();
    let vegetation = launch::prepare_vegetation(
        &sources,
        &vfs,
        &stock_world,
        vegetation_cache,
        hlod_editor_base.as_deref(),
        user_dir.as_deref(),
    )?;
    if let Some(mount) = &vegetation.mount {
        authored_mounts.push(mount.clone());
    }
    vfs = vegetation.vfs.clone();
    if let Some(editor) = prepared_records
        .as_mut()
        .and_then(|records| records.editor.as_mut())
    {
        editor.set_prepared_assets(vfs.clone());
    }
    let mut author = if loose_editor {
        Some(launch::open_world_editor(
            user_dir.as_deref().expect("loose editor directory"),
            &vfs,
            |authored| {
                let effective = if let Some(records) = &prepared_records {
                    records
                        .resources
                        .project(authored)
                        .map_err(|source| mundus_world::WorldError::Io {
                            key: mundus_world::WORLD_INDEX_KEY.to_owned(),
                            source,
                        })?
                        .0
                } else {
                    authored.clone()
                };
                Ok(Arc::new(NativeWorld::new_with_source(
                    effective,
                    authored.clone(),
                    catalog.clone(),
                )?))
            },
        )?)
    } else {
        None
    };
    let projected_world = match &author {
        Some(editor) => Arc::new(vegetation.world.with_headers(
            editor.world.index().header().clone(),
            editor.world.index().source_header().clone(),
        )?),
        None => vegetation.world.clone(),
    };
    let texture_retention = config::texture_retention::TextureRetention::open(
        &vfs,
        user_dir.as_deref(),
        settings.texture_retention,
    )?;
    let probe_policy_pack =
        std::env::var_os("MUNDUS_C3_TERRAIN_OMISSION_PROBE_POLICY_PACK").map(PathBuf::from);
    let terrain_omission = config::c3_terrain_omission_enabled(&vfs, probe_policy_pack.as_deref())?;
    if terrain_omission && settings.static_shadow_lod.is_none() {
        return Err("C3 terrain omission requires static_shadow_lod settings".into());
    }
    let mut water_settings = settings
        .exterior_view
        .water
        .filter(|water| water.planar_height_meters.is_some() || water.screen_reflections);
    if let Some(water) = &mut water_settings {
        if author.is_none() {
            water.resolve_compact_planar(&vfs)?;
        } else {
            water.compact_planar = None;
        }
        if water.compact_planar.is_none() {
            water.resolve_planar_mesh_lods(&vfs)?;
        }
    }
    let mut compact_paths = render::shadow_lod::products::Paths {
        authored: sources
            .iter()
            .map(|source| source.path().to_owned())
            .collect(),
        prewarmed: sources
            .iter()
            .rev()
            .filter_map(|source| match source {
                Source::Packed(path) => Some(path.clone()),
                Source::Loose(_) => None,
            })
            .chain(hlod_editor_base.iter().cloned())
            .collect(),
        private_root: hlod_cache.clone().or_else(|| portable_cache.clone()),
    };
    if sources.is_empty() {
        let default_pack = PathBuf::from(DEFAULT_PACK);
        compact_paths.authored.push(default_pack.clone());
        compact_paths.prewarmed.push(default_pack);
    }
    compact_paths.authored.extend(
        user_dir
            .iter()
            .chain(&hlod_editor_base)
            .chain(&hlod_recipe_root)
            .cloned(),
    );
    let prepare_registered_casters = |alive: &std::sync::atomic::AtomicBool| {
        render::shadow_lod::products::prewarm_registered(
            &compact_paths,
            &vfs,
            &projected_world,
            startup::host_budget(settings.memory),
            || alive.load(std::sync::atomic::Ordering::Acquire),
        )
        .map_err(|error| -> Box<dyn Error> {
            format!("preparing compact registered casters: {error}").into()
        })
    };
    let has_registered_meshes = projected_world
        .meshes()
        .iter()
        .any(|mesh| mesh.key.starts_with(mundus_cook::resources::MESH_PREFIX));
    let registered_casters = if lookup_only || !has_registered_meshes {
        None
    } else {
        startup::prepare(&timeline, headless, prepare_registered_casters)?
    };
    let (index, placements, donor, forest, forest_tiers, prepared_forest_casters) =
        if let Some(editor) = &mut author {
            if let (Some(pack), Some(cache)) = (hlod_editor_base.as_deref(), hlod_cache.as_deref())
            {
                let [Source::Loose(source)] = sources.as_slice() else {
                    return Err("--hlod-editor-base requires one loose authoring source".into());
                };
                let authored: Vec<_> = [source.as_path(), pack]
                    .into_iter()
                    .chain(user_dir.as_deref())
                    .chain(hlod_recipe_root.as_deref())
                    .collect();
                let output = mundus_cook::hlod::dedicated_output(cache, authored.iter().copied())?;
                let forest =
                    mundus_cook::hlod::forest_packets::ForestPacketPolicy::read_editor_optional(
                        &vfs,
                        hlod_recipe_root.as_deref(),
                    )?;
                let recipe = match mundus_cook::hlod::HlodCookRecipe::read_overlay(
                    &vfs,
                    hlod_recipe_root.as_deref(),
                    "settings/compact-planar-hlod.json",
                ) {
                    Ok(recipe) => Some(recipe),
                    Err(mundus_world::WorldError::Io { source, .. })
                        if source.kind() == io::ErrorKind::NotFound && forest.is_some() =>
                    {
                        None
                    }
                    Err(error) => return Err(error.into()),
                };
                let forest = forest
                    .map(|policy| {
                        placement_startup::forest_product_store(&output, pack, &authored)
                            .map(|store| (policy, store))
                    })
                    .transpose()?;
                editor.enable_hlod_products(recipe, forest, output)?;
                editor.attach_hlod_base(pack, source, vfs.clone())?;
            }
            timeline.enter(startup::Stage::FarGeometryPreparation);
            timeline.enter(startup::Stage::PlacementPreparation);
            timeline.enter(startup::Stage::CacheValidation);
            timeline.enter(startup::Stage::Generation);
            timeline.enter(startup::Stage::Publication);
            (projected_world.clone(), None, None, None, None, None)
        } else {
            let package_placements = prepared_records
                .as_ref()
                .map(|records| Arc::clone(&records.placements));
            let prepare = |alive: &std::sync::atomic::AtomicBool| -> Result<_, Box<dyn Error>> {
                use mundus_cook::hlod::{
                    forest_packets,
                    forest_preprocess::{ForestPreprocess, ForestPreprocessOptions},
                };
                use mundus_world::hlod::HlodRequest;
                use std::sync::atomic::Ordering;

                let current = || alive.load(Ordering::Acquire);
                let base = if let Some(profile) = &installed {
                    if let Some(index) = projected_world
                        .graph()
                        .and_then(|graph| graph.source_mount())
                    {
                        sources
                            .get(index)
                            .ok_or("selected World header provider is outside the profile")?
                            .path()
                    } else {
                        profile.root.path()
                    }
                } else {
                    sources
                        .first()
                        .map_or(Path::new(DEFAULT_PACK), Source::path)
                };
                let authored: Vec<_> = sources
                    .iter()
                    .map(Source::path)
                    .chain((installed.is_none() && sources.is_empty()).then_some(base))
                    .chain(hlod_recipe_root.as_deref())
                    .collect();
                let policy = water_settings
                    .and_then(|water| water.compact_planar)
                    .map(|p| p.donor_cache);
                if hlod_recipe_root.is_some() && policy.is_none() {
                    return Err(
                        "game --hlod-recipe-root requires a compact donor cache policy".into(),
                    );
                }
                let recipe = policy
                    .map(|_| render::water::cache::read_recipe(&vfs, hlod_recipe_root.as_deref()))
                    .transpose()?;
                let target = recipe.as_ref().map(|recipe| recipe.target()).transpose()?;
                let forest_tiers =
                    mundus_cook::hlod::forest_tiers::ForestTierPolicy::read_optional(&vfs)?;
                let forest =
                    mundus_cook::hlod::forest_packets::ForestPacketPolicy::read_optional(&vfs)?
                        .filter(|policy| {
                            forest_tiers.is_some() || !policy.startup_parents().is_empty()
                        })
                        .map(Arc::new);
                if let Some(tiers) = &forest_tiers {
                    let lower = forest
                        .as_ref()
                        .ok_or("forest tiers require the canonical forest packet policy")?;
                    let target = lower.target();
                    if tiers.scope() != (target.world.as_str(), target.space.as_str()) {
                        return Err(
                            "forest tier and canonical packet policies must select the same room"
                                .into(),
                        );
                    }
                }
                let forest_source = forest.as_ref().map(|policy| {
                    let target = policy.target();
                    placement_startup::ForestStartupInputs {
                        scope: (target.world.as_str(), target.space.as_str()),
                        tiers: forest_tiers.as_ref(),
                        mounts: &authored_mounts,
                    }
                });
                let keyed = package_placements
                    .as_ref()
                    .filter(|effective| !effective.rows.is_empty())
                    .map(|effective| {
                        mundus_cook::placement_projection::project(effective, &projected_world)
                    })
                    .transpose()?;
                let retain_identities_by_id = editor_browse || user_dir.is_some();
                #[cfg(feature = "render-debug")]
                let retain_identities_by_id = retain_identities_by_id || render_debug.wants_id();
                let keyed =
                    keyed
                        .as_ref()
                        .map(|projection| placement_startup::KeyedStartupInputs {
                            projection,
                            memory: settings.memory,
                            retain_identities_by_id,
                        });
                let placements = placement_startup::Startup::prepare_game_with_keys(
                    vfs.clone(),
                    projected_world.clone(),
                    base,
                    &authored,
                    hlod_cache.as_deref().or(portable_cache.as_deref()),
                    target
                        .as_ref()
                        .map(|t| (t.world.as_str(), t.space.as_str())),
                    forest_source,
                    keyed,
                    settings.memory,
                    Some(&timeline),
                    &current,
                )?;
                if lookup_only {
                    return Ok((
                        placements.world.clone(),
                        Some(placements),
                        None,
                        None,
                        None,
                        None,
                    ));
                }
                let effective_world = placements.world.clone();
                if hlod_cache.is_some() && placements.cut.is_none() {
                    return Err(
                        "--hlod-cache requires settings/packed-placements.json in the packed game"
                            .into(),
                    );
                }
                let forest = forest
                    .map(|policy| {
                        placements
                            .forest_products
                            .clone()
                            .ok_or("missing private forest packet store")
                            .map(|output| (policy, output))
                    })
                    .transpose()?;
                if forest_tiers.is_some() && !placements.forest_geometry_ready() {
                    return Err("required forest geometry preparation failed".into());
                }
                let forest_pages = forest
                    .as_ref()
                    .map(|(policy, _)| {
                        placements
                            .cut
                            .as_ref()
                            .and_then(|cut| cut.room(&policy.target().space))
                            .map(|(pages, _)| pages)
                            .ok_or("missing effective forest placement pages")
                    })
                    .transpose()?;
                timeline.enter(startup::Stage::CacheValidation);
                let request = HlodRequest {
                    source_generation: 1,
                    sequence: 1,
                };
                let tiers = forest_tiers.zip(forest.as_ref());
                let preprocess = tiers
                    .as_ref()
                    .zip(forest_pages)
                    .map(|((policy, (lower, output)), pages)| {
                        let canopy = if settings
                            .exterior_view
                            .shadows
                            .and_then(|shadows| shadows.forest_hlod)
                            .is_some()
                        {
                            use mundus_world::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY;
                            match pages.source().0.resource_len(FOREST_CANOPY_RECIPE_KEY) {
                                Ok(_) => true,
                                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                                Err(error) => {
                                    return Err(mundus_world::WorldError::Io {
                                        key: FOREST_CANOPY_RECIPE_KEY.into(),
                                        source: error,
                                    });
                                }
                            }
                        } else {
                            false
                        };
                        ForestPreprocess::validate(
                            pages,
                            lower,
                            policy,
                            output,
                            ForestPreprocessOptions {
                                canopy,
                                visual: true,
                                host_budget_bytes: startup::host_budget(settings.memory),
                                selected: None,
                            },
                            &current,
                        )
                    })
                    .transpose()?;
                timeline.enter(startup::Stage::Generation);
                let donor = if let Some((recipe, policy)) = recipe.zip(policy) {
                    Some(render::water::cache::Startup::prepare(
                        placements.cut.as_ref().ok_or("missing packed donor room")?,
                        recipe,
                        placements
                            .products
                            .as_deref()
                            .ok_or("missing packed donor store")?,
                        policy,
                        &current,
                    )?)
                } else {
                    None
                };
                let prepared_forest_casters = forest
                    .as_ref()
                    .map(|(policy, _)| {
                        render::shadow_lod::products::prewarm_forest(
                            &compact_paths,
                            &placements.vfs,
                            &effective_world,
                            policy.placement_bases(),
                            startup::host_budget(settings.memory),
                            &current,
                        )
                    })
                    .transpose()
                    .map_err(|error| format!("preparing compact forest casters: {error}"))?;
                if let Some(casters) = &prepared_forest_casters {
                    eprintln!(
                        "mundus_startup event=compact_forest_casters stats={:?}",
                        casters.stats()
                    );
                }
                let legacy = forest
                    .as_ref()
                    .zip(forest_pages)
                    .filter(|((policy, _), _)| !policy.startup_parents().is_empty())
                    .map(|((policy, output), pages)| {
                        let report = forest_packets::reconcile_with_retention(
                            pages,
                            policy,
                            policy.startup_parents(),
                            output,
                            request,
                            policy
                                .read_main_view(pages.source().0)?
                                .map(|view| view.parent),
                            &current,
                            &current,
                        )?;
                        Ok::<_, mundus_world::WorldError>((policy.clone(), report))
                    })
                    .transpose()?;
                let forest_tiers = if let Some(preprocess) = preprocess {
                    let report = preprocess.generate_with_publication(request, &current, || {
                        timeline.enter(startup::Stage::Publication);
                    })?;
                    eprintln!(
                        "mundus_startup event=forest_preprocess stats={:?}",
                        report.stats
                    );
                    let prepared = report
                        .prepared
                        .ok_or("forest preprocessing did not seal its products")?;
                    let (policy, (lower, output)) = tiers.expect("validated forest tiers");
                    Some((policy, lower.clone(), output.clone(), prepared))
                } else {
                    timeline.enter(startup::Stage::Publication);
                    None
                };
                Ok((
                    effective_world,
                    Some(placements),
                    donor,
                    legacy,
                    forest_tiers,
                    prepared_forest_casters,
                ))
            };
            if lookup_only {
                prepare(&std::sync::atomic::AtomicBool::new(true))?
            } else {
                startup::prepare(&timeline, headless, prepare)?
            }
        };
    if lookup_only {
        return stream::placement_lookup::probe(
            placements.ok_or("placement lookup requires packed Game startup")?,
            settings.memory,
            settings.placement_page_read_bytes.get(),
            &placement_lookups,
            &placement_key_lookups,
            prepared_records
                .as_ref()
                .map(records_host::Prepared::snapshot),
            world_lookup,
        );
    }
    timeline.enter(startup::Stage::WorldInitialization);
    let vfs = placements
        .as_ref()
        .map(|startup| startup.vfs.clone())
        .unwrap_or(vfs);
    if let Some(lod) = &mut settings.static_shadow_lod
        && let Some(id) = &lod.category
    {
        let categories = mundus_world::LodCategories::read(&index, |key| vfs.read(key))?
            .ok_or("static_shadow_lod requires mounted world LOD categories")?;
        let category = categories
            .category(id)
            .ok_or_else(|| format!("unknown static shadow LOD category {id}"))?;
        lod.mesh_ids = category
            .mesh_slots()
            .iter()
            .map(|&slot| index.meshes()[slot].id.clone())
            .collect();
        if lod
            .paired_mask_indices
            .iter()
            .map(|c| &c.mesh_id)
            .chain(&lod.paired_mask_c2_mesh_ids)
            .chain(&lod.paired_mask_c3_mesh_ids)
            .chain(&lod.paired_mask_mirror_c3_mesh_ids)
            .any(|mesh| !lod.mesh_ids.contains(mesh))
        {
            return Err("paired shadow mesh is outside the mounted shadow category".into());
        }
    }
    if placements
        .as_ref()
        .and_then(|startup| startup.cut.as_ref())
        .and_then(|cut| cut.receipts.get(&index.spawn.space))
        .is_some_and(|room| !room.legacy_index_matches)
    {
        if shadow_atlas_export.is_some() {
            return Err(
                "legacy shadow atlas export cannot use changed effective placement pages".into(),
            );
        }
        if let Some(lod) = &mut settings.static_shadow_lod
            && lod.cooked_restore.take().is_some()
        {
            lod.cooked_c2_restore = None;
            lod.cooked_upload = None;
        }
    }
    let shadow_atlas_export = match (
        shadow_atlas_export,
        shadow_atlas_export_staging_bytes,
        shadow_atlas_export_storage_bytes,
        shadow_atlas_export_resident_layers,
    ) {
        (None, None, None, None) => None,
        (Some(output), Some(staging_bytes), Some(storage_bytes), resident_layers)
            if resident_layers.is_some() != flight_evidence.is_some() && author.is_none()
                && settings.static_shadow_lod.as_ref()
                    .and_then(|policy| policy.cooked_upload)
                    .and_then(|upload| upload.raster)
                    .is_some_and(|raster| raster.receiver.is_none()) =>
        {
            Some(render::shadow_lod::tile_export::Request {
                output, staging_bytes, storage_bytes, resident_layers,
            })
        }
        _ => return Err(
            "offline shadow atlas export needs both byte grants and cooked raster with stock consumers. Choose a flight route or a standalone resident layer allowance".into()
        ),
    };
    let cooked_restore = settings.static_shadow_lod.as_ref().and_then(|policy| {
        let (c3, upload) = policy.cooked_restore.clone().zip(policy.restore_upload())?;
        Some((c3, upload, policy.cooked_c2_restore.clone()))
    });
    let verify_restored_atlas = flight_evidence.is_some();
    if cooked_restore.is_some()
        && (!vfs.is_packed_snapshot() || author.is_some() || shadow_atlas_export.is_some())
    {
        return Err(
            "shadow atlas restore requires an immutable packed world without export or editing"
                .into(),
        );
    }
    let edit_route = edit_evidence
        .as_deref()
        .filter(|_| !package_terrain_route)
        .map(|dir| route::TerrainEditRoute::new(dir, &index, expect_terrain_edit_hold))
        .transpose()?;
    let package_terrain_route = edit_evidence
        .as_deref()
        .filter(|_| package_terrain_route)
        .map(|dir| route::PackageTerrainRoute::new(dir, &index, user_dir.is_some()))
        .transpose()?;
    let authoring_route = authoring_evidence
        .as_deref()
        .map(|dir| route::AuthoringResidencyRoute::new(dir, &index, started, authoring_reopen))
        .transpose()?;
    if flight_profile.is_some_and(route::FlightProfile::is_standing)
        && settings.flight_first_turn_only
    {
        return Err("profiling.flight_first_turn_only requires a moving flight profile".into());
    }
    let flight_route = flight_evidence
        .as_deref()
        .map(|dir| {
            route::TerrainFlightRoute::new(
                dir,
                &vfs,
                &index,
                flight_laps,
                flight_speed,
                flight_profile
                    .unwrap_or_default()
                    .with_pitch(flight_pitch)
                    .with_height(flight_altitude, flight_sweep_rise)
                    .with_span(flight_span_meters)
                    .with_west_hold(flight_west_hold),
                started,
                flight_coverage_control,
            )
            .and_then(|mut route| {
                route.first_turn_only = settings.flight_first_turn_only;
                route.settled_startup_capture = settings.flight_settled_startup_capture;
                route.capture_checkpoints |=
                    settings.startup_coverage || settings.flight_settled_startup_capture;
                route.with_sun_motion(flight_sun_degrees_per_second)
            })
        })
        .transpose()?;
    let large_edit_route = large_edit_evidence
        .as_deref()
        .zip(large_edit_mode.zip(large_edit_input))
        .map(|(dir, (mode, input))| {
            route::LargeTerrainEditRoute::new(dir, &index, mode, input, started)
        })
        .transpose()?;
    let plugins = DefaultPlugins.set(WindowPlugin {
        primary_window: (!headless).then(|| Window {
            title: if editor_browse {
                "Mundus · Editor"
            } else if author.is_some() {
                "Mundus · World editor"
            } else if user_dir.is_some() {
                "Mundus · Records editor"
            } else if large_edit_route.is_some() {
                "Mundus · Terrain edit proof"
            } else if flight_route.is_some() {
                "Mundus · Terrain flight"
            } else {
                "Mundus · Portal lab"
            }
            .into(),
            resolution: settings.resolution,
            present_mode: settings.present_mode,
            ..default()
        }),
        exit_condition: if headless {
            ExitCondition::DontExit
        } else if editor_browse {
            ExitCondition::OnPrimaryClosed
        } else {
            ExitCondition::OnAllClosed
        },
        ..default()
    });
    let plugins = if headless {
        plugins.disable::<WinitPlugin>()
    } else {
        plugins
    };
    let plugins = if settings.ray_irradiance.is_some() {
        plugins.set(rtgi::render_plugin())
    } else {
        plugins
    };
    #[cfg(feature = "tracy")]
    let plugins = plugins.set(bevy::log::LogPlugin {
        enable_tracy: settings.tracy,
        ..default()
    });
    let scene_index = SceneIndex::new(index.clone());
    let mut app = App::new();
    let (texture_memory, mesh_memory) = memory::install(&mut app, settings.memory);
    let terrain_memory = app
        .world()
        .resource::<memory::Memory>()
        .account(memory::Consumer::Terrain, memory::BackingKind::Dedicated);
    #[cfg(not(target_arch = "wasm32"))]
    memory::install_pressure_route(
        &mut app,
        author.is_some(),
        (output.is_some() && flight_route.is_none())
            || capture_spawn.is_some()
            || lighting_profile_evidence.is_some()
            || local_shadow_motion_evidence.is_some()
            || ray_sun_evidence.is_some(),
        flight_route.is_some(),
    )?;
    #[cfg(feature = "dlaa")]
    let plugins = if settings.dlaa {
        app.insert_resource(dlaa::project_id());
        plugins
    } else {
        plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>()
    };
    let mut stream = stream::Stream::new(vfs.clone(), settings.load_delay);
    stream.install_package_terrain(package_terrain_rooms);
    if author.is_none()
        && prepared_records
            .as_ref()
            .is_some_and(|records| records.editor.is_some())
    {
        stream.enable_packed_editor_picking();
        stream.enable_editor_terrain_picking();
    }
    #[cfg(feature = "render-debug")]
    if !editor_browse && render_debug.wants_id() {
        stream.enable_packed_editor_picking();
    }
    stream.initialize_record_texture_versions(scene_index.0.catalog());
    if let Some(editor) = &author {
        editor.configure_forest_source(&mut stream);
    }
    // Offline atlas export and certified cooked restores qualify the complete caster domain.
    stream.require_all_placement_pages = shadow_atlas_export.is_some()
        || settings
            .static_shadow_lod
            .as_ref()
            .is_some_and(|policy| policy.cooked_upload.is_some());
    stream.static_mesh_batch = settings.static_mesh_batch;
    stream.static_mesh_batch_cell_meters = settings.static_mesh_batch_cell_meters;
    stream.static_mesh_batch_spatial_lod = settings.static_mesh_batch_spatial_lod;
    stream.static_mesh_batch_deferred = settings.static_mesh_batch_deferred;
    stream.placement_page_apply_budget =
        std::time::Duration::from_micros(settings.placement_page_apply_budget_us.get());
    stream.placement_page_jobs = settings.placement_page_jobs;
    stream.placement_page_read_bytes = settings.placement_page_read_bytes.get();
    if let Some(dir) = output.filter(|_| settings.static_mesh_batch_spatial_lod) {
        stream.trace_draw_lods(dir)?;
    }
    stream.skin_settings = settings.skin;
    if let (Some(dir), Some(editor)) = (output, &author) {
        std::fs::create_dir_all(dir)?;
        stream.trace_authoring(dir, editor)?;
    }
    app.insert_resource(Pilot {
        space: continuation
            .as_ref()
            .filter(|entry| index.space(&entry.space).is_some())
            .map(|entry| entry.space.clone())
            .unwrap_or_else(|| {
                package_terrain_route.as_ref().map_or_else(
                    || index.spawn.space.clone(),
                    |route| route.space().to_owned(),
                )
            }),
        pose: continuation
            .as_ref()
            .filter(|entry| index.space(&entry.space).is_some())
            .map(|entry| entry.pose)
            .or_else(|| edit_route.as_ref().map(route::TerrainEditRoute::camera))
            .or_else(|| {
                package_terrain_route
                    .as_ref()
                    .map(route::PackageTerrainRoute::camera)
            })
            .or_else(|| flight_route.as_ref().map(route::TerrainFlightRoute::camera))
            .or_else(|| {
                large_edit_route
                    .as_ref()
                    .map(route::LargeTerrainEditRoute::camera)
            })
            .or_else(|| {
                fixture
                    .as_ref()
                    .and_then(spawn_capture::Fixture::initial_pose)
            })
            .unwrap_or(index.spawn.pose),
        open: continuation.as_ref().map_or_else(
            || {
                edit_route.is_none()
                    && package_terrain_route.is_none()
                    && flight_route.is_none()
                    && large_edit_route.is_none()
                    && authoring_route.is_none()
                    && ray_editor_evidence.is_none()
                    && ray_sun_evidence.is_none()
                    && local_shadow_motion_evidence.is_none()
                    && lighting_profile_evidence.is_none()
            },
            |entry| entry.open_portals,
        ),
        crossings: 0,
        blocked: 0,
    })
    .insert_resource(
        texture::TextureStream::new(
            vfs.clone(),
            index.textures(),
            settings.texture,
            settings.texture_read_ahead,
            settings.load_delay,
            streaming_evidence,
        )?
        .with_lod_materials(&scene_index)
        .with_memory(texture_memory),
    )
    .insert_resource(texture_retention)
    .add_systems(
        PostUpdate,
        texture::track_authored_image_changes.after(bevy::asset::AssetEventSystems),
    )
    .insert_resource(
        geometry::MeshStream::for_scene(
            vfs.clone(),
            &scene_index,
            settings.mesh,
            settings.load_delay,
            streaming_evidence.map(|dir| (dir, settings.mesh_attachments)),
        )?
        .with_memory(mesh_memory)
        .with_schedule_budget(settings.mesh_schedule_budget_us)
        .with_main_spatial_middle_lod(settings.main_spatial_middle_lod)
        .with_main_spatial_visual_projection(settings.main_spatial_visual_projection)
        .with_main_forest_distance_lod(settings.main_forest_distance_lod.as_ref())?,
    )
    .insert_resource(
        terrain::TerrainStream::new(
            vfs.clone(),
            settings.terrain,
            settings.terrain_overview,
            settings.terrain_detail_radius_meters,
            settings.load_delay,
            output,
        )?
        .with_memory(terrain_memory)
        .with_coarse_jobs(settings.terrain_coarse_jobs)
        .with_edit_capture_budget(settings.terrain_edit_capture_budget_us)
        .with_residency_budget(settings.terrain_residency_budget_us)
        .with_overview_stall_timeout(settings.terrain_overview_stall_timeout_ms)
        .with_appearance(settings.terrain_colors),
    )
    .insert_resource(settings.exterior_view)
    .insert_resource(quality)
    .insert_resource(lighting)
    .insert_resource(scene_index)
    .insert_resource(stream)
    .add_plugins(plugins);
    if headless {
        if app.get_sub_app(bevy::render::RenderApp).is_none() {
            return Err("could not initialize a GPU renderer for --headless".into());
        }
        app.add_plugins(ScheduleRunnerPlugin::run_loop(std::time::Duration::ZERO));
    }
    let pick_after_capture_ready = replay_fixture && !pick_pixels.is_empty();
    if pick_after_capture_ready {
        app.insert_resource(editor::viewport_pick::ScriptedPicks::new(pick_pixels));
    }
    app.insert_resource(environment::EnvironmentControls {
        scripted_seconds: (output.is_some()
            || lighting_profile_evidence.is_some()
            || capture_spawn_fixed_environment)
            .then_some(0.0),
        ..default()
    })
    .add_plugins(bevy_water::water::material::WaterMaterialPlugin)
    .init_resource::<stream::PlacementDemand>()
    .insert_resource(frame_budget::PublicationBudget::new(
        std::time::Duration::from_micros(
            settings
                .mesh_schedule_budget_us
                .max(settings.placement_page_apply_budget_us)
                .max(settings.terrain_residency_budget_us)
                .get(),
        ),
    ))
    .add_systems(First, frame_budget::begin_publication_frame)
    .add_plugins(render::PortalRenderer)
    .add_systems(
        Update,
        (
            route::drive.run_if(startup::gameplay),
            portal::fly
                .run_if(startup::gameplay)
                .run_if(not(resource_exists::<rtgi::editor_route::Route>))
                .run_if(not(resource_exists::<editor::lighting::proof::Route>))
                .run_if(not(resource_exists::<route::TerrainEditRoute>))
                .run_if(not(resource_exists::<route::PackageTerrainRoute>))
                .run_if(not(resource_exists::<route::AuthoringResidencyRoute>))
                .run_if(not(resource_exists::<route::TerrainFlightRoute>))
                .run_if(not(resource_exists::<route::LargeTerrainEditRoute>))
                .run_if(not(resource_exists::<local_shadow_motion::Route>))
                .run_if(not(resource_exists::<spawn_capture::SpawnCapture>)),
            portal::advance.run_if(startup::gameplay),
            stream::stream_spaces,
            stream::apply_sun_edits,
            skin::animate,
            render::lighting::apply,
            environment::update,
            render::update_views,
            stream::update_placement_demand,
            memory::update,
            texture::update,
            geometry::update,
            terrain::update,
            route::record,
        )
            .chain(),
    )
    .add_systems(
        PostUpdate,
        texture::stage_completed_reads.before(bevy::asset::AssetEventSystems),
    );
    if settings.main_spatial_middle_lod {
        bevy::pbr::install_main_view_mesh_lods(&mut app);
    }
    render::scene_probe::install(&mut app, &vfs)?;
    if let Some(placements) = placements {
        if editor_mod_proof.is_some() {
            for receipt in placements.lookup_receipts() {
                println!("PLACEMENT_STARTUP_ROOM {receipt}");
            }
        }
        let canonical = app.world().resource::<SceneIndex>().3.clone();
        placements.install(&mut app, &canonical)?;
    }
    if let Some((policy, report)) = forest {
        forest_startup::install(&mut app, &vfs, policy, report)?;
    }
    let cull_receivers = settings
        .exterior_view
        .shadows
        .is_some_and(|s| s.c3_receiver_culling);
    if let Some(policy) = settings.exterior_view.shadows.and_then(|s| s.cadence) {
        bevy::pbr::DirectionalCascadeCadence::from(policy).install(&mut app);
        bevy::pbr::DirectionalCasterContent::register_material::<
            bevy_wilderness::streamed::SurfaceMaterial,
        >(&mut app, |surface| {
            Some(
                bevy::pbr::DirectionalShadowMaterial::standard(&surface.base)?
                    .with_image(surface.extension.samples.id()),
            )
        });
    }
    if let Some(lod) = &settings.static_shadow_lod
        && let Some(packet) = &lod.forest_shadow_packet
    {
        if packet.offer && cull_receivers && lod.ordinary_receiver_refinement().is_some() {
            warn!("main C3 receiver refinement retains ownership of the stock caster bins");
        } else {
            forest_view::shadow::install(&mut app, packet.clone())?;
        }
    }
    if let Some(mode) = settings.coarse_visual_retention {
        app.insert_resource(mode);
    }
    app.insert_resource(settings.main_forest_regional_lod);
    if let Some((policy, lower, cache, prepared)) = forest_tiers {
        forest_tier_startup::install(&mut app, &vfs, policy, lower, cache, prepared)?;
        if let Some(spatial) = app
            .world()
            .resource::<forest_tier_startup::ForestTierStartup>()
            .configured_distance_bands()
        {
            let mut metadata = settings
                .main_forest_regional_lod
                .resolve(spatial)
                .metadata(spatial);
            metadata["individual_mesh"] =
                serde_json::json!(settings.main_forest_distance_lod.as_ref());
            info!(target: "mundus_forest_lod", %metadata, "effective forest LOD settings");
            if let Some(folder) = &alpha_evidence {
                std::fs::write(
                    folder.join("forest_lod_settings.json"),
                    serde_json::to_vec_pretty(&metadata)?,
                )?;
            }
        }
        forest_discovery::dispatch::install(&mut app);
        forest_view::runtime::install(&mut app);
        forest_tier_startup::regional::install(&mut app)?;
    } else if hlod_editor_base.is_some() {
        forest_view::runtime::install(&mut app);
        forest_tier_startup::regional::install(&mut app)?;
    }
    stream::local_lights::install(&mut app);
    stream::shadow_visibility::install(&mut app);
    if let Some(policy) = settings.local_spot_shadows {
        render::local_spot_shadows::install(&mut app, policy);
    } else {
        app.add_systems(
            Update,
            render::lighting::volumetric_fog::apply
                .after(render::update_views)
                .before(stream::update_placement_demand),
        );
    }
    if let Some(donor) = donor.and_then(render::water::cache::Startup::finish) {
        app.insert_resource(donor);
    }
    if let Some(water) = water_settings {
        render::water::install(&mut app, water);
    }
    #[cfg(feature = "dlaa")]
    if settings.dlaa {
        app.add_systems(PostStartup, render::enable_dlaa)
            .add_systems(PostUpdate, render::reset_dlaa_on_camera_cut);
        dlaa::observe_resolution::<bevy::anti_alias::dlss::DlssSuperResolutionFeature>(&mut app);
        if capture_spawn.is_some() {
            app.add_plugins(bevy::render::diagnostic::RenderDiagnosticsPlugin);
        }
    }
    app.add_plugins(bevy_wilderness::streamed::StreamedTerrainPlugin);
    if settings
        .exterior_view
        .water
        .is_some_and(|water| water.planar_sealed_terrain_bounds)
    {
        bevy_wilderness::streamed::StreamedTerrainPlugin::enable_planar_bounds(&mut app);
    }
    if cull_receivers || settings.c3_reuse_diagnostics {
        let early = cull_receivers
            && !settings.c3_reuse_diagnostics
            && !terrain_omission
            && shadow_atlas_export.is_none()
            && settings.shadow_mask_bypass_cascade.is_none()
            && settings.ray_irradiance.is_none()
            && !settings
                .exterior_view
                .water
                .is_some_and(|water| water.planar_height_meters.is_some())
            && settings.static_shadow_lod.as_ref().is_none_or(|lod| {
                lod.cooked_upload.is_none()
                    && lod.selected_opaque_c3.is_none()
                    && lod.forest_shadow_packet.is_none()
                    && lod.ordinary_receiver_refinement().is_none()
                    && !lod.has_paired_mask()
            });
        render::gpu_frame_timing::install_c3_receivers(&mut app, cull_receivers, early);
    }
    grass::install(
        &mut app,
        settings.terrain_grass.unwrap_or_default(),
        settings.terrain_detail_radius_meters,
        output.is_some() || capture_spawn.is_some(),
    );
    let restored_atlas = match cooked_restore
        .map(|(config, upload, c2)| {
            let index = app.world().resource::<SceneIndex>().0.clone();
            render::shadow_lod::tile_restore::install(
                &mut app,
                config,
                upload,
                c2,
                &vfs,
                &index,
                !verify_restored_atlas,
            )
        })
        .transpose()
    {
        Ok(atlas) => atlas,
        Err(error) if !verify_restored_atlas => {
            // Installation checks both sidecars before registering either producer.
            warn!(%error, "packed shadow restore unavailable; using ordinary shadow casters");
            if let Some(policy) = &mut settings.static_shadow_lod {
                policy.cooked_restore = None;
                policy.cooked_c2_restore = None;
                policy.cooked_upload = None;
            }
            None
        }
        Err(error) => return Err(error),
    };
    if let Some(policy) = settings.static_shadow_lod {
        render::shadow_lod::install(&mut app, policy, terrain_omission, cull_receivers);
    }
    let shadow_policy = settings.exterior_view.shadows.unwrap_or_default();
    render::shadow_lod::products::install(
        &mut app,
        compact_paths,
        shadow_policy.directional_lod_error_texels,
        prepared_forest_casters,
        registered_casters,
    );
    render::shadow_lod::local::install(&mut app, shadow_policy.local_lod_error_texels);
    if let Some(policy) = shadow_policy.mixed_local_seed {
        memory::install_mixed_local_seeds(&mut app, policy);
    }
    let shadow_atlas_export = shadow_atlas_export
        .map(|request| {
            let index = app.world().resource::<SceneIndex>().0.clone();
            render::shadow_lod::tile_export::install(&mut app, request, &vfs, &index)
        })
        .transpose()?;
    #[cfg(feature = "tracy")]
    if settings.tracy {
        render::turn_probe::install(&mut app);
    }
    if flight_coverage_control {
        app.insert_resource(portal::FlightTerrainCoverageControl);
    }
    if settings.terrain_publish_before_motion && flight_coverage_control {
        app.add_systems(
            Update,
            terrain::publish_before_motion
                .after(portal::fly)
                .after(route::drive_terrain_flight)
                .before(route::sample_flight_guard)
                .before(portal::advance),
        );
    }
    let next_editor = editor::mod_target::Next::default();
    if let Some(records) = prepared_records {
        records.install_records(&mut app);
        if let Some(mut workspace) = records.editor {
            if editor_browse {
                editor::workbench::records_window::install(&mut app);
                editor::workbench::install_layout(
                    &mut app,
                    installed
                        .as_ref()
                        .filter(|_| !headless)
                        .map(|profile| profile.root.clone()),
                );
                app.add_systems(
                    editor::workbench::records_window::RecordsContextPass,
                    (
                        editor::records::detached_panel,
                        editor::mod_target::detached_picker,
                    )
                        .chain(),
                );
                if let Some(history) = placement_history {
                    workspace.install_placement_history(
                        history,
                        continuation
                            .as_ref()
                            .and_then(|entry| entry.records.placement.clone()),
                    );
                }
                let snapshot = workspace.visible();
                let snapshot = snapshot.snapshot();
                let order = snapshot
                    .load_order()
                    .iter()
                    .filter_map(|&symbol| snapshot.package(symbol).cloned())
                    .collect();
                let selection = browse_draft.expect("installed editor draft");
                let active = continuation
                    .as_ref()
                    .and_then(|entry| entry.folder.clone())
                    .zip(workspace.target_id());
                if let Some(key) = continuation.as_ref().and_then(|entry| entry.key.clone()) {
                    workspace.select(key);
                }
                app.insert_resource(next_editor.clone())
                    .insert_resource(editor::records::HostGrant(startup::host_budget(
                        settings.memory,
                    )))
                    .init_resource::<editor::records::PlacementPointer>()
                    .init_resource::<editor::workbench::Tab>()
                    .init_resource::<editor::workbench::CameraInput>()
                    .init_resource::<editor::terrain::ViewportBrush>()
                    .add_systems(
                        Update,
                        editor::workbench::navigate
                            .run_if(startup::gameplay)
                            .after(editor::records::update_placement_preview)
                            .before(portal::fly),
                    )
                    .add_systems(
                        EguiPrimaryContextPass,
                        editor::workbench::camera_input
                            .after(editor::mod_target::panel)
                            .after(editor::records::panel)
                            .after(editor::terrain::browse_tools)
                            .after(editor::terrain::panel),
                    )
                    .add_systems(
                        Update,
                        editor::records::update_placement_preview
                            .after(editor::records::poll)
                            .before(stream::stream_spaces)
                            .before(editor::mod_target::poll),
                    )
                    .add_systems(
                        EguiPrimaryContextPass,
                        editor::records::placement_pointer.after(editor::workbench::camera_input),
                    )
                    .insert_resource(editor::mod_target::Mode::new(
                        disk_profile.expect("installed editor disk profile"),
                        selection,
                        active,
                        order,
                        continuation.as_ref(),
                    ))
                    .add_systems(
                        Update,
                        editor::mod_target::poll
                            .after(editor::records::poll)
                            .after(editor::terrain::poll_save),
                    )
                    .add_systems(
                        EguiPrimaryContextPass,
                        (
                            editor::terrain::browse_tools.after(editor::records::panel),
                            editor::mod_target::panel
                                .before(editor::records::panel)
                                .before(editor::terrain::browse_tools),
                        ),
                    );
            }
            app.insert_resource(workspace)
                .add_systems(Update, editor::records::poll.before(stream::stream_spaces));
            // The scripted terrain capture uses the editing controller without
            // panels covering the terrain samples in the main image.
            if author.is_none() && (package_terrain_route.is_none() || editor_browse) {
                app.add_plugins(EguiPlugin::default())
                    .add_systems(EguiPrimaryContextPass, editor::records::panel);
                install_viewport_picking(&mut app);
            }
        }
        if let Some(panel) = records.game
            && !editor_browse
        {
            app.insert_resource(panel)
                .add_plugins(EguiPlugin::default())
                .add_systems(Update, game_definitions::poll)
                .add_systems(EguiPrimaryContextPass, game_definitions::draw);
        }
    }
    if let Some(editor) = author {
        app.insert_resource(editor);
        if hlod_editor_base.is_some() {
            app.add_systems(Update, editor::poll_hlod.after(stream::stream_spaces));
        }
        if edit_route.is_none()
            && large_edit_route.is_none()
            && authoring_route.is_none()
            && ray_editor_evidence.is_none()
            && lighting_profile_evidence.is_none()
        {
            app.add_plugins(EguiPlugin::default()).add_systems(
                EguiPrimaryContextPass,
                (
                    editor::panel,
                    editor::records::panel,
                    editor::lighting::panel,
                    editor::texture_retention::panel,
                )
                    .chain(),
            );
            if (output.is_none() || flight_evidence.is_some())
                && (capture_spawn.is_none() || pick_after_capture_ready)
                && local_shadow_motion_evidence.is_none()
            {
                install_viewport_picking(&mut app);
            }
        }
    }
    if let Some(editor) = package_editor {
        app.insert_resource(editor)
            .add_systems(Update, editor::terrain::poll_save);
        if package_terrain_route.is_none() {
            if !app.is_plugin_added::<EguiPlugin>() {
                app.add_plugins(EguiPlugin::default());
            }
            app.add_systems(
                EguiPrimaryContextPass,
                editor::terrain::panel
                    .after(editor::mod_target::panel)
                    .after(editor::records::panel)
                    .after(editor::terrain::browse_tools),
            );
        }
    }
    if editor_browse {
        app.configure_sets(
            PostUpdate,
            EguiPostUpdateSet::EndPass
                .after(CameraUpdateSystems)
                .after(TransformSystems::Propagate),
        );
    }
    if let Some(path) = editor_mod_proof {
        editor::mod_target::proof::install(&mut app, path, capture_spawn.is_some())?;
    }
    if let Some(output) = records_editor_proof {
        editor::records::proof::install(&mut app, output)?;
    }
    if let Some(ray) = settings.ray_irradiance {
        rtgi::install(&mut app, vfs.clone(), ray);
    }
    if let Some(dir) = ray_sun_evidence {
        rtgi::sun_route::install(&mut app, dir, ray_sun_cost, headless)?;
    }
    if let Some((dir, fixture)) = local_shadow_motion_evidence.zip(local_shadow_motion_fixture) {
        local_shadow_motion::install(&mut app, dir, &fixture)?;
    }
    if let Some(dir) = ray_editor_evidence {
        rtgi::editor_route::install(&mut app, dir, user_dir.as_deref(), vfs.clone())?;
    }
    if let Some(dir) = lighting_profile_evidence {
        use editor::lighting::proof::Mode;
        let mode = if authored_sun_edit {
            Mode::SunEdit
        } else if lighting_profile_edit {
            Mode::QualityEdit
        } else {
            Mode::Observe
        };
        editor::lighting::proof::install(&mut app, dir, mode)?;
    }
    if let Some(route) = edit_route {
        app.insert_resource(route)
            .add_systems(Update, route::record_terrain_edit.after(route::record));
    }
    if let Some(route) = package_terrain_route {
        app.insert_resource(route)
            .add_systems(Update, route::record_package_terrain.after(route::record));
    }
    if let Some(route) = authoring_route {
        app.insert_resource(route).add_systems(
            Update,
            route::record_authoring_residency.after(route::record),
        );
    }
    if let Some(route) = flight_route {
        if flight_startup_turn {
            app.add_systems(
                Update,
                route::observe_startup_turn
                    .run_if(startup::gameplay)
                    .after(portal::advance)
                    .before(stream::stream_spaces),
            );
        }
        if flight_sun_degrees_per_second.is_some_and(|speed| speed != 0.) {
            app.add_systems(
                Update,
                route::drive_flight_sun
                    .run_if(startup::gameplay)
                    .after(portal::advance)
                    .before(stream::stream_spaces),
            );
        }
        if settings.startup_coverage {
            startup_coverage::install(
                &mut app,
                route.startup_coverage_path(),
                route.material_witness().cloned(),
            );
        } else if route.material_witness().is_some() {
            return Err("receiver material_witness requires profiling.startup_coverage".into());
        }
        app.insert_resource(route).add_systems(
            Update,
            (
                route::drive_terrain_flight
                    .after(route::drive)
                    .before(portal::advance),
                route::sample_flight_guard
                    .after(route::drive_terrain_flight)
                    .before(portal::advance),
                route::record_terrain_flight.after(terrain::update),
            )
                .run_if(startup::gameplay),
        );
    }
    if let Some(route) = large_edit_route {
        app.insert_resource(route).add_systems(
            Update,
            (
                route::drive_large_terrain_edit
                    .after(route::drive)
                    .before(portal::advance),
                route::record_large_terrain_edit.after(route::record),
            ),
        );
    }
    if let Some(dir) = evidence {
        use bevy::render::diagnostic::RenderDiagnosticsPlugin;

        app.insert_resource(route::Route::new(dir)?);
        if !app.is_plugin_added::<RenderDiagnosticsPlugin>() {
            app.add_plugins(RenderDiagnosticsPlugin);
        }
        if app.world().resource::<SceneIndex>().0.id == "portal-lab" {
            route::install_render_proof(&mut app);
        }
    }
    app.init_resource::<portal::Motion>();
    let gpu_writer = if settings.gpu_frame_timing {
        let directory = flight_evidence
            .as_deref()
            .ok_or("missing GPU timing flight directory")?;
        Some(render::gpu_frame_timing::install(
            &mut app,
            directory,
            settings.shadow_cascade_diagnostics,
            settings.c3_reuse_diagnostics,
            settings.shadow_mask_bypass_cascade,
            settings.camera_geometry_workload,
        )?)
    } else {
        None
    };
    if settings.atmosphere_diffuse_filter == config::AtmosphereDiffuseFilter::Sh2 {
        app.add_plugins(bevy::pbr::AtmosphereDiffuseShPlugin);
    }
    if settings.atmosphere_lut_reuse {
        app.add_plugins(bevy::pbr::AtmosphereLutReusePlugin);
    }
    if settings.atmosphere_stable_aerial_rays {
        app.add_plugins(bevy::pbr::AtmosphereStableAerialRaysPlugin);
    }
    if settings.atmosphere_environment_reuse {
        app.sub_app_mut(bevy::render::RenderApp)
            .init_resource::<bevy::pbr::AtmosphereEnvironmentReuse>();
    }
    let atmosphere_proof = if let Some(row) = settings.atmosphere_diffuse_proof_row {
        let directory = flight_evidence
            .as_ref()
            .ok_or("missing atmosphere proof flight directory")?;
        Some(render::atmosphere_proof::install(
            &mut app,
            directory,
            row.get(),
        ))
    } else {
        None
    };
    let pass_writer = if settings.gpu_pass_rows {
        let directory = flight_evidence
            .as_deref()
            .ok_or("missing pass timing flight directory")?;
        Some(render::gpu_frame_timing::pass_rows::install(
            &mut app, directory,
        )?)
    } else {
        None
    };
    let memory_writer = if settings.lighting_allocator {
        let directory = flight_evidence
            .as_deref()
            .ok_or("missing memory evidence directory")?;
        Some(render::gpu_frame_timing::pass_rows::memory::install(
            &mut app, directory,
        )?)
    } else {
        None
    };
    let shadow_fragment_proof = render::shadow_fragment_proof::install(
        &mut app,
        alpha_evidence.as_deref(),
        settings.gpu_frame_timing || settings.gpu_pass_rows,
    )?;
    let alpha_mask_proof = render::alpha_mask_proof::install(
        &mut app,
        alpha_evidence.as_deref(),
        settings.gpu_frame_timing || settings.gpu_pass_rows,
    )?;
    #[cfg(feature = "render-debug")]
    render::diagnostics::install(
        &mut app,
        render_debug,
        installed
            .as_ref()
            .filter(|_| editor_browse)
            .map(|profile| {
                profile
                    .root
                    .checked_path(Path::new("Screenshots/render-debug"))
            })
            .transpose()?,
    );
    let captured = capture_spawn.map(|path| {
        spawn_capture::install(
            &mut app,
            path,
            capture_spawn_ao,
            capture_spawn_wait_terrain,
            capture_spawn_wait_ray,
            capture_spawn_wait_sun_fog,
            fixture,
        )
    });
    if user_dir.is_none() && !settings.startup_coverage {
        startup::install(&mut app, timeline, headless);
    }
    if let Some(key) = placement_lifecycle {
        stream::placement_lookup::lifecycle::install(
            &mut app,
            key,
            settings.placement_page_read_bytes.get(),
            editor_browse,
        )?;
    }
    if headless {
        // Native RenderPlugin makes the adapter/device ready during plugin build.
        // Finalize it before validating the offscreen allocation and running any schedules.
        app.finish();
    }
    let output = main_view::MainViewOutput::new(app.world_mut(), headless, size)?;
    app.insert_resource(output);
    if headless {
        app.cleanup();
    }
    let exit = app.run();
    if exit == AppExit::Success
        && let Some(next) = next_editor.take()?
    {
        return editor::mod_target::Next::launch(next, &args, headless);
    }
    if exit == AppExit::Success
        && captured.is_some_and(|complete| !complete.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Err("viewer exited before saving the spawn capture".into());
    }
    if let Some(writer) = gpu_writer {
        writer.join().map_err(|_| "GPU timing writer panicked")??;
    }
    if let Some(writer) = pass_writer {
        writer.join().map_err(|_| "GPU pass writer panicked")??;
    }
    if let Some(writer) = memory_writer {
        writer
            .join()
            .map_err(|_| "lighting memory writer panicked")??;
    }
    if let Some(proof) = atmosphere_proof {
        proof.save()?;
    }
    if let Some(proof) = shadow_fragment_proof {
        proof.save()?;
    }
    if let Some(proof) = alpha_mask_proof {
        proof.save()?;
    }
    if let Some(export) = shadow_atlas_export {
        export.finish("viewer exited before publishing the shadow atlas export")?;
    }
    if verify_restored_atlas && let Some((primary, c2)) = restored_atlas {
        primary.finish("viewer exited before publishing the restored shadow atlas")?;
        if let Some(c2) = c2 {
            c2.finish("viewer exited before publishing the restored primary C2 atlas")?;
        }
    }
    Ok(exit)
}

fn install_viewport_picking(app: &mut App) {
    render::viewport_depth::install_placement(app);
    render::selection_outline::install(app);
    app.add_systems(
        PostUpdate,
        editor::viewport_pick::pick
            .after(CameraUpdateSystems)
            .after(TransformSystems::Propagate)
            .after(EguiPostUpdateSet::ProcessOutput),
    );
    app.add_systems(
        PostUpdate,
        editor::selection_outline::update.after(editor::viewport_pick::pick),
    );
}
