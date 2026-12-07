#[cfg(feature = "render-debug")]
pub(crate) mod diagnostics;
mod bootstrap;
mod cover;
pub(crate) mod edit;
mod live;
mod overview;
mod package;
mod page;
pub(crate) mod ray;
mod recovery;
mod retention;
mod samples;
use bootstrap::Bootstrap;
use edit::{EditPhase, Edits};
#[cfg(test)]
mod tests;
use crate::memory::{Account, Lease};
pub(crate) use package::{
    install_package_content, package_material_roots, report_package_preparation,
};
use page::{Built, Cost};
pub(crate) use page::{PageData, PageSource};
use samples::SampleBudget;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    io::{self, BufWriter, Write},
    num::NonZeroU64,
    ops::Bound::{Excluded, Unbounded},
    path::Path,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use crate::{
    Pilot,
    editor::Editor,
    frame_budget::{FrameBudget, PublicationBudget, Publisher, StreamingPhase},
    geometry::handle_text,
    grass::{self, PageStats},
    render::Surface,
    residency::Budgets,
    stream::Stream,
};
use bevy::{
    app::AppExit,
    camera::visibility::NoAutoAabb,
    camera::{primitives::Aabb, visibility::NoFrustumCulling},
    ecs::system::SystemParam,
    pbr::PreparedMaterial,
    prelude::*,
    render::erased_render_asset::ErasedRenderAssets,
    render::{
        MainWorld,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::{ExtractedAssets, RenderAssets},
        render_resource::IndexFormat,
        renderer::{RenderDevice, RenderQueue},
        texture::GpuImage,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_wilderness::streamed::{self, PatchMesh, PatchMeshes, SurfaceMaterial};
use mundus_vfs::Vfs;
use mundus_world::{Terrain, TerrainLayout, TerrainLod, TerrainTile};

/// Selected at startup from the accepted package generation and keyed by runtime room.
#[derive(Clone)]
pub(crate) struct PackageTerrainRoom {
    pub(crate) key: mundus_records::TerrainKey,
    pub(crate) cell_origin: [i64; 2],
    pub(crate) grid: mundus_cook::terrain_input::TerrainGrid,
    pub(crate) layout: TerrainLayout,
    pub(crate) palette: Arc<BTreeMap<u16, mundus_records::TerrainLayerKey>>,
    pub(crate) appearance: Arc<TerrainAppearance>,
    pub(crate) editable: bool,
    pub(crate) inspect_samples: bool,
}

#[derive(Clone)]
pub(crate) enum PackageTerrainBinding {
    Prepared(Arc<PackageTerrainRoom>),
    Removed,
}

trait TerrainEditorInput {
    fn terrain(&self, space: &str) -> Option<&Terrain>;

    fn needs_snapshot(&self, _space: &str, _tile: TerrainTile) -> bool {
        true
    }
}

impl TerrainEditorInput for Editor {
    fn terrain(&self, space: &str) -> Option<&Terrain> {
        self.world.scene(space)?.terrain.as_ref()
    }
}

impl TerrainEditorInput for crate::editor::terrain::PackageTerrainEditor {
    fn terrain(&self, space: &str) -> Option<&Terrain> {
        self.terrain(space)
    }

    fn needs_snapshot(&self, space: &str, tile: TerrainTile) -> bool {
        self.needs_snapshot(space, tile)
    }
}

#[derive(Clone)]
struct Request {
    digest: Option<[u8; 32]>,
    space: Arc<str>,
    root: Entity,
    revision: u64,
    generation: u64,
    edit_epoch: u64,
    coord: [u32; 2],
    lod: TerrainLod,
    view: &'static str,
    cost: Cost,
}
impl Request {
    fn coarse(name: &Arc<str>, room: &Room, coord: Cell) -> Self {
        Self {
            digest: None,
            space: name.clone(),
            root: room.root,
            revision: room.revision,
            generation: 0,
            edit_epoch: 0,
            coord,
            lod: TerrainLod::Coarse,
            view: if room.main { "main" } else { "portal" },
            cost: room.source.coarse_cost(coord),
        }
    }
}

struct PageAssets<'a> {
    meshes: &'a mut Assets<Mesh>,
    cache: &'a mut PatchMeshes,
    images: &'a mut Assets<Image>,
    materials: &'a mut Assets<SurfaceMaterial>,
}

impl PageAssets<'_> {
    fn surface(
        &mut self,
        page: streamed::Page,
        ray: Option<ray::RasterSamples>,
        lease: Option<Lease>,
    ) -> Buffer {
        let bounds = page.bounds();
        let (geometry, samples, material) =
            page.upload(self.cache, self.meshes, self.images, self.materials);
        Buffer {
            lease,
            ray,
            geometry,
            samples,
            material,
            bounds,
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct Gpu<'w> {
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    extracted_images: Res<'w, ExtractedAssets<GpuImage>>,
    queue: Res<'w, RenderQueue>,
    images: Res<'w, RenderAssets<GpuImage>>,
}

struct Buffer {
    lease: Option<Lease>,
    ray: Option<ray::RasterSamples>,
    geometry: Arc<PatchMesh>,
    samples: Handle<Image>,
    material: Handle<SurfaceMaterial>,
    bounds: Aabb,
}

impl Buffer {
    fn draw(&self) -> impl Bundle {
        (
            Mesh3d(self.geometry.handle.clone()),
            MeshMaterial3d(self.material.clone()),
            NoAutoAabb,
            self.bounds,
        )
    }

    fn rebind(&self, space: &str, entity: Entity, stream: &mut Stream) {
        stream.bind_terrain_lod(
            space,
            entity,
            self.geometry.handle.id(),
            self.material.id().untyped(),
        );
    }

    fn ready(
        &mut self,
        gpu: &Gpu,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Result<bool, String> {
        let id = self.geometry.handle.id();
        let (Some(render), Some(vertices), Some(indices), Some(samples), Some(_)) = (
            meshes.get(id),
            allocator.mesh_vertex_slice(&id),
            allocator.mesh_index_slice(&id),
            gpu.images.get(self.samples.id()),
            gpu.materials.get(self.material.id()),
        ) else {
            return Ok(false);
        };
        if render.vertex_count != self.geometry.vertices
            || vertices.range.len() < self.geometry.vertices as usize
            || !matches!(render.buffer_info, RenderMeshBufferInfo::Indexed { count,index_format: IndexFormat::Uint32 } if count == self.geometry.indices)
            || indices.range.len() < self.geometry.indices as usize
            || samples.texture_descriptor.size.width != self.geometry.vertices
            || samples.texture_descriptor.size.height != 3
            || samples.texture_descriptor.format
                != bevy::render::render_resource::TextureFormat::Rgba32Uint
        {
            return Err("unexpected Wilderness terrain GPU allocation".into());
        }
        if let Some(lease) = &mut self.lease {
            lease.confirm_upload(0, 0);
        }
        Ok(true)
    }

    fn retirement(mut self) -> RetiredSurface {
        if let Some(lease) = &mut self.lease {
            lease.retire();
        }
        RetiredSurface {
            lease: self.lease,
            unused_extracted: false,
            previous_device: None,
            geometry: Arc::downgrade(&self.geometry),
            mesh: self.geometry.handle.id(),
            samples: self.samples.id(),
            material: self.material.id(),
        }
    }
}

struct RetiredSurface {
    lease: Option<Lease>,
    unused_extracted: bool,
    previous_device: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    geometry: Weak<PatchMesh>,
    mesh: AssetId<Mesh>,
    samples: AssetId<Image>,
    material: AssetId<SurfaceMaterial>,
}

impl RetiredSurface {
    fn released(
        &mut self,
        gpu: &Gpu,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        // PrepareAssets processes the Unused extract after this system. A missing
        // image in this extract can still have deferred preparation to cancel.
        let may_release = self.lease.is_none() || self.unused_extracted;
        self.unused_extracted |= gpu.extracted_images.removed.contains(&self.samples);
        may_release
            && self
                .previous_device
                .as_ref()
                .is_none_or(|done| done.load(std::sync::atomic::Ordering::Acquire))
            && gpu.images.get(self.samples).is_none()
            && gpu.materials.get(self.material).is_none()
            && (self.geometry.strong_count() != 0
                || (meshes.get(self.mesh).is_none()
                    && allocator.mesh_vertex_slice(&self.mesh).is_none()
                    && allocator.mesh_index_slice(&self.mesh).is_none()))
    }
}

struct Uploaded {
    surface: Buffer,
    grass: Option<grass::Page>,
    counts: PageStats,
}

fn spawn_grass(
    In((page, parent, layers)): In<(grass::Page, Entity, bevy::camera::visibility::RenderLayers)>,
    mut commands: Commands,
    mut assets: grass::GrassAssets,
) {
    page.spawn(&mut commands, &mut assets, parent, layers);
}

struct Allocation {
    request: Request,
    buffers: Uploaded,
}
struct Fine {
    allocation: Allocation,
    grass_entity: Option<Entity>,
}
struct Draw {
    visible: bool,
    coarse: Allocation,
    fine: Option<Fine>,
    entity: Entity,
    fine_cost: Option<Cost>,
    bounds: [Vec2; 2],
    held: bool,
    failed: bool,
}
type Cell = [u32; 2];

fn in_radius(cell: Cell, center: Cell, radius: u32) -> bool {
    cell[0].abs_diff(center[0]).max(cell[1].abs_diff(center[1])) <= radius
}

/// The published eye and a requested step can share most or all of a core.
/// For a held crossing the exit is mandatory, with the mapped RTT eye second.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Cores {
    first: Option<Cell>,
    second: Option<Cell>,
}
impl Cores {
    fn contains(self, coord: Cell) -> bool {
        [self.first, self.second]
            .into_iter()
            .flatten()
            .any(|c| in_radius(coord, c, 1))
    }
    fn coords(self, source: &PageSource) -> impl Iterator<Item = Cell> {
        let first = self
            .first
            .into_iter()
            .flat_map(move |c| source.window(c, 1));
        let second = self
            .second
            .into_iter()
            .flat_map(move |c| source.window(c, 1))
            .filter(move |&coord| !self.first.is_some_and(|c| in_radius(coord, c, 1)));
        first.chain(second)
    }
    fn bytes(self, source: &PageSource) -> u128 {
        if !source.local() {
            return source.full_coarse_gpu;
        }
        self.coords(source)
            .map(|coord| u128::from(source.coarse_cost(coord).gpu))
            .sum()
    }
}

type TerrainColors = BTreeMap<u16, [f32; 4]>;

#[derive(Default)]
pub(crate) struct TerrainAppearance {
    colors: TerrainColors,
}

impl TerrainAppearance {
    pub(crate) fn records(
        catalog: &mundus_world::records_native::NativeCatalog,
        materials: &BTreeMap<u16, mundus_records::RecordKey>,
    ) -> Result<Arc<Self>, String> {
        let colors = materials
            .iter()
            .map(|(&slot, key)| {
                let material = catalog.terrain_material(key).ok_or_else(|| {
                    format!("terrain palette slot {slot} has no prepared Material {key}")
                })?;
                let [r, g, b] = material.surface().color;
                Ok((slot, Color::srgb(r, g, b).to_linear().to_f32_array()))
            })
            .collect::<Result<_, String>>()?;
        Ok(Arc::new(Self { colors }))
    }

    pub(crate) fn linear_palette(&self) -> &BTreeMap<u16, [f32; 4]> {
        &self.colors
    }
}

struct PrefetchHeading {
    root: Entity,
    step: [i32; 2],
    frame: u64,
}

struct DirectOverviewStep {
    frame: u64,
    proposed: Vec2,
    delta: Vec2,
}

struct Room {
    ray_sources: Option<ray::TerrainRaySources>,
    live: live::LiveRoom,
    near_changed: bool,
    recovering_device: bool,
    root: Entity,
    revision: u64,
    source: Arc<PageSource>,
    appearance: Option<Arc<TerrainAppearance>>,
    pages: BTreeMap<usize, Draw>,
    dormant: retention::ParkedPages<(Cell, TerrainLod), retention::Parked>,
    failed_coarse: BTreeSet<[u32; 2]>,
    target: Option<Cell>,
    cores: Cores,
    detail_visible: bool,
    eye: Option<Vec2>,
    direct_overview_step: Option<DirectOverviewStep>,
    main: bool,
    allowed: bool,
    failed: bool,
    ready: bool,
    edits: Edits,
    bootstrap: Option<Bootstrap>,
}
impl Room {
    fn page(&self, coord: [u32; 2]) -> Option<&Draw> {
        self.pages.get(&self.source.index(coord)?)
    }
    fn coverage(&self, eye: Vec2) -> (usize, usize) {
        if !self.source.local() {
            return (self.source.page_count() as usize, self.pages.len());
        }
        self.source.window(self.source.center(eye), 1).fold(
            (0, 0),
            |(required, confirmed), coord| {
                (
                    required + 1,
                    confirmed + usize::from(self.page(coord).is_some()),
                )
            },
        )
    }

    fn covered(&self) -> bool {
        if !self.allowed || self.failed {
            return false;
        }
        if !self.source.local() {
            return self.pages.len() as u64 == self.source.page_count();
        }
        self.cores.first.is_some_and(|center| {
            self.source
                .window(center, 1)
                .all(|coord| self.page(coord).is_some())
        })
    }

    fn revision_committed(&self) -> bool {
        if self.recovering_device {
            return false;
        }
        if self.source.local() && self.source.is_editor() {
            self.live.revision_committed()
        } else {
            self.bootstrap.is_none() && !self.edits.pending()
        }
    }
    fn withdraws_terrain_as_room(&self) -> bool {
        !self.allowed && !self.main && self.source.is_editor() && !self.source.local()
    }

    fn wants_coarse(&self, coord: Cell) -> bool {
        !self.source.local()
            || self.cores.contains(coord)
            || self
                .eye
                .is_some_and(|eye| in_radius(coord, self.source.center(eye), 2))
    }

    fn requested_cores(&self, budget: u128) -> Cores {
        let eye = self.eye.map(|eye| self.source.center(eye));
        let (first, second) = if self.main {
            (eye, self.target)
        } else {
            (self.target.or(eye), eye)
        };
        let mut cores = Cores {
            first,
            second: second.filter(|s| Some(*s) != first),
        };
        if cores.second.is_some() && cores.bytes(&self.source) > budget {
            cores.second = None;
        }
        cores
    }

    fn missing_coarse(&self, coord: Cell) -> bool {
        self.page(coord).is_none() && !self.failed_coarse.contains(&coord)
    }

    fn next_coarse(&self, prefetch: bool, free: u64) -> Option<Cell> {
        if self.source.local() {
            let missing = |coord: &Cell| self.missing_coarse(*coord);
            if !prefetch {
                return self.cores.coords(&self.source).find(missing);
            }
            return self
                .source
                .window(self.source.center(self.eye?), 2)
                .find(|coord| missing(coord) && self.source.coarse_cost(*coord).gpu <= free);
        }
        let next = self
            .bootstrap
            .as_ref()
            .map_or(self.pages.len(), Bootstrap::next) as u64;
        let width = u64::from(self.source.layout.page_counts()[0]);
        (!prefetch && next < self.source.page_count())
            .then(|| [(next % width) as u32, (next / width) as u32])
    }

    fn distance(&self, coord: [u32; 2]) -> f32 {
        let Some(eye) = self.eye.filter(|_| self.detail_visible) else {
            return f32::INFINITY;
        };
        let [min, max] = self
            .page(coord)
            .expect("distance only for covered pages")
            .bounds;
        eye.distance(eye.clamp(min, max))
    }
    fn detail_candidates(&self, radius: f32) -> Vec<(f32, usize)> {
        let Some(eye) = self.eye.filter(|_| self.detail_visible && radius >= 0.) else {
            return Vec::new();
        };
        let layout = &self.source.layout;
        let [nx, nz] = layout.page_counts();
        let width = f64::from(layout.spacing) * f64::from(mundus_world::TerrainLayout::PAGE_CELLS);
        // Round out by one page before checking published f32 bounds exactly.
        let range = |axis: usize, count: u32| {
            let page = |offset: f32| {
                ((f64::from(eye[axis]) + f64::from(offset) - f64::from(layout.origin[axis]))
                    / width)
                    .floor() as i64
            };
            let start = page(-radius).saturating_sub(1).clamp(0, i64::from(count)) as u32;
            let end = page(radius).saturating_add(2).clamp(0, i64::from(count)) as u32;
            start..end
        };
        let mut candidates = Vec::new();
        let center = self.source.center(eye);
        let fine_range = |axis: usize, count| {
            let mut span = range(axis, count);
            if self.source.local() {
                span.start = span.start.max(center[axis].saturating_sub(2));
                span.end = span.end.min(center[axis].saturating_add(3));
            }
            span
        };
        let columns = fine_range(0, nx);
        for z in fine_range(1, nz) {
            for x in columns.clone() {
                let coord = [x, z];
                let i = self
                    .source
                    .index(coord)
                    .expect("clamped terrain coordinate");
                let Some(draw) = self.pages.get(&i) else {
                    continue;
                };
                let needs_detail = draw.fine.is_none();
                if needs_detail && !draw.failed && !self.edits.contains(coord) {
                    let distance = self.distance(coord);
                    if distance <= radius {
                        candidates.push((distance, i));
                    }
                }
            }
        }
        candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        candidates
    }

    fn wants(&self, r: &Request, radius: f32) -> bool {
        if r.edit_epoch != 0 && self.source.local() {
            // The transaction follows its resident owner through admission and camera changes.
            // Reconciliation cancels it when that owner's actual binding changes.
            return self.root == r.root
                && self.revision == r.revision
                && self.live.accepts(r)
                && self.page(r.coord).is_some();
        }
        self.allowed
            && !self.failed
            && self.root == r.root
            && self.revision == r.revision
            && (r.edit_epoch == 0 || self.edits.accepts(r))
            && self.wants_coarse(r.coord)
            && (r.lod == TerrainLod::Coarse
                || (self.page(r.coord).is_some() && self.distance(r.coord) <= radius))
    }
}
#[expect(
    clippy::large_enum_variant,
    reason = "Bounded in-flight terrain jobs own their upload inline to avoid a per-page allocation"
)]
enum Stage {
    Reading(Task<(Result<Built, String>, u64)>),
    Uploading { buffers: Uploaded, ready: bool },
}
struct Job {
    sample_lease: Option<Lease>,
    request: Request,
    stale: bool,
    directional: bool,
    stage: Stage,
}
struct Retired {
    surface: RetiredSurface,
    request: Request,
    counts: PageStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupTerrainCoverage {
    pub ready: bool,
    pub main_room: bool,
    pub near_allowed: bool,
    pub near_failed: bool,
    pub near_required: usize,
    pub near_confirmed: usize,
    #[serde(flatten)]
    pub overview: overview::StartupOverview,
}

// Limits outstanding retirement records while the render world is delayed.
const RETIREMENT_BACKLOG: usize = 2 * 5 * 5;

type ResidentPage = (Arc<str>, usize);

#[derive(Default)]
struct ResidencyScan {
    after: Option<ResidentPage>,
    requested: bool,
}

impl ResidencyScan {
    fn pending(&self) -> bool {
        self.requested || self.after.is_some()
    }
}

#[derive(Default)]
struct CoarseRecovery {
    after: Option<ResidentPage>,
    spare_coarse: bool,
    revisit: bool,
}

#[derive(Resource)]
pub(crate) struct TerrainStream {
    live_trace: Option<live::Trace>,
    overview: overview::Overview,
    samples: SampleBudget,
    under_pressure: bool,
    discarded_grass: Vec<Entity>,
    vfs: Arc<Vfs>,
    budgets: Budgets,
    detail_radius_meters: f32,
    edit_capture_budget_us: NonZeroU64,
    residency_budget: Duration,
    motion_budget: Option<FrameBudget<fn() -> Instant>>,
    motion_duration: Duration,
    residency_scan: ResidencyScan,
    coarse_recovery: Option<CoarseRecovery>,
    live_capture_after: Option<Arc<str>>,
    appearance: Option<Arc<TerrainAppearance>>,
    delay: Duration,
    rooms: BTreeMap<Arc<str>, Room>,
    job: Option<Job>,
    // Ordinary local pages can share this bounded lane. Editor work, non-local
    // bootstrap, prefetch and Fine continue through the serial owner above.
    coarse_job_limit: usize,
    coarse_jobs: VecDeque<Job>,
    prefetch_heading: Option<PrefetchHeading>,
    retired: Vec<Retired>,
    reserved: u64,
    frame: u64,
    generation: u64,
    device_limit: u64,
    pub radius_override: Option<f32>,
    evaluated_radius: Option<f32>,
    needs_work: bool,
    admission_dirty: bool,
    update_duration: Duration,
    trace: Option<BufWriter<File>>,
}
impl TerrainStream {
    pub fn new(
        vfs: Arc<Vfs>,
        budgets: Budgets,
        overview_budgets: Budgets,
        detail_radius_meters: f32,
        delay: Duration,
        evidence: Option<&Path>,
    ) -> io::Result<Self> {
        let trace = evidence.map(|dir| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("terrain.csv"))?);
            writeln!(out, "frame,event,space,page_x,page_z,lod,revision,generation,view,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,material_handle,grass_fields,start,end,read_bound,page_gpu_bytes,grass_map_bytes,grass_covered_texels,edit_epoch,before_motion")?;
            Ok(out)
        }).transpose()?;
        Ok(Self {
            live_trace: live::open_trace(evidence)?,
            overview: overview::Overview::new(overview_budgets, evidence)?,
            samples: Default::default(),
            under_pressure: false,
            discarded_grass: Vec::new(),
            vfs,
            budgets,
            detail_radius_meters,
            edit_capture_budget_us: crate::config::DEFAULT_TERRAIN_EDIT_CAPTURE_BUDGET_US,
            residency_budget: Duration::from_micros(
                crate::config::DEFAULT_TERRAIN_RESIDENCY_BUDGET_US.get(),
            ),
            motion_budget: None,
            motion_duration: Duration::ZERO,
            residency_scan: ResidencyScan::default(),
            coarse_recovery: None,
            live_capture_after: None,
            appearance: None,
            delay,
            rooms: default(),
            job: None,
            coarse_job_limit: 1,
            coarse_jobs: VecDeque::new(),
            prefetch_heading: None,
            retired: default(),
            reserved: 0,
            frame: 0,
            generation: 0,
            device_limit: 0,
            radius_override: None,
            evaluated_radius: None,
            needs_work: true,
            admission_dirty: true,
            update_duration: Duration::ZERO,
            trace,
        })
    }
    pub(crate) fn with_memory(mut self, account: Account) -> Self {
        self.samples.account = Some(account.clone());
        self.overview.samples.account = Some(account);
        self
    }

    pub(crate) fn with_coarse_jobs(mut self, limit: usize) -> Self {
        self.coarse_job_limit = limit;
        self
    }

    pub(crate) fn with_edit_capture_budget(mut self, micros: NonZeroU64) -> Self {
        self.edit_capture_budget_us = micros;
        self
    }

    pub(crate) fn with_residency_budget(mut self, micros: NonZeroU64) -> Self {
        self.residency_budget = Duration::from_micros(micros.get());
        self
    }

    pub(crate) fn with_overview_stall_timeout(mut self, millis: NonZeroU64) -> Self {
        self.overview
            .set_stall_timeout(Duration::from_millis(millis.get()));
        self
    }

    pub(crate) fn with_appearance(mut self, colors: BTreeMap<u16, [f32; 3]>) -> Self {
        if !colors.is_empty() {
            self.appearance = Some(Arc::new(TerrainAppearance {
                colors: colors
                    .into_iter()
                    .map(|(id, [r, g, b])| (id, Color::srgb(r, g, b).to_linear().to_f32_array()))
                    .collect(),
            }));
        }
        self
    }

    pub(crate) fn update_duration(&self) -> Duration {
        self.update_duration
    }

    pub(crate) fn flight_coverage(&self, space: &str, position: Vec3) -> Option<(usize, usize)> {
        let room = self.rooms.get(space)?;
        let (required, confirmed) = room.coverage(position.xz());
        Some((
            required,
            if room.allowed && !room.failed {
                confirmed
            } else {
                0
            },
        ))
    }

    pub(crate) fn was_auxiliary(&self, space: &str, root: Entity) -> bool {
        self.rooms
            .get(space)
            .is_some_and(|room| room.root == root && !room.main)
    }

    pub(crate) fn initial_cover_available(&self, space: &str, root: Entity) -> bool {
        self.rooms.get(space).is_some_and(|room| {
            room.root == root
                && room.covered()
                && self.overview.initial_cover_available(space, room)
        })
    }

    /// Near coverage permits promotion to the regular room layer. Until then
    /// the main view can use the available root coverage during refinement.
    pub(crate) fn initial_near_visible(&self, space: &str, root: Entity) -> bool {
        if !self.initial_cover_available(space, root) {
            return false;
        }
        let room = &self.rooms[space];
        if !room.source.local() {
            return true;
        }
        let Some(eye) = room.eye else {
            return false;
        };
        self.overview
            .initial_near_visible(space, room, room.source.center(eye))
    }

    pub(crate) fn revealed_coverage(&self, space: &str, eye: Vec3) -> StartupTerrainCoverage {
        self.coverage_report(space, eye, overview::StartupDetail::Near)
    }

    pub(crate) fn startup_coverage(&self, space: &str, eye: Vec3) -> StartupTerrainCoverage {
        self.coverage_report(space, eye, overview::StartupDetail::Refined)
    }

    fn coverage_report(
        &self,
        space: &str,
        held_eye: Vec3,
        required: overview::StartupDetail,
    ) -> StartupTerrainCoverage {
        let Some(room) = self.rooms.get(space) else {
            return StartupTerrainCoverage::default();
        };
        let eye = held_eye.xz();
        let (near_required, near_confirmed) = room.coverage(eye);
        let center = room.source.center(eye);
        let near_failed = room.failed
            || room
                .failed_coarse
                .iter()
                .any(|&p| !room.source.local() || in_radius(p, center, 1));
        let main_room = room.main && room.eye.is_some_and(|p| room.source.center(p) == center);
        let overview = self
            .overview
            .startup_coverage(space, room, center, required);
        StartupTerrainCoverage {
            ready: main_room
                && room.allowed
                && !near_failed
                && near_required != 0
                && near_confirmed == near_required
                && overview.ready(),
            main_room,
            near_allowed: room.allowed,
            near_failed,
            near_required,
            near_confirmed,
            overview,
        }
    }

    pub(crate) fn covered_at(&self, space: &str, root: Entity, position: Vec3) -> bool {
        self.rooms.get(space).is_some_and(|r| r.root == root)
            && self
                .flight_coverage(space, position)
                .is_some_and(|(need, have)| need == have)
    }

    pub(crate) fn reflection_ready(&self, space: &str, root: Entity, position: Vec3) -> bool {
        self.rooms.get(space).is_some_and(|room| {
            if room.root != root || !room.allowed || room.failed || !room.revision_committed() {
                return false;
            }
            let (required, confirmed) = room.coverage(position.xz());
            required != 0 && required == confirmed
        })
    }

    pub(crate) fn compact_appearance(
        &self,
        space: &str,
        root: Entity,
    ) -> Option<&Arc<TerrainAppearance>> {
        let room = self.rooms.get(space)?;
        (room.root == root && room.revision_committed())
            .then(|| room.appearance.as_ref())
            .flatten()
    }

    pub(crate) fn reflection_revision_committed(&self, space: &str, root: Entity) -> bool {
        self.rooms
            .get(space)
            .is_some_and(|room| room.root == root && room.revision_committed())
    }

    pub(crate) fn request_steps(
        &mut self,
        source: (&str, Vec3),
        destination: Option<(&str, Vec3)>,
        direct_step: Option<Vec2>,
    ) {
        if self.coarse_job_limit > 1 {
            let heading = direct_step
                .filter(|delta| destination.is_none() && delta.is_finite() && *delta != Vec2::ZERO)
                .and_then(|delta| {
                    let room = self.rooms.get(source.0)?;
                    if !room.main || !room.source.local() || !room.source.is_cooked() {
                        return None;
                    }
                    let sign = |axis| i32::from(axis > 0.) - i32::from(axis < 0.);
                    Some(PrefetchHeading {
                        root: room.root,
                        step: [sign(delta.x), sign(delta.y)],
                        frame: self.frame + 1,
                    })
                });
            let identity = |h: &PrefetchHeading| (h.root, h.step);
            self.needs_work |=
                self.prefetch_heading.as_ref().map(identity) != heading.as_ref().map(identity);
            self.prefetch_heading = heading;
        }
        for (name, room) in &mut self.rooms {
            if !room.source.local() {
                continue;
            }
            room.direct_overview_step = direct_step
                .filter(|delta| {
                    room.main
                        && name.as_ref() == source.0
                        && destination.is_none()
                        && delta.is_finite()
                        && *delta != Vec2::ZERO
                })
                .map(|delta| DirectOverviewStep {
                    frame: self.frame + 1,
                    proposed: source.1.xz(),
                    delta,
                });
            let target = [Some(source), destination]
                .into_iter()
                .flatten()
                .find(|(space, _)| *space == name.as_ref())
                .map(|(_, eye)| room.source.center(eye.xz()))
                .filter(|&cell| !room.eye.is_some_and(|eye| cell == room.source.center(eye)));
            if room.target != target {
                room.target = target;
                self.admission_dirty = true;
                self.needs_work = true;
            }
        }
    }

    fn begin_update(&mut self) {
        self.frame += 1;
        if self
            .prefetch_heading
            .as_ref()
            .is_some_and(|h| h.frame != self.frame)
        {
            self.prefetch_heading = None;
            self.needs_work = true;
        }
    }

    /// Keep the next core inside the current prefetch window even after a long frame.
    pub(crate) fn limit_step(&self, space: &str, from: Vec3, to: Vec3) -> Vec3 {
        let Some(room) = self.rooms.get(space).filter(|r| r.source.local()) else {
            return to;
        };
        let from_cell = room.source.center(from.xz());
        let to_cell = room.source.center(to.xz());
        if in_radius(to_cell, from_cell, 1) {
            return to;
        }
        let delta = to - from;
        let width = room.source.layout.spacing * mundus_world::TerrainLayout::PAGE_CELLS as f32;
        let step = delta * (width / delta.xz().abs().max_element()).min(1.);
        let next = from + step;
        if in_radius(room.source.center(next.xz()), from_cell, 1) {
            next
        } else {
            from + step * 0.5
        }
    }

    pub fn counts(&self, space: &str) -> (usize, usize) {
        self.rooms.get(space).map_or((0, 0), |r| {
            (
                r.pages.len(),
                r.pages.values().filter(|p| p.fine.is_some()).count(),
            )
        })
    }
    pub fn level(&self, space: &str, coord: [u32; 2]) -> Option<TerrainLod> {
        Some(if self.rooms.get(space)?.page(coord)?.fine.is_some() {
            TerrainLod::Fine
        } else {
            TerrainLod::Coarse
        })
    }
    pub fn held_page(&self, space: &str, coord: [u32; 2]) -> bool {
        self.rooms
            .get(space)
            .and_then(|r| r.page(coord))
            .is_some_and(|p| p.held)
    }
    pub fn settled(&self) -> bool {
        self.job.is_none()
            && self.coarse_jobs.is_empty()
            && self.retired.is_empty()
            && self.overview.settled()
            && !self.rooms.values().any(|r| {
                r.edits.phase == EditPhase::Building || r.live.phase == EditPhase::Building
            })
    }

    pub(crate) fn spawn_capture_ready(&self, space: &str, eye: Vec3) -> bool {
        // Coarse ownership is enough for movement, but grass belongs to the
        // visible fine draw and is published with its GPU-confirmed buffers.
        self.settled()
            && self.rooms.get(space).is_some_and(|room| {
                room.page(room.source.center(eye.xz()))
                    .is_some_and(|page| page.visible && page.fine.is_some())
            })
            && self.startup_coverage(space, eye).ready
    }

    /// Frozen packed terrain allocation behind each physical draw at a diagnostic checkpoint.
    pub(crate) fn shadow_witnesses(&self, space: &str) -> Vec<(Entity, AssetId<Mesh>, String)> {
        let mut out = Vec::new();
        if let Some(room) = self.rooms.get(space) {
            for page in room.pages.values() {
                let a = page.fine.as_ref().map_or(&page.coarse, |f| &f.allocation);
                let r = &a.request;
                out.push((
                    page.entity,
                    a.buffers.surface.geometry.handle.id(),
                    format!(
                        "near:{:?}:{:?}:{}:{:?}",
                        r.coord, r.lod, r.edit_epoch, r.digest
                    ),
                ));
            }
        }
        self.overview.shadow_witnesses(space, &mut out);
        out
    }

    pub fn binding(
        &self,
        space: &str,
        coord: [u32; 2],
    ) -> Option<(Entity, AssetId<SurfaceMaterial>)> {
        let p = self.rooms.get(space)?.page(coord)?;
        let a = p.fine.as_ref().map_or(&p.coarse, |f| &f.allocation);
        Some((p.entity, a.buffers.surface.material.id()))
    }
    pub fn grass(&self, space: &str) -> PageStats {
        self.rooms
            .get(space)
            .into_iter()
            .flat_map(|room| room.pages.values())
            .filter(|p| p.visible)
            .filter_map(|p| p.fine.as_ref())
            .map(|fine| fine.allocation.buffers.counts)
            .fold(PageStats::default(), |mut total, page| {
                total += page;
                total
            })
    }
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.live_trace {
            trace.flush()?;
        }
        self.overview.flush()?;
        if let Some(trace) = &mut self.trace {
            trace.flush()?
        }
        Ok(())
    }
    fn radius(&self) -> f32 {
        self.radius_override.unwrap_or(self.detail_radius_meters)
    }
    fn note(
        &mut self,
        event: &str,
        r: &Request,
        id: Option<AssetId<SurfaceMaterial>>,
        read: u64,
        counts: PageStats,
    ) -> io::Result<()> {
        self.note_phase(event, r, id, read, counts, false)
    }

    fn note_phase(
        &mut self,
        event: &str,
        r: &Request,
        id: Option<AssetId<SurfaceMaterial>>,
        read: u64,
        counts: PageStats,
        before_motion: bool,
    ) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let lod = match r.lod {
                TerrainLod::Coarse => "coarse",
                TerrainLod::Fine => "fine",
            };
            writeln!(
                out,
                "{},{event},{},{},{},{lod},{},{},{},{},{read},{},{},{},{},{},0,{},{},{},{},{},{},{before_motion}",
                self.frame + u64::from(before_motion),
                r.space,
                r.coord[0],
                r.coord[1],
                r.revision,
                r.generation,
                r.view,
                r.cost.logical,
                self.reserved,
                self.budgets.gpu_bytes,
                self.budgets.read_bytes,
                id.map(handle_text).unwrap_or_default(),
                counts.fields,
                r.cost.logical,
                r.cost.read,
                r.cost.gpu,
                counts.map_bytes,
                counts.covered_texels,
                r.edit_epoch
            )?;
        }
        Ok(())
    }
    fn retire(&mut self, a: Allocation, event: &str) -> io::Result<()> {
        let id = a.buffers.surface.material.id();
        let counts = a.buffers.counts;
        self.note(event, &a.request, Some(id), 0, counts)?;
        self.retired.push(Retired {
            surface: a.buffers.surface.retirement(),
            request: a.request,
            counts,
        });
        Ok(())
    }
    fn sync_rooms(
        &mut self,
        stream: &Stream,
        pilot: &Pilot,
        surface: &Surface,
        ray_sources: Option<&ray::TerrainRaySources>,
    ) -> io::Result<()> {
        let gone: Vec<_> = self
            .rooms
            .iter()
            .filter(|(name, r)| {
                !stream
                    .terrain_rooms()
                    .any(|(s, root, _, _)| s == name.as_ref() && root == r.root)
            })
            .map(|(s, _)| s.clone())
            .collect();
        if !gone.is_empty() {
            self.admission_dirty = true;
            self.needs_work = true;
        }
        for name in gone {
            self.cancel_live(&name)?;
            let room = self.rooms.remove(&name).expect("removed room");
            if let Some(bootstrap) = room.bootstrap {
                for a in bootstrap.into_allocations() {
                    self.retire(a, "discard")?;
                }
            }
            for (_, a) in room.edits.staged {
                self.retire(a, "discard")?;
            }
            for parked in room.dormant.into_values() {
                self.retire(parked.allocation, "retire")?;
            }
            for page in room.pages.into_values() {
                self.retire(page.coarse, "retire")?;
                if let Some(f) = page.fine {
                    self.retire(f.allocation, "retire")?
                }
            }
        }
        for (name, root, revision, source) in stream.terrain_rooms() {
            if !self.rooms.contains_key(name) {
                self.admission_dirty = true;
                self.needs_work = true;
                self.rooms.insert(
                    Arc::from(name),
                    Room {
                        ray_sources: None,
                        live: default(),
                        near_changed: true,
                        recovering_device: false,
                        root,
                        revision,
                        source: source.clone(),
                        appearance: source
                            .record_appearance()
                            .cloned()
                            .or_else(|| self.appearance.clone()),
                        pages: BTreeMap::new(),
                        dormant: default(),
                        failed_coarse: default(),
                        target: None,
                        cores: default(),
                        detail_visible: false,
                        eye: None,
                        direct_overview_step: None,
                        main: false,
                        allowed: false,
                        failed: false,
                        ready: false,
                        edits: default(),
                        bootstrap: (source.is_editor() && !source.local()).then(Bootstrap::default),
                    },
                );
            }
            let room = self.rooms.get_mut(name).expect("registered room");
            room.ray_sources = ray_sources.cloned();
            let before = (room.main, room.eye, room.ready, room.detail_visible);
            room.main = name == pilot.space;
            let view = if room.main {
                Some(Vec3::from_array(pilot.pose.translation))
            } else {
                surface
                    .terrain_eye
                    .as_ref()
                    .filter(|(s, _)| s == name)
                    .map(|(_, eye)| *eye)
            };
            room.eye = view.map(|v| v.xz());
            self.admission_dirty |= before.0 != room.main
                || (room.source.local()
                    && before.1 != room.eye
                    && before.1.map(|eye| room.source.center(eye))
                        != room.eye.map(|eye| room.source.center(eye)));
            if before.0 != room.main
                || room
                    .target
                    .is_some_and(|c| room.eye.is_some_and(|eye| room.source.center(eye) == c))
            {
                room.target = None;
            }
            room.detail_visible = room.main
                || (surface.active
                    && surface
                        .texture_view
                        .as_ref()
                        .is_some_and(|(s, v)| s == name && !v.prefetch));
            room.ready = stream.ready(name);
            self.needs_work |= before != (room.main, room.eye, room.ready, room.detail_visible);
        }
        if std::mem::take(&mut self.admission_dirty) {
            self.admit_views(&pilot.space)?;
        }
        Ok(())
    }

    fn admit_views(&mut self, main: &str) -> io::Result<()> {
        let budget = u128::from(self.budgets.gpu_bytes);
        let main_bytes = self
            .rooms
            .get(main)
            .map_or(0, |r| r.requested_cores(budget).bytes(&r.source));
        for (name, room) in &mut self.rooms {
            let available = if room.main {
                budget
            } else {
                budget.saturating_sub(main_bytes)
            };
            let cores = room.requested_cores(available);
            let bytes = cores.bytes(&room.source);
            let allowed = bytes <= available && room.source.coarse_read <= self.budgets.read_bytes;
            if (cores, allowed) != (room.cores, room.allowed) {
                room.cores = cores;
                room.allowed = allowed;
                self.needs_work = true;
            }
            if !room.failed_coarse.is_empty() {
                let mut failed = std::mem::take(&mut room.failed_coarse);
                failed.retain(|coord| room.wants_coarse(*coord));
                room.failed_coarse = failed;
            }
            if room.main && !allowed {
                return Err(io::Error::other(format!(
                    "terrain {name} coarse coverage requires {bytes} GPU bytes and a {} byte read; budgets {} and {}",
                    room.source.coarse_read, self.budgets.gpu_bytes, self.budgets.read_bytes
                )));
            }
        }
        Ok(())
    }
    fn downgrade(
        &mut self,
        space: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let page = self
            .rooms
            .get_mut(space)
            .expect("current room")
            .pages
            .get_mut(&index)
            .expect("resident page");
        let detail = page.fine.take().expect("active detail");
        if let Some(entity) = detail.grass_entity {
            commands.entity(entity).despawn();
        }
        let buffer = &page.coarse.buffers.surface;
        commands.entity(page.entity).insert(buffer.draw());
        if page.visible {
            buffer.rebind(space, page.entity, stream);
        }
        let r = page.coarse.request.clone();
        let id = buffer.material.id();
        self.retire(detail.allocation, "retire")?;
        self.note("downgrade", &r, Some(id), 0, PageStats::default())
    }
    fn next_resident_page(&self, after: Option<&ResidentPage>) -> Option<ResidentPage> {
        if let Some((name, index)) = after
            && let Some(room) = self.rooms.get(name)
            && !room.withdraws_terrain_as_room()
            && let Some((&next, _)) = room.pages.range((Excluded(index), Unbounded)).next()
        {
            return Some((name.clone(), next));
        }
        let start = after.map_or(Unbounded, |(name, _)| Excluded(name));
        self.rooms
            .range::<Arc<str>, _>((start, Unbounded))
            .filter(|(_, room)| !room.withdraws_terrain_as_room())
            .find_map(|(name, room)| Some((name.clone(), *room.pages.first_key_value()?.0)))
    }

    fn withdraw_editor_terrain(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let suspended: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, room)| {
                !room.allowed
                    && (!room.edits.staged.is_empty()
                        || room
                            .bootstrap
                            .as_ref()
                            .is_some_and(Bootstrap::has_allocations)
                        || (room.withdraws_terrain_as_room() && !room.pages.is_empty()))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in suspended {
            let Some(result) =
                budget.run(|| Some(self.withdraw_suspended_room(&name, stream, commands)))
            else {
                self.needs_work = true;
                break;
            };
            result?;
        }
        Ok(())
    }

    fn withdraw_suspended_room(
        &mut self,
        name: &str,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.release_staged(name)?;
        let room = self.rooms.get_mut(name).expect("suspended room");
        if let Some(bootstrap) = &mut room.bootstrap {
            for allocation in std::mem::take(bootstrap).into_allocations() {
                self.retire(allocation, "discard")?;
            }
        }
        let room = self.rooms.get_mut(name).expect("suspended room");
        // A whole non-local authoring room and its staged edits withdraw together.
        if room.withdraws_terrain_as_room() && !room.pages.is_empty() {
            room.bootstrap = Some(default());
            for page in std::mem::take(&mut room.pages).into_values() {
                self.evict(name, page, stream, commands)?;
            }
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        if !self.residency_scan.pending() {
            return Ok(());
        }
        while self.retired.len() < RETIREMENT_BACKLOG {
            let Some(step) = budget.run(|| Some(self.reconcile_page(stream, commands))) else {
                break;
            };
            if !step? {
                break;
            }
        }
        Ok(())
    }

    fn reconcile_page(&mut self, stream: &mut Stream, commands: &mut Commands) -> io::Result<bool> {
        if self.residency_scan.after.is_none() {
            self.residency_scan.requested = false;
        }
        let Some((name, index)) = self.next_resident_page(self.residency_scan.after.as_ref())
        else {
            self.residency_scan.after = None;
            return Ok(false);
        };
        let radius = self.radius();
        let room = &self.rooms[&name];
        let page = &room.pages[&index];
        let coord = page.coarse.request.coord;
        let shared_pressure =
            self.under_pressure && room.live.revision_committed() && self.samples.pressured();
        // Every non-core near page in a published overview cut has an
        // allocator-confirmed overview tile to draw when it withdraws.
        let spare = shared_pressure
            && room.source.local()
            && !room.cores.contains(coord)
            && self.overview.has_published_cover(&name, room.root);
        if (!room.main && !room.allowed) || !room.wants_coarse(coord) || spare {
            if !self.has_evict_space(room, page) {
                self.residency_scan.requested = true;
                return Ok(false);
            }
            if !shared_pressure && self.can_park(&name) {
                self.park_page(&name, index, stream, commands)?;
            } else {
                self.evict_page(&name, index, stream, commands)?;
            }
            self.needs_work = true;
        } else if !room.allowed || room.distance(coord) > radius || shared_pressure {
            if page.fine.is_some() {
                if !shared_pressure && self.can_park(&name) {
                    self.park_detail(&name, index, stream, commands)?;
                } else {
                    self.downgrade(&name, index, stream, commands)?;
                }
                self.needs_work = true;
            } else {
                let page = self
                    .rooms
                    .get_mut(&name)
                    .unwrap()
                    .pages
                    .get_mut(&index)
                    .unwrap();
                page.held = false;
                page.failed = false;
            }
        }
        self.residency_scan.after = Some((name, index));
        Ok(true)
    }

    fn has_evict_space(&self, room: &Room, page: &Draw) -> bool {
        let count = 1
            + usize::from(page.fine.is_some())
            + usize::from(room.edits.staged.contains_key(&page.coarse.request.coord));
        count <= RETIREMENT_BACKLOG.saturating_sub(self.retired.len())
    }

    fn evict_page(
        &mut self,
        name: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let page = self
            .rooms
            .get_mut(name)
            .expect("current room")
            .pages
            .remove(&index)
            .expect("resident page");
        self.evict(name, page, stream, commands)
    }

    fn evict(
        &mut self,
        name: &str,
        page: Draw,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.forget_edit_page(name, page.coarse.request.coord)?;
        self.rooms
            .get_mut(name)
            .expect("evicting room")
            .near_changed = true;
        stream.unbind_coarse(name, page.entity);
        commands.entity(page.entity).despawn();
        if let Some(f) = page.fine {
            self.retire(f.allocation, "retire")?;
        }
        self.retire(page.coarse, "retire")?;
        Ok(())
    }
    fn attach(
        &mut self,
        a: Allocation,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.attach_page(a, stream, commands, false)
    }

    fn attach_page(
        &mut self,
        a: Allocation,
        stream: &mut Stream,
        commands: &mut Commands,
        before_motion: bool,
    ) -> io::Result<()> {
        let r = a.request.clone();
        let room = self.rooms.get_mut(&r.space).expect("current room");
        let buffer = &a.buffers.surface;
        let id = buffer.material.id();
        let counts = a.buffers.counts;
        match r.lod {
            TerrainLod::Coarse => {
                room.near_changed = true;
                let [min, max] = room.source.layout.page_bounds(r.coord).expect("valid page");
                let entity = commands
                    .spawn((
                        ChildOf(room.root),
                        buffer.draw(),
                        Transform::IDENTITY,
                        stream.terrain_layers(&r.space),
                    ))
                    .id();
                stream.tag_editor_terrain(commands, entity);
                if stream.bind_coarse(&r.space, entity, buffer.geometry.handle.id(), id.untyped()) {
                    commands.entity(entity).insert(NoFrustumCulling);
                }
                room.pages.insert(
                    room.source.index(r.coord).expect("valid page"),
                    Draw {
                        visible: true,
                        coarse: a,
                        fine: None,
                        entity,
                        fine_cost: None,
                        bounds: [min.into(), max.into()],
                        held: false,
                        failed: false,
                    },
                );
            }
            TerrainLod::Fine => {
                let i = room.source.index(r.coord).expect("valid page");
                let p = room.pages.get_mut(&i).expect("resident page");
                commands.entity(p.entity).insert(buffer.draw());
                if p.visible {
                    buffer.rebind(&r.space, p.entity, stream);
                }
                let mut a = a;
                let grass_entity = a.buffers.grass.take().map(|grass| {
                    let parent = commands
                        .spawn((
                            ChildOf(p.entity),
                            Transform::IDENTITY,
                            Visibility::Inherited,
                        ))
                        .id();
                    commands.run_system_cached_with(
                        spawn_grass,
                        (grass, parent, stream.layers(&r.space)),
                    );
                    parent
                });
                let replaced = p.fine.replace(Fine {
                    allocation: a,
                    grass_entity,
                });
                p.held = false;
                self.coarse_recovery = None;
                if let Some(old) = replaced {
                    if let Some(entity) = old.grass_entity {
                        commands.entity(entity).despawn();
                    }
                    self.retire(old.allocation, "retire")?;
                }
            }
        }
        self.note_phase("attach", &r, Some(id), 0, counts, before_motion)
    }
    fn fail_request(&mut self, r: &Request, error: &str) -> io::Result<()> {
        warn!("terrain {} {:?} {:?}: {error}", r.space, r.coord, r.lod);
        if r.edit_epoch != 0 {
            if self.rooms[&r.space].source.local() {
                self.rooms.get_mut(&r.space).unwrap().live.phase = EditPhase::Failed;
                return Ok(());
            }
            return self.fail_edit(&r.space);
        }
        let room = self.rooms.get_mut(&r.space).expect("admitted room");
        if r.lod == TerrainLod::Fine {
            let i = room.source.index(r.coord).expect("current coordinate");
            room.pages.get_mut(&i).expect("current page").failed = true;
        } else if room.source.local()
            && (!room.main || !room.cores.first.is_some_and(|c| in_radius(r.coord, c, 1)))
        {
            // A corrupt future page holds steps requiring it. Other directions
            // and the current confirmed view stay available. Leaving its window
            // allows a fresh read when the page is demanded again.
            room.failed_coarse.insert(r.coord);
        } else {
            room.failed = true;
            if room.main {
                return Err(io::Error::other(error.to_owned()));
            }
        }
        Ok(())
    }

    fn wants_job(&self, job: &Job) -> bool {
        let r = &job.request;
        self.rooms.get(&r.space).is_some_and(|room| {
            room.wants(r, self.radius())
                && (!job.directional
                    || room.cores.contains(r.coord)
                    || self
                        .prefetch_core(room)
                        .is_some_and(|(_, next)| in_radius(r.coord, next, 1)))
        })
    }

    fn reject_upload(&mut self, job: Job, error: &str) -> io::Result<()> {
        let active = !job.stale && self.wants_job(&job);
        let Stage::Uploading { buffers, .. } = job.stage else {
            unreachable!()
        };
        let r = job.request;
        let outcome = if active {
            self.fail_request(&r, error)
        } else {
            self.record_discard(&r);
            Ok(())
        };
        self.needs_work = true;
        self.retire(
            Allocation {
                request: r,
                buffers,
            },
            if active { "failed" } else { "discard" },
        )?;
        outcome
    }

    fn poll(
        &mut self,
        stream: &mut Stream,
        pages: &mut PageAssets,
        commands: &mut Commands,
        mut publication: Option<&mut PublicationBudget>,
    ) -> io::Result<()> {
        if let Some(job) = self.job.take() {
            self.job = self.poll_job_publication(
                job,
                stream,
                pages,
                commands,
                publication.as_deref_mut(),
            )?;
        }
        for _ in 0..self.coarse_jobs.len() {
            let job = self.coarse_jobs.pop_front().expect("bounded coarse job");
            if let Some(job) =
                self.poll_job_publication(job, stream, pages, commands, publication.as_deref_mut())?
            {
                self.coarse_jobs.push_back(job);
            }
        }
        Ok(())
    }

    fn poll_job_publication(
        &mut self,
        mut job: Job,
        stream: &mut Stream,
        pages: &mut PageAssets,
        commands: &mut Commands,
        publication: Option<&mut PublicationBudget>,
    ) -> io::Result<Option<Job>> {
        job.stale |= !self.wants_job(&job);
        let Some(publication) = publication.filter(|_| !job.stale) else {
            return self.poll_job(job, stream, pages, commands);
        };
        let ready = match &job.stage {
            Stage::Reading(task) => task.is_finished(),
            Stage::Uploading { ready, .. } => *ready,
        };
        if !ready || !publication.admit(Publisher::Terrain) {
            return Ok(Some(job));
        }
        let started = Instant::now();
        let result = self.poll_job(job, stream, pages, commands);
        publication.record(Publisher::Terrain, started.elapsed());
        result
    }

    fn poll_job(
        &mut self,
        mut job: Job,
        stream: &mut Stream,
        pages: &mut PageAssets,
        commands: &mut Commands,
    ) -> io::Result<Option<Job>> {
        let r = &mut job.request;
        match &mut job.stage {
            Stage::Reading(task) => {
                if let Some((result, read)) = block_on(poll_once(task)) {
                    self.note("read", r, None, read, PageStats::default())?;
                    if job.stale {
                        self.record_discard(r);
                        self.reserved -= r.cost.gpu;
                        self.note("discard", r, None, 0, PageStats::default())?;
                        return Ok(None);
                    }
                    let built = match result {
                        Ok(b) => b,
                        Err(e) => {
                            self.reserved -= r.cost.gpu;
                            self.fail_request(r, &e)?;
                            self.note("failed", r, None, 0, PageStats::default())?;
                            return Ok(None);
                        }
                    };
                    self.reserved -= r.cost.gpu - built.bytes;
                    r.cost.gpu = built.bytes;
                    let counts = built
                        .grass
                        .as_ref()
                        .map_or_else(PageStats::default, |g| g.stats());
                    let surface = pages.surface(built.surface, built.ray, job.sample_lease.take());
                    self.note("uploaded", r, Some(surface.material.id()), 0, counts)?;
                    job.stage = Stage::Uploading {
                        buffers: Uploaded {
                            surface,
                            grass: built.grass,
                            counts,
                        },
                        ready: false,
                    };
                }
            }
            Stage::Uploading { ready, .. } if *ready => {
                let Stage::Uploading { buffers, .. } = job.stage else {
                    unreachable!()
                };
                let a = Allocation {
                    request: job.request,
                    buffers,
                };
                if job.stale {
                    self.record_discard(&a.request);
                    self.retire(a, "discard")
                } else if a.request.edit_epoch != 0 && self.rooms[&a.request.space].source.local() {
                    let room = self.rooms.get_mut(&a.request.space).unwrap();
                    room.live.staged.insert(a.request.coord, a);
                    Ok(())
                } else if a.request.edit_epoch != 0 {
                    self.stage_edit(a, stream, commands)
                } else if self.rooms[&a.request.space].bootstrap.is_some() {
                    self.stage_bootstrap(a, stream, commands)
                } else {
                    self.attach(a, stream, commands)
                }?;
                return Ok(None);
            }
            Stage::Uploading { .. } => {}
        }
        Ok(Some(job))
    }

    fn observe_job(
        &mut self,
        mut job: Job,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        gpu: &Gpu,
    ) -> io::Result<Option<Job>> {
        if let Stage::Uploading { buffers, ready } = &mut job.stage
            && !*ready
        {
            match buffers.surface.ready(gpu, meshes, allocator) {
                Ok(true) => {
                    *ready = true;
                    self.note(
                        "gpu_ready",
                        &job.request,
                        Some(buffers.surface.material.id()),
                        0,
                        buffers.counts,
                    )?;
                }
                Ok(false) => {}
                Err(error) => {
                    self.reject_upload(job, &error)?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(job))
    }
    fn start(&mut self, r: Request, editor: Option<&dyn TerrainEditorInput>) -> io::Result<()> {
        let room = &self.rooms[&r.space];
        let required =
            r.lod == TerrainLod::Coarse && (!room.source.local() || room.cores.contains(r.coord));
        let Ok(lease) = self.samples.reserve(r.cost, required) else {
            return Ok(());
        };
        self.start_reserved(r, editor, lease)
    }

    fn start_reserved(
        &mut self,
        mut r: Request,
        editor: Option<&dyn TerrainEditorInput>,
        lease: Option<Lease>,
    ) -> io::Result<()> {
        self.reserved += r.cost.gpu;
        let room = &self.rooms[&r.space];
        let product = live::Product::Near(r.coord, r.lod);
        let snapshot = editor
            .filter(|editor| editor.needs_snapshot(&r.space, product.tile()))
            .map(|editor| room.capture(editor, &r.space, product, true));
        if snapshot.is_some() {
            r.cost.read = 0;
        }
        self.start_snapshot(r, snapshot, lease)
    }
    fn start_snapshot(
        &mut self,
        r: Request,
        snapshot: Option<Result<Arc<mundus_world::TerrainGeometrySnapshot>, String>>,
        lease: Option<Lease>,
    ) -> io::Result<()> {
        self.job = Some(self.spawn_job(r, snapshot, lease)?);
        Ok(())
    }

    fn spawn_job(
        &mut self,
        mut r: Request,
        snapshot: Option<Result<Arc<mundus_world::TerrainGeometrySnapshot>, String>>,
        lease: Option<Lease>,
    ) -> io::Result<Job> {
        self.generation += 1;
        r.generation = self.generation;
        r.digest = snapshot
            .as_ref()
            .and_then(|s| s.as_ref().ok())
            .map(|s| s.source_hash());
        let room = &self.rooms[&r.space];
        let source = room.source.clone();
        let appearance = room.appearance.clone();
        let ray_sources = room.ray_sources.clone();
        let (vfs, delay, request) = (self.vfs.clone(), self.delay, r.clone());
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            source.build(
                vfs,
                &request,
                snapshot,
                appearance.as_deref(),
                ray_sources.as_ref(),
            )
        });
        self.note("request", &r, None, 0, PageStats::default())?;
        Ok(Job {
            sample_lease: lease,
            request: r,
            stale: false,
            directional: false,
            stage: Stage::Reading(task),
        })
    }
    fn allows_parallel_coarse(&self, editor: Option<&dyn TerrainEditorInput>) -> bool {
        self.coarse_job_limit > 1
            && editor.is_none()
            && self
                .rooms
                .values()
                .all(|room| room.source.local() && room.source.is_cooked() && !room.edits.pending())
            && self.job.as_ref().is_none_or(|job| {
                let request = &job.request;
                request.edit_epoch == 0
                    && self.rooms.get(&request.space).is_some_and(|room| {
                        room.root == request.root && room.revision == request.revision
                    })
            })
    }

    fn coarse_available(&self, room: &Room, coord: Cell) -> bool {
        room.missing_coarse(coord)
            && !room.dormant.contains_key(&(coord, TerrainLod::Coarse))
            && !self
                .job
                .iter()
                .chain(&self.coarse_jobs)
                .any(|job| job.request.root == room.root && job.request.coord == coord)
    }

    fn prefetch_core(&self, room: &Room) -> Option<(Cell, Cell)> {
        let h = self.prefetch_heading.as_ref()?;
        if !room.main || room.root != h.root {
            return None;
        }
        let center = room.source.center(room.eye?);
        let counts = room.source.layout.page_counts();
        let next = std::array::from_fn(|i| {
            center[i]
                .saturating_add_signed(h.step[i])
                .min(counts[i] - 1)
        });
        (center != next).then_some((center, next))
    }

    fn next_directional_coarse(&self, order: &[Arc<str>]) -> Option<Request> {
        let name = order.first()?;
        let room = &self.rooms[name];
        if !room.allowed || room.failed {
            return None;
        }
        let (center, next) = self.prefetch_core(room)?;
        let coord = room.source.window(next, 1).find(|&coord| {
            !in_radius(coord, center, 1)
                && in_radius(coord, center, 2)
                && !room.cores.contains(coord)
                && self.coarse_available(room, coord)
        })?;
        let mut request = Request::coarse(name, room, coord);
        request.view = "main_directional";
        Some(request)
    }

    fn publish_step(
        &mut self,
        pilot: &Pilot,
        motion: Option<Transform>,
        index: &crate::SceneIndex,
        stream: &mut Stream,
        commands: &mut Commands,
        phase: StreamingPhase,
    ) -> io::Result<()> {
        let from = Vec3::from_array(pilot.pose.translation);
        let Some(mut eye) = motion.filter(|eye| eye.translation != from) else {
            return Ok(());
        };
        let space = &pilot.space;
        let Some(room) = self.rooms.get(space.as_str()) else {
            return Ok(());
        };
        if !stream.ready(space) || !room.source.local() || !room.source.is_cooked() {
            return Ok(());
        }
        eye.translation = self.limit_step(space, from, eye.translation);
        let center = room.source.center(eye.translation.xz());
        if center == room.source.center(from.xz()) {
            return Ok(());
        }
        let (need, have) = room.coverage(eye.translation.xz());
        if need == have {
            return Ok(());
        }
        // A validated portal's structural frame includes the opening and closed wall.
        if index.portals(space).any(|p| {
            p.frame_crossing(space, pilot.pose.translation, crate::pose(eye))
                .is_some()
        }) {
            return Ok(());
        }
        let mut budget = FrameBudget::new(
            phase.allowance(self.residency_budget),
            Instant::now as fn() -> Instant,
        );
        self.publish_motion_core(space, center, stream, commands, &mut budget)?;
        self.motion_budget = Some(budget);
        Ok(())
    }

    fn publish_motion_core(
        &mut self,
        space: &str,
        center: Cell,
        stream: &mut Stream,
        commands: &mut Commands,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> io::Result<()> {
        let Some(room) = self.rooms.get(space) else {
            return Ok(());
        };
        if !room.main
            || !room.allowed
            || room.failed
            || room.bootstrap.is_some()
            || !room.source.local()
            || !room.source.is_cooked()
            || stream.terrain_changes.contains_key(space)
            || !stream.owns_terrain(space, room.root, room.revision, &room.source)
        {
            return Ok(());
        }
        while let Some(result) = budget.run(|| {
            let eligible = |job: &Job| {
                let r = &job.request;
                !job.stale
                    && r.space.as_ref() == space
                    && r.lod == TerrainLod::Coarse
                    && r.edit_epoch == 0
                    && in_radius(r.coord, center, 1)
                    && matches!(&job.stage, Stage::Uploading { ready: true, .. })
                    && self.rooms[space].missing_coarse(r.coord)
                    && self.wants_job(job)
            };
            let job = if self.job.as_ref().is_some_and(eligible) {
                self.job.take()?
            } else {
                let index = self.coarse_jobs.iter().position(eligible)?;
                self.coarse_jobs.remove(index)?
            };
            let Stage::Uploading { buffers, .. } = job.stage else {
                unreachable!()
            };
            Some(self.attach_page(
                Allocation {
                    request: job.request,
                    buffers,
                },
                stream,
                commands,
                true,
            ))
        }) {
            result?;
        }
        Ok(())
    }

    fn next_mandatory_coarse(&self, order: &[Arc<str>]) -> Option<Request> {
        order.iter().find_map(|name| {
            let room = &self.rooms[name];
            if !room.allowed || room.failed {
                return None;
            }
            let coord = room
                .cores
                .coords(&room.source)
                .find(|&coord| self.coarse_available(room, coord))?;
            Some(Request::coarse(name, room, coord))
        })
    }

    fn schedule_parallel_coarse(
        &mut self,
        order: &[Arc<str>],
        slots: usize,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        recovery: &mut Option<CoarseRecovery>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<bool> {
        let reading = self
            .job
            .iter()
            .chain(&self.coarse_jobs)
            .filter(|job| matches!(job.stage, Stage::Reading(_)))
            .map(|job| job.request.cost.read)
            .sum::<u64>();
        let mut free_read = self.budgets.read_bytes - reading;
        while self.coarse_jobs.len() < slots {
            let (request, directional) = if let Some(request) = self.next_mandatory_coarse(order) {
                (request, false)
            } else if self.coarse_jobs.len() + 1 < slots
                && let Some(request) = self.next_directional_coarse(order)
            {
                // Leave one slot and one page's read/GPU headroom for a new mandatory step.
                (request, true)
            } else {
                return Ok(!self.coarse_jobs.is_empty());
            };
            let cost = request.cost;
            if directional {
                let (spare_read, spare_gpu) = self.largest_coarse_cost();
                if cost.gpu > self.device_limit
                    || cost.read > free_read.saturating_sub(spare_read)
                    || cost.gpu > (self.budgets.gpu_bytes - self.reserved).saturating_sub(spare_gpu)
                {
                    return Ok(!self.coarse_jobs.is_empty());
                }
            }
            if cost.gpu > self.device_limit {
                return Err(io::Error::other(
                    "terrain page exceeds adapter buffer limit",
                ));
            }
            if cost.read > free_read {
                return Ok(true);
            }
            if cost.gpu > self.budgets.gpu_bytes - self.reserved {
                self.make_coarse_space(cost.gpu, recovery.take(), budget, stream, commands)?;
                return Ok(true);
            }
            let Ok(lease) = self.samples.reserve(cost, !directional) else {
                return Ok(!directional || !self.coarse_jobs.is_empty());
            };
            free_read -= cost.read;
            self.reserved += cost.gpu;
            let mut job = self.spawn_job(request, None, lease)?;
            job.directional = directional;
            self.coarse_jobs.push_back(job);
        }
        Ok(true)
    }

    fn largest_coarse_cost(&self) -> (u64, u64) {
        self.rooms
            .values()
            .filter(|room| room.allowed && !room.failed)
            .fold((0_u64, 0_u64), |(read, gpu), room| {
                (
                    read.max(room.source.coarse_read),
                    gpu.max(room.source.coarse_gpu),
                )
            })
    }

    fn coarse_headroom(&self) -> (u64, u64) {
        let (read, gpu) = self.largest_coarse_cost();
        let limit = self.coarse_job_limit as u64;
        (read.saturating_mul(limit), gpu.saturating_mul(limit))
    }

    fn schedule(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
        editor: Option<&dyn TerrainEditorInput>,
    ) -> io::Result<()> {
        if self.restore_parked(stream, commands)? {
            self.needs_work = true;
            return Ok(());
        }
        let mut recovery = self.coarse_recovery.take();
        let parallel = self.allows_parallel_coarse(editor);
        if self.device_limit == 0
            || self.retired.len() >= RETIREMENT_BACKLOG
            || (!parallel && (self.job.is_some() || !self.coarse_jobs.is_empty()))
        {
            return Ok(());
        }
        if self.rooms.values().any(|r| r.live.waiting_near()) {
            return Ok(());
        }
        let radius = self.radius();
        let mut order: Vec<_> = self.rooms.keys().cloned().collect();
        order.sort_by_key(|name| !self.rooms[name].main);
        if parallel {
            let serial_coarse = self
                .job
                .as_ref()
                .is_some_and(|job| job.request.lod == TerrainLod::Coarse);
            let coarse_slots = self.coarse_job_limit - usize::from(serial_coarse);
            let retirement_slots =
                RETIREMENT_BACKLOG - self.retired.len() - usize::from(self.job.is_some());
            let slots = coarse_slots.min(retirement_slots);
            if self.schedule_parallel_coarse(
                &order,
                slots,
                budget,
                &mut recovery,
                stream,
                commands,
            )? || self.job.is_some()
            {
                return Ok(());
            }
        }
        if self.rooms.values().any(|room| room.edits.pending()) {
            order.sort_by_key(|name| {
                (
                    self.rooms[name].edits.staged.is_empty(),
                    !self.rooms[name].main,
                )
            });
            if self.schedule_edits(&order, budget, stream, commands, editor)? {
                return Ok(());
            }
            order.sort_by_key(|name| !self.rooms[name].main);
        }
        let free = self.budgets.gpu_bytes - self.reserved;
        // Optional loads leave room for the next set of mandatory Coarse jobs.
        let (read_headroom, gpu_headroom) = if parallel {
            self.coarse_headroom()
        } else {
            (0, 0)
        };
        let optional_read = self.budgets.read_bytes.saturating_sub(read_headroom);
        let optional_gpu = free.saturating_sub(gpu_headroom);
        // Complete the mandatory coverage of admitted views before admitting detail.
        for (prefetch, name) in [false, true]
            .into_iter()
            .flat_map(|prefetch| order.iter().map(move |name| (prefetch, name)))
        {
            let room = &self.rooms[name];
            if !room.allowed || room.failed || room.edits.pending() {
                continue;
            }
            let coarse_free = if prefetch { optional_gpu } else { free };
            let Some(coord) = room.next_coarse(prefetch, coarse_free) else {
                continue;
            };
            let r = Request::coarse(name, room, coord);
            if parallel && prefetch && r.cost.read > optional_read {
                continue;
            }
            if r.cost.gpu > self.device_limit {
                return Err(io::Error::other(
                    "terrain page exceeds adapter buffer limit",
                ));
            }
            if r.cost.gpu <= free {
                return self.start(r, editor);
            }
            return self.make_coarse_space(r.cost.gpu, recovery.take(), budget, stream, commands);
        }
        for name in order {
            let room = &self.rooms[&name];
            if !room.allowed || room.failed || !room.ready {
                continue;
            }
            for (_, i) in room.detail_candidates(radius) {
                let room = self.rooms.get_mut(&name).expect("admitted room");
                let page = room.pages.get_mut(&i).expect("resident page");
                let cost = *page
                    .fine_cost
                    .get_or_insert_with(|| room.source.fine_cost(page.coarse.request.coord));
                let r = Request {
                    digest: None,
                    generation: 0,
                    edit_epoch: 0,
                    lod: TerrainLod::Fine,
                    view: if room.main { "main" } else { "portal" },
                    cost,
                    ..page.coarse.request.clone()
                };
                if r.cost.read <= optional_read
                    && r.cost.gpu <= optional_gpu
                    && r.cost.gpu <= self.device_limit
                {
                    page.held = false;
                    return self.start(r, editor);
                }
                if r.cost.gpu <= self.budgets.gpu_bytes.saturating_sub(gpu_headroom)
                    && r.cost.gpu > optional_gpu
                    && self.retired.is_empty()
                    && self.retire_one_parked()?
                {
                    self.needs_work = true;
                    return Ok(());
                }
                let page = self
                    .rooms
                    .get_mut(&name)
                    .unwrap()
                    .pages
                    .get_mut(&i)
                    .unwrap();
                if !page.held {
                    page.held = true;
                    self.note("hold", &r, None, 0, PageStats::default())?;
                }
            }
        }
        Ok(())
    }

    fn make_coarse_space(
        &mut self,
        requested: u64,
        recovery: Option<CoarseRecovery>,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        // Pending releases stay charged until render-world acknowledgement.
        let shortfall = requested - (self.budgets.gpu_bytes - self.reserved);
        let mut pending: u64 = self.retired.iter().map(|a| a.request.cost.gpu).sum();
        let mut recovery = recovery.unwrap_or_default();
        if pending < shortfall && self.retire_one_parked()? {
            self.needs_work = true;
            return Ok(());
        }
        while pending < shortfall && self.retired.len() < RETIREMENT_BACKLOG {
            let first = self.retired.len();
            let Some(step) =
                budget.run(|| Some(self.recover_coarse_page(&mut recovery, stream, commands)))
            else {
                self.coarse_recovery = Some(recovery);
                break;
            };
            if !step? {
                break;
            }
            pending += self.retired[first..]
                .iter()
                .map(|a| a.request.cost.gpu)
                .sum::<u64>();
        }
        Ok(())
    }

    fn recover_coarse_page(
        &mut self,
        recovery: &mut CoarseRecovery,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<bool> {
        let Some((name, index)) = self.next_resident_page(recovery.after.as_ref()) else {
            if !recovery.spare_coarse {
                recovery.spare_coarse = true;
                recovery.after = None;
                return Ok(true);
            }
            // Changed demand can make a page we already visited disposable.
            if recovery.revisit {
                self.coarse_recovery = Some(CoarseRecovery::default());
            }
            return Ok(false);
        };
        let room = &self.rooms[&name];
        let page = &room.pages[&index];
        if !recovery.spare_coarse {
            if page.fine.is_some() {
                self.downgrade(&name, index, stream, commands)?;
            }
        } else if room.source.local()
            && (!room.allowed || !room.cores.contains(page.coarse.request.coord))
            && self.has_evict_space(room, page)
        {
            self.evict_page(&name, index, stream, commands)?;
        }
        recovery.after = Some((name, index));
        Ok(true)
    }
}

/// Inputs are available, and the ordinary motion guard has not yet sampled coverage.
pub(crate) fn publish_before_motion(
    pilot: Res<Pilot>,
    motion: Res<crate::portal::Motion>,
    index: Res<crate::SceneIndex>,
    mut terrain: ResMut<TerrainStream>,
    mut stream: ResMut<Stream>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
    mut recovery: recovery::DeviceRecovery,
    mut publication: Option<ResMut<PublicationBudget>>,
    phase: Option<Res<StreamingPhase>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.publish_before_motion.terrain").entered();
    if let Some(old) = recovery.replacement() {
        if let Err(error) = terrain.replace_device(&mut stream, &mut commands, |surface| {
            recovery.revoke(surface, &old)
        }) {
            error!("terrain device recovery: {error}");
            exit.write(AppExit::error());
            return;
        }
    }
    let start = terrain.trace.is_some().then(Instant::now);
    if let Err(error) = terrain.publish_step(
        &pilot,
        motion.0,
        &index,
        &mut stream,
        &mut commands,
        phase.as_deref().copied().unwrap_or_default(),
    ) {
        error!("terrain motion publication: {error}");
        exit.write(AppExit::error());
    }
    if let Some(shared) = publication.as_deref_mut()
        && let Some(motion) = &terrain.motion_budget
        && !motion.spent.is_zero()
    {
        shared.record(Publisher::Terrain, motion.spent);
    }
    if let Some(start) = start {
        terrain.motion_duration = start.elapsed();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Terrain residency binds the admitted page to its room"
)]
pub(crate) fn update(
    mut terrain: ResMut<TerrainStream>,
    mut publication: Option<ResMut<PublicationBudget>>,
    phase: Option<Res<StreamingPhase>>,
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    editor: Option<Res<Editor>>,
    package_editor: Option<Res<crate::editor::terrain::PackageTerrainEditor>>,
    ray_sources: Option<Res<ray::TerrainRaySources>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut cache: ResMut<PatchMeshes>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<SurfaceMaterial>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.terrain").entered();
    let start = terrain.trace.is_some().then(std::time::Instant::now);
    terrain.begin_update();
    let motion_budget = terrain.motion_budget.take();
    let early_spent = std::mem::take(&mut terrain.motion_duration);
    let mut pages = PageAssets {
        meshes: &mut meshes,
        cache: &mut cache,
        images: &mut images,
        materials: &mut materials,
    };
    let editor = editor
        .as_deref()
        .map(|editor| editor as &dyn TerrainEditorInput)
        .or_else(|| {
            package_editor
                .as_deref()
                .map(|editor| editor as &dyn TerrainEditorInput)
        });
    let result = (|| -> io::Result<()> {
        let radius = terrain.radius();
        terrain.needs_work |= terrain.evaluated_radius.replace(radius) != Some(radius);
        terrain.sync_rooms(&stream, &pilot, &surface, ray_sources.as_deref())?;
        for (space, (epoch, dirty, samples)) in std::mem::take(&mut stream.terrain_changes) {
            if terrain
                .rooms
                .get(space.as_str())
                .is_some_and(|r| r.source.local() && r.source.is_editor())
            {
                terrain.change_live(&space, epoch, dirty, samples)?;
            } else {
                terrain.changed(&space, epoch, dirty)?;
            }
        }
        let pressure = terrain.samples.pressured();
        if pressure && !terrain.under_pressure {
            terrain.residency_scan.requested = true;
        }
        terrain.under_pressure = pressure;
        if pressure && terrain.retired.len() < RETIREMENT_BACKLOG && terrain.retire_one_parked()? {
            terrain.needs_work = true;
        }
        let changed = std::mem::take(&mut terrain.needs_work);
        if changed
            || terrain.samples.retry_ready()
            || motion_budget
                .as_ref()
                .is_some_and(|budget| budget.completed > 0)
            || terrain.job.is_some()
            || !terrain.coarse_jobs.is_empty()
            || terrain.residency_scan.pending()
            || terrain.coarse_recovery.is_some()
        {
            let mut residency = motion_budget.unwrap_or_else(|| {
                let phase = phase.as_deref().copied().unwrap_or_default();
                FrameBudget::new(
                    phase.allowance(terrain.residency_budget),
                    Instant::now as fn() -> Instant,
                )
            });
            if changed {
                terrain.withdraw_editor_terrain(&mut residency, &mut stream, &mut commands)?;
                terrain.residency_scan.requested = true;
                if let Some(recovery) = &mut terrain.coarse_recovery {
                    recovery.revisit = true;
                }
            }
            terrain.samples.begin();
            terrain.poll(
                &mut stream,
                &mut pages,
                &mut commands,
                publication.as_deref_mut(),
            )?;
            for (space, room) in &terrain.rooms {
                stream.set_coverage(space, room.covered());
            }
            terrain.schedule(&mut residency, &mut stream, &mut commands, editor)?;
            if terrain.samples.denied_by_headroom()
                && terrain.retired.is_empty()
                && terrain.retire_one_parked()?
            {
                terrain.needs_work = true;
            }
            terrain.reconcile(&mut residency, &mut stream, &mut commands)?;
        }
        for entity in terrain.discarded_grass.drain(..) {
            commands.entity(entity).try_despawn();
        }
        let terrain = &mut *terrain;
        terrain.overview.samples.begin();
        terrain.overview.update(
            terrain.frame,
            Instant::now(),
            &terrain.vfs,
            terrain.delay,
            terrain.device_limit,
            &mut terrain.rooms,
            &mut stream,
            &mut pages,
            &mut commands,
            editor,
        )?;
        for (space, room) in &mut terrain.rooms {
            if room.recovering_device
                && room.covered()
                && terrain.overview.initial_cover_available(space, room)
            {
                room.recovering_device = false;
            }
        }
        if let Some(editor) = editor {
            terrain.advance_live(editor, &mut stream, &mut commands)?;
        }
        if let Some(account) = &terrain.samples.account {
            let need = terrain
                .samples
                .coverage
                .into_iter()
                .chain(terrain.overview.samples.coverage)
                .min();
            account.set_coverage_need(need);
        }
        Ok(())
    })();
    if let Some(start) = start {
        terrain.update_duration = early_spent + start.elapsed();
    }
    if let Err(e) = result {
        error!("terrain streaming: {e}");
        exit.write(AppExit::error());
    }
}
pub(crate) fn observe_gpu(
    mut world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    gpu: Gpu,
    device: Res<RenderDevice>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.terrain").entered();
    let mut stream = world.resource_mut::<TerrainStream>();
    let limit = device.limits().max_buffer_size;
    stream.needs_work |= stream.device_limit != limit;
    stream.device_limit = limit;
    let mut released = Vec::new();
    let result = (|| -> io::Result<()> {
        stream
            .overview
            .observe(Instant::now(), &meshes, &allocator, &gpu, &mut released)?;
        if let Some(job) = stream.job.take() {
            stream.job = stream.observe_job(job, &meshes, &allocator, &gpu)?;
        }
        for _ in 0..stream.coarse_jobs.len() {
            let job = stream.coarse_jobs.pop_front().expect("bounded coarse job");
            if let Some(job) = stream.observe_job(job, &meshes, &allocator, &gpu)? {
                stream.coarse_jobs.push_back(job);
            }
        }
        for i in (0..stream.retired.len()).rev() {
            if stream.retired[i]
                .surface
                .released(&gpu, &meshes, &allocator)
            {
                let old = stream.retired.swap_remove(i);
                released.extend(old.surface.lease);
                stream.reserved -= old.request.cost.gpu;
                stream.needs_work = true;
                stream.note(
                    "gpu_release",
                    &old.request,
                    Some(old.surface.material),
                    0,
                    old.counts,
                )?;
            }
        }
        Ok(())
    })();
    if !released.is_empty() {
        gpu.queue.on_submitted_work_done(move || drop(released));
    }
    if let Err(e) = result {
        error!("terrain GPU residency: {e}");
        world.write_message(AppExit::error());
    }
}
