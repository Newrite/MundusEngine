use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::texture::{Subject, SubjectBounds, TextureStream};
use crate::{Pilot, SceneIndex, editor::Editor, portal, render::Surface, transform};
use bevy::{
    app::AppExit,
    asset::RenderAssetUsages,
    camera::visibility::{NoFrustumCulling, RenderLayers},
    mesh::Indices,
    pbr::{PreparedMaterial, SpecializedMaterialPipelineCache},
    prelude::*,
    render::{
        MainWorld,
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_resource::{CachedPipelineState, PipelineCache, PrimitiveTopology},
        view::RetainedViewEntity,
    },
    shader::ShaderCacheError,
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_vfs::Vfs;
use mundus_world::{Primitive, SpaceScene, Terrain};

pub const ROOM_LAYERS: [usize; 2] = [1, 2];

struct Object {
    mesh: Mesh,
    texture: Option<(String, SubjectBounds)>,
    color: Color,
    transform: Transform,
}

struct Resident {
    textures: Vec<Subject>,
    root: Entity,
    layer: usize,
    revision: u64,
    assets: Vec<(Entity, AssetId<Mesh>, AssetId<StandardMaterial>)>,
    ready: bool,
}

impl Resident {
    fn release(&self, commands: &mut Commands, materials: &mut Assets<StandardMaterial>) {
        commands.entity(self.root).despawn();
        // A per-placement material exclusively belongs to this room. Drop its
        // image handle together with the room, including during editor republish.
        for subject in &self.textures {
            materials.remove(subject.material);
        }
    }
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
    pub aperture_ready: bool,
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
            aperture_ready: false,
            discarded: 0,
            requested: 0,
        }
    }
    pub fn ready(&self, space: &str) -> bool {
        self.aperture_ready
            && self
                .resident
                .get(space)
                .is_some_and(|r| r.ready && r.revision == self.revision)
    }
    pub fn resident_names(&self) -> impl Iterator<Item = &str> {
        self.resident.keys().map(String::as_str)
    }
    pub fn subjects(&self, space: &str) -> &[Subject] {
        self.resident.get(space).map_or(&[], |room| &room.textures)
    }

    pub fn subjects_in_rooms(&self) -> impl Iterator<Item = (&str, &Subject)> {
        self.resident
            .iter()
            .flat_map(|(name, room)| room.textures.iter().map(move |s| (name.as_str(), s)))
    }

    pub fn loading(&self) -> Option<&str> {
        self.inflight.as_ref().map(|l| l.space.as_str())
    }

    pub fn layers(&self, space: &str) -> RenderLayers {
        self.resident
            .get(space)
            .map_or_else(RenderLayers::none, |room| RenderLayers::layer(room.layer))
    }

    fn layer_for_publish(&self, space: &str) -> Option<usize> {
        if let Some(room) = self.resident.get(space) {
            return Some(room.layer);
        }
        ROOM_LAYERS
            .into_iter()
            .find(|layer| self.resident.values().all(|room| room.layer != *layer))
    }
}

pub fn gpu_readiness(
    mut main_world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<PipelineCache>,
    specialized: Res<SpecializedMaterialPipelineCache>,
) {
    let stream = main_world.resource::<Stream>();
    if stream.aperture_ready && stream.resident.values().all(|room| room.ready) {
        return;
    }
    let Some(surface) = main_world.get_resource::<Surface>() else {
        return;
    };
    let (main, portal, aperture) = (surface.main_camera, surface.portal_camera, surface.entity);
    let draw_ready = |camera: Entity, mesh: Entity| -> Result<bool, String> {
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(id) = specialized
            .get(&view)
            .and_then(|draws| draws.get(&bevy::render::sync_world::MainEntity::from(mesh)))
        else {
            return Ok(false);
        };
        match pipelines.get_render_pipeline_state(*id) {
            CachedPipelineState::Ok(_) => Ok(true),
            CachedPipelineState::Err(
                ShaderCacheError::ShaderNotLoaded(_)
                | ShaderCacheError::ShaderImportNotYetAvailable,
            )
            | CachedPipelineState::Queued
            | CachedPipelineState::Creating(_) => Ok(false),
            CachedPipelineState::Err(err) => Err(format!(
                "pipeline {id:?} for view {camera:?}, mesh {mesh:?}: {err}"
            )),
        }
    };
    let result =
        main_world.resource_scope(|world, mut stream: Mut<Stream>| -> Result<(), String> {
            if !stream.aperture_ready {
                stream.aperture_ready = draw_ready(main, aperture)?;
            }
            let current = &world.resource::<Pilot>().space;
            for (name, room) in &mut stream.resident {
                if room.ready {
                    continue;
                }
                let camera = if name == current { main } else { portal };
                let mut ready = true;
                for (entity, mesh, material) in &room.assets {
                    ready &= draw_ready(camera, *entity)?
                        && meshes.get(*mesh).is_some()
                        && materials.get(*material).is_some();
                }
                if ready {
                    room.ready = true;
                    info!("GPU ready {name}");
                }
            }
            // Bootstrap even offscreen meshes once so every concrete material/layout
            // specializes. Restore normal frustum culling as soon as its GPU draw exists.
            for room in stream
                .resident
                .values_mut()
                .filter(|r| r.ready && !r.assets.is_empty())
            {
                for (entity, _, _) in std::mem::take(&mut room.assets) {
                    world.entity_mut(entity).remove::<NoFrustumCulling>();
                }
            }
            Ok(())
        });
    if let Err(err) = result {
        error!("scene draw preparation failed: {err}");
        main_world.write_message(AppExit::error());
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Scene streaming declares its ECS resource access"
)]
pub fn stream_spaces(
    mut commands: Commands,
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    window: Single<&Window, With<PrimaryWindow>>,
    editor: Option<Res<Editor>>,
    mut stream: ResMut<Stream>,
    textures: Res<TextureStream>,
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
        room.release(&mut commands, &mut materials);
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
                        let Some(layer) = stream.layer_for_publish(&load.space) else {
                            error!("no render layer available for {}", load.space);
                            exit.write(AppExit::error());
                            return;
                        };
                        let layers = RenderLayers::layer(layer);
                        let mut assets = Vec::with_capacity(objects.len());
                        let mut subjects = Vec::new();
                        let root = commands
                            .spawn((Transform::default(), Visibility::default()))
                            .with_children(|parent| {
                                for obj in objects {
                                    let mesh = meshes.add(obj.mesh);
                                    let mat = materials.add(StandardMaterial {
                                        base_color: obj.color,
                                        base_color_texture: obj
                                            .texture
                                            .as_ref()
                                            .map(|_| Handle::<Image>::default()),
                                        perceptual_roughness: 0.85,
                                        ..default()
                                    });
                                    if let Some((id, bounds)) = obj.texture {
                                        subjects.push(Subject {
                                            slot: textures.slot(&id),
                                            bounds,
                                            material: mat.id(),
                                        });
                                    }
                                    let ids = (mesh.id(), mat.id());
                                    let entity = parent
                                        .spawn((
                                            Mesh3d(mesh),
                                            MeshMaterial3d(mat),
                                            obj.transform,
                                            layers.clone(),
                                            NoFrustumCulling,
                                        ))
                                        .id();
                                    assets.push((entity, ids.0, ids.1));
                                }
                            })
                            .id();
                        let room = Resident {
                            textures: subjects,
                            root,
                            layer,
                            revision,
                            assets,
                            ready: false,
                        };
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            previous.release(&mut commands, &mut materials);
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
    let texture_slots = textures.slots();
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
            index
                .check_scene_with_textures(&scene, |id| texture_slots.contains_key(id))
                .map_err(|e| e.to_string())?;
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
                texture: p
                    .base_color_texture
                    .map(|id| (id, SubjectBounds::new(transform(p.pose), p.primitive))),
                color: Color::srgb(r, g, b),
                transform: transform(p.pose),
            }
        })
        .collect();
    if let Some(terrain) = scene.terrain {
        objects.push(Object {
            mesh: terrain_mesh(terrain)?,
            texture: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_layers_follow_residency_past_sixty_four_world_spaces() {
        let mut stream = Stream::new(Arc::new(Vfs::new(vec![])), Duration::ZERO);
        let mut current = String::from("space-0");
        for number in 1..=257 {
            let next = format!("space-{number}");
            let layer = stream.layer_for_publish(&next).unwrap();
            stream.resident.insert(
                next.clone(),
                Resident {
                    textures: Vec::new(),
                    root: Entity::PLACEHOLDER,
                    layer,
                    revision: 0,
                    assets: Vec::new(),
                    ready: true,
                },
            );
            assert!(!stream.layers(&current).intersects(&stream.layers(&next)));
            assert_eq!(stream.layer_for_publish(&next), Some(layer));
            stream.resident.remove(&current);
            current = next;
        }
        assert_eq!(stream.resident_names().count(), 1);
    }
}
