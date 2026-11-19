use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::environment::{self, GrassCounts, WaterFlow, WaterNormals};
use crate::texture::{Subject, SubjectBounds, TextureStream};
use crate::{Pilot, SceneIndex, editor::Editor, portal, render::Surface, transform};
use bevy::{
    app::AppExit,
    asset::RenderAssetUsages,
    camera::visibility::{NoFrustumCulling, RenderLayers},
    ecs::system::SystemParam,
    light::NotShadowCaster,
    mesh::Indices,
    pbr::{
        ExtractedDirectionalLight, PendingShadowQueues, PreparedMaterial, Shadow,
        SpecializedMaterialPipelineCache,
    },
    prelude::*,
    render::{
        MainWorld,
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{
            CachedPipelineState, CachedRenderPipelineId, PipelineCache, PrimitiveTopology,
        },
        sync_world::MainEntity,
        view::RetainedViewEntity,
    },
    shader::ShaderCacheError,
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_vfs::Vfs;
use mundus_world::{Primitive, SpaceScene, Sun, Terrain};

pub const ROOM_LAYERS: [usize; 2] = [1, 2];

struct Object {
    mesh: Mesh,
    texture: Option<(String, SubjectBounds)>,
    material: StandardMaterial,
    water: Option<WaterFlow>,
    transform: Transform,
}

struct PreparedRoom {
    objects: Vec<Object>,
    sun: Option<Sun>,
    water_count: usize,
    grass_patch_count: usize,
    grass: GrassCounts,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RoomView {
    camera: Entity,
    shadows: bool,
}

#[derive(Clone, Copy, Default)]
enum Preparation {
    #[default]
    Unassigned,
    AwaitExtraction(RoomView),
    Checking(RoomView),
    Ready(RoomView),
}

impl Preparation {
    fn assign(&mut self, view: RoomView, reactivated: bool) -> bool {
        if let Self::AwaitExtraction(old) | Self::Checking(old) | Self::Ready(old) = *self
            && old == view
            && !reactivated
        {
            return false;
        }
        *self = Self::AwaitExtraction(view);
        true
    }

    fn check(&mut self) -> Option<RoomView> {
        match *self {
            // ExtractSchedule sees the pipelines queued by the previous render.
            // Wait for this assignment to run through extraction and queuing.
            Self::AwaitExtraction(view) => {
                *self = Self::Checking(view);
                None
            }
            Self::Checking(view) => Some(view),
            _ => None,
        }
    }

    fn ready(self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

struct Resident {
    sun: Option<Entity>,
    textures: Vec<Subject>,
    root: Entity,
    layer: usize,
    revision: u64,
    assets: Vec<(Entity, AssetId<Mesh>, AssetId<StandardMaterial>)>,
    preparation: Preparation,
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
    task: Task<Result<PreparedRoom, String>>,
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
                .is_some_and(|r| r.preparation.ready() && r.revision == self.revision)
    }
    pub fn prepare_view(
        &mut self,
        space: &str,
        camera: Entity,
        reactivated: bool,
        lights: &Query<&DirectionalLight>,
        commands: &mut Commands,
    ) {
        let Some(room) = self.resident.get_mut(space) else {
            return;
        };
        let shadows = room.sun.is_some_and(|sun| {
            lights
                .get(sun)
                .expect("published room sun")
                .shadow_maps_enabled
        });
        if room
            .preparation
            .assign(RoomView { camera, shadows }, reactivated)
        {
            // Warm all layouts even if the current pose faces away from them.
            for (entity, _, _) in &room.assets {
                commands.entity(*entity).insert(NoFrustumCulling);
            }
        }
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

fn pipeline_ready(cache: &PipelineCache, id: CachedRenderPipelineId) -> Result<bool, String> {
    match cache.get_render_pipeline_state(id) {
        CachedPipelineState::Ok(_) => Ok(true),
        CachedPipelineState::Err(
            ShaderCacheError::ShaderNotLoaded(_) | ShaderCacheError::ShaderImportNotYetAvailable,
        )
        | CachedPipelineState::Queued
        | CachedPipelineState::Creating(_) => Ok(false),
        CachedPipelineState::Err(err) => Err(format!("pipeline {id:?}: {err}")),
    }
}

#[derive(SystemParam)]
pub struct SunReadiness<'w, 's> {
    lights: Query<'w, 's, (&'static MainEntity, &'static ExtractedDirectionalLight)>,
    phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    pending: Res<'w, PendingShadowQueues>,
}

impl SunReadiness<'_, '_> {
    fn ready_batches(
        &self,
        sun: Entity,
        camera: Entity,
        shadows: bool,
        pipelines: &PipelineCache,
    ) -> Result<Option<usize>, String> {
        let Some((_, light)) = self.lights.iter().find(|(id, _)| id.id() == sun) else {
            return Ok(None);
        };
        if light.shadow_maps_enabled != shadows {
            return Ok(None);
        }
        let mut batch_count = 0;
        if shadows {
            for index in 0..light.cascade_shadow_config.bounds.len() {
                let view = RetainedViewEntity::new(sun.into(), Some(camera.into()), index as u32);
                let (Some(phase), Some(queue)) = (self.phases.get(&view), self.pending.get(&view))
                else {
                    return Ok(None);
                };
                if !queue.current_frame.is_empty() {
                    return Ok(None);
                }
                // A legitimately empty cascade is ready. Check pipelines only for
                // actual queued shadow draws, including the portal camera's cascades.
                let batches = phase
                    .multidrawable_meshes
                    .keys()
                    .chain(phase.batchable_meshes.keys().map(|(batch, _)| batch))
                    .chain(phase.unbatchable_meshes.keys().map(|(batch, _)| batch));
                for batch in batches {
                    batch_count += 1;
                    if !pipeline_ready(pipelines, batch.pipeline)? {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(batch_count))
    }
}

pub fn gpu_readiness(
    mut main_world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<PipelineCache>,
    specialized: Res<SpecializedMaterialPipelineCache>,
    sunlight: SunReadiness,
) {
    let stream = main_world.resource::<Stream>();
    if stream.aperture_ready
        && stream
            .resident
            .values()
            .all(|room| room.preparation.ready())
    {
        return;
    }
    let Some(surface) = main_world.get_resource::<Surface>() else {
        return;
    };
    let (main, aperture) = (surface.main_camera, surface.entity);
    let draw_ready = |camera: Entity, mesh: Entity| -> Result<bool, String> {
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(id) = specialized
            .get(&view)
            .and_then(|draws| draws.get(&bevy::render::sync_world::MainEntity::from(mesh)))
        else {
            return Ok(false);
        };
        pipeline_ready(&pipelines, *id)
            .map_err(|err| format!("view {camera:?}, mesh {mesh:?}: {err}"))
    };
    let result =
        main_world.resource_scope(|world, mut stream: Mut<Stream>| -> Result<(), String> {
            if !stream.aperture_ready {
                stream.aperture_ready = draw_ready(main, aperture)?;
            }
            for (name, room) in &mut stream.resident {
                let Some(view) = room.preparation.check() else {
                    continue;
                };
                let shadow_batches = if let Some(sun) = room.sun {
                    let Some(batches) = sunlight.ready_batches(sun, view.camera, view.shadows, &pipelines)? else { continue };
                    batches
                } else { 0 };
                let mut ready = true;
                for (entity, mesh, material) in &room.assets {
                    ready &= draw_ready(view.camera, *entity)?
                        && meshes.get(*mesh).is_some()
                        && materials.get(*material).is_some();
                }
                if ready {
                    room.preparation = Preparation::Ready(view);
                    for (entity, _, _) in &room.assets {
                        world.entity_mut(*entity).remove::<NoFrustumCulling>();
                    }
                    info!(
                        "GPU ready {name} view={} shadows_enabled={} shadow_batches={shadow_batches}",
                        if view.camera == main { "main" } else { "portal" }, view.shadows
                    );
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
    water_normals: Res<WaterNormals>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut exit: MessageWriter<AppExit>,
) {
    let target = portal::candidate(&index, &pilot, portal::aspect(&window))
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
                    Ok(room) => {
                        let Some(layer) = stream.layer_for_publish(&load.space) else {
                            error!("no render layer available for {}", load.space);
                            exit.write(AppExit::error());
                            return;
                        };
                        let layers = RenderLayers::layer(layer);
                        let mut assets = Vec::with_capacity(room.objects.len());
                        let mut subjects = Vec::new();
                        let mut sun_entity = None;
                        let root = commands
                            .spawn((Transform::default(), Visibility::default()))
                            .with_children(|parent| {
                                if let Some(sun) = &room.sun {
                                    sun_entity = Some(
                                        parent
                                            .spawn((environment::sunlight(sun), layers.clone()))
                                            .id(),
                                    );
                                }
                                for mut obj in room.objects {
                                    let mesh = meshes.add(obj.mesh);
                                    if obj.water.is_some() {
                                        obj.material.normal_map_texture =
                                            Some(water_normals.0.clone());
                                    }
                                    let mat = materials.add(obj.material);
                                    if let Some((id, bounds)) = obj.texture {
                                        subjects.push(Subject {
                                            slot: textures.slot(&id),
                                            bounds,
                                            material: mat.id(),
                                        });
                                    }
                                    let ids = (mesh.id(), mat.id());
                                    let mut entity = parent.spawn((
                                        Mesh3d(mesh),
                                        MeshMaterial3d(mat),
                                        obj.transform,
                                        layers.clone(),
                                    ));
                                    if let Some(flow) = obj.water {
                                        entity.insert((NotShadowCaster, flow));
                                    }
                                    assets.push((entity.id(), ids.0, ids.1));
                                }
                            })
                            .id();
                        info!(
                            "publish {} water_surfaces={} grass_patches={} grass_candidates={} grass_blades={} grass_meshes={} sun={} authored_shadows={}",
                            load.space,
                            room.water_count,
                            room.grass_patch_count,
                            room.grass.candidates,
                            room.grass.blades,
                            room.grass.meshes,
                            room.sun.is_some(),
                            room.sun.as_ref().is_some_and(|s| s.shadows),
                        );
                        if room.grass.unrepresentable != 0 {
                            warn!(
                                "{}: skipped {} grass blades outside GPU coordinate precision",
                                load.space, room.grass.unrepresentable
                            );
                        }
                        let room = Resident {
                            sun: sun_entity,
                            textures: subjects,
                            root,
                            layer,
                            revision,
                            assets,
                            preparation: Preparation::default(),
                        };
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            previous.release(&mut commands, &mut materials);
                        }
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
    let Some(space) = index.space(name) else {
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

fn prepare(scene: SpaceScene) -> Result<PreparedRoom, String> {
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
                material: StandardMaterial {
                    base_color: Color::srgb(r, g, b),
                    base_color_texture: p
                        .base_color_texture
                        .as_ref()
                        .map(|_| Handle::<Image>::default()),
                    perceptual_roughness: 0.85,
                    ..default()
                },
                water: None,
                texture: p
                    .base_color_texture
                    .map(|id| (id, SubjectBounds::new(transform(p.pose), p.primitive))),
                transform: transform(p.pose),
            }
        })
        .collect();
    let water_count = scene.water_surfaces.len();
    for surface in scene.water_surfaces {
        let (mesh, material, flow) = environment::water(surface)?;
        objects.push(Object {
            mesh,
            material,
            water: Some(flow),
            texture: None,
            transform: Transform::IDENTITY,
        });
    }
    let grass_patch_count = scene.grass_patches.len();
    let mut grass = GrassCounts::default();
    if let Some(terrain) = scene.terrain {
        grass = environment::grass(scene.grass_patches, &terrain, |mesh, material| {
            objects.push(Object {
                mesh,
                material,
                water: None,
                texture: None,
                transform: Transform::IDENTITY,
            });
        });
        objects.push(Object {
            mesh: terrain_mesh(terrain)?,
            texture: None,
            water: None,
            material: StandardMaterial {
                perceptual_roughness: 0.85,
                ..default()
            },
            transform: Transform::IDENTITY,
        });
    }
    Ok(PreparedRoom {
        objects,
        sun: scene.sun,
        water_count,
        grass_patch_count,
        grass,
    })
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
    fn changing_camera_shadow_mode_or_reactivating_rtt_requires_a_fresh_render() {
        let mut world = World::new();
        let main = world.spawn_empty().id();
        let portal = world.spawn_empty().id();
        let mut preparation = Preparation::default();
        for (camera, shadows, reactivated) in [
            (main, true, false),
            (portal, true, false),
            (portal, true, true),
            (portal, false, false),
            (portal, true, false),
            (main, true, false),
        ] {
            let view = RoomView { camera, shadows };
            assert!(preparation.assign(view, reactivated));
            assert!(!preparation.ready());
            assert_eq!(preparation.check(), None);
            assert!(!preparation.assign(view, false));
            assert_eq!(preparation.check(), Some(view));
            assert_eq!(preparation.check(), Some(view));
            preparation = Preparation::Ready(view);
            assert!(!preparation.assign(view, false));
            assert!(preparation.ready());
            assert_eq!(preparation.check(), None);
        }
    }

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
                    sun: None,
                    textures: Vec::new(),
                    root: Entity::PLACEHOLDER,
                    layer,
                    revision: 0,
                    assets: Vec::new(),
                    preparation: Preparation::default(),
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
