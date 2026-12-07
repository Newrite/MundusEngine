use crate::editor::profiles::Selection;
use crate::{config, editor, route, spawn_capture};
use mundus_cook::records::installation::{DEFAULT_PROFILE, GameRoot, InstalledProfile};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{NativeWorld, USER_LAYER_KEY, WorldEditor, WorldIndex};
use std::{
    collections::BTreeSet,
    error::Error,
    ffi::OsString,
    fs, io,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) const DEFAULT_PACK: &str = "local-data/portal-lab";

const USAGE: &str = r#"mundus-viewer --game-root DIR [--profile Default] [--editor Data/Mods/Editor]
mundus-viewer --editor-browse [--game-root DIR]
mundus-viewer [--loose DIR | --pack DIR]... [--route OUTPUT_DIR | --terrain-flight-route OUTPUT_DIR]
mundus-viewer --loose AUTHORING_DIR --editor USER_DIR [--route OUTPUT_DIR | --terrain-flight-route OUTPUT_DIR | --terrain-edit-route OUTPUT_DIR | --ray-editor-route OUTPUT_DIR]
Use --ray-sun-cost-route OUTPUT_DIR to measure held packed RT sun and reference arms.
Use --ray-sun-route OUTPUT_DIR with the packed RT sun segment fixture to verify hardware blocker, clear and live source withdrawal.
Use --lighting-profile-route OUTPUT_DIR to verify the applied Portal Lab lighting profile. Add --lighting-profile-edit with a fresh --editor USER_DIR to save a custom profile. Add --authored-sun-edit with --editor to verify the authored sun edit, undo, redo and save.
Use --capture-spawn PNG to save one GPU frame at the authored spawn and exit. Add --capture-spawn-wait-terrain to require settled, visible fine terrain and the confirmed overview. Add --capture-spawn-wait-ray to require GPU evidence for the current ray irradiance generation. Use --capture-spawn-wait-ray-volume to require a bound coverage volume. Use --capture-spawn-wait-sun-fog to require a completed sun volumetric fog GPU span. Add --capture-spawn-fixed-environment to hold authored water waves at time zero.
Use --capture-spawn-fixture PATH with --capture-spawn for an optional settled camera path and linear HDR controls.
Use --capture-spawn-ao FILE to save pre-lighting ambient visibility. This capture requires enabled ambient occlusion.
Use --flight-laps N and --flight-speed UNITS_PER_SECOND to configure --terrain-flight-route (defaults: 2 laps, 8 units/s outbound, 25% faster returning).
Use --flight-profile straight|sweep|valley-still|sea-still|snap-turn|startup-turn with --terrain-flight-route (default straight). Sweep turns left and right and varies altitude along the same path. Valley-still and sea-still hold west or east for eight seconds at the eastern endpoint. Snap-turn alternates six eight-second views starting west. Startup-turn faces west at launch, turns east after the loaded-frame handoff and holds for three seconds. Standing profiles take no speed or lap count. Use --flight-west-hold-seconds N to extend only the west-facing snap-turn holds.
Use --flight-span-meters METERS to center a shorter moving flight inside the full route (at least one terrain page wide).
Use --flight-coverage-control for the terrain-pressure fixture with confirmed coarse coverage and held screenshot checkpoints.
Use --flight-sun-degrees-per-second RATE to sweep the mounted sun azimuth after startup. A signed rate rotates the sun; zero records the unchanged authored sun. Both write flight_sun.csv.
Use --flight-pitch DEGREES to set the pitch center (-90 < DEGREES < 90, positive looks up, defaults: straight about -58, sweep -12, standing -4).
Use --flight-altitude METERS to set the route's baseline world height inside the room. With sweep, --flight-sweep-rise METERS overrides the peak rise, which must fit under the room ceiling (default up to 40 m).
Use --expect-terrain-edit-hold with --terrain-edit-route to require a GPU budget hold.
Use --large-terrain-edit-route OUTPUT_DIR --large-terrain-edit-mode live|held|capture with the original terrain corpus. Live and held require --editor USER_DIR. Capture accepts authoring, cooked loose, or packed inputs.
Use --authoring-residency-route OUTPUT_DIR with --editor to exercise room loading and editing. Add --authoring-residency-reopen to verify a saved layer.
Use --lookup-placement SPACE/ID with packed inputs to print one JSON result per occurrence before loading any room.
Use --lookup-placement-key PACKAGE:0xID to resolve an installed placement and its winning provider before room admission.
Use --lookup-world to print the selected installed spatial graph and prepared room receipts before room admission.
Use --placement-lifecycle PACKAGE:0xID to observe lookup before streaming and after eviction in the running Game or Editor.
Use --records-overlay DIR to add an ordered loose or packed records-only package. The editor keeps one --loose world baseline.
Use --records-cache DIR to choose a private surface preparation cache outside the authored inputs.
Use --lookup-object PACKAGE:0xID to inspect the accepted visual definition and its local bindings before room admission and exit.
Use --lookup-resource PACKAGE:0xID to inspect the accepted Model or Image source without opening a world.
Use --lookup-weapon PACKAGE:0xID to print a RECORDS_RECEIPT before loading a room, then continue normal startup.
Press F10 in Game to open the weapon definitions panel when a records profile is active.
Use --headless for GPU rendering to an offscreen image. In Editor with --capture-spawn, repeat --pick-pixel X,Y to select physical pixels.
All modes accept --config PATH, --tracy, --load-delay-ms N, --resolution WxH, --texture-read-bytes N, --mesh-read-bytes N, --terrain-gpu-bytes N, --terrain-read-bytes N, --terrain-overview-gpu-bytes N and --terrain-overview-read-bytes N.
CLI settings override individual fields in the JSON config.
WASD move, Q/E descend/ascend, right drag to look, Shift to sprint, O toggles the portal."#;

pub(super) enum Source {
    Loose(PathBuf),
    Packed(PathBuf),
}

impl Source {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Loose(path) | Self::Packed(path) => path,
        }
    }

    fn mount(&self) -> io::Result<Mount> {
        match self {
            Self::Loose(path) => Mount::loose(path),
            Self::Packed(path) => Mount::packed(path),
        }
    }
}

pub(super) fn open_inputs(sources: &[Source]) -> io::Result<(Arc<Vfs>, Vec<Mount>)> {
    let mut mounts = sources
        .iter()
        .map(Source::mount)
        .collect::<io::Result<Vec<_>>>()?;
    if mounts.is_empty() {
        mounts.push(Mount::packed(Path::new(DEFAULT_PACK))?);
    }
    Ok((Arc::new(Vfs::new(mounts.clone())), mounts))
}

pub(super) fn world_editor_source(sources: &[Source]) -> Result<&Path, Box<dyn Error>> {
    let [Source::Loose(source)] = sources else {
        return Err(
            "editor requires exactly one --loose AUTHORING_DIR as its original baseline".into(),
        );
    };
    Ok(source)
}

pub(super) fn prepare_world_editor_baseline(
    source: &Path,
    directory: &Path,
    assets: &Vfs,
) -> Result<(), Box<dyn Error>> {
    match assets.resource_len(USER_LAYER_KEY) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => return Err("authoring source already contains a user layer; use separate authoring and edit directories".into()),
    }
    match directory.canonicalize() {
        Ok(directory) if source.canonicalize()? == directory => {
            return Err(
                "authoring source and writable user layer must be separate directories".into(),
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Quality settings and Records can open the writable mount during effective content.
    fs::create_dir_all(directory)?;
    Ok(())
}

pub(super) fn open_world_editor(
    directory: &Path,
    assets: &Vfs,
    project: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, mundus_world::WorldError>,
) -> Result<editor::Editor, Box<dyn Error>> {
    let user = Vfs::new(vec![Mount::loose(directory)?]);
    let world = WorldEditor::open_index_with_world(
        |key| {
            if key == USER_LAYER_KEY {
                user.read(key)
            } else {
                assets.read(key)
            }
        },
        project,
    )?;
    Ok(editor::Editor::new(world, directory.to_owned()))
}

pub(super) struct PreparedVegetation {
    pub(super) vfs: Arc<Vfs>,
    pub(super) world: Arc<NativeWorld>,
    pub(super) mount: Option<Mount>,
}

pub(super) fn prepare_vegetation(
    sources: &[Source],
    vfs: &Arc<Vfs>,
    stock: &Arc<NativeWorld>,
    portable_cache: Option<&Path>,
    seed: Option<&Path>,
    user: Option<&Path>,
) -> Result<PreparedVegetation, Box<dyn Error>> {
    use mundus_cook::mesh::vegetation;
    if let Some(world) = vegetation::open(vfs, stock)? {
        return Ok(PreparedVegetation {
            vfs: vfs.clone(),
            world,
            mount: None,
        });
    }
    let cache = match portable_cache {
        Some(path) => path.to_owned(),
        None => {
            let inputs = sources
                .iter()
                .map(Source::path)
                .chain(user)
                .chain(seed)
                .collect::<Vec<_>>();
            crate::placement_startup::native_cache_root(&inputs)?
        }
    };
    fs::create_dir_all(&cache)?;
    let digest = vegetation::selection_key(vfs, stock)?;
    let pack = cache
        .join("vegetation-publications")
        .join(blake3::Hash::from_bytes(digest).to_hex().as_str());
    let open = |mount: Mount| -> Result<Option<PreparedVegetation>, Box<dyn Error>> {
        let private = Vfs::new(vec![mount.clone()]);
        let Some(world) = vegetation::open_with_products(vfs, &private, stock)? else {
            return Ok(None);
        };
        if !vegetation_publication_matches(&private, &world)? {
            return Ok(None);
        }
        Ok(Some(PreparedVegetation {
            vfs: Arc::new(vfs.with_authored_mount(mount.clone())),
            world,
            mount: Some(mount),
        }))
    };
    match Mount::packed(&pack) {
        Ok(mount) => {
            if let Some(ready) = open(mount)? {
                return Ok(ready);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let stage = tempfile::Builder::new()
        .prefix("native-vegetation-")
        .tempdir_in(&cache)?;
    let mut product_cache = mundus_cook::cache::ProductCache::open(cache.join("vegetation-lods"))?;
    if let Some(seed) = seed {
        product_cache = product_cache.with_seed(seed.join(".cook-cache"));
    }
    vegetation::prepare(vfs, stock, stage.path(), Some(&mut product_cache))?;
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(stage.path())?]), &pack)?;
    open(Mount::packed(&pack)?)?
        .ok_or_else(|| "prepared vegetation inputs changed during publication".into())
}

fn vegetation_publication_matches(private: &Vfs, world: &NativeWorld) -> io::Result<bool> {
    let derived: BTreeSet<_> = world.meshes()[world.header().meshes.len()..]
        .iter()
        .map(|mesh| mesh.key.as_str())
        .chain(
            world.textures()[world.header().textures.len()..]
                .iter()
                .map(|texture| texture.key.as_str()),
        )
        .chain(std::iter::once(mundus_cook::mesh::vegetation::CATALOG_KEY))
        .collect();
    let keys = private.keys()?;
    Ok(keys.iter().map(String::as_str).eq(derived))
}

#[derive(Default)]
pub(super) struct LaunchOptions {
    pub(super) headless: bool,
    #[cfg(feature = "render-debug")]
    pub(super) render_debug: crate::render::diagnostics::Launch,
    pub(super) pick_pixels: Vec<bevy::math::UVec2>,
    pub(super) game_root: Option<PathBuf>,
    pub(super) profile: Option<String>,
    pub(super) sources: Vec<Source>,
    pub(super) placement_lookups: Vec<(String, String)>,
    pub(super) placement_key_lookups: Vec<mundus_records::PlacementKey>,
    pub(super) world_lookup: bool,
    pub(super) placement_lifecycle: Option<mundus_records::PlacementKey>,
    pub(super) records_overlays: Vec<PathBuf>,
    pub(super) object_lookups: Vec<mundus_records::RecordKey>,
    pub(super) resource_lookups: Vec<mundus_records::RecordKey>,
    pub(super) weapon_lookups: Vec<mundus_records::RecordKey>,
    pub(super) records_editor_proof: Option<PathBuf>,
    pub(super) records_cache: Option<PathBuf>,
    pub(super) user_dir: Option<PathBuf>,
    pub(super) editor_browse: bool,
    pub(super) editor_profile_proof: Option<PathBuf>,
    pub(super) editor_mod_proof: Option<PathBuf>,
    pub(super) evidence: Option<PathBuf>,
    pub(super) capture_spawn: Option<PathBuf>,
    pub(super) capture_spawn_fixture: Option<PathBuf>,
    pub(super) capture_spawn_ao: bool,
    pub(super) capture_spawn_wait_terrain: bool,
    pub(super) capture_spawn_wait_ray: Option<spawn_capture::RayWait>,
    pub(super) capture_spawn_wait_sun_fog: bool,
    pub(super) capture_spawn_fixed_environment: bool,
    pub(super) edit_evidence: Option<PathBuf>,
    pub(super) flight_evidence: Option<PathBuf>,
    pub(super) shadow_atlas_export: Option<PathBuf>,
    pub(super) shadow_atlas_export_staging_bytes: Option<std::num::NonZeroU64>,
    pub(super) shadow_atlas_export_storage_bytes: Option<std::num::NonZeroU64>,
    pub(super) shadow_atlas_export_resident_layers: Option<std::num::NonZeroU32>,
    pub(super) large_edit_evidence: Option<PathBuf>,
    pub(super) authoring_evidence: Option<PathBuf>,
    pub(super) ray_editor_evidence: Option<PathBuf>,
    pub(super) ray_sun_evidence: Option<PathBuf>,
    pub(super) ray_sun_cost: bool,
    pub(super) lighting_profile_evidence: Option<PathBuf>,
    pub(super) local_shadow_motion_evidence: Option<PathBuf>,
    pub(super) local_shadow_motion_fixture: Option<PathBuf>,
    pub(super) lighting_profile_edit: bool,
    pub(super) authored_sun_edit: bool,
    pub(super) authoring_reopen: bool,
    pub(super) large_edit_mode: Option<route::LargeTerrainEditMode>,
    pub(super) flight_laps: Option<NonZeroU16>,
    pub(super) flight_speed: Option<f32>,
    pub(super) flight_span_meters: Option<f64>,
    pub(super) flight_sun_degrees_per_second: Option<f32>,
    pub(super) flight_pitch: Option<route::FlightPitch>,
    pub(super) flight_profile: Option<route::FlightProfile>,
    pub(super) flight_altitude: Option<f32>,
    pub(super) flight_sweep_rise: Option<f32>,
    pub(super) flight_west_hold: Option<route::FlightWestHold>,
    pub(super) flight_coverage_control: bool,
    pub(super) expect_terrain_edit_hold: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) hlod_cache: Option<PathBuf>,
    pub(super) hlod_editor_base: Option<PathBuf>,
    pub(super) hlod_recipe_root: Option<PathBuf>,
    pub(super) overrides: config::Overrides,
}

impl LaunchOptions {
    /// Installed launches resolve everything relative to the executable or an explicit GameRoot.
    /// The detached world-development CLI still accepts explicit --pack/--loose inputs.
    pub(super) fn installed(
        &mut self,
        selected: Option<Selection>,
    ) -> io::Result<Option<InstalledProfile>> {
        let explicit = self.game_root.is_some() || self.profile.is_some() || self.editor_browse;
        let executable_root = GameRoot::resolve(self.game_root.as_deref())?;
        let installed_binary =
            std::env::current_exe()?.file_stem() == Some(std::ffi::OsStr::new("Game"));
        if !explicit
            && !installed_binary
            && (!self.sources.is_empty() || !self.records_overlays.is_empty())
        {
            return Ok(None);
        }
        let profile_name = self.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
        let chosen = match selected {
            Some(selection) => executable_root.select_profile(selection.name, selection.profile),
            None => executable_root.read_profile(profile_name),
        };
        let installed = match chosen {
            Ok(profile) => profile,
            Err(error)
                if !explicit && error.kind() == io::ErrorKind::NotFound && !installed_binary =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if !self.sources.is_empty() || !self.records_overlays.is_empty() {
            return Err(io::Error::other(
                "installed package precedence comes from Profile.json; remove --pack, --loose and --records-overlay",
            ));
        }
        if let Some(path) = self.user_dir.as_mut() {
            *path = executable_root
                .writable_terrain_mod(path, "mundus.editor".parse().map_err(io::Error::other)?)?;
        }
        if self.config_path.is_none() {
            self.config_path.clone_from(&installed.profile.config);
        }
        #[cfg(feature = "render-debug")]
        for path in [
            &mut self.render_debug.output,
            &mut self.render_debug.runtime,
        ]
        .into_iter()
        .flatten()
        {
            *path = executable_root.checked_path(path)?;
        }
        for path in [
            &mut self.config_path,
            &mut self.records_cache,
            &mut self.records_editor_proof,
            &mut self.editor_mod_proof,
            &mut self.evidence,
            &mut self.capture_spawn,
            &mut self.capture_spawn_fixture,
            &mut self.edit_evidence,
            &mut self.flight_evidence,
            &mut self.shadow_atlas_export,
            &mut self.large_edit_evidence,
            &mut self.authoring_evidence,
            &mut self.ray_editor_evidence,
            &mut self.ray_sun_evidence,
            &mut self.lighting_profile_evidence,
            &mut self.local_shadow_motion_evidence,
            &mut self.local_shadow_motion_fixture,
            &mut self.hlod_cache,
            &mut self.hlod_editor_base,
            &mut self.hlod_recipe_root,
        ]
        .into_iter()
        .filter_map(Option::as_mut)
        {
            *path = executable_root.checked_path(path)?;
        }
        Ok(Some(installed))
    }
}

pub(super) fn parse_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<Option<LaunchOptions>, Box<dyn Error>> {
    let mut options = LaunchOptions::default();
    while let Some(flag) = args.next() {
        let flag = flag.to_str().ok_or(USAGE)?;
        match flag {
            "--editor-browse" => {
                options.editor_browse = true;
                continue;
            }
            #[cfg(feature = "render-debug")]
            "--render-debug-timing" => {
                options.render_debug.timing = true;
                continue;
            }
            #[cfg(not(feature = "render-debug"))]
            "--render-debug-timing" => {
                return Err("this executable was built without the render-debug feature".into());
            }
            "--headless" => {
                options.headless = true;
                continue;
            }
            "--lookup-world" => {
                options.world_lookup = true;
                continue;
            }
            "--help" | "-h" => return Ok(None),
            "--capture-spawn-wait-ray" => {
                options
                    .capture_spawn_wait_ray
                    .get_or_insert(spawn_capture::RayWait::Result);
                continue;
            }
            "--capture-spawn-wait-ray-volume" => {
                options.capture_spawn_wait_ray = Some(spawn_capture::RayWait::BoundVolume);
                continue;
            }
            "--capture-spawn-wait-terrain" => {
                options.capture_spawn_wait_terrain = true;
                continue;
            }
            "--capture-spawn-wait-sun-fog" => {
                options.capture_spawn_wait_sun_fog = true;
                continue;
            }
            "--capture-spawn-fixed-environment" => {
                options.capture_spawn_fixed_environment = true;
                continue;
            }
            "--authoring-residency-reopen" => {
                options.authoring_reopen = true;
                continue;
            }
            "--lighting-profile-edit" => {
                options.lighting_profile_edit = true;
                continue;
            }
            "--authored-sun-edit" => {
                options.authored_sun_edit = true;
                continue;
            }
            "--expect-terrain-edit-hold" => {
                options.expect_terrain_edit_hold = true;
                continue;
            }
            "--tracy" => {
                options.overrides.profiling.tracy = Some(true);
                continue;
            }
            "--flight-coverage-control" => {
                options.flight_coverage_control = true;
                continue;
            }
            _ => {}
        }
        let value = args.next().ok_or(USAGE)?;
        let text = || value.to_str().ok_or(USAGE);
        match flag {
            #[cfg(feature = "render-debug")]
            "--render-debug" => options.render_debug.output = Some(PathBuf::from(value)),
            #[cfg(feature = "render-debug")]
            "--render-debug-runtime" => options.render_debug.runtime = Some(PathBuf::from(value)),
            #[cfg(feature = "render-debug")]
            "--render-debug-modes" => options.render_debug.parse_modes(text()?)?,
            #[cfg(feature = "render-debug")]
            "--render-debug-shadow-layer" => {
                options.render_debug.shadow_layer = Some(text()?.parse()
                    .map_err(|_| "--render-debug-shadow-layer expects an unsigned physical layer")?);
            }
            #[cfg(feature = "render-debug")]
            "--render-debug-placement" => {
                options.render_debug.placement = Some(text()?.parse().map_err(|error| {
                    format!("--render-debug-placement expects a placement key: {error}")
                })?);
            }
            #[cfg(feature = "render-debug")]
            "--render-debug-pixel" => options
                .render_debug
                .pixels
                .push(editor::viewport_pick::parse_pixel(text()?)?),
            #[cfg(feature = "render-debug")]
            "--render-debug-depth" => {
                let (near, far) = text()?
                    .split_once(',')
                    .ok_or("--render-debug-depth expects MIN,MAX in metres")?;
                options.render_debug.depth_range =
                    crate::render::diagnostics::DepthRange::new(near.parse()?, far.parse()?)?;
            }
            #[cfg(not(feature = "render-debug"))]
            "--render-debug"
            | "--render-debug-runtime"
            | "--render-debug-modes"
            | "--render-debug-shadow-layer"
            | "--render-debug-placement"
            | "--render-debug-pixel"
            | "--render-debug-depth" => {
                return Err("this executable was built without the render-debug feature".into());
            }
            "--game-root" => options.game_root = Some(PathBuf::from(value)),
            "--profile" => options.profile = Some(text()?.to_owned()),
            "--loose" => options.sources.push(Source::Loose(PathBuf::from(value))),
            "--pack" => options.sources.push(Source::Packed(PathBuf::from(value))),
            "--editor" => options.user_dir = Some(PathBuf::from(value)),
            "--editor-profile-proof" => options.editor_profile_proof = Some(PathBuf::from(value)),
            "--records-overlay" => options.records_overlays.push(PathBuf::from(value)),
            "--records-cache" => options.records_cache = Some(PathBuf::from(value)),
            "--lookup-object" => options.object_lookups.push(text()?.parse()?),
            "--lookup-resource" => options.resource_lookups.push(text()?.parse()?),
            "--lookup-weapon" => options.weapon_lookups.push(text()?.parse()?),
            "--records-editor-proof" => options.records_editor_proof = Some(PathBuf::from(value)),
            "--editor-mod-proof" => options.editor_mod_proof = Some(PathBuf::from(value)),
            "--route" => options.evidence = Some(PathBuf::from(value)),
            "--capture-spawn-fixture" => options.capture_spawn_fixture = Some(PathBuf::from(value)),
            "--capture-spawn" | "--capture-spawn-ao" => {
                if options
                    .capture_spawn
                    .replace(PathBuf::from(value))
                    .is_some()
                {
                    return Err("choose one spawn capture output".into());
                }
                options.capture_spawn_ao = flag == "--capture-spawn-ao";
            }
            "--authoring-residency-route" => {
                options.authoring_evidence = Some(PathBuf::from(value))
            }
            "--ray-sun-route" | "--ray-sun-cost-route" => {
                if options.ray_sun_evidence.is_some() {
                    return Err("choose one RT sun route".into());
                }
                options.ray_sun_cost = flag == "--ray-sun-cost-route";
                options.ray_sun_evidence = Some(PathBuf::from(value));
            }
            "--lighting-profile-route" => {
                options.lighting_profile_evidence = Some(PathBuf::from(value))
            }
            "--local-shadow-motion-route" => {
                options.local_shadow_motion_evidence = Some(PathBuf::from(value))
            }
            "--local-shadow-motion-fixture" => {
                options.local_shadow_motion_fixture = Some(PathBuf::from(value))
            }
            "--ray-editor-route" => options.ray_editor_evidence = Some(PathBuf::from(value)),
            "--terrain-edit-route" => options.edit_evidence = Some(PathBuf::from(value)),
            "--terrain-flight-route" => options.flight_evidence = Some(PathBuf::from(value)),
            "--placement-lifecycle" => options.placement_lifecycle = Some(text()?.parse()?),
            "--lookup-placement-key" => options.placement_key_lookups.push(text()?.parse()?),
            "--lookup-placement" => {
                let (space, id) = text()?
                    .split_once('/')
                    .filter(|(space, id)| !space.is_empty() && !id.is_empty() && !id.contains('/'))
                    .ok_or("--lookup-placement requires SPACE/ID")?;
                options
                    .placement_lookups
                    .push((space.to_owned(), id.to_owned()));
            }
            "--export-shadow-atlas" => {
                if options
                    .shadow_atlas_export
                    .replace(PathBuf::from(value))
                    .is_some()
                {
                    return Err("choose one offline shadow atlas export path".into());
                }
            }
            "--shadow-atlas-export-staging-bytes" => {
                options.shadow_atlas_export_staging_bytes = Some(text()?.parse()?);
            }
            "--shadow-atlas-export-storage-bytes" => {
                options.shadow_atlas_export_storage_bytes = Some(text()?.parse()?);
            }
            "--shadow-atlas-export-resident-layers" => {
                options.shadow_atlas_export_resident_layers = Some(text()?.parse()?);
            }
            "--large-terrain-edit-route" => {
                options.large_edit_evidence = Some(PathBuf::from(value))
            }
            "--large-terrain-edit-mode" => options.large_edit_mode = Some(text()?.parse()?),
            "--flight-laps" => options.flight_laps = Some(text()?.parse()?),
            "--flight-speed" => options.flight_speed = Some(text()?.parse()?),
            "--flight-span-meters" => options.flight_span_meters = Some(text()?.parse()?),
            "--flight-sun-degrees-per-second" => {
                options.flight_sun_degrees_per_second = Some(text()?.parse()?);
            }
            "--flight-pitch" => options.flight_pitch = Some(text()?.parse()?),
            "--flight-profile" => options.flight_profile = Some(text()?.parse()?),
            "--flight-altitude" => options.flight_altitude = Some(text()?.parse()?),
            "--flight-sweep-rise" => options.flight_sweep_rise = Some(text()?.parse()?),
            "--flight-west-hold-seconds" => options.flight_west_hold = Some(text()?.parse()?),
            "--config" => options.config_path = Some(PathBuf::from(value)),
            "--hlod-cache" => options.hlod_cache = Some(PathBuf::from(value)),
            "--hlod-editor-base" => options.hlod_editor_base = Some(PathBuf::from(value)),
            "--hlod-recipe-root" => options.hlod_recipe_root = Some(PathBuf::from(value)),
            "--pick-pixel" => options
                .pick_pixels
                .push(editor::viewport_pick::parse_pixel(text()?)?),
            "--resolution" => {
                options.overrides.window.resolution = Some(config::parse_resolution(text()?)?)
            }
            "--terrain-gpu-bytes" => options.overrides.terrain.gpu_bytes = Some(text()?.parse()?),
            "--terrain-read-bytes" => options.overrides.terrain.read_bytes = Some(text()?.parse()?),
            "--terrain-overview-gpu-bytes" => {
                options.overrides.terrain_overview.gpu_bytes = Some(text()?.parse()?)
            }
            "--terrain-overview-read-bytes" => {
                options.overrides.terrain_overview.read_bytes = Some(text()?.parse()?)
            }
            "--mesh-read-bytes" => options.overrides.mesh.read_bytes = Some(text()?.parse()?),
            "--texture-read-bytes" => options.overrides.texture.read_bytes = Some(text()?.parse()?),
            "--load-delay-ms" => options.overrides.load_delay_ms = Some(text()?.parse()?),
            _ => return Err(USAGE.into()),
        }
    }
    #[cfg(feature = "render-debug")]
    {
        options.render_debug.validate()?;
        if options.render_debug.placement.is_some() && !options.editor_browse {
            return Err("--render-debug-placement requires --editor-browse".into());
        }
    }
    if options.editor_browse
        && (options.user_dir.is_some()
            || !options.sources.is_empty()
            || !options.records_overlays.is_empty())
    {
        return Err("--editor-browse requires installed packages and no --editor directory".into());
    }
    if options.editor_mod_proof.is_some() && (!options.editor_browse || !options.headless) {
        return Err("--editor-mod-proof requires --editor-browse and --headless".into());
    }
    if options.editor_profile_proof.is_some()
        && (!options.editor_browse || !options.headless || options.profile.is_some())
    {
        return Err(
            "--editor-profile-proof requires --editor-browse and --headless without --profile"
                .into(),
        );
    }
    if !options.pick_pixels.is_empty()
        && (!options.headless
            || (options.user_dir.is_none() && !options.editor_browse)
            || options.capture_spawn.is_none()
            || options.capture_spawn_ao)
    {
        return Err(
            "--pick-pixel requires --headless, Editor mode and a PNG --capture-spawn".into(),
        );
    }
    if options.flight_pitch.is_some() && options.flight_evidence.is_none() {
        return Err("--flight-pitch requires --terrain-flight-route".into());
    }
    if options.flight_coverage_control
        && (options.flight_evidence.is_none() || options.user_dir.is_some())
    {
        return Err("--flight-coverage-control requires a cooked game flight".into());
    }
    if options.flight_profile.is_some() && options.flight_evidence.is_none() {
        return Err("--flight-profile requires --terrain-flight-route".into());
    }
    if let Some(span) = options.flight_span_meters {
        if options.flight_evidence.is_none() {
            return Err("--flight-span-meters requires --terrain-flight-route".into());
        }
        if options
            .flight_profile
            .is_some_and(route::FlightProfile::is_standing)
        {
            return Err("--flight-span-meters requires a moving flight profile".into());
        }
        if !span.is_finite() || span <= 0.0 {
            return Err("--flight-span-meters must be positive and finite".into());
        }
    }
    if let Some(speed) = options.flight_sun_degrees_per_second {
        if options.flight_evidence.is_none() {
            return Err("--flight-sun-degrees-per-second requires --terrain-flight-route".into());
        }
        if !speed.is_finite() {
            return Err("--flight-sun-degrees-per-second must be finite".into());
        }
    }
    if options
        .flight_profile
        .is_some_and(route::FlightProfile::is_standing)
        && (options.flight_speed.is_some() || options.flight_laps.is_some())
    {
        return Err(
            "standing flight profiles do not accept --flight-speed or --flight-laps".into(),
        );
    }
    if (options.flight_altitude.is_some() || options.flight_sweep_rise.is_some())
        && options.flight_evidence.is_none()
    {
        return Err(
            "--flight-altitude and --flight-sweep-rise require --terrain-flight-route".into(),
        );
    }
    if options
        .flight_altitude
        .is_some_and(|altitude| !altitude.is_finite())
    {
        return Err("--flight-altitude must be finite".into());
    }
    if let Some(rise) = options.flight_sweep_rise {
        if options.flight_profile != Some(route::FlightProfile::Sweep) {
            return Err("--flight-sweep-rise requires --flight-profile sweep".into());
        }
        if !rise.is_finite() || rise <= 0.0 {
            return Err("--flight-sweep-rise must be positive and finite".into());
        }
    }
    if options.flight_west_hold.is_some()
        && options.flight_profile != Some(route::FlightProfile::SnapTurn)
    {
        return Err("--flight-west-hold-seconds requires --flight-profile snap-turn".into());
    }
    if options.capture_spawn_fixed_environment
        && (options.capture_spawn.is_none() || options.capture_spawn_ao)
    {
        return Err("--capture-spawn-fixed-environment requires --capture-spawn".into());
    }
    if options.capture_spawn_wait_terrain && options.capture_spawn.is_none() {
        return Err("--capture-spawn-wait-terrain requires a spawn capture output".into());
    }
    if options.capture_spawn_wait_ray.is_some() && options.capture_spawn.is_none() {
        return Err("--capture-spawn-wait-ray requires a spawn capture output".into());
    }
    if options.capture_spawn_wait_sun_fog && options.capture_spawn.is_none() {
        return Err("--capture-spawn-wait-sun-fog requires --capture-spawn".into());
    }
    if options.capture_spawn_fixture.is_some()
        && (options.capture_spawn.is_none() || options.capture_spawn_ao)
    {
        return Err("--capture-spawn-fixture requires a PNG --capture-spawn".into());
    }
    if options.lighting_profile_edit && options.authored_sun_edit {
        return Err("choose one lighting proof edit".into());
    }
    if (options.lighting_profile_edit || options.authored_sun_edit)
        && (options.lighting_profile_evidence.is_none() || options.user_dir.is_none())
    {
        return Err(
            "lighting proof edit flags require --lighting-profile-route and --editor".into(),
        );
    }
    let routes = [
        &options.records_editor_proof,
        &options.evidence,
        &options.edit_evidence,
        &options.flight_evidence,
        &options.large_edit_evidence,
        &options.authoring_evidence,
        &options.ray_editor_evidence,
        &options.ray_sun_evidence,
        &options.lighting_profile_evidence,
        &options.local_shadow_motion_evidence,
    ]
    .into_iter()
    .filter(|route| route.is_some())
    .count();
    #[cfg(feature = "render-debug")]
    if options.render_debug.requested()
        && (routes != 0
            || options.capture_spawn.is_some()
            || options.shadow_atlas_export.is_some()
            || options.placement_lifecycle.is_some()
            || options.world_lookup
            || !options.placement_lookups.is_empty()
            || !options.placement_key_lookups.is_empty()
            || !options.object_lookups.is_empty()
            || !options.resource_lookups.is_empty())
    {
        return Err("a render diagnostic capture needs its own viewer session".into());
    }
    if options.placement_lifecycle.is_some()
        && (routes != 0
            || options.capture_spawn.is_some()
            || !options.placement_key_lookups.is_empty()
            || !options.placement_lookups.is_empty()
            || options.world_lookup
            || !options.object_lookups.is_empty()
            || !options.resource_lookups.is_empty()
            || options.shadow_atlas_export.is_some())
    {
        return Err("--placement-lifecycle needs its own session".into());
    }
    if (options.world_lookup || !options.placement_key_lookups.is_empty())
        && (routes != 0
            || options.capture_spawn.is_some()
            || !options.object_lookups.is_empty()
            || options.shadow_atlas_export.is_some())
    {
        return Err("world and placement-key lookups resolve before room streaming".into());
    }
    if !options.placement_lookups.is_empty()
        && (routes != 0
            || options.capture_spawn.is_some()
            || options.shadow_atlas_export.is_some()
            || options.user_dir.is_some()
            || options
                .sources
                .iter()
                .any(|source| matches!(source, Source::Loose(_))))
    {
        return Err(
            "--lookup-placement requires packed Game input and no other diagnostic mode".into(),
        );
    }
    if routes != 0 && options.capture_spawn.is_some() {
        return Err("--capture-spawn and scripted routes are mutually exclusive".into());
    }
    if !options.resource_lookups.is_empty()
        && (routes != 0
            || options.capture_spawn.is_some()
            || options.shadow_atlas_export.is_some()
            || options.user_dir.is_some()
            || !options.placement_lookups.is_empty()
            || !options.placement_key_lookups.is_empty()
            || options.world_lookup
            || !options.object_lookups.is_empty()
            || !options.weapon_lookups.is_empty())
    {
        return Err("--lookup-resource requires a read-only launch".into());
    }
    if routes > 1 {
        return Err("choose one route per viewer run".into());
    }
    if options.local_shadow_motion_evidence.is_some()
        != options.local_shadow_motion_fixture.is_some()
    {
        return Err("local shadow motion requires --local-shadow-motion-route and --local-shadow-motion-fixture".into());
    }
    Ok(Some(options))
}

pub(super) fn print_usage() {
    println!("{USAGE}");
    #[cfg(feature = "render-debug")]
    {
        println!(
            "Use --render-debug DIR [--render-debug-modes MODE,...] [--render-debug-depth MIN,MAX] [--render-debug-pixel X,Y] to capture a settled main-eye frame. Pixels are relative to its physical viewport. Use --render-debug-runtime DIR to enable capture on F9 instead. --render-debug-timing adds exact-frame GPU spans. --render-debug-shadow-layer N selects a physical caster layer. In --editor-browse, --render-debug-placement PACKAGE:0xID selects a placement for vertices or vertex-normals."
        );
        let modes = crate::render::diagnostics::Mode::ALL.map(|mode| mode.code());
        println!("Frame modes: {}", modes.join(", "));
    }
    println!(
        r#"Use --local-shadow-motion-route OUTPUT_DIR --local-shadow-motion-fixture PATH with the native local-light motion world.
The packed game reads placement startup policy from settings/packed-placements.json. --hlod-cache DIR overrides its private placement cache location.
For editor HLOD file builds, supply --hlod-editor-base PACK and --hlod-cache DIR with --editor. Cook PACK with mundus-cook --placement-pages --authoring-provenance. --hlod-recipe-root DIR supplies a loose recipe overlay for editor builds or an opted-in packed game donor.
Use --export-shadow-atlas DIR --shadow-atlas-export-staging-bytes N --shadow-atlas-export-storage-bytes N with a packed world and stock shadow consumers. Add --shadow-atlas-export-resident-layers N for a standalone bounded bake, or --terrain-flight-route to export the whole resident atlas.
Set MUNDUS_MEMORY_PRESSURE_SCRIPT to apply staged memory limits during ordinary launches or --terrain-flight-route. Combined stage frame counts use accepted flight steps or observed standing views."#
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_browse_is_explicit_and_keeps_script_entry_points() {
        let parse = |args: &[&str]| parse_args(args.iter().copied().map(OsString::from));
        assert!(parse(&["--editor-browse"]).unwrap().unwrap().editor_browse);
        let direct = parse(&["--editor-browse", "--headless", "--profile", "Example"])
            .unwrap()
            .unwrap();
        assert_eq!(direct.profile.as_deref(), Some("Example"));
        assert!(direct.editor_profile_proof.is_none());
        let legacy = parse(&[
            "--editor",
            "Data/Mods/Editor",
            "--headless",
            "--profile",
            "Default",
        ])
        .unwrap()
        .unwrap();
        assert!(!legacy.editor_browse);
        assert!(legacy.user_dir.is_some());
        assert!(parse(&["--editor-browse", "--editor", "Data/Mods/Editor"]).is_err());
        assert!(parse(&["--editor-browse", "--pack", "Pack"]).is_err());
        assert!(parse(&["--editor-browse", "--editor-profile-proof", "Plan.json"]).is_err());
        assert!(parse(&["--headless", "--editor-profile-proof", "Plan.json"]).is_err());
    }

    #[test]
    fn headless_is_explicit_and_accepts_repeated_editor_pixels() {
        let parse = |args: &[&str]| parse_args(args.iter().map(OsString::from));
        assert!(!parse(&[]).unwrap().unwrap().headless);
        let args = [
            "--headless",
            "--editor",
            "edits",
            "--capture-spawn",
            "image.png",
            "--pick-pixel",
            "10,20",
            "--pick-pixel",
            "30,40",
        ];
        let options = parse(&args).unwrap().unwrap();
        assert!(options.headless);
        assert_eq!(
            options.pick_pixels,
            [
                bevy::math::UVec2::new(10, 20),
                bevy::math::UVec2::new(30, 40)
            ]
        );
        assert!(parse(&args[1..]).is_err());
        let installed = parse(&[
            "--headless",
            "--editor-browse",
            "--capture-spawn",
            "image.png",
            "--pick-pixel",
            "10,20",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(installed.pick_pixels, [bevy::math::UVec2::new(10, 20)]);
        assert!(
            parse(&["--headless", "--lookup-world"])
                .unwrap()
                .unwrap()
                .world_lookup
        );
    }

    #[test]
    fn world_lookup_keeps_editor_and_placement_queries_in_one_headless_profile() {
        let options = parse_args(
            [
                "--lookup-world",
                "--editor",
                "Data/Mods/Editor",
                "--lookup-placement-key",
                "mundus.base:0xa0",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap()
        .unwrap();
        assert!(options.world_lookup);
        assert_eq!(
            options.user_dir.as_deref(),
            Some(Path::new("Data/Mods/Editor"))
        );
        assert_eq!(options.placement_key_lookups.len(), 1);
        assert!(
            parse_args(
                ["--lookup-world", "--capture-spawn", "Screenshots/live.png"]
                    .into_iter()
                    .map(OsString::from),
            )
            .is_err()
        );
    }

    #[test]
    fn private_vegetation_publication_rejects_spatial_keys() {
        use mundus_cook::mesh::vegetation::CATALOG_KEY;

        let directory = tempfile::tempdir().unwrap();
        let loose = directory.path().join("loose");
        let catalogue = loose.join(CATALOG_KEY);
        fs::create_dir_all(catalogue.parent().unwrap()).unwrap();
        fs::write(
            &catalogue,
            b"catalogue already accepted by vegetation::open",
        )
        .unwrap();
        let pack = directory.path().join("pack");
        let staged = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
        mundus_vfs::publish(&staged, &pack).unwrap();
        let private = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
        let header = Arc::new(
            WorldIndex::from_bytes(include_bytes!(
                "../../../data/portal-lab/world/portal-lab/index.json"
            ))
            .unwrap(),
        );
        let world = crate::test_content::portal_world(header);
        assert!(vegetation_publication_matches(&private, &world).unwrap());

        let scene = loose.join(&world.space("courtyard").unwrap().scene);
        fs::create_dir_all(scene.parent().unwrap()).unwrap();
        fs::write(scene, b"foreign spatial data").unwrap();
        mundus_vfs::publish(&staged, &pack).unwrap();
        let polluted = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
        assert!(!vegetation_publication_matches(&polluted, &world).unwrap());
        assert!(vegetation_publication_matches(&private, &world).unwrap());
    }

    #[test]
    fn records_overlays_preserve_profile_order_without_becoming_world_mounts() {
        let parse = |args: &[&str]| parse_args(args.iter().copied().map(OsString::from));
        let launch = parse(&[
            "--loose",
            "world",
            "--records-overlay",
            "first",
            "--records-overlay",
            "second",
            "--lookup-weapon",
            "author.weapons:0x800",
        ])
        .unwrap()
        .unwrap();
        assert!(
            matches!(launch.sources.as_slice(), [Source::Loose(path)] if path == Path::new("world"))
        );
        assert_eq!(
            launch.records_overlays,
            [PathBuf::from("first"), PathBuf::from("second")]
        );
        assert_eq!(launch.weapon_lookups[0].to_string(), "author.weapons:0x800");
        assert!(parse(&["--lookup-weapon", "Author.Weapons:0x800"]).is_err());
    }

    #[test]
    fn managed_streams_reject_local_gpu_budget_flags() {
        for flag in ["--mesh-gpu-bytes", "--texture-gpu-bytes"] {
            assert!(
                parse_args([flag, "1"].into_iter().map(OsString::from)).is_err(),
                "{flag}"
            );
            assert!(!USAGE.contains(flag), "{flag}");
        }
    }

    #[test]
    fn offline_shadow_bake_resident_layer_allowance_is_nonzero() {
        let parse = |args: &[&str]| parse_args(args.iter().map(|arg| OsString::from(*arg)));
        let bake = parse(&["--shadow-atlas-export-resident-layers", "32"])
            .unwrap()
            .unwrap();
        assert_eq!(bake.shadow_atlas_export_resident_layers.unwrap().get(), 32);
        assert!(parse(&["--shadow-atlas-export-resident-layers", "0"]).is_err());
    }

    #[test]
    fn capture_spawn_cli_accepts_one_path_and_rejects_routes() {
        let parse = |args: &[&str]| parse_args(args.iter().map(|arg| OsString::from(*arg)));
        let capture = parse(&["--capture-spawn", "spawn.png"]).unwrap().unwrap();
        assert_eq!(
            capture.capture_spawn.as_deref(),
            Some(Path::new("spawn.png"))
        );
        assert!(!capture.capture_spawn_wait_terrain);
        assert!(!capture.capture_spawn_wait_sun_fog);
        assert!(capture.capture_spawn_wait_ray.is_none());
        assert!(parse(&["--capture-spawn-wait-ray"]).is_err());
        assert!(
            parse(&["--capture-spawn", "spawn.png", "--capture-spawn-wait-ray"])
                .unwrap()
                .unwrap()
                .capture_spawn_wait_ray
                .is_some()
        );
        let terrain = parse(&[
            "--capture-spawn-wait-terrain",
            "--capture-spawn",
            "spawn.png",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(terrain.capture_spawn, capture.capture_spawn);
        assert!(terrain.capture_spawn_wait_terrain);
        assert!(parse(&["--capture-spawn-wait-terrain"]).is_err());
        assert!(parse(&["--capture-spawn-wait-sun-fog"]).is_err());
        assert!(
            parse(&[
                "--capture-spawn",
                "spawn.png",
                "--capture-spawn-wait-sun-fog"
            ])
            .unwrap()
            .unwrap()
            .capture_spawn_wait_sun_fog
        );
        assert!(parse(&["--capture-spawn"]).is_err());
        assert!(parse(&["--capture-spawn", "a.png", "--capture-spawn", "b.png"]).is_err());
        let ao = parse(&["--capture-spawn-ao", "visibility.ao"])
            .unwrap()
            .unwrap();
        assert!(ao.capture_spawn_ao);
        assert!(parse(&["--capture-spawn", "a.png", "--capture-spawn-ao", "b.ao"]).is_err());
        for flag in [
            "--route",
            "--terrain-edit-route",
            "--terrain-flight-route",
            "--large-terrain-edit-route",
            "--authoring-residency-route",
        ] {
            assert!(
                parse(&[flag, "route", "--capture-spawn", "spawn.png"]).is_err(),
                "capture accepted with {flag}"
            );
        }
    }

    #[test]
    fn flight_height_cli_rejects_invalid_and_unsupported_overrides() {
        let flight = ["--terrain-flight-route", "flight"];
        let parse = |args: &[&str]| parse_args(args.iter().copied().map(OsString::from));
        for flags in [
            ["--flight-altitude", "NaN"],
            ["--flight-altitude", "inf"],
            ["--flight-sweep-rise", "12"],
            ["--flight-sweep-rise", "0"],
        ] {
            assert!(parse(&[flight, flags].concat()).is_err());
        }
        assert!(parse(&["--flight-altitude", "88"]).is_err());
        for value in ["0", "-10", "inf", "NaN"] {
            assert!(
                parse(
                    &[
                        flight,
                        ["--flight-profile", "sweep"],
                        ["--flight-sweep-rise", value]
                    ]
                    .concat(),
                )
                .is_err()
            );
        }
        let options = parse(
            &[
                flight,
                ["--flight-profile", "sweep"],
                ["--flight-altitude", "-12"],
                ["--flight-sweep-rise", "30"],
            ]
            .concat(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(options.flight_altitude, Some(-12.));
        assert_eq!(options.flight_sweep_rise, Some(30.));
    }

    #[test]
    fn fixed_environment_is_explicit_and_requires_an_actual_spawn_capture() {
        let parse = |flags: &[&str]| parse_args(flags.iter().copied().map(OsString::from));
        assert!(
            !parse(&["--capture-spawn", "spawn.png"])
                .unwrap()
                .unwrap()
                .capture_spawn_fixed_environment
        );
        assert!(
            parse(&[
                "--capture-spawn",
                "spawn.png",
                "--capture-spawn-fixed-environment"
            ])
            .unwrap()
            .unwrap()
            .capture_spawn_fixed_environment
        );
        assert!(parse(&["--capture-spawn-fixed-environment"]).is_err());
        assert!(
            parse(&[
                "--capture-spawn-ao",
                "ao.png",
                "--capture-spawn-fixed-environment"
            ])
            .is_err()
        );
    }

    #[test]
    fn west_hold_override_requires_a_snap_turn_flight() {
        let parse = |profile, seconds| {
            parse_args(
                [
                    "--terrain-flight-route",
                    "flight",
                    "--flight-profile",
                    profile,
                    "--flight-west-hold-seconds",
                    seconds,
                ]
                .into_iter()
                .map(OsString::from),
            )
        };
        assert!(
            parse("snap-turn", "16")
                .unwrap()
                .unwrap()
                .flight_west_hold
                .is_some()
        );
        assert!(parse("snap-turn", "7").is_err());
        assert!(parse("snap-turn", "60").is_err());
        for profile in ["straight", "sweep", "valley-still", "sea-still"] {
            assert!(parse(profile, "16").is_err());
        }
        assert!(
            parse_args(
                ["--flight-west-hold-seconds", "16"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
    }

    #[test]
    fn flight_profiles_require_a_route_and_accept_their_own_motion_options() {
        assert_eq!(
            route::FlightProfile::default(),
            route::FlightProfile::Straight
        );
        for (value, expected) in [
            ("straight", route::FlightProfile::Straight),
            ("sweep", route::FlightProfile::Sweep),
            ("valley-still", route::FlightProfile::ValleyStill),
            ("sea-still", route::FlightProfile::SeaStill),
            ("snap-turn", route::FlightProfile::SnapTurn),
            ("startup-turn", route::FlightProfile::StartupTurn),
        ] {
            let options = parse_args(
                [
                    "--terrain-flight-route",
                    "flight",
                    "--flight-profile",
                    value,
                ]
                .into_iter()
                .map(OsString::from),
            )
            .unwrap()
            .unwrap();
            assert_eq!(options.flight_profile, Some(expected));
            if expected.is_standing() {
                for (flag, arg) in [
                    ("--flight-laps", "1"),
                    ("--flight-speed", "1"),
                    ("--flight-sweep-rise", "5"),
                    ("--flight-span-meters", "1200"),
                ] {
                    assert!(
                        parse_args(
                            [
                                "--terrain-flight-route",
                                "flight",
                                "--flight-profile",
                                value,
                                flag,
                                arg
                            ]
                            .into_iter()
                            .map(OsString::from)
                        )
                        .is_err()
                    );
                }
            }
        }
        assert!(
            parse_args(
                ["--flight-profile", "sweep"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                [
                    "--terrain-flight-route",
                    "flight",
                    "--flight-profile",
                    "orbit"
                ]
                .into_iter()
                .map(OsString::from),
            )
            .is_err()
        );
    }

    #[test]
    fn flight_sun_cli_requires_a_route_and_accepts_observation_or_finite_motion() {
        let args = |flags: &[&str]| parse_args(flags.iter().copied().map(OsString::from));
        assert!(args(&["--flight-sun-degrees-per-second", "3"]).is_err());
        assert_eq!(
            args(&[
                "--terrain-flight-route",
                "evidence",
                "--flight-sun-degrees-per-second",
                "0",
            ])
            .unwrap()
            .unwrap()
            .flight_sun_degrees_per_second,
            Some(0.)
        );
        for rate in ["NaN", "inf", "east"] {
            assert!(
                args(&[
                    "--terrain-flight-route",
                    "evidence",
                    "--flight-sun-degrees-per-second",
                    rate,
                ])
                .is_err()
            );
        }
        assert_eq!(
            args(&[
                "--terrain-flight-route",
                "evidence",
                "--flight-profile",
                "snap-turn",
                "--flight-sun-degrees-per-second",
                "-3.5",
            ])
            .unwrap()
            .unwrap()
            .flight_sun_degrees_per_second,
            Some(-3.5)
        );
    }

    #[test]
    fn flight_span_cli_requires_a_positive_finite_moving_route() {
        let parse = |args: &[&str]| parse_args(args.iter().copied().map(OsString::from));
        assert!(parse(&["--flight-span-meters", "1200"]).is_err());
        for value in ["bad", "0", "-1", "NaN", "inf", "-inf"] {
            assert!(
                parse(&[
                    "--terrain-flight-route",
                    "flight",
                    "--flight-span-meters",
                    value
                ])
                .is_err(),
                "accepted invalid flight span {value}",
            );
        }
        for profile in ["straight", "sweep"] {
            let options = parse(&[
                "--terrain-flight-route",
                "flight",
                "--flight-profile",
                profile,
                "--flight-span-meters",
                "1200.5",
            ])
            .unwrap()
            .unwrap();
            assert_eq!(options.flight_span_meters, Some(1200.5));
        }
    }

    #[test]
    fn flight_pitch_cli_requires_the_flight_route() {
        let options = parse_args(
            ["--terrain-flight-route", "flight", "--flight-pitch", "0"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap()
        .unwrap();
        assert!(options.flight_pitch.is_some());
        let result = parse_args(["--flight-pitch", "0"].into_iter().map(OsString::from));
        let Err(error) = result else {
            panic!("flight pitch without a terrain flight route was accepted");
        };
        assert_eq!(
            error.to_string(),
            "--flight-pitch requires --terrain-flight-route"
        );
    }

    #[test]
    fn flight_pitch_cli_rejects_nonnumeric_nonfinite_and_vertical_angles() {
        for value in ["bad", "NaN", "inf", "-inf", "-90", "90", "91"] {
            let result = parse_args(
                ["--terrain-flight-route", "flight", "--flight-pitch", value]
                    .into_iter()
                    .map(OsString::from),
            );
            assert!(result.is_err(), "accepted invalid flight pitch {value}");
        }
        let result = parse_args(
            [
                "--terrain-flight-route",
                "flight",
                "--flight-pitch",
                "-89.999999",
            ]
            .into_iter()
            .map(OsString::from),
        );
        assert!(result.is_ok());
    }
}
