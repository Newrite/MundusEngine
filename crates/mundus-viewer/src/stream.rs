use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::{Pilot, SceneIndex, editor::Editor, portal, transform};
use bevy::{
    app::AppExit,
    asset::RenderAssetUsages,
    camera::visibility::RenderLayers,
    mesh::Indices,
    pbr::PreparedMaterial,
    prelude::*,
    render::{
        MainWorld,
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_resource::{PipelineCache, PrimitiveTopology},
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_vfs::Vfs;
use mundus_world::{Primitive, SpaceScene, Terrain};

struct Object {
    mesh: Mesh,
    color: Color,
    transform: Transform,
}

struct Resident {
    root: Entity,
    revision: u64,
    assets: Vec<(AssetId<Mesh>, AssetId<StandardMaterial>)>,
    ready: bool,
}

struct Load {
    space: String,
    revision: u64,
    cancelled: bool,
    task: Task<Result<Vec<Object>, String>>,
}

#[derive(Resource)]
pub struct Stream {
    vfs: Arc<Vfs>,
    delay: Duration,
    inflight: Option<Load>,
    resident: BTreeMap<String, Resident>,
    failed: HashSet<String>,
    pub revision: u64,
    pub discarded: u32,
    pub requested: u32,
}

impl Stream {
    pub fn new(vfs: Arc<Vfs>, delay: Duration) -> Self {
        Self {
            vfs,
            delay,
            inflight: None,
            resident: BTreeMap::new(),
            failed: HashSet::new(),
            revision: 0,
            discarded: 0,
            requested: 0,
        }
    }
    pub fn ready(&self, space: &str) -> bool {
        self.resident
            .get(space)
            .is_some_and(|r| r.ready && r.revision == self.revision)
    }
    pub fn resident_names(&self) -> impl Iterator<Item = &str> {
        self.resident.keys().map(String::as_str)
    }
    pub fn loading(&self) -> Option<&str> {
        self.inflight.as_ref().map(|l| l.space.as_str())
    }
}

pub fn gpu_readiness(
    mut main_world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<PipelineCache>,
) {
    let Some(mut stream) = main_world.get_resource_mut::<Stream>() else {
        return;
    };
    if pipelines.waiting_pipelines().next().is_some() {
        return;
    }
    for (name, room) in &mut stream.resident {
        if !room.ready
            && room
                .assets
                .iter()
                .all(|(m, s)| meshes.get(*m).is_some() && materials.get(*s).is_some())
        {
            room.ready = true;
            info!("GPU ready {name}");
        }
    }
}

pub fn layer(index: &mundus_world::WorldIndex, space: &str) -> RenderLayers {
    // Layer zero is reserved for the main view's aperture.
    let number = index
        .spaces
        .iter()
        .position(|s| s.id == space)
        .expect("validated space");
    RenderLayers::layer(number + 1)
}

pub fn stream_spaces(
    mut commands: Commands,
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    window: Single<&Window, With<PrimaryWindow>>,
    editor: Option<Res<Editor>>,
    mut stream: ResMut<Stream>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut exit: MessageWriter<AppExit>,
) {
    let target = portal::candidate(&index.0, &pilot, portal::aspect(&window))
        .filter(|c| c.demand)
        .map(|c| c.target.space.as_str());
    let wanted = |s: &str| s == pilot.space || Some(s) == target;
    stream.resident.retain(|name, room| {
        if wanted(name) {
            return true;
        }
        commands.entity(room.root).despawn();
        info!("release {name}");
        false
    });
    stream.failed.retain(|name| wanted(name));
    let revision = stream.revision;
    if let Some(load) = stream.inflight.as_mut() {
        load.cancelled |= !wanted(&load.space) || load.revision != revision;
        if let Some(result) = block_on(poll_once(&mut load.task)) {
            let load = stream.inflight.take().expect("polled active load");
            if load.cancelled {
                stream.discarded += 1;
                info!("discard {}", load.space);
            } else {
                match result {
                    Ok(objects) => {
                        let layers = layer(&index.0, &load.space);
                        let mut assets = Vec::with_capacity(objects.len());
                        let root = commands
                            .spawn((Transform::default(), Visibility::default()))
                            .with_children(|parent| {
                                for obj in objects {
                                    let mesh = meshes.add(obj.mesh);
                                    let mat = materials.add(StandardMaterial {
                                        base_color: obj.color,
                                        perceptual_roughness: 0.85,
                                        ..default()
                                    });
                                    assets.push((mesh.id(), mat.id()));
                                    parent.spawn((
                                        Mesh3d(mesh),
                                        MeshMaterial3d(mat),
                                        obj.transform,
                                        layers.clone(),
                                    ));
                                }
                            })
                            .id();
                        let room = Resident {
                            root,
                            revision,
                            assets,
                            ready: false,
                        };
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            commands.entity(previous.root).despawn();
                        }
                        info!("publish {}", load.space);
                    }
                    Err(err) => {
                        error!("loading {}: {err}", load.space);
                        if load.space == pilot.space {
                            exit.write(AppExit::error());
                        }
                        stream.failed.insert(load.space);
                    }
                }
            }
        }
    }
    if stream.inflight.is_some() {
        return;
    }
    let next = std::iter::once(pilot.space.as_str())
        .chain(target)
        .find(|s| {
            !stream.failed.contains(*s)
                && !stream
                    .resident
                    .get(*s)
                    .is_some_and(|r| r.revision == revision)
        });
    let Some(name) = next else { return };
    let Some(space) = index.0.spaces.iter().find(|s| s.id == name) else {
        return;
    };
    let key = space.scene.clone();
    let snapshot = editor.and_then(|e| e.world.scene(name).cloned());
    let vfs = Arc::clone(&stream.vfs);
    let index = Arc::clone(&index.0);
    let expected = name.to_owned();
    let delay = stream.delay;
    info!("request {name}");
    stream.requested += 1;
    stream.inflight = Some(Load {
        space: name.to_owned(),
        revision,
        cancelled: false,
        task: IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let scene = match snapshot {
                Some(scene) => scene,
                None => {
                    let bytes = vfs.read(&key).map_err(|e| format!("{key}: {e}"))?;
                    SpaceScene::from_bytes(&bytes).map_err(|e| format!("{key}: {e}"))?
                }
            };
            index.check_scene(&scene).map_err(|e| e.to_string())?;
            if scene.space != expected {
                return Err(format!("{key}: expected {expected}, got {}", scene.space));
            }
            prepare(scene)
        }),
    });
}

fn prepare(scene: SpaceScene) -> Result<Vec<Object>, String> {
    let mut objects: Vec<_> = scene
        .placements
        .into_iter()
        .map(|p| {
            let mesh = match p.primitive {
                Primitive::Box { size: [x, y, z] } => Mesh::from(Cuboid::new(x, y, z)),
                Primitive::Sphere { radius } => Mesh::from(Sphere::new(radius)),
                Primitive::Cylinder { radius, height } => Mesh::from(Cylinder::new(radius, height)),
            };
            let [r, g, b] = p.color;
            Object {
                mesh,
                color: Color::srgb(r, g, b),
                transform: transform(p.pose),
            }
        })
        .collect();
    if let Some(terrain) = scene.terrain {
        objects.push(Object {
            mesh: terrain_mesh(terrain)?,
            color: Color::WHITE,
            transform: Transform::IDENTITY,
        });
    }
    Ok(objects)
}

fn terrain_mesh(t: Terrain) -> Result<Mesh, String> {
    let [w, h] = t.dimensions;
    let last =
        u32::try_from(t.samples.len() - 1).map_err(|_| "terrain exceeds u32 mesh indexing")?;
    debug_assert_eq!(u64::from(last) + 1, u64::from(w) * u64::from(h));
    let mut positions = Vec::with_capacity(t.samples.len());
    let mut colors = Vec::with_capacity(t.samples.len());
    for (i, sample) in t.samples.iter().enumerate() {
        let i = i as u32;
        positions.push(
            t.sample_position([i % w, i / w])
                .ok_or("invalid terrain sample coordinate")?,
        );
        // A deterministic false-color material display makes all authorable u16 IDs inspectable.
        let hue = (sample.material as f32 * 137.508 + 107.) % 360.;
        colors.push(Color::hsl(hue, 0.42, 0.43).to_linear().to_f32_array());
    }
    let mut indices = Vec::new();
    for z in 0..h - 1 {
        for x in 0..w - 1 {
            let i = z * w + x;
            indices.extend_from_slice(&[i, i + w, i + 1, i + 1, i + w, i + w + 1]);
        }
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
    .with_inserted_indices(Indices::U32(indices));
    mesh.compute_smooth_normals();
    Ok(mesh)
}
