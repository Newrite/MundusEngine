use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Weak},
    time::Duration,
};

use crate::environment::{self, WaterFlow, WaterNormals};
use crate::texture::{Subject, SubjectBounds, TextureStream};
use crate::{
    Pilot, SceneIndex, editor::Editor, geometry::MeshStream, portal, render::Surface, transform,
};
use bevy::{
    app::AppExit,
    asset::StrongHandle,
    camera::visibility::{NoFrustumCulling, RenderLayers},
    ecs::system::SystemParam,
    light::NotShadowCaster,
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
        render_resource::{CachedPipelineState, CachedRenderPipelineId, PipelineCache},
        sync_world::MainEntity,
        view::RetainedViewEntity,
    },
    shader::ShaderCacheError,
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_vfs::Vfs;
use mundus_world::{BaseGeometry, Placement, Primitive, SpaceScene, Sun};

pub const ROOM_LAYERS: [usize; 2] = [1, 2];
type TerrainChanges = (
    u64,
    BTreeSet<[u32; 2]>,
    Vec<mundus_world::TerrainSampleChange>,
);

struct Object {
    mesh: Mesh,
    material: StandardMaterial,
    water: Option<WaterFlow>,
    transform: Transform,
}

struct PreparedRoom {
    placements: Vec<Placement>,
    objects: Vec<Object>,
    sun: Option<Sun>,
    water_count: usize,
    grass_patch_count: usize,
    terrain: Option<Arc<crate::terrain::PageSource>>,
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

type DrawAsset = (Entity, Option<AssetId<Mesh>>, AssetId<StandardMaterial>);

struct Resident {
    terrain: Option<Arc<crate::terrain::PageSource>>,
    terrain_draws: BTreeMap<Entity, DrawAsset>,
    coverage_ready: bool,
    sun: Option<Entity>,
    textures: Vec<Subject>,
    root: Entity,
    layer: usize,
    revision: u64,
    assets: Vec<DrawAsset>,
    placements: Vec<MeshPlacement>,
    preparation: Preparation,
}

impl Resident {
    fn covered(&self) -> bool {
        self.terrain.is_none() || self.coverage_ready
    }
    fn draws(&self) -> impl Iterator<Item = &DrawAsset> {
        self.assets.iter().chain(self.terrain_draws.values())
    }
}

pub struct MeshPlacement {
    pub record: Arc<Placement>,
    pub slot: usize,
    pub bounds: SubjectBounds,
    draw: usize,
}

/// Authored identity survives visual handle swaps and is recovered from
/// the same records after a room unload, edit, or process restart.
#[derive(Component)]
pub struct PlacementIdentity {
    pub space: Arc<str>,
    pub record: Arc<Placement>,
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
    edit_epoch: u64,
    pub(crate) terrain_changes: BTreeMap<String, TerrainChanges>,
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
            edit_epoch: 0,
            terrain_changes: BTreeMap::new(),
            revision: 0,
            aperture_ready: false,
            discarded: 0,
            requested: 0,
        }
    }
    pub fn terrain_changed(
        &mut self,
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<mundus_world::TerrainSampleChange>,
    ) {
        self.edit_epoch += 1;
        let (epoch, dirty, changes) = self.terrain_changes.entry(space).or_default();
        *epoch = self.edit_epoch;
        dirty.extend(pages);
        changes.extend(samples);
    }

    pub fn ready(&self, space: &str) -> bool {
        self.aperture_ready
            && self.resident.get(space).is_some_and(|r| {
                r.preparation.ready() && r.covered() && r.revision == self.revision
            })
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
            for (entity, _, _) in room.draws() {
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

    pub fn mesh_subjects(&self) -> impl Iterator<Item = (&str, &MeshPlacement)> {
        self.resident
            .iter()
            .flat_map(|(name, room)| room.placements.iter().map(move |p| (name.as_str(), p)))
    }

    pub fn mesh_bounds(&self, space: &str, id: &str) -> Option<SubjectBounds> {
        Some(
            self.resident
                .get(space)?
                .placements
                .iter()
                .find(|p| p.record.id == id)?
                .bounds,
        )
    }

    pub fn mesh_placement(
        &self,
        space: &str,
        id: &str,
    ) -> Option<(&str, Entity, AssetId<Mesh>, AssetId<StandardMaterial>)> {
        let room = self.resident.get(space)?;
        let placement = room.placements.iter().find(|p| p.record.id == id)?;
        let (entity, mesh, material) = room.assets[placement.draw];
        Some((&placement.record.base, entity, mesh?, material))
    }

    pub fn bind_geometry(&mut self, geometry: &mut MeshStream, commands: &mut Commands) {
        for (name, room) in &mut self.resident {
            for placement in &room.placements {
                let Some((tier, mesh)) = geometry.selected(placement.slot) else {
                    continue;
                };
                let (entity, current, material) = &mut room.assets[placement.draw];
                if *current == Some(mesh.id()) {
                    continue;
                }
                // Streamed tiers have the same topology, attributes, material
                // and shadow pipeline. A confirmed replacement can reuse its
                // entity's prepared view while the first binding must warm it.
                if current.is_none() {
                    room.preparation = Preparation::Unassigned;
                }
                *current = Some(mesh.id());
                commands.entity(*entity).insert(Mesh3d(mesh.clone()));
                geometry.attached(tier, name, placement, *material);
            }
        }
    }

    pub(crate) fn terrain_rooms(
        &self,
    ) -> impl Iterator<Item = (&str, Entity, u64, &Arc<crate::terrain::PageSource>)> {
        self.resident.iter().filter_map(|(name, room)| {
            Some((
                name.as_str(),
                room.root,
                room.revision,
                room.terrain.as_ref()?,
            ))
        })
    }

    pub(crate) fn bind_coarse(
        &mut self,
        space: &str,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: AssetId<StandardMaterial>,
    ) -> bool {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws
            .insert(entity, (entity, Some(mesh), material));
        !room.preparation.ready()
    }

    pub(crate) fn unbind_coarse(&mut self, space: &str, entity: Entity) {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws.remove(&entity);
    }

    pub(crate) fn bind_terrain_lod(&mut self, space: &str, entity: Entity, mesh: AssetId<Mesh>) {
        self.resident
            .get_mut(space)
            .expect("current terrain room")
            .terrain_draws
            .get_mut(&entity)
            .expect("bound terrain page")
            .1 = Some(mesh);
    }

    pub(crate) fn set_coverage(&mut self, space: &str, covered: bool) {
        self.resident
            .get_mut(space)
            .expect("current terrain room")
            .coverage_ready = covered;
    }

    pub(crate) fn covered_at(
        &self,
        terrain: &crate::terrain::TerrainStream,
        space: &str,
        eye: Vec3,
    ) -> bool {
        self.resident.get(space).is_some_and(|r| {
            r.revision == self.revision
                && (r.terrain.is_none() || terrain.covered_at(space, r.root, eye))
        })
    }

    #[cfg(test)]
    pub(crate) fn mark_test_view_ready(&mut self, space: &str) {
        self.aperture_ready = true;
        let room = self.resident.get_mut(space).unwrap();
        room.coverage_ready = true;
        room.preparation = Preparation::Ready(RoomView {
            camera: Entity::PLACEHOLDER,
            shadows: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn terrain_draw_count(&self, space: &str) -> usize {
        self.resident[space].terrain_draws.len()
    }

    #[cfg(test)]
    pub(crate) fn register_test_terrain(
        &mut self,
        name: &str,
        root: Entity,
        source: Arc<crate::terrain::PageSource>,
    ) {
        self.resident.insert(
            name.to_owned(),
            Resident {
                terrain: Some(source),
                terrain_draws: default(),
                coverage_ready: false,
                sun: None,
                textures: Vec::new(),
                root,
                layer: 1,
                revision: self.revision,
                assets: Vec::new(),
                placements: Vec::new(),
                preparation: Preparation::default(),
            },
        );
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
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.room").entered();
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
                if !room.covered() { continue; }
                let mut ready = true;
                for (entity, mesh, material) in room.draws() {
                    ready &= mesh.is_some_and(|id| meshes.get(id).is_some())
                        && draw_ready(view.camera, *entity)?
                        && materials.get(*material).is_some();
                }
                if ready {
                    room.preparation = Preparation::Ready(view);
                    for (entity, _, _) in room.draws() {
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
    mut shared: Local<PlacementAssets>,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.room").entered();
    let target = portal::candidate(&index, &pilot, portal::aspect(&window))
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
                    Ok(room) => {
                        let Some(layer) = stream.layer_for_publish(&load.space) else {
                            error!("no render layer available for {}", load.space);
                            exit.write(AppExit::error());
                            return;
                        };
                        let layers = RenderLayers::layer(layer);
                        let mut assets = Vec::with_capacity(room.objects.len());
                        let mut subjects = Vec::new();
                        let mut placements = Vec::new();
                        let space_id: Arc<str> = load.space.as_str().into();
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
                                    assets.push((entity.id(), Some(ids.0), ids.1));
                                }
                                for p in room.placements {
                                    let p = Arc::new(p);
                                    let base_slot = index.2.bases[&p.base];
                                    let base = &index.0.base_objects[base_slot];
                                    let pose = transform(p.pose);
                                    let texture = base
                                        .base_color_texture
                                        .as_ref()
                                        .map(|id| textures.slot(id));
                                    let mat = shared.material(base.color, texture, &mut materials);
                                    let material = mat.id();
                                    let mut entity = parent.spawn((
                                        MeshMaterial3d(mat),
                                        pose,
                                        layers.clone(),
                                        PlacementIdentity {
                                            space: space_id.clone(),
                                            record: p.clone(),
                                        },
                                    ));
                                    let (mesh, bounds) = match &base.geometry {
                                        BaseGeometry::Primitive { primitive } => {
                                            let mesh = shared.primitive(
                                                base_slot,
                                                *primitive,
                                                &mut meshes,
                                            );
                                            let id = mesh.id();
                                            entity.insert(Mesh3d(mesh));
                                            (Some(id), SubjectBounds::new(pose, *primitive))
                                        }
                                        BaseGeometry::Mesh { mesh } => {
                                            let slot = index.2.meshes[mesh];
                                            let local = index.0.meshes[slot].bounds;
                                            let bounds = SubjectBounds::mesh(pose, local);
                                            entity.insert(
                                                bevy::camera::primitives::Aabb::from_min_max(
                                                    local.min.into(),
                                                    local.max.into(),
                                                ),
                                            );
                                            placements.push(MeshPlacement {
                                                record: p,
                                                slot,
                                                bounds,
                                                draw: assets.len(),
                                            });
                                            (None, bounds)
                                        }
                                    };
                                    if let Some(slot) = texture {
                                        subjects.push(Subject {
                                            slot,
                                            bounds,
                                            material,
                                        });
                                    }
                                    assets.push((entity.id(), mesh, material));
                                }
                            })
                            .id();
                        info!(
                            "publish {} water_surfaces={} grass_patches={} sun={} authored_shadows={}",
                            load.space,
                            room.water_count,
                            room.grass_patch_count,
                            room.sun.is_some(),
                            room.sun.as_ref().is_some_and(|s| s.shadows)
                        );
                        let room = Resident {
                            terrain: room.terrain,
                            terrain_draws: default(),
                            coverage_ready: false,
                            sun: sun_entity,
                            textures: subjects,
                            root,
                            layer,
                            revision,
                            assets,
                            placements,
                            preparation: Preparation::default(),
                        };
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            commands.entity(previous.root).despawn();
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
    let space = space.clone();
    let key = space.scene.clone();
    // WorldEditor validates records when opening a layer and before each edit.
    // Freeze room metadata for publication. Terrain workers snapshot samples
    // separately, only once a page is admitted to the streaming budget.
    let snapshot = editor.as_ref().map(|e| {
        let scene = e.world.scene(name).expect("editor owns indexed scene");
        SpaceScene {
            terrain: None,
            terrain_pages: scene.terrain.as_ref().map(Into::into),
            placements: scene.placements.clone(),
            sun: scene.sun,
            water_surfaces: scene.water_surfaces.clone(),
            grass_patches: scene.grass_patches.clone(),
            version: scene.version,
            space: scene.space.clone(),
        }
    });
    let vfs = Arc::clone(&stream.vfs);
    let slots = Arc::clone(&index.2);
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
            if let Some(scene) = snapshot {
                return prepare(scene, space.bounds, true);
            }
            let scene = {
                let bytes = {
                    #[cfg(feature = "tracy")]
                    let _zone = info_span!("streaming.worker.room.read").entered();
                    vfs.read(&key).map_err(|e| format!("{key}: {e}"))?
                };
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.room.decode").entered();
                SpaceScene::from_bytes(&bytes).map_err(|e| format!("{key}: {e}"))?
            };
            scene
                .check_in_space(
                    &space,
                    index.representation,
                    |id| slots.bases.get(id).map(|&i| &index.base_objects[i]),
                    |id| slots.meshes.get(id).map(|&i| &index.meshes[i]),
                )
                .map_err(|e| e.to_string())?;
            if scene.space != expected {
                return Err(format!("{key}: expected {expected}, got {}", scene.space));
            }
            prepare(scene, space.bounds, false)
        }),
    });
}

fn prepare(
    scene: SpaceScene,
    bounds: mundus_world::Bounds,
    editor: bool,
) -> Result<PreparedRoom, String> {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.worker.room.prepare").entered();
    let mut objects = Vec::new();
    let water_count = scene.water_surfaces.len();
    for surface in scene.water_surfaces {
        let (mesh, material, flow) = environment::water(surface)?;
        objects.push(Object {
            mesh,
            material,
            water: Some(flow),
            transform: Transform::IDENTITY,
        });
    }
    let grass_patch_count = scene.grass_patches.len();
    use crate::terrain::{PageData, PageSource};
    let terrain = match (scene.terrain_pages, scene.terrain) {
        (Some(layout), None) => Some((
            layout,
            if editor {
                PageData::Editor
            } else {
                PageData::Cooked
            },
        )),
        (None, Some(terrain)) => Some(((&terrain).into(), PageData::Authoring(terrain))),
        (None, None) => None,
        (Some(_), Some(_)) => return Err("conflicting terrain representations".into()),
    }
    .map(|(layout, data)| Arc::new(PageSource::new(layout, data, scene.grass_patches, bounds)));
    Ok(PreparedRoom {
        placements: scene.placements,
        objects,
        sun: scene.sun,
        water_count,
        grass_patch_count,
        terrain,
    })
}

// Non-owning indices let room/entity handles control asset lifetime. A new
// room can acquire a live shared asset or recreate one after the last unload.
#[derive(Default)]
pub struct PlacementAssets {
    primitives: HashMap<usize, Weak<StrongHandle>>,
    materials: HashMap<([u32; 3], Option<usize>), Weak<StrongHandle>>,
}

/// All placements clone the same Bevy strong handle. Reacquiring an
/// independent handle from Assets for each placement uses a u16 counter.
pub(crate) fn shared_asset<K: Eq + std::hash::Hash, A: Asset>(
    cache: &mut HashMap<K, Weak<StrongHandle>>,
    key: K,
    assets: &mut Assets<A>,
    create: impl FnOnce() -> A,
) -> Handle<A> {
    let weak = cache.entry(key).or_default();
    if let Some(handle) = weak.upgrade() {
        return Handle::Strong(handle);
    }
    let handle = assets.add(create());
    let Handle::Strong(strong) = &handle else {
        unreachable!("Assets::add returns a strong handle")
    };
    *weak = Arc::downgrade(strong);
    handle
}

impl PlacementAssets {
    fn primitive(
        &mut self,
        slot: usize,
        primitive: Primitive,
        assets: &mut Assets<Mesh>,
    ) -> Handle<Mesh> {
        shared_asset(&mut self.primitives, slot, assets, || match primitive {
            Primitive::Box { size: [x, y, z] } => Mesh::from(Cuboid::new(x, y, z)),
            Primitive::Cylinder { radius, height } => Mesh::from(Cylinder::new(radius, height)),
            Primitive::Sphere { radius } => Mesh::from(Sphere::new(radius)),
        })
    }

    fn material(
        &mut self,
        color: [f32; 3],
        texture: Option<usize>,
        assets: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let key = (color.map(f32::to_bits), texture);
        let [r, g, b] = color;
        shared_asset(&mut self.materials, key, assets, || StandardMaterial {
            base_color: Color::srgb(r, g, b),
            base_color_texture: texture.map(|_| Handle::default()),
            perceptual_roughness: 0.85,
            ..default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_placements_share_one_handle_and_release_it_together() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let handles: Vec<_> = (0..=u16::MAX)
            .map(|_| shared.material([1.; 3], None, &mut assets))
            .collect();
        let id = handles[0].id();
        assert!(handles.iter().all(|h| h.id() == id));
        assert_eq!(assets.len(), 1);
        drop(handles);
        assert_ne!(shared.material([1.; 3], None, &mut assets).id(), id);
    }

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
                    terrain: None,
                    terrain_draws: default(),
                    coverage_ready: false,
                    textures: Vec::new(),
                    root: Entity::PLACEHOLDER,
                    layer,
                    revision: 0,
                    assets: Vec::new(),
                    placements: Vec::new(),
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
