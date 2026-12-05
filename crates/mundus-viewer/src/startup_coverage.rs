mod material_witness;
pub(crate) use material_witness::MaterialWitness;

use std::{
    any::TypeId,
    collections::{BTreeMap, HashMap},
    fs, io,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use crate::{
    Pilot,
    geometry::MeshStream,
    stream::{PlacementDemand, StartupMeshCoverage, Stream, material_textures::material_image},
    terrain::{StartupTerrainCoverage, TerrainStream},
    texture::TextureStream,
};
use bevy::{
    app::AppExit,
    diagnostic::FrameCount,
    pbr::{
        PrepareStaticColorGpuScene, PreparedMaterial, StaticColorCoverage, StaticColorRequirement,
        StaticMeshInstanceBuffers, static_color_lods_confirmed,
    },
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems,
        camera::ExtractedCamera,
        erased_render_asset::{ErasedRenderAssets, ExtractedAssets, prepare_erased_assets},
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::RenderAssets,
        render_resource::TextureId,
        sync_world::{MainEntity, RenderEntity},
        texture::GpuImage,
        view::image_output::ImageOutputDraws,
    },
};
use mundus_world::{Pose, TextureFormat};
use serde::Serialize;

type MaterialId = AssetId<StandardMaterial>;
type MaterialSlot = (MaterialId, TextureFormat);
type StaticGroup = (Entity, Option<AssetId<Mesh>>, u32);
const READINESS_TRACE: &str = "mundus_startup_readiness";

#[derive(Clone, PartialEq)]
struct Binding {
    slot: MaterialSlot,
    image: AssetId<Image>,
    gpu: TextureId,
}

impl Binding {
    fn matches(&self, image: AssetId<Image>, gpu: TextureId) -> bool {
        self.image == image && self.gpu == gpu
    }
}

struct Request {
    generation: u64,
    bindings: Vec<Binding>,
    groups: Arc<[StaticGroup]>,
    camera: Option<Entity>,
    color_lods: Vec<StaticColorRequirement>,
    witness: Option<material_witness::Draw>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CaptureReceipt {
    entity: u64,
    generation: u64,
    route_frame: u64,
    render_frame: u32,
    resolution: [u32; 2],
    ready: bool,
}

pub(crate) struct ShotTicket {
    entity: Entity,
    generation: u64,
    route_frame: u64,
    resolution: [u32; 2],
    extracted: OnceLock<u32>,
    receipt: OnceLock<CaptureReceipt>,
}

impl ShotTicket {
    fn new(entity: Entity, generation: u64, route_frame: u64, resolution: [u32; 2]) -> Self {
        Self {
            entity,
            generation,
            route_frame,
            resolution,
            extracted: OnceLock::new(),
            receipt: OnceLock::new(),
        }
    }
    pub(crate) fn extracted(&self, frame: u32) {
        let _ = self.extracted.set(frame);
    }
    fn attest(&self, render_frame: u32, generation: u64, ready: bool) {
        if self.extracted.get() != Some(&render_frame) {
            return;
        }
        let _ = self.receipt.set(CaptureReceipt {
            entity: self.entity.to_bits(),
            generation: self.generation,
            route_frame: self.route_frame,
            render_frame,
            resolution: self.resolution,
            ready: ready && generation == self.generation,
        });
    }
    pub(crate) fn accepted(
        &self,
        entity: Entity,
        generation: Option<u64>,
        size: UVec2,
    ) -> Option<&CaptureReceipt> {
        self.receipt.get().filter(|r| {
            r.ready
                && self.entity == entity
                && generation == Some(r.generation)
                && size.to_array() == r.resolution
        })
    }
}

struct Acknowledgement {
    generation: u64,
    render_frame: u32,
    materials: HashMap<MaterialSlot, (AssetId<Image>, TextureId)>,
    group_query: Arc<[StaticGroup]>,
    groups: usize,
    color_lods: StaticColorCoverage,
    witness_ready: bool,
}

impl Acknowledgement {
    fn proves(&self, query: &Request) -> bool {
        self.generation == query.generation
            && self.groups == query.groups.len()
            && self.color_lods.confirmed() == query.color_lods.len()
            && query.bindings.iter().all(|binding| {
                self.materials.get(&binding.slot) == Some(&(binding.image, binding.gpu))
            })
    }
}

#[derive(Clone, Default, Serialize)]
struct TextureSlot {
    id: String,
    base_color: bool,
    required_mip: u32,
    resident_mip: Option<u32>,
    budget_hold: bool,
    resident_image: Option<String>,
    resident_gpu: Option<String>,
    render_image: Option<String>,
    render_gpu: Option<String>,
    bindings: usize,
    cpu_confirmed: usize,
    render_confirmed: usize,
}

impl TextureSlot {
    fn cpu_bound(&self) -> bool {
        self.resident_mip.is_some() && self.bindings != 0 && self.cpu_confirmed == self.bindings
    }

    fn textured(&self) -> bool {
        self.cpu_bound() && self.render_confirmed == self.bindings
    }

    fn cpu_ready(&self) -> bool {
        self.cpu_bound()
            && self
                .resident_mip
                .is_some_and(|mip| mip <= self.required_mip)
    }

    fn ready(&self) -> bool {
        self.cpu_ready() && self.render_confirmed == self.bindings
    }
}

#[derive(Clone, Serialize)]
struct Sample {
    frame: u32,
    route_frame: u64,
    render_generation: Option<u64>,
    render_frame: Option<u32>,
    generation: u64,
    space: String,
    pose: Pose,
    resolution: [u32; 2],
    evaluated: bool,
    terrain: StartupTerrainCoverage,
    meshes: StartupMeshCoverage,
    textures_required: usize,
    textures_confirmed: usize,
    base_colors_required: usize,
    base_colors_confirmed: usize,
    textures: Vec<TextureSlot>,
    native_groups_required: usize,
    native_groups_confirmed: usize,
    color_lods_required: usize,
    color_lods_confirmed: usize,
    color_lods_prepared: usize,
    color_lods_outside_scope: usize,
    color_detail_pending: usize,
    reason: &'static str,
}

#[derive(Default, Serialize)]
struct Report {
    status: &'static str,
    coarse_ready_ms: Option<f64>,
    coarse_readback_ms: Option<f64>,
    geometry_ready_ms: Option<f64>,
    initial_base_color_ready_ms: Option<f64>,
    target_ready_ms: Option<f64>,
    target_readback_ms: Option<f64>,
    target_ready_generation: Option<u64>,
    target_ready_render_frame: Option<u32>,
    target_capture_requested_ms: Option<f64>,
    target_capture: Option<CaptureReceipt>,
    rejected_target_readbacks: usize,
    current: Option<Sample>,
    coarse: Option<Sample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    material_witness: Option<material_witness::Sample>,
}

#[derive(Resource)]
pub(crate) struct StartupCoverage {
    path: Option<PathBuf>,
    report: Report,
    query: Option<Arc<Request>>,
    ack: Option<Acknowledgement>,
    done: bool,
    shot: Option<Arc<ShotTicket>>,
    witness: Option<MaterialWitness>,
    generation: u64,
    initial_origin: Option<Instant>,
    last_status: Option<Instant>,
    reported_geometry: bool,
    frame_candidate: Option<u64>,
}

impl StartupCoverage {
    pub(crate) fn frame_candidate_generation(&self) -> Option<u64> {
        self.frame_candidate
    }

    fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    pub(crate) fn is_diagnostic(&self) -> bool {
        self.path.is_some()
    }

    pub(crate) fn is_material_witness(&self) -> bool {
        self.witness.is_some()
    }

    pub(crate) fn witness_captured(&self) -> bool {
        self.is_material_witness() && self.done
    }

    pub(crate) fn target_generation(&self) -> Option<u64> {
        if self.is_material_witness() {
            let sample = self.report.material_witness.as_ref()?;
            return sample.ready.then_some(sample.generation?);
        }
        self.report
            .current
            .as_ref()
            .filter(|s| s.reason == "ready")
            .map(|s| s.generation)
    }

    pub(crate) fn coarse_captured(&self) -> bool {
        self.report.coarse_readback_ms.is_some()
    }

    fn save(&self) -> io::Result<()> {
        if let Some(path) = &self.path {
            fs::write(path, serde_json::to_vec_pretty(&self.report)?)?;
        }
        Ok(())
    }
    pub(crate) fn coarse_ready(&mut self, ms: f64) -> io::Result<()> {
        self.report.status = "coarse_ready";
        self.report.coarse_ready_ms = Some(ms);
        self.save()
    }
    pub(crate) fn coarse_readback(&mut self, ms: f64) -> io::Result<()> {
        self.report.status = "awaiting_target";
        self.report.coarse_readback_ms = Some(ms);
        self.report.coarse.clone_from(&self.report.current);
        self.save()
    }
    pub(crate) fn first_target_ready(&mut self, ms: f64) -> io::Result<bool> {
        if self.report.target_ready_ms.is_some() || self.target_generation().is_none() {
            return Ok(false);
        }
        self.report.target_ready_ms = Some(ms);
        self.report.target_ready_generation = self.target_generation();
        self.report.target_ready_render_frame = if self.is_material_witness() {
            self.report
                .material_witness
                .as_ref()
                .and_then(|s| s.render_frame)
        } else {
            self.report.current.as_ref().and_then(|s| s.render_frame)
        };
        self.save()?;
        Ok(true)
    }
    pub(crate) fn request_target(
        &mut self,
        entity: Entity,
        ms: f64,
        route_frame: u64,
    ) -> io::Result<Arc<ShotTicket>> {
        let generation = self
            .target_generation()
            .ok_or_else(|| io::Error::other("target not ready"))?;
        let resolution = if let Some(witness) = &self.report.material_witness {
            witness.resolution
        } else {
            self.report
                .current
                .as_ref()
                .expect("target evaluated")
                .resolution
        };
        let ticket = Arc::new(ShotTicket::new(entity, generation, route_frame, resolution));
        self.shot = Some(ticket.clone());
        self.report.status = "awaiting_target_readback";
        self.report.target_capture_requested_ms = Some(ms);
        self.save()?;
        Ok(ticket)
    }
    pub(crate) fn invalidated(&mut self) -> io::Result<()> {
        self.report.status = "awaiting_target";
        self.report.rejected_target_readbacks += 1;
        self.shot = None;
        self.save()
    }
    pub(crate) fn target_readback(&mut self, ms: f64, receipt: CaptureReceipt) -> io::Result<()> {
        self.report.status = "complete";
        self.report.target_capture = Some(receipt);
        self.shot = None;
        self.report.target_readback_ms = Some(ms);
        self.done = true;
        self.query = None;
        self.ack = None;
        self.save()
    }
    pub(crate) fn timeout(&mut self) -> io::Result<()> {
        self.report.status = "timeout";
        self.save()
    }
}

pub(crate) fn install(app: &mut App, path: PathBuf, witness: Option<MaterialWitness>) {
    install_probe(app, Some(path), witness, None);
}

pub(crate) fn install_initial(app: &mut App, origin: Instant) {
    if !app.world().contains_resource::<StartupCoverage>() {
        install_probe(app, None, None, Some(origin));
    }
}

fn install_probe(
    app: &mut App,
    path: Option<PathBuf>,
    witness: Option<MaterialWitness>,
    initial_origin: Option<Instant>,
) {
    let scoped = witness.is_some();
    let diagnostic = path.is_some();
    app.insert_resource(StartupCoverage {
        path,
        report: Report::default(),
        query: None,
        ack: None,
        done: false,
        shot: None,
        witness,
        generation: 0,
        initial_origin,
        last_status: None,
        reported_geometry: false,
        frame_candidate: None,
    });
    let pending = |p: Res<StartupCoverage>,
                   phase: Option<Res<crate::frame_budget::StreamingPhase>>| {
        !p.done && (p.path.is_some() || phase.is_some_and(|phase| phase.is_initial_loading()))
    };
    if scoped {
        app.add_systems(
            Update,
            material_witness::sample
                .after(crate::terrain::update)
                .before(crate::route::record_terrain_flight)
                .run_if(pending),
        );
    } else if diagnostic {
        app.add_systems(
            Update,
            sample
                .after(crate::terrain::update)
                .before(crate::route::record_terrain_flight)
                .run_if(pending),
        );
    } else {
        // Forest color and C3 select their actual targets in PostUpdate.
        app.add_systems(Last, sample.run_if(pending));
    }
    let render = app.sub_app_mut(RenderApp);
    render
        .init_resource::<RenderProof>()
        .add_systems(ExtractSchedule, transfer);
    if scoped {
        render.add_systems(
            Render,
            material_witness::confirm
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
    } else {
        render.add_systems(
            Render,
            (
                observe_extracted
                    .after(RenderSystems::ExtractCommands)
                    .before(prepare_erased_assets::<MeshMaterial3d<StandardMaterial>>),
                confirm
                    .after(RenderSystems::PrepareBindGroups)
                    .after(PrepareStaticColorGpuScene)
                    .before(RenderSystems::Render),
            ),
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Startup readiness joins the streaming owners at the held main view"
)]
pub(crate) fn sample(
    mut probe: ResMut<StartupCoverage>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    projected: Res<PlacementDemand>,
    terrain: Res<TerrainStream>,
    meshes: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
    frame: Res<FrameCount>,
    route: Option<Res<crate::route::TerrainFlightRoute>>,
    physical_meshes: Query<&Mesh3d>,
    camera: Query<(Entity, &Camera, &RenderEntity), With<crate::render::MainEye>>,
    forest: Option<Res<crate::forest_view::runtime::ForestRuntime>>,
    canopies: Option<Res<crate::forest_tier_startup::regional::RegionalCanopies>>,
    mut exit: MessageWriter<AppExit>,
) {
    let trace = bevy::log::tracing::enabled!(target: READINESS_TRACE, bevy::log::Level::DEBUG)
        .then(Instant::now);
    let space = &pilot.space;
    let evaluated = projected.evaluated_for(&stream, space);
    let terrain =
        stream.initial_terrain_coverage(space, Vec3::from_array(pilot.pose.translation), &terrain);
    probe.frame_candidate = None;
    let Some((eye, resolution, render_camera)) = camera
        .single()
        .ok()
        .and_then(|(eye, camera, render)| Some((eye, camera.physical_target_size()?, render)))
    else {
        probe.query = None;
        probe.ack = None;
        probe.report.current = None;
        return;
    };
    let resolution = resolution.to_array();
    let camera = Some(render_camera.id());
    let color_pages_published = evaluated && stream.startup_color_pages_published(space);
    let room = stream.ready_forest_room(space, eye);
    let forest_ready = forest
        .as_ref()
        .is_none_or(|forest| room.is_some_and(|room| forest.startup_ready(eye, room)))
        && canopies
            .as_ref()
            .is_none_or(|canopies| room.is_some_and(|room| canopies.startup_ready(room, eye)));
    if let Some(origin) = probe.initial_origin {
        // The full physical draw and binding proof cannot succeed until these
        // resident inputs exist. Keep it off the acquisition path until then.
        let (mesh_ready, mesh_total) = meshes.startup_main_residency();
        let (texture_ready, texture_total) =
            textures
                .startup_main_targets()
                .fold((0, 0), |(ready, total), target| {
                    let resident = target
                        .allocation
                        .is_some_and(|(mip, _, _)| mip <= target.required);
                    (ready + usize::from(resident), total + 1)
                });
        if !(color_pages_published
            && terrain.ready
            && stream.ready(space)
            && forest_ready
            && mesh_ready == mesh_total
            && texture_ready == texture_total)
        {
            probe.query = None;
            probe.ack = None;
            probe.report.current = None;
            let now = Instant::now();
            if probe
                .last_status
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
            {
                eprintln!(
                    "mundus_startup event=initial_residency frame={} elapsed_us={} placement_ready={color_pages_published} terrain_ready={} room_ready={} forest_ready={forest_ready} resident_meshes={mesh_ready}/{mesh_total} resident_texture_mips={texture_ready}/{texture_total}",
                    frame.0,
                    now.duration_since(origin).as_micros(),
                    terrain.ready,
                    stream.ready(space)
                );
                probe.last_status = Some(now);
            }
            return;
        }
    }
    let mut color_lods = Vec::new();
    let meshes = stream.startup_mesh_coverage(space, &meshes, &physical_meshes, &mut color_lods);
    let mut by_slot = BTreeMap::<_, Vec<MaterialSlot>>::new();
    for (room, slot, role, material) in stream.texture_bindings() {
        if room == space {
            by_slot.entry(slot).or_default().push((material, role));
        }
    }
    let mut slots = Vec::new();
    let mut bindings = Vec::new();
    for target in textures.startup_main_targets() {
        let crate::texture::StartupMip {
            slot,
            id,
            role,
            required: required_mip,
            allocation: resident,
            budget_hold,
        } = target;
        let mut cpu_confirmed = 0;
        let handles = by_slot.get(&slot).map(Vec::as_slice).unwrap_or_default();
        if let Some((_, image, gpu)) = resident {
            for &(material, role) in handles {
                if materials
                    .get(material)
                    .and_then(|m| material_image(m, role))
                    .map(Handle::id)
                    == Some(image)
                {
                    cpu_confirmed += 1;
                    bindings.push(Binding {
                        slot: (material, role),
                        image,
                        gpu,
                    });
                }
            }
        }
        slots.push(TextureSlot {
            id: id.to_owned(),
            base_color: role == TextureFormat::BaseColorSrgb,
            resident_image: resident.map(|r| crate::geometry::handle_text(r.1)),
            resident_gpu: resident.map(|r| format!("{:?}", r.2)),
            render_image: None,
            render_gpu: None,
            required_mip,
            resident_mip: resident.map(|r| r.0),
            budget_hold,
            bindings: handles.len(),
            cpu_confirmed,
            render_confirmed: 0,
        });
    }
    let groups = || stream.startup_static_groups(space);
    let previous = probe.query.as_deref();
    let same_groups = previous.is_some_and(|p| groups().eq(p.groups.iter().copied()));
    let same_sample = probe.report.current.as_ref().is_some_and(|s| {
        s.evaluated == evaluated
            && s.pose == pilot.pose
            && s.resolution == resolution
            && s.space == *space
            && s.terrain == terrain
            && s.meshes == meshes
            && s.textures.len() == slots.len()
            && s.textures.iter().zip(&slots).all(|(a, b)| {
                a.id == b.id && a.required_mip == b.required_mip && a.bindings == b.bindings
            })
    });
    let same_bindings = previous.is_some_and(|p| p.bindings == bindings);
    let same_eye = previous.is_some_and(|p| p.camera == camera);
    let same_colors = previous.is_some_and(|p| p.color_lods == color_lods);
    if !(same_sample && same_groups && same_bindings && same_eye && same_colors) {
        let groups = if same_groups {
            Arc::clone(&previous.unwrap().groups)
        } else {
            groups().collect()
        };
        probe.query = Some(Arc::new(Request {
            generation: probe.next_generation(),
            groups,
            bindings,
            camera,
            color_lods,
            witness: None,
        }));
    }
    let query = probe
        .query
        .as_deref()
        .expect("sample always issues a request");
    let ack = probe
        .ack
        .as_ref()
        .filter(|a| a.generation == query.generation);
    let mut offset = 0;
    for slot in &mut slots {
        let bound = &query.bindings[offset..offset + slot.cpu_confirmed];
        if let Some(ack) = probe.ack.as_ref() {
            for b in bound {
                if let Some(&(image, gpu)) = ack.materials.get(&b.slot)
                    && image == b.image
                    && gpu == b.gpu
                {
                    slot.render_confirmed += 1;
                    if slot.render_image.is_none() {
                        slot.render_image = Some(crate::geometry::handle_text(image));
                        slot.render_gpu = Some(format!("{gpu:?}"));
                    }
                }
            }
        }
        offset += slot.cpu_confirmed;
    }
    let textures_confirmed = slots.iter().filter(|s| s.ready()).count();
    let base_colors_required = slots.iter().filter(|slot| slot.base_color).count();
    let base_colors_confirmed = slots
        .iter()
        .filter(|slot| slot.base_color && slot.textured())
        .count();
    let native_groups_required = query.groups.len();
    let group_ack = probe
        .ack
        .as_ref()
        .filter(|a| Arc::ptr_eq(&a.group_query, &query.groups));
    let native_groups_confirmed = group_ack.map_or(0, |a| a.groups);
    let color_lods_required = query.color_lods.len();
    let color_lods = ack.map_or_else(StaticColorCoverage::default, |a| a.color_lods);
    let color_lods_confirmed = color_lods.confirmed();
    let frame_candidate = (probe.initial_origin.is_some()
        && color_pages_published
        && terrain.ready
        && meshes.ready
        && forest_ready
        && slots.iter().all(TextureSlot::cpu_ready))
    .then_some(query.generation);
    let geometry_ready = color_pages_published
        && terrain.ready
        && meshes
            .slots
            .iter()
            .all(|slot| slot.draws != 0 && slot.confirmed_draws == slot.draws)
        && group_ack.is_some()
        && native_groups_confirmed == native_groups_required;
    let reason = if !evaluated {
        "projection_pending"
    } else if !color_pages_published {
        "placement_pending"
    } else if !terrain.ready {
        "terrain_pending"
    } else if !meshes.ready {
        "mesh_pending"
    } else if slots.iter().any(|s| s.bindings == 0) {
        "texture_missing_binding"
    } else if textures_confirmed != slots.len() {
        "texture_pending"
    } else if ack.is_none() || native_groups_confirmed != native_groups_required {
        "render_pending"
    } else if color_lods_confirmed != color_lods_required {
        "color_lod_pending"
    } else if probe.path.is_none() && !forest_ready {
        "forest_or_c3_pending"
    } else {
        "ready"
    };
    let sample = Sample {
        frame: frame.0,
        route_frame: route.as_ref().map_or(0, |route| route.recorded_rows() + 1),
        render_generation: ack.map(|a| a.generation),
        render_frame: ack.map(|a| a.render_frame),
        generation: query.generation,
        space: space.clone(),
        pose: pilot.pose,
        resolution,
        evaluated,
        terrain,
        meshes,
        textures_required: slots.len(),
        textures_confirmed,
        base_colors_required,
        base_colors_confirmed,
        textures: slots,
        native_groups_required,
        native_groups_confirmed,
        color_lods_required,
        color_lods_confirmed,
        color_lods_prepared: color_lods.prepared,
        color_lods_outside_scope: color_lods.outside_scope,
        color_detail_pending: color_lods.detail_pending,
        reason,
    };
    if let Some(start) = trace {
        debug!(target: READINESS_TRACE, phase = "sample", frame = frame.0,
            generation = sample.generation, ack_generation = probe.ack.as_ref().map_or(0, |a| a.generation),
            same_sample, same_groups, same_bindings, same_eye, same_colors,
            reason, meshes_ready = sample.meshes.ready, textures_confirmed,
            textures_required = sample.textures_required, color_lods_required,
            elapsed_us = start.elapsed().as_micros() as u64);
    }
    if let Some(origin) = probe.initial_origin {
        let now = Instant::now();
        let elapsed_us = now.duration_since(origin).as_micros();
        if geometry_ready && !probe.reported_geometry {
            eprintln!(
                "mundus_startup event=initial_geometry frame={} elapsed_us={elapsed_us}",
                frame.0,
            );
            probe.reported_geometry = true;
        }
        if (reason == "ready" && probe.target_generation().is_none())
            || probe
                .last_status
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            eprintln!(
                "mundus_startup event=initial_targets frame={} elapsed_us={elapsed_us} reason={reason} terrain={}/{} meshes={}/{} textures={}/{} groups={}/{} color_lods={}/{} forest_ready={forest_ready}",
                frame.0,
                sample.terrain.near_confirmed,
                sample.terrain.near_required,
                sample.meshes.confirmed,
                sample.meshes.required,
                textures_confirmed,
                sample.textures_required,
                native_groups_confirmed,
                native_groups_required,
                color_lods_confirmed,
                color_lods_required,
            );
            probe.last_status = Some(now);
        }
    }
    probe.report.current = Some(sample);
    probe.frame_candidate = frame_candidate;

    let Some(route) = route.filter(|_| probe.path.is_some()) else {
        return;
    };
    let mut milestone = false;
    if geometry_ready && probe.report.geometry_ready_ms.is_none() {
        probe.report.geometry_ready_ms = Some(route.elapsed_ms());
        milestone = true;
    }
    if color_pages_published
        && base_colors_required != 0
        && base_colors_confirmed == base_colors_required
        && probe.report.initial_base_color_ready_ms.is_none()
    {
        probe.report.initial_base_color_ready_ms = Some(route.elapsed_ms());
        milestone = true;
    }
    if milestone && let Err(error) = probe.save() {
        error!(%error, "recording startup coverage milestones");
        exit.write(AppExit::error());
    }
}

#[derive(Resource, Default)]
struct RenderProof {
    query: Option<Arc<Request>>,
    images: HashMap<MaterialSlot, AssetId<Image>>,
    ack: Option<Acknowledgement>,
    finished: bool,
    shot: Option<Arc<ShotTicket>>,
    startup: Option<crate::startup::FrameCandidate>,
}

fn transfer(mut commands: Commands, mut main: ResMut<MainWorld>, mut proof: ResMut<RenderProof>) {
    if proof.finished {
        return;
    }
    let gameplay = main
        .get_resource::<crate::frame_budget::StreamingPhase>()
        .is_some_and(|phase| !phase.is_initial_loading());
    proof.startup = main
        .get_resource::<crate::startup::InitialLoad>()
        .and_then(crate::startup::InitialLoad::frame_candidate);
    let mut probe = main.resource_mut::<StartupCoverage>();
    probe.ack = proof.ack.take();
    proof.query = probe.query.clone();
    proof.shot = probe.shot.clone();
    if probe.done || (gameplay && probe.path.is_none()) {
        proof.images.clear();
        proof.query = None;
        proof.startup = None;
        proof.finished = true;
        commands.remove_resource::<ImageOutputDraws>();
    }
}

fn observe_extracted(
    mut proof: ResMut<RenderProof>,
    extracted: Res<ExtractedAssets<MeshMaterial3d<StandardMaterial>>>,
) {
    if proof.finished {
        return;
    }
    for role in [
        TextureFormat::BaseColorSrgb,
        TextureFormat::NormalXy,
        TextureFormat::MetallicRoughness,
    ] {
        for id in &extracted.removed {
            proof.images.remove(&(*id, role));
        }
        for (id, material) in &extracted.extracted {
            let slot = (*id, role);
            if let Some(image) = material_image(material, role) {
                proof.images.insert(slot, image.id());
            } else {
                proof.images.remove(&slot);
            }
        }
    }
}

fn confirm(world: &mut World) {
    world.resource_scope(|world, mut proof: Mut<RenderProof>| {
        confirm_request(world, &mut proof);
        let Some(candidate) = &proof.startup else {
            return;
        };
        let Some((query, ack)) = proof.query.as_ref().zip(proof.ack.as_ref()) else {
            return;
        };
        if query.generation != candidate.generation
            || ack.render_frame != world.resource::<FrameCount>().0
            || !query.camera.is_some_and(|entity| {
                world.get::<MainEntity>(entity).map(MainEntity::id) == Some(candidate.camera)
            })
            || !ack.proves(query)
        {
            return;
        }
        let Some(first) = candidate.approve(ack.render_frame, world) else {
            return;
        };
        if let Some((token, elapsed)) = candidate.diagnostic_stamp() {
            let camera = query
                .camera
                .and_then(|entity| world.get::<ExtractedCamera>(entity));
            let target = camera.and_then(|camera| camera.physical_target_size);
            let viewport = camera.and_then(|camera| camera.physical_viewport_size);
            eprintln!(
                "mundus_startup event=initial_render_ready render_frame={} generation={} bindings={} groups={} color_lods={} elapsed_us={elapsed} token={token} target_width={:?} target_height={:?} viewport_width={:?} viewport_height={:?}",
                ack.render_frame,
                ack.generation,
                query.bindings.len(),
                ack.groups,
                ack.color_lods.confirmed(),
                target.map(|size| size.x),
                target.map(|size| size.y),
                viewport.map(|size| size.x),
                viewport.map(|size| size.y),
            );
        } else if first {
            eprintln!("mundus_startup event=initial_render_ready render_frame={} generation={} bindings={} groups={} color_lods={}",
                ack.render_frame, ack.generation, query.bindings.len(), ack.groups, ack.color_lods.confirmed());
        }
    });
}

fn confirm_request(world: &World, proof: &mut RenderProof) {
    let Some(q) = &proof.query else {
        return;
    };
    let trace = bevy::log::tracing::enabled!(target: READINESS_TRACE, bevy::log::Level::DEBUG)
        .then(Instant::now);
    let prepared = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
    let images = world.resource::<RenderAssets<GpuImage>>();
    let buffers = world.get_resource::<StaticMeshInstanceBuffers>();
    let frame = world.resource::<FrameCount>().0;
    let allocator = world
        .resource::<MaterialBindGroupAllocators>()
        .get(&TypeId::of::<StandardMaterial>());
    let materials: HashMap<_, _> = q
        .bindings
        .iter()
        .filter_map(|b| {
            // Bevy removes the previous prepared asset upon fresh extraction, including retries.
            let image = *proof.images.get(&b.slot)?;
            let gpu = images.get(image)?.texture.id();
            let material = prepared.get(b.slot.0)?;
            let slab = allocator?.get(material.binding.group)?;
            let _group = slab.bind_group()?;
            (b.matches(image, gpu)).then_some((b.slot, (image, gpu)))
        })
        .collect();
    let groups = q
        .groups
        .iter()
        .filter(|&&(entity, mesh, count)| {
            mesh.and_then(|id| buffers?.instance_count(entity.into(), id)) == Some(count)
        })
        .count();
    let color_lods = q
        .camera
        .map_or_else(StaticColorCoverage::default, |camera| {
            static_color_lods_confirmed(world, camera, &q.color_lods)
        });
    if let Some(start) = trace {
        let bindings_confirmed = q
            .bindings
            .iter()
            .filter(|binding| materials.get(&binding.slot) == Some(&(binding.image, binding.gpu)))
            .count();
        debug!(target: READINESS_TRACE, phase = "render", frame, generation = q.generation,
            bindings_confirmed, bindings_required = q.bindings.len(),
            groups_confirmed = groups, groups_required = q.groups.len(),
            color_prepared = color_lods.prepared, color_outside = color_lods.outside_scope,
            color_detail_pending = color_lods.detail_pending, color_required = q.color_lods.len(),
            elapsed_us = start.elapsed().as_micros() as u64);
    }
    if let Some(shot) = &proof.shot {
        let ready = groups == q.groups.len()
            && color_lods.confirmed() == q.color_lods.len()
            && q.bindings
                .iter()
                .all(|b| materials.get(&b.slot) == Some(&(b.image, b.gpu)));
        shot.attest(frame, q.generation, ready);
    }
    proof.ack = Some(Acknowledgement {
        generation: q.generation,
        render_frame: frame,
        materials,
        group_query: Arc::clone(&q.groups),
        groups,
        color_lods,
        witness_ready: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_texture_requires_the_requested_mip_and_actual_bindings() {
        let mut slot = TextureSlot {
            required_mip: 2,
            ..default()
        };
        assert!(!slot.ready());
        slot.resident_mip = Some(1);
        assert!(!slot.ready());
        slot.bindings = 2;
        slot.cpu_confirmed = 2;
        slot.render_confirmed = 1;
        assert!(slot.cpu_ready());
        assert!(!slot.ready());
        slot.render_confirmed = 2;
        assert!(slot.ready());
        slot.resident_mip = Some(3);
        assert!(!slot.ready());
        slot.resident_mip = None;
        assert!(!slot.ready());
    }

    #[test]
    fn presentation_requires_the_exact_current_render_proof() {
        let mut world = World::new();
        let owner = world.spawn_empty().id();
        let binding = Binding {
            slot: (AssetId::default(), TextureFormat::BaseColorSrgb),
            image: AssetId::default(),
            gpu: TextureId::new(),
        };
        let request = Request {
            generation: 2,
            bindings: vec![binding.clone()],
            groups: Arc::from([(owner, None, 1)]),
            camera: Some(owner),
            color_lods: vec![StaticColorRequirement {
                owner,
                selection: None,
                detail_ready: true,
            }],
            witness: None,
        };
        let mut proof = Acknowledgement {
            generation: 1,
            render_frame: 5,
            materials: HashMap::from([(binding.slot, (binding.image, binding.gpu))]),
            group_query: Arc::clone(&request.groups),
            groups: 1,
            color_lods: StaticColorCoverage {
                prepared: 1,
                ..default()
            },
            witness_ready: false,
        };
        assert!(!proof.proves(&request));
        proof.generation = 2;
        assert!(proof.proves(&request));
        proof.color_lods.prepared = 0;
        assert!(!proof.proves(&request));
        proof.color_lods.prepared = 1;
        proof.groups = 0;
        assert!(!proof.proves(&request));
        proof.groups = 1;
        proof
            .materials
            .insert(binding.slot, (binding.image, TextureId::new()));
        assert!(!proof.proves(&request));
    }

    #[test]
    fn same_material_id_requires_the_current_extracted_image_and_gpu() {
        let mut images = Assets::<Image>::default();
        let old = images.add(Image::default());
        let current = images.add(Image::default());
        let expected = Binding {
            slot: (AssetId::default(), TextureFormat::BaseColorSrgb),
            image: current.id(),
            gpu: TextureId::new(),
        };
        assert!(!expected.matches(old.id(), expected.gpu));
        assert!(!expected.matches(current.id(), TextureId::new()));
        assert!(expected.matches(current.id(), expected.gpu));
    }

    #[test]
    fn screenshot_receipt_only_accepts_its_first_extracted_frame_and_generation() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let size = UVec2::new(3440, 1440);
        let missed = ShotTicket::new(entity, 9, 17, size.to_array());
        missed.attest(17, 9, true);
        missed.extracted(18);
        missed.attest(18, 8, true);
        missed.extracted(19);
        missed.attest(19, 9, true);
        assert!(missed.accepted(entity, Some(9), size).is_none());
        let exact = ShotTicket::new(entity, 9, 17, size.to_array());
        exact.extracted(18);
        exact.attest(18, 9, true);
        exact.attest(19, 8, false);
        assert!(exact.accepted(other, Some(9), size).is_none());
        assert!(exact.accepted(entity, Some(8), size).is_none());
        assert!(exact.accepted(entity, Some(9), UVec2::ONE).is_none());
        assert_eq!(
            exact.accepted(entity, Some(9), size).unwrap().render_frame,
            18
        );
    }
}
