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
mod local_shadow_motion;
mod frame_budget;
mod placement_startup;
mod geometry;
mod memory;
mod grass;
mod portal;
mod render;
mod residency;
mod route;
mod rtgi;
mod skin;
mod spawn_capture;
mod startup_coverage;
mod stream;
mod terrain;
mod texture;

use bevy::{app::AppExit, camera::CameraUpdateSystems, prelude::*, transform::TransformSystems};
use bevy_egui::{EguiPlugin, EguiPostUpdateSet, EguiPrimaryContextPass};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{Portal, Pose, Space, USER_LAYER_KEY, WorldEditor, WorldIndex};
use std::{
    collections::HashMap,
    error::Error,
    ffi::OsString,
    fs, io,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[cfg(feature = "allocator-mimalloc")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Resource)]
struct SceneIndex(
    Arc<WorldIndex>,
    HashMap<String, IndexedSpace>,
    Arc<ModelSlots>,
);

struct ModelSlots {
    textures: HashMap<String, usize>,
    bases: HashMap<String, usize>,
    meshes: HashMap<String, usize>,
}

struct IndexedSpace {
    position: usize,
    portals: Vec<usize>,
}

impl SceneIndex {
    fn new(index: Arc<WorldIndex>) -> Self {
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
        let slots = ModelSlots {
            textures: index
                .textures
                .iter()
                .enumerate()
                .map(|(i, t)| (t.id.clone(), i))
                .collect(),
            bases: index
                .base_objects
                .iter()
                .enumerate()
                .map(|(i, b)| (b.id.clone(), i))
                .collect(),
            meshes: index
                .meshes
                .iter()
                .enumerate()
                .map(|(i, m)| (m.id.clone(), i))
                .collect(),
        };
        Self(index, spaces, Arc::new(slots))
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

const USAGE: &str = "mundus-viewer [--loose DIR | --pack DIR]... [--route OUTPUT_DIR | --terrain-flight-route OUTPUT_DIR]\nmundus-viewer --loose AUTHORING_DIR --editor USER_DIR [--route OUTPUT_DIR | --terrain-edit-route OUTPUT_DIR | --ray-editor-route OUTPUT_DIR]\nUse --ray-sun-cost-route OUTPUT_DIR to measure held packed RT sun and reference arms.\nUse --ray-sun-route OUTPUT_DIR with the packed RT sun segment fixture to verify hardware blocker, clear and live source withdrawal.\nUse --lighting-profile-route OUTPUT_DIR to verify the applied Portal Lab lighting profile. Add --lighting-profile-edit with a fresh --editor USER_DIR to save a custom profile. Add --authored-sun-edit with --editor to verify the authored sun edit, undo, redo and save.\nUse --capture-spawn PNG to save one GPU frame at the authored spawn and exit. Add --capture-spawn-wait-terrain to require settled, visible fine terrain and the confirmed overview. Add --capture-spawn-wait-ray to require GPU evidence for the current ray irradiance generation. Use --capture-spawn-wait-ray-volume to require a bound coverage volume. Use --capture-spawn-wait-sun-fog to require a completed sun volumetric fog GPU span. Add --capture-spawn-fixed-environment to hold authored water waves at time zero.\nUse --capture-spawn-fixture PATH with --capture-spawn for an optional settled camera path and linear HDR controls.\nUse --capture-spawn-ao FILE to save pre-lighting ambient visibility. This capture requires enabled ambient occlusion.\nUse --flight-laps N and --flight-speed UNITS_PER_SECOND to configure --terrain-flight-route (defaults: 2 laps, 8 units/s outbound, 25% faster returning).\nUse --flight-profile straight|sweep|valley-still|sea-still|snap-turn with --terrain-flight-route (default straight). Sweep turns left and right and varies altitude along the same path. Standing profiles hold at the eastern endpoint for eight seconds per view. Valley looks west, sea looks east, and snap-turn alternates six views starting west. Standing profiles take no speed or lap count. Use --flight-west-hold-seconds N to extend only the west-facing snap-turn holds.\nUse --flight-span-meters METERS to center a shorter moving flight inside the full route (at least one terrain page wide).\nUse --flight-sun-degrees-per-second RATE to sweep the mounted sun azimuth after startup. A signed rate rotates the sun; zero records the unchanged authored sun. Both write flight_sun.csv.\nUse --flight-pitch DEGREES to set the pitch center (-90 < DEGREES < 90, positive looks up, defaults: straight about -58, sweep -12, standing -4).\nUse --flight-altitude METERS to set the route's baseline world height inside the room. With sweep, --flight-sweep-rise METERS overrides the peak rise, which must fit under the room ceiling (default up to 40 m).\nUse --expect-terrain-edit-hold with --terrain-edit-route to require a GPU budget hold.\nUse --large-terrain-edit-route OUTPUT_DIR --large-terrain-edit-mode live|held|capture with the original terrain corpus. Live and held require --editor USER_DIR. Capture accepts authoring, cooked loose, or packed inputs.\nUse --authoring-residency-route OUTPUT_DIR with --editor to exercise room loading and editing. Add --authoring-residency-reopen to verify a saved layer.\nAll modes accept --config PATH, --tracy, --load-delay-ms N, --resolution WxH, --texture-read-bytes N, --mesh-read-bytes N, --terrain-gpu-bytes N, --terrain-read-bytes N, --terrain-overview-gpu-bytes N and --terrain-overview-read-bytes N.\nCLI settings override individual fields in the JSON config.\nWASD move, Q/E descend/ascend, right drag to look, Shift to sprint, O toggles the portal.";

enum Source {
    Loose(PathBuf),
    Packed(PathBuf),
}

impl Source {
    fn path(&self) -> &Path {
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

fn open_inputs(
    sources: &[Source],
    user: Option<&Path>,
) -> Result<(Arc<Vfs>, Option<editor::Editor>, Vec<Mount>), Box<dyn Error>> {
    if let Some(directory) = user {
        let [Source::Loose(source)] = sources else {
            return Err(
                "editor requires exactly one --loose AUTHORING_DIR as its original baseline".into(),
            );
        };
        let base = Arc::new(Vfs::new(vec![Mount::loose(source)?]));
        match base.read(USER_LAYER_KEY) {
            Err(e) if e.kind()==io::ErrorKind::NotFound => {}
            Err(e)=>return Err(e.into()),
            Ok(_)=>return Err("authoring source already contains a user layer; use separate authoring and edit directories".into()),
        }
        fs::create_dir_all(directory)?;
        if source.canonicalize()? == directory.canonicalize()? {
            return Err(
                "authoring source and writable user layer must be separate directories".into(),
            );
        }
        let user = Vfs::new(vec![Mount::loose(directory)?]);
        let world = WorldEditor::open_index(|key| {
            if key == USER_LAYER_KEY {
                user.read(key)
            } else {
                base.read(key)
            }
        })?;
        let editor = editor::Editor::new(world, directory.to_owned());
        return Ok((base, Some(editor), Vec::new()));
    }
    let mut mounts = sources
        .iter()
        .map(Source::mount)
        .collect::<io::Result<Vec<_>>>()?;
    if mounts.is_empty() {
        mounts.push(Mount::packed("local-data/portal-lab".as_ref())?);
    }
    Ok((Arc::new(Vfs::new(mounts.clone())), None, mounts))
}

#[derive(Default)]
struct LaunchOptions {
    sources: Vec<Source>,
    user_dir: Option<PathBuf>,
    evidence: Option<PathBuf>,
    capture_spawn: Option<PathBuf>,
    capture_spawn_fixture: Option<PathBuf>,
    capture_spawn_ao: bool,
    capture_spawn_wait_terrain: bool,
    capture_spawn_wait_ray: Option<spawn_capture::RayWait>,
    capture_spawn_wait_sun_fog: bool,
    capture_spawn_fixed_environment: bool,
    edit_evidence: Option<PathBuf>,
    flight_evidence: Option<PathBuf>,
    shadow_atlas_export: Option<PathBuf>,
    shadow_atlas_export_staging_bytes: Option<std::num::NonZeroU64>,
    shadow_atlas_export_storage_bytes: Option<std::num::NonZeroU64>,
    shadow_atlas_export_resident_layers: Option<std::num::NonZeroU32>,
    large_edit_evidence: Option<PathBuf>,
    authoring_evidence: Option<PathBuf>,
    ray_editor_evidence: Option<PathBuf>,
    ray_sun_evidence: Option<PathBuf>,
    ray_sun_cost: bool,
    lighting_profile_evidence: Option<PathBuf>,
    local_shadow_motion_evidence: Option<PathBuf>,
    local_shadow_motion_fixture: Option<PathBuf>,
    lighting_profile_edit: bool,
    authored_sun_edit: bool,
    authoring_reopen: bool,
    large_edit_mode: Option<route::LargeTerrainEditMode>,
    flight_laps: Option<NonZeroU16>,
    flight_speed: Option<f32>,
    flight_span_meters: Option<f64>,
    flight_sun_degrees_per_second: Option<f32>,
    flight_pitch: Option<route::FlightPitch>,
    flight_profile: Option<route::FlightProfile>,
    flight_altitude: Option<f32>,
    flight_sweep_rise: Option<f32>,
    flight_west_hold: Option<route::FlightWestHold>,
    expect_terrain_edit_hold: bool,
    config_path: Option<PathBuf>,
    hlod_cache: Option<PathBuf>,
    hlod_editor_base: Option<PathBuf>,
    hlod_recipe_root: Option<PathBuf>,
    overrides: config::Overrides,
}

fn parse_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<Option<LaunchOptions>, Box<dyn Error>> {
    let mut options = LaunchOptions::default();
    while let Some(flag) = args.next() {
        let flag = flag.to_str().ok_or(USAGE)?;
        match flag {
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
            _ => {}
        }
        let value = args.next().ok_or(USAGE)?;
        let text = || value.to_str().ok_or(USAGE);
        match flag {
            "--loose" => options.sources.push(Source::Loose(PathBuf::from(value))),
            "--pack" => options.sources.push(Source::Packed(PathBuf::from(value))),
            "--editor" => options.user_dir = Some(PathBuf::from(value)),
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
    if options.flight_pitch.is_some() && options.flight_evidence.is_none() {
        return Err("--flight-pitch requires --terrain-flight-route".into());
    }
    if options.flight_profile.is_some() && options.flight_evidence.is_none() {
        return Err("--flight-profile requires --terrain-flight-route".into());
    }
    if let Some(span) = options.flight_span_meters {
        if options.flight_evidence.is_none() {
            return Err("--flight-span-meters requires --terrain-flight-route".into());
        }
        if options.flight_profile.is_some_and(route::FlightProfile::is_standing) {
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
        return Err("lighting proof edit flags require --lighting-profile-route and --editor".into());
    }
    let routes = [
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
    if routes != 0 && options.capture_spawn.is_some() {
        return Err("--capture-spawn and scripted routes are mutually exclusive".into());
    }
    if routes > 1 {
        return Err("choose one route per viewer run".into());
    }
    if options.local_shadow_motion_evidence.is_some() != options.local_shadow_motion_fixture.is_some() {
        return Err("local shadow motion requires --local-shadow-motion-route and --local-shadow-motion-fixture".into());
    }
    Ok(Some(options))
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    run(std::env::args_os().skip(1))
}

fn run(args: impl Iterator<Item = OsString>) -> Result<AppExit, Box<dyn Error>> {
    let started = Instant::now();
    let Some(LaunchOptions {
        sources,
        user_dir,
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
        expect_terrain_edit_hold,
        config_path,
        hlod_cache,
        hlod_editor_base,
        hlod_recipe_root,
        overrides,
    }) = parse_args(args)?
    else {
        println!("{USAGE}");
        println!("Use --local-shadow-motion-route OUTPUT_DIR --local-shadow-motion-fixture PATH with the native local-light motion world.");
        println!(
            "The packed game reads placement startup policy from settings/packed-placements.json. --hlod-cache DIR overrides its private placement cache location."
        );
        println!(
            "For editor HLOD file builds, supply --hlod-editor-base PACK and --hlod-cache DIR with --editor. Cook PACK with mundus-cook --placement-pages --authoring-provenance. --hlod-recipe-root DIR supplies a loose recipe overlay for editor builds or an opted-in packed game donor."
        );
        println!(
            "Use --export-shadow-atlas DIR --shadow-atlas-export-staging-bytes N --shadow-atlas-export-storage-bytes N with a packed world and stock shadow consumers. Add --shadow-atlas-export-resident-layers N for a standalone bounded bake, or --terrain-flight-route to export the whole resident atlas."
        );
        println!(
            "Set MUNDUS_MEMORY_PRESSURE_SCRIPT to apply staged memory limits during ordinary launches or --terrain-flight-route. Combined stage frame counts use accepted flight steps or observed standing views."
        );
        return Ok(AppExit::Success);
    };
    if hlod_editor_base.is_some() && (user_dir.is_none() || hlod_cache.is_none()) {
        return Err("--hlod-editor-base requires --editor and --hlod-cache".into());
    }
    if user_dir.is_some() && hlod_editor_base.is_none()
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
    if edit_evidence.is_some() && user_dir.is_none() {
        return Err("--terrain-edit-route requires --editor".into());
    }
    if expect_terrain_edit_hold && edit_evidence.is_none() {
        return Err("--expect-terrain-edit-hold requires --terrain-edit-route".into());
    }
    if flight_evidence.is_some() && user_dir.is_some() {
        return Err("--terrain-flight-route requires a compiled world without --editor".into());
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
    let mut settings = overrides.resolve(
        config_path.as_deref(),
        edit_evidence.is_some(),
        flight_evidence.is_some(),
    )?;
    if capture_spawn_wait_ray.is_some() && settings.ray_irradiance.is_none() {
        return Err("--capture-spawn-wait-ray requires ray_irradiance in the viewer config".into());
    }
    let fixture = capture_spawn_fixture
        .as_deref()
        .map(spawn_capture::Fixture::read)
        .transpose()?;
    let (vfs, mut author, authored_mounts) = open_inputs(&sources, user_dir.as_deref())?;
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
        return Err("--capture-spawn-wait-sun-fog requires enabled fog with positive extinction".into());
    }
    let mut water_settings = settings.exterior_view.water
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
    let (index, placements, donor, forest, forest_tiers) = if let Some(editor) = &mut author {
        if let (Some(pack), Some(cache)) = (hlod_editor_base.as_deref(), hlod_cache.as_deref()) {
            let [Source::Loose(source)] = sources.as_slice() else {
                return Err("--hlod-editor-base requires one loose authoring source".into());
            };
            let authored: Vec<_> = [source.as_path(), pack]
                .into_iter()
                .chain(user_dir.as_deref())
                .chain(hlod_recipe_root.as_deref())
                .collect();
            let output = mundus_cook::hlod::dedicated_output(cache, authored.iter().copied())?;
            let forest = mundus_cook::hlod::forest_packets::ForestPacketPolicy::read_editor_optional(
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
                    if source.kind() == io::ErrorKind::NotFound && forest.is_some() => None,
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
        (Arc::new(editor.world.index().clone()), None, None, None, None)
    } else {
        let base = sources
            .first()
            .map_or(Path::new("local-data/portal-lab"), Source::path);
        let authored: Vec<_> = sources
            .iter()
            .map(Source::path)
            .chain(sources.is_empty().then_some(base))
            .chain(hlod_recipe_root.as_deref())
            .collect();
        let policy = water_settings.and_then(|water| water.compact_planar).map(|p| p.donor_cache);
        if hlod_recipe_root.is_some() && policy.is_none() {
            return Err("game --hlod-recipe-root requires a compact donor cache policy".into());
        }
        let recipe = policy
            .map(|_| render::water::cache::read_recipe(&vfs, hlod_recipe_root.as_deref()))
            .transpose()?;
        let target = recipe.as_ref().map(|recipe| recipe.target()).transpose()?;
        let forest_tiers = mundus_cook::hlod::forest_tiers::ForestTierPolicy::read_optional(&vfs)?;
        let forest = mundus_cook::hlod::forest_packets::ForestPacketPolicy::read_optional(&vfs)?
            .filter(|policy| forest_tiers.is_some() || !policy.startup_parents().is_empty())
            .map(Arc::new);
        if let Some(tiers) = &forest_tiers {
            let lower = forest.as_ref().ok_or("forest tiers require the canonical forest packet policy")?;
            let target = lower.target();
            if tiers.scope() != (target.world.as_str(), target.space.as_str()) {
                return Err("forest tier and canonical packet policies must select the same room".into());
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
        let placements = placement_startup::Startup::prepare_game(
            vfs.clone(), base, &authored, hlod_cache.as_deref(),
            target.as_ref().map(|t| (t.world.as_str(), t.space.as_str())),
            forest_source,
        )?;
        if hlod_cache.is_some() && placements.cut.is_none() {
            return Err(
                "--hlod-cache requires settings/packed-placements.json in the packed game".into(),
            );
        }
        let donor = if let Some((recipe, policy)) = recipe.zip(policy) {
            Some(render::water::cache::Startup::prepare(
                placements.cut.as_ref().ok_or("missing packed donor room")?, recipe,
                placements.products.as_deref().ok_or("missing packed donor store")?, policy)?)
        } else {
            None
        };
        let forest = forest
            .map(|policy| {
                placements
                    .forest_products
                    .clone()
                    .ok_or("missing private forest packet store")
                    .map(|output| (policy, output))
            })
            .transpose()?;
        let forest_tiers = forest_tiers
            .filter(|_| placements.forest_geometry_ready())
            .zip(forest.as_ref())
            .map(|(policy, (lower, output))| (policy, lower.clone(), output.clone()));
        let forest = forest.filter(|(policy, _)| !policy.startup_parents().is_empty());
        (placements.world.clone(), Some(placements), donor, forest, forest_tiers)
    };
    let vfs = placements.as_ref().map_or(vfs, |startup| startup.vfs.clone());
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
            .map(|&slot| index.meshes[slot].id.clone())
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
        return Err("shadow atlas restore requires an immutable packed world without export or editing".into());
    }
    let edit_route = edit_evidence
        .as_deref()
        .map(|dir| route::TerrainEditRoute::new(dir, &index, expect_terrain_edit_hold))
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
            )
            .and_then(|mut route| {
                route.first_turn_only = settings.flight_first_turn_only;
                route.settled_startup_capture = settings.flight_settled_startup_capture;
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
        primary_window: Some(Window {
            title: if author.is_some() {
                "Mundus · World editor"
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
        ..default()
    });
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
        space: index.spawn.space.clone(),
        pose: edit_route
            .as_ref()
            .map(route::TerrainEditRoute::camera)
            .or_else(|| flight_route.as_ref().map(route::TerrainFlightRoute::camera))
            .or_else(|| {
                large_edit_route
                    .as_ref()
                    .map(route::LargeTerrainEditRoute::camera)
            })
            .unwrap_or(index.spawn.pose),
        open: edit_route.is_none()
            && flight_route.is_none()
            && large_edit_route.is_none()
            && authoring_route.is_none()
            && ray_editor_evidence.is_none()
            && ray_sun_evidence.is_none()
            && local_shadow_motion_evidence.is_none()
            && lighting_profile_evidence.is_none(),
        crossings: 0,
        blocked: 0,
    })
    .insert_resource(texture::TextureStream::new(
        vfs.clone(),
        &index.textures,
        settings.texture,
        settings.texture_read_ahead,
        settings.load_delay,
        output,
    )?.with_memory(texture_memory))
    .insert_resource(texture_retention)
    .add_systems(
        PostUpdate,
        texture::track_authored_image_changes.after(bevy::asset::AssetEventSystems),
    )
    .insert_resource(
        geometry::MeshStream::new(
            vfs.clone(),
            index.clone(),
            settings.mesh,
            settings.load_delay,
            output.map(|dir| (dir, settings.mesh_attachments)),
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
    .insert_resource(SceneIndex::new(index))
    .insert_resource(stream)
    .add_plugins(plugins)
    .insert_resource(environment::EnvironmentControls {
        scripted_seconds: (output.is_some()
            || lighting_profile_evidence.is_some()
            || capture_spawn_fixed_environment)
            .then_some(0.0),
        ..default()
    })
    .add_plugins(bevy_water::water::material::WaterMaterialPlugin)
    .init_resource::<stream::PlacementDemand>()
    .add_plugins(render::PortalRenderer)
    .add_systems(
        Update,
        (
            route::drive,
            portal::fly
                .run_if(not(resource_exists::<rtgi::editor_route::Route>))
                .run_if(not(resource_exists::<editor::lighting::proof::Route>))
                .run_if(not(resource_exists::<route::TerrainEditRoute>))
                .run_if(not(resource_exists::<route::AuthoringResidencyRoute>))
                .run_if(not(resource_exists::<route::TerrainFlightRoute>))
                .run_if(not(resource_exists::<route::LargeTerrainEditRoute>))
                .run_if(not(resource_exists::<local_shadow_motion::Route>))
                .run_if(not(resource_exists::<spawn_capture::SpawnCapture>)),
            portal::advance,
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
    );
    if settings.main_spatial_middle_lod {
        bevy::pbr::install_main_view_mesh_lods(&mut app);
    }
    render::scene_probe::install(&mut app, &vfs)?;
    if let Some(placements) = placements {
        placements.install(&mut app)?;
    }
    if let Some((policy, output)) = forest {
        forest_startup::install(&mut app, &vfs, policy, output)?;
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
    if let Some((policy, lower, output)) = forest_tiers {
        forest_tier_startup::install(&mut app, &vfs, policy, lower, output)?;
        forest_discovery::dispatch::install(&mut app);
        forest_view::runtime::install(&mut app);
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
            && !settings.exterior_view.water.is_some_and(|water| water.planar_height_meters.is_some())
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
                &mut app, config, upload, c2, &vfs, &index, !verify_restored_atlas,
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
    let mut compact_paths = render::shadow_lod::products::Paths {
        authored: sources.iter().map(|source| source.path().to_owned()).collect(),
        prewarmed: sources
            .iter()
            .rev()
            .filter_map(|source| match source {
                Source::Packed(path) => Some(path.clone()),
                Source::Loose(_) => None,
            })
            .chain(hlod_editor_base.iter().cloned())
            .collect(),
        private_root: hlod_cache.clone(),
    };
    if sources.is_empty() {
        let default_pack = PathBuf::from("local-data/portal-lab");
        compact_paths.authored.push(default_pack.clone());
        compact_paths.prewarmed.push(default_pack);
    }
    compact_paths.authored.extend(
        user_dir.iter().chain(&hlod_editor_base).chain(&hlod_recipe_root).cloned(),
    );
    let shadow_policy = settings.exterior_view.shadows.unwrap_or_default();
    render::shadow_lod::products::install(&mut app, compact_paths, shadow_policy.directional_lod_error_texels);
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
    if settings.terrain_publish_before_motion && author.is_none() {
        app.add_systems(
            Update,
            terrain::publish_before_motion
                .after(portal::fly)
                .after(route::drive_terrain_flight)
                .before(route::sample_flight_guard)
                .before(portal::advance),
        );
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
                    editor::lighting::panel,
                    editor::texture_retention::panel,
                )
                    .chain(),
            );
            if output.is_none() && capture_spawn.is_none() && local_shadow_motion_evidence.is_none() {
                render::viewport_depth::install(&mut app);
                app.add_systems(
                    PostUpdate,
                    editor::viewport_pick::pick
                        .after(CameraUpdateSystems)
                        .after(TransformSystems::Propagate)
                        .after(EguiPostUpdateSet::ProcessOutput),
                );
            }
        }
    }
    if let Some(ray) = settings.ray_irradiance {
        rtgi::install(&mut app, vfs.clone(), ray);
    }
    if let Some(dir) = ray_sun_evidence {
        rtgi::sun_route::install(&mut app, dir, ray_sun_cost)?;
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
    if let Some(route) = authoring_route {
        app.insert_resource(route).add_systems(
            Update,
            route::record_authoring_residency.after(route::record),
        );
    }
    if let Some(route) = flight_route {
        if flight_sun_degrees_per_second.is_some_and(|speed| speed != 0.) {
            app.add_systems(
                Update,
                route::drive_flight_sun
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
            ),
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
        Some(render::atmosphere_proof::install(&mut app, directory, row.get()))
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
        let directory = flight_evidence.as_deref().ok_or("missing memory evidence directory")?;
        Some(render::gpu_frame_timing::pass_rows::memory::install(&mut app, directory)?)
    } else {
        None
    };
    let shadow_fragment_proof = render::shadow_fragment_proof::install(
        &mut app, alpha_evidence.as_deref(), settings.gpu_frame_timing || settings.gpu_pass_rows,
    )?;
    let alpha_mask_proof = render::alpha_mask_proof::install(
        &mut app,
        alpha_evidence.as_deref(),
        settings.gpu_frame_timing || settings.gpu_pass_rows,
    )?;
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
    let exit = app.run();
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
        writer.join().map_err(|_| "lighting memory writer panicked")??;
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

#[cfg(test)]
mod tests {
    use super::*;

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
            parse(&["--capture-spawn", "spawn.png", "--capture-spawn-wait-sun-fog"])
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
                parse(&["--terrain-flight-route", "flight", "--flight-span-meters", value])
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
