mod editor;
mod environment;
mod geometry;
mod portal;
mod render;
mod residency;
mod route;
mod stream;
mod terrain;
mod texture;

use bevy::{app::AppExit, prelude::*};
use bevy_egui::{EguiPlugin, EguiPrimaryContextPass};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{Portal, Pose, Space, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldEditor, WorldIndex};
use std::{
    collections::HashMap,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Resource)]
struct SceneIndex(
    Arc<WorldIndex>,
    HashMap<String, IndexedSpace>,
    Arc<ModelSlots>,
);

struct ModelSlots {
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

const USAGE: &str = "mundus-viewer [--loose DIR | --pack DIR]... [--route OUTPUT_DIR | --terrain-flight-route OUTPUT_DIR] [--load-delay-ms N]\nmundus-viewer --loose AUTHORING_DIR --editor USER_DIR [--route OUTPUT_DIR | --terrain-edit-route OUTPUT_DIR] [--load-delay-ms N]\nUse --flight-laps N and --flight-speed UNITS_PER_SECOND to configure --terrain-flight-route (defaults: 2 laps, 8 units/s outbound, 25% faster returning).\nUse --expect-terrain-edit-hold with --terrain-edit-route to require a GPU budget hold.\nAll modes accept --resolution WxH, --texture-gpu-bytes N, --texture-read-bytes N, --mesh-gpu-bytes N, --mesh-read-bytes N, --terrain-gpu-bytes N and --terrain-read-bytes N.\nWASD move, Q/E descend/ascend, right drag to look, Shift to sprint, O toggles the portal.";

fn resolution(value: &str) -> Result<(u32, u32), Box<dyn Error>> {
    let (width, height) = value
        .split_once('x')
        .ok_or("--resolution expects WxH in pixels")?;
    Ok((
        width.parse::<std::num::NonZeroU32>()?.get(),
        height.parse::<std::num::NonZeroU32>()?.get(),
    ))
}

enum Source {
    Loose(PathBuf),
    Packed(PathBuf),
}

impl Source {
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
) -> Result<(Arc<Vfs>, Option<editor::Editor>), Box<dyn Error>> {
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
        let world = WorldEditor::open(|key| {
            if key == USER_LAYER_KEY {
                user.read(key)
            } else {
                base.read(key)
            }
        })?;
        return Ok((base, Some(editor::Editor::new(world, directory.to_owned()))));
    }
    let mut mounts = sources
        .iter()
        .map(Source::mount)
        .collect::<io::Result<Vec<_>>>()?;
    if mounts.is_empty() {
        mounts.push(Mount::packed("local-data/portal-lab".as_ref())?);
    }
    Ok((Arc::new(Vfs::new(mounts)), None))
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let started = Instant::now();
    let mut args = std::env::args_os().skip(1);
    let mut sources = Vec::new();
    let mut user_dir = None;
    let mut evidence = None;
    let mut edit_evidence = None;
    let mut flight_evidence = None;
    let mut flight_laps = None;
    let mut flight_speed = None;
    let mut window_resolution = None;
    let mut expect_terrain_edit_hold = false;
    let mut delay = None;
    let mut budgets = texture::Budgets::default();
    let mut mesh_budgets = texture::Budgets::default();
    let mut terrain_budgets = residency::Budgets::default();
    while let Some(flag) = args.next() {
        let flag = flag.to_str().ok_or(USAGE)?;
        if matches!(flag, "--help" | "-h") {
            println!("{USAGE}");
            return Ok(AppExit::Success);
        }
        if flag == "--expect-terrain-edit-hold" {
            expect_terrain_edit_hold = true;
            continue;
        }
        let value = args.next().ok_or(USAGE)?;
        match flag {
            "--loose" => sources.push(Source::Loose(PathBuf::from(value))),
            "--pack" => sources.push(Source::Packed(PathBuf::from(value))),
            "--editor" => user_dir = Some(PathBuf::from(value)),
            "--route" => evidence = Some(PathBuf::from(value)),
            "--terrain-edit-route" => edit_evidence = Some(PathBuf::from(value)),
            "--terrain-flight-route" => flight_evidence = Some(PathBuf::from(value)),
            "--flight-laps" => flight_laps = Some(value.to_str().ok_or(USAGE)?.parse()?),
            "--flight-speed" => flight_speed = Some(value.to_str().ok_or(USAGE)?.parse()?),
            "--resolution" => window_resolution = Some(resolution(value.to_str().ok_or(USAGE)?)?),
            "--terrain-gpu-bytes" => {
                terrain_budgets.gpu_bytes = value.to_str().ok_or(USAGE)?.parse()?
            }
            "--terrain-read-bytes" => {
                terrain_budgets.read_bytes = value.to_str().ok_or(USAGE)?.parse()?
            }
            "--mesh-gpu-bytes" => mesh_budgets.gpu_bytes = value.to_str().ok_or(USAGE)?.parse()?,
            "--mesh-read-bytes" => {
                mesh_budgets.read_bytes = value.to_str().ok_or(USAGE)?.parse()?
            }
            "--texture-gpu-bytes" => budgets.gpu_bytes = value.to_str().ok_or(USAGE)?.parse()?,
            "--texture-read-bytes" => budgets.read_bytes = value.to_str().ok_or(USAGE)?.parse()?,
            "--load-delay-ms" => {
                delay = Some(Duration::from_millis(value.to_str().ok_or(USAGE)?.parse()?))
            }
            _ => return Err(USAGE.into()),
        }
    }
    if [&evidence, &edit_evidence, &flight_evidence]
        .into_iter()
        .filter(|route| route.is_some())
        .count()
        > 1
    {
        return Err(
            "choose one route: --route, --terrain-edit-route, or --terrain-flight-route".into(),
        );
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
    let output = evidence
        .as_deref()
        .or(edit_evidence.as_deref())
        .or(flight_evidence.as_deref());
    let delay = delay.unwrap_or_else(|| {
        if edit_evidence.is_some() {
            Duration::from_millis(80)
        } else {
            Duration::ZERO
        }
    });
    let (vfs, author) = open_inputs(&sources, user_dir.as_deref())?;
    let index = Arc::new(match &author {
        Some(editor) => editor.world.index().clone(),
        None => WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?,
    });
    let edit_route = edit_evidence
        .as_deref()
        .map(|dir| route::TerrainEditRoute::new(dir, &index, expect_terrain_edit_hold))
        .transpose()?;
    let flight_route = flight_evidence
        .as_deref()
        .map(|dir| {
            route::TerrainFlightRoute::new(dir, &vfs, &index, flight_laps, flight_speed, started)
        })
        .transpose()?;
    let mut app = App::new();
    app.insert_resource(Pilot {
        space: index.spawn.space.clone(),
        pose: edit_route
            .as_ref()
            .map(route::TerrainEditRoute::camera)
            .or_else(|| flight_route.as_ref().map(route::TerrainFlightRoute::camera))
            .unwrap_or(index.spawn.pose),
        open: edit_route.is_none() && flight_route.is_none(),
        crossings: 0,
        blocked: 0,
    })
    .insert_resource(texture::TextureStream::new(
        vfs.clone(),
        &index.textures,
        budgets,
        delay,
        output,
    )?)
    .insert_resource(geometry::MeshStream::new(
        vfs.clone(),
        index.clone(),
        mesh_budgets,
        delay,
        output,
    )?)
    .insert_resource(terrain::TerrainStream::new(
        vfs.clone(),
        terrain_budgets,
        delay,
        output,
    )?)
    .insert_resource(SceneIndex::new(index))
    .insert_resource(stream::Stream::new(vfs, delay))
    .add_plugins(
        DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: if author.is_some() {
                    "Mundus · World editor"
                } else if flight_route.is_some() {
                    "Mundus · Terrain flight"
                } else {
                    "Mundus · Portal lab"
                }
                .into(),
                resolution: window_resolution.map_or_else(
                    || (960, 600).into(),
                    |(width, height)| {
                        bevy::window::WindowResolution::new(width, height)
                            .with_scale_factor_override(1.0)
                    },
                ),
                ..default()
            }),
            ..default()
        }),
    )
    .insert_resource(environment::EnvironmentControls {
        scripted_seconds: output.is_some().then_some(0.0),
        ..default()
    })
    .init_resource::<environment::WaterNormals>()
    .add_plugins(render::PortalRenderer)
    .add_systems(
        Update,
        (
            route::drive,
            portal::fly
                .run_if(not(resource_exists::<route::TerrainEditRoute>))
                .run_if(not(resource_exists::<route::TerrainFlightRoute>)),
            portal::advance,
            stream::stream_spaces,
            environment::update,
            render::update_views,
            texture::update,
            geometry::update,
            terrain::update,
            route::record,
        )
            .chain(),
    );
    if let Some(editor) = author {
        app.insert_resource(editor);
        if edit_route.is_none() {
            app.add_plugins(EguiPlugin::default())
                .add_systems(EguiPrimaryContextPass, editor::panel);
        }
    }
    if let Some(route) = edit_route {
        app.insert_resource(route)
            .add_systems(Update, route::record_terrain_edit.after(route::record));
    }
    if let Some(route) = flight_route {
        app.insert_resource(route).add_systems(
            Update,
            (
                route::drive_terrain_flight
                    .after(route::drive)
                    .before(portal::advance),
                route::record_terrain_flight.after(terrain::update),
            ),
        );
    }
    if let Some(dir) = evidence {
        app.insert_resource(route::Route::new(dir)?)
            .add_plugins(bevy::render::diagnostic::RenderDiagnosticsPlugin);
        if app.world().resource::<SceneIndex>().0.id == "portal-lab" {
            route::install_render_proof(&mut app);
        }
    }
    app.init_resource::<portal::Motion>();
    Ok(app.run())
}
