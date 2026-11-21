//! Main-camera direct rendering. Only a successful terrain draw in this pass family
//! activates current coverage. Shadow and other camera command registrations stay stock.
use super::{
    budget::Budget,
    connected::{Coverage, Grid, Topology},
    raster::{BoundsProjection, Rect},
    *,
};
use crate::render::gpu_frame_timing::camera_geometry::CameraPhase;
use bevy::{
    camera::visibility::VisibleEntities,
    mesh::{morph::MorphWeights, skinning::SkinnedMesh},
    render::sync_world::MainEntityHashMap,
};
use bevy::{
    core_pipeline::{
        core_3d::{AlphaMask3d, Opaque3d},
        prepass::{AlphaMask3dPrepass, Opaque3dPrepass},
    },
    pbr::{
        DrawDepthOnlyPrepass, DrawMaterial, DrawPrepass, RenderMaterialInstances,
        RenderMeshInstances, StaticMeshInstanceBuffers,
    },
    render::{
        mesh::{RenderMesh, RenderMeshBufferInfo},
        render_asset::RenderAssets,
        render_phase::{
            BinnedMeshDraw, BinnedMeshDrawFilter, CachedRenderPipelinePhaseItem, Draw, DrawError,
            DrawFunctionId, DrawFunctions, PhaseItemExtraIndex, TrackedRenderPass,
        },
        render_resource::{
            CompareFunction, DepthBiasState, FrontFace, PipelineCache, PolygonMode,
            PrimitiveTopology,
        },
    },
};
use std::{
    any::TypeId,
    cmp::Reverse,
    collections::BinaryHeap,
    sync::atomic::{AtomicU8, Ordering},
};

#[derive(Default, Clone, Copy)]
pub(in crate::render::gpu_frame_timing) struct Stats {
    pub extract: Duration,
    pub build: Duration,
    pub ranking: Duration,
    pub test: Duration,
    pub dispatch: Duration,
    pub activation: Duration,
    pub activation_family: [Duration; 2],
    pub setup: Duration,
    pub total: Duration,
    pub limit: Duration,
    pub completed: u32,
    pub nonempty: u32,
    pub proved: [u32; 4],
    pub exhausted: u32,
    pub activated: [u32; 2],
    pub tested: [u32; 4],
    pub filtered: [u32; 4],
    pub triangles: [u64; 4],
    pub calls: [u32; 4],
    pub verified_groups: usize,
    pub verified_pages: usize,
}
impl Stats {
    pub(in crate::render::gpu_frame_timing) fn write(
        &self,
        row: u64,
        out: &mut impl Write,
    ) -> io::Result<()> {
        for i in 0..4 {
            writeln!(
                out,
                "{row},{i},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                self.extract.as_nanos(),
                self.build.as_nanos(),
                self.test.as_nanos(),
                self.completed,
                self.exhausted,
                self.activated[i / 2],
                self.tested[i],
                self.filtered[i],
                self.triangles[i],
                self.activation.as_nanos(),
                self.setup.as_nanos(),
                self.total.as_nanos(),
                self.limit.as_nanos(),
                self.dispatch.as_nanos(),
                self.calls[i],
                self.verified_groups,
                self.verified_pages,
                self.ranking.as_nanos(),
                self.activation_family[i / 2].as_nanos(),
                self.nonempty,
                self.proved[i],
            )?;
        }
        Ok(())
    }
}
struct Source {
    terrain: TerrainDraw,
    topology: Arc<Topology>,
    bounds: [Vec3; 2],
}
struct Ready {
    coverage: Option<Coverage>,
    active: u8,
}
#[derive(Default)]
struct Epoch {
    projection: Option<Projection>,
    bounds_projection: Option<BoundsProjection>,
    grid: Grid,
    pages: HashMap<MainEntity, Ready>,
    // Only acknowledged stock draws for this view and family enter its heap.
    pending: [BinaryHeap<(u32, Reverse<MainEntity>)>; 2],
    probes: Vec<(Vec2, f32)>,
    projected: MainEntityHashMap<Option<(Rect, f64)>>,
    budget: Budget,
    stats: Stats,
    timed: bool,
}
#[derive(Resource)]
pub(in crate::render::gpu_frame_timing) struct Runtime {
    budget: Duration,
    source: TerrainRaySources,
    camera: Option<RetainedViewEntity>,
    view: Option<Entity>,
    pages: HashMap<MainEntity, Source>,
    groups: MainEntityHashMap<[Vec3; 2]>,
    centers: Vec<Vec3>,
    group_cursor: usize,
    page_cursor: usize,
    modified_assets: [std::collections::HashSet<UntypedAssetId>; 3],
    lost_before: [Option<Instant>; 3],
    capture_frame: Option<u64>,
    epoch: Mutex<Epoch>,
    enabled: AtomicU8,
}
pub(crate) fn install(app: &mut App, budget: Duration) {
    app.world_mut()
        .get_resource_or_insert_with(|| TerrainRaySources::new(WITNESS_BYTES));
    let render = app.sub_app_mut(RenderApp);
    render
        .insert_resource(Runtime {
            budget,
            source: TerrainRaySources::new(WITNESS_BYTES),
            camera: None,
            view: None,
            pages: default(),
            groups: default(),
            centers: Vec::with_capacity(priority::PROBES),
            group_cursor: 0,
            page_cursor: 0,
            modified_assets: default(),
            lost_before: [None; 3],
            capture_frame: None,
            epoch: default(),
            enabled: AtomicU8::new(0),
        })
        .add_systems(
            ExtractSchedule,
            (
                reset,
                asset_changes::<Mesh, 0>,
                asset_changes::<Image, 1>,
                asset_changes::<SurfaceMaterial, 2>,
                extract_pages,
                extract_groups,
            )
                .chain(),
        )
        .add_systems(
            Render,
            begin
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Render,
            finish
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
    let world = render.world_mut();
    wrap::<Opaque3d, DrawMaterial>(world, None);
    wrap::<AlphaMask3d, DrawMaterial>(world, None);
    let depth_only = world
        .resource::<DrawFunctions<Opaque3dPrepass>>()
        .read()
        .id::<DrawDepthOnlyPrepass>();
    wrap::<Opaque3dPrepass, DrawPrepass>(world, Some(depth_only));
    wrap::<AlphaMask3dPrepass, DrawPrepass>(world, None);
}
struct Filter {
    standard: DrawFunctionId,
    alternate: Option<DrawFunctionId>,
}
fn wrap<P: CameraPhase + CachedRenderPipelinePhaseItem, C: 'static>(
    world: &mut World,
    alternate: Option<DrawFunctionId>,
) {
    let standard = world.resource::<DrawFunctions<P>>().read().id::<C>();
    world.insert_resource(BinnedMeshDrawFilter::<P>(Box::new(Filter {
        standard,
        alternate,
    })));
}

fn reset(mut rt: ResMut<Runtime>) {
    let start = Instant::now();
    let limit = rt.budget;
    rt.enabled.store(0, Ordering::Relaxed);
    rt.view = None;
    rt.camera = None;
    rt.groups.clear();
    rt.centers.clear();
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.pages.clear();
    for heap in &mut epoch.pending {
        heap.clear();
    }
    epoch.probes.clear();
    epoch.projected.clear();
    epoch.budget = Budget {
        limit,
        spent: Duration::ZERO,
    };
    epoch.stats = Stats { limit, ..default() };
    epoch.stats.setup = epoch.budget.charge(start, Instant::now());
}

fn asset_changes<A: Asset, const SLOT: usize>(
    mut rt: ResMut<Runtime>,
    mut changes: Extract<MessageReader<AssetEvent<A>>>,
) {
    let start = Instant::now();
    let limit = rt.budget / 8;
    let deadline = rt.epoch.get_mut().unwrap().budget.deadline(start, limit);
    let mut unused = Vec::new();
    let mut lost = false;
    for (i, event) in changes.read().enumerate() {
        if i.is_multiple_of(32) && deadline.is_none_or(|d| Instant::now() >= d) {
            lost = true;
            break;
        }
        match event {
            AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
                rt.modified_assets[SLOT].insert(id.untyped());
            }
            AssetEvent::Unused { id } => unused.push(id.untyped()),
            _ => {}
        }
    }
    if lost {
        // Unknown mutations disqualify *all* earlier assets of this type.
        // Only assets whose publisher recorded a later creation can recover.
        rt.lost_before[SLOT] = Some(Instant::now());
        rt.modified_assets[SLOT].clear();
        changes.clear();
    }
    for id in unused {
        rt.modified_assets[SLOT].remove(&id);
    }
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.stats.extract += epoch.budget.charge(start, Instant::now());
}

type RigidGroup = (
    With<StaticMeshInstances>,
    With<MeshMaterial3d<StandardMaterial>>,
    Without<SkinnedMesh>,
    Without<MorphWeights>,
);

fn scan_visible<T>(
    items: &[T],
    cursor: &mut usize,
    mut allowed: impl FnMut() -> bool,
    mut visit: impl FnMut(&T),
) {
    if items.is_empty() {
        return;
    }
    let first = *cursor % items.len();
    let mut checked = 0;
    for item in items[first..].iter().chain(&items[..first]) {
        if checked % 32 == 0 && !allowed() {
            break;
        }
        visit(item);
        checked += 1;
    }
    *cursor = (first + checked) % items.len();
}

fn source_observed(origins: [Instant; 3], lost: [Option<Instant>; 3]) -> bool {
    origins
        .into_iter()
        .zip(lost)
        .all(|(created, lost)| lost.is_none_or(|t| created > t))
}

fn extract_groups(
    mut rt: ResMut<Runtime>,
    views: Extract<Query<&VisibleEntities>>,
    groups: Extract<Query<(&GlobalTransform, &Aabb), RigidGroup>>,
) {
    let start = Instant::now();
    let ceiling = rt.budget / 4;
    let deadline = rt.epoch.get_mut().unwrap().budget.deadline(start, ceiling);
    if let Some(deadline) = deadline
        && let Some(visible) = rt.camera.and_then(|c| views.get(c.main_entity.id()).ok())
    {
        let ids = visible.get(TypeId::of::<Mesh3d>());
        let Runtime {
            group_cursor,
            groups: out,
            centers,
            ..
        } = &mut *rt;
        let stride = ids.len().div_ceil(priority::PROBES).max(1);
        let mut next_probe = 0;
        scan_visible(
            ids,
            group_cursor,
            || Instant::now() < deadline,
            |&id| {
                if let Ok((t, b)) = groups.get(id)
                    && let Some(bounds) = group_bounds(t, b)
                {
                    out.insert(id.into(), bounds);
                    if next_probe == 0 {
                        centers.push(bounds[0].midpoint(bounds[1]));
                        next_probe = stride;
                    }
                    next_probe -= 1;
                }
            },
        );
    }
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.stats.extract += epoch.budget.charge(start, Instant::now());
}
#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the published terrain and asset sources separately from the camera and capture state"
)]
fn extract_pages(
    mut rt: ResMut<Runtime>,
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    terrain: Extract<Res<TerrainStream>>,
    meshes: Extract<Res<Assets<Mesh>>>,
    materials: Extract<Res<Assets<SurfaceMaterial>>>,
    pages: Extract<Query<TerrainQuery>>,
    capture: Extract<Option<Res<crate::spawn_capture::SpawnCapture>>>,
    mesh_stream: Extract<Res<crate::geometry::MeshStream>>,
) {
    let start = Instant::now();
    rt.capture_frame = capture
        .as_ref()
        .and_then(|c| c.requested_frame())
        .filter(|frame| *frame == mesh_stream.frame());
    rt.camera = surface
        .as_ref()
        .map(|s| RetainedViewEntity::new(s.main_camera.into(), None, 0));
    let mut old = std::mem::take(&mut rt.pages);
    let limit = rt.budget / 6;
    let deadline = rt.epoch.get_mut().unwrap().budget.deadline(start, limit);
    let mut topologies = HashMap::new();
    let mut budget = FrameBudget::new(limit, Instant::now);
    let mut missing = Vec::new();
    for draw @ (_, e, mesh, ..) in &pages {
        if deadline.is_none_or(|d| Instant::now() >= d) {
            break;
        }
        let Some((page, samples)) = current_page(&terrain, &pilot.space, draw, &materials) else {
            continue;
        };
        let id = e.into();
        let Some(origins) = page.asset_origins() else {
            continue;
        };
        if !source_observed(origins, rt.lost_before) {
            continue;
        }
        if [
            mesh.id().untyped(),
            samples.untyped(),
            page.key.material.untyped(),
        ]
        .iter()
        .zip(&rt.modified_assets)
        .any(|(id, modified)| modified.contains(id))
        {
            continue;
        }
        if let Some(previous) = old.remove(&id)
            && previous.terrain.key == page.key
            && previous.terrain.samples == samples
            && previous.terrain.mesh == mesh.id()
        {
            topologies.insert(mesh.id(), Arc::clone(&previous.topology));
            rt.pages.insert(id, previous);
            continue;
        }
        missing.push((id, mesh.id(), samples, page));
    }
    // Revalidate the current cut before spending time on a costly cache miss.
    // Rotate incomplete admissions across extractions; source geometry has
    // no camera-dependent visibility and is checked against the cut on reuse.
    let count = missing.len();
    if count > 0 {
        let first = rt.page_cursor % count;
        missing.rotate_left(first);
        rt.page_cursor = first;
    }
    for (id, mesh, samples, page) in missing {
        let Some(deadline) = deadline.filter(|d| Instant::now() < *d) else {
            break;
        };
        rt.page_cursor = (rt.page_cursor + 1) % count;
        let Some(geometry) = rt
            .source
            .capture_while(&page, &meshes, &mut budget, || Instant::now() < deadline)
        else {
            continue;
        };
        let topology = if let Some(t) = topologies.get(&mesh) {
            Arc::clone(t)
        } else {
            let Some(t) = Topology::build(&geometry.indices, || Instant::now() < deadline) else {
                continue;
            };
            Arc::clone(topologies.entry(mesh).or_insert_with(|| Arc::new(t)))
        };
        rt.pages.insert(
            id,
            Source {
                bounds: [page.bounds().min().into(), page.bounds().max().into()],
                terrain: TerrainDraw {
                    key: page.key,
                    mesh,
                    samples,
                    geometry,
                },
                topology,
            },
        );
    }
    drop(old);
    drop(topologies);
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.stats.extract += epoch.budget.charge(start, Instant::now());
}
fn begin(
    mut rt: ResMut<Runtime>,
    timing: Option<Res<Timing>>,
    views: Query<(Entity, CameraProjection), With<NoIndirectDrawing>>,
) {
    let start = Instant::now();
    let current = views
        .iter()
        .find(|(_, (v, _, _))| Some(v.retained_view_entity) == rt.camera)
        .and_then(|(e, (v, jitter, res))| Some((e, view_projection(v, jitter, res)?)));
    let capture = rt.capture_frame.is_some();
    let verified = (rt.groups.len(), rt.pages.len());
    rt.view = current.map(|p| p.0);
    let Runtime { centers, epoch, .. } = &mut *rt;
    let epoch = epoch.get_mut().unwrap();
    (epoch.stats.verified_groups, epoch.stats.verified_pages) = verified;
    epoch.timed = capture
        || timing
            .as_ref()
            .and_then(|t| t.timeline.frame.as_ref())
            .is_some_and(|f| {
                f.first_return || f.row().is_multiple_of(super::super::shadows::CADENCE)
            });
    epoch.projection = current.map(|p| p.1);
    epoch.bounds_projection = epoch.projection.map(BoundsProjection::new);
    let ranking = Instant::now();
    if let Some(p) = epoch.projection
        && epoch
            .budget
            .deadline(start, epoch.budget.limit / 3)
            .is_some_and(|stop| ranking < stop)
    {
        epoch.probes.extend(
            centers
                .iter()
                .filter_map(|&center| priority::project(p, center)),
        );
    }
    let ranking = ranking.elapsed();
    epoch.stats.ranking += ranking;
    let ready = current.is_some_and(|(_, p)| {
        epoch
            .budget
            .deadline(start, epoch.budget.limit)
            .is_some_and(|deadline| epoch.grid.begin_while(p.size, || Instant::now() < deadline))
    });
    epoch.stats.setup += epoch
        .budget
        .charge(start, Instant::now())
        .saturating_sub(ranking);
    if ready
        && epoch.budget.spent < epoch.budget.limit
        && !rt.groups.is_empty()
        && !rt.pages.is_empty()
    {
        rt.enabled.store(0b1111, Ordering::Relaxed);
    }
}
fn finish(mut rt: ResMut<Runtime>, timing: Option<ResMut<Timing>>) {
    let start = Instant::now();
    let capture_frame = rt.capture_frame;
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.stats.total = epoch.budget.spent;
    if !epoch.timed {
        return;
    }
    if let Some(frame) = capture_frame {
        info!(
            "spawn capture terrain occlusion mesh_frame={frame} completed={} aborted={} tested={:?} filtered={:?} triangles={:?} verified_groups={} verified_pages={} optional_us={} budget_us={} nonempty={} proved={:?} ranking_us={} coverage_us={} activation_us={:?} query_us={} dispatch_us={} extract_us={} setup_us={}",
            epoch.stats.completed,
            epoch.stats.exhausted,
            epoch.stats.tested,
            epoch.stats.filtered,
            epoch.stats.triangles,
            epoch.stats.verified_groups,
            epoch.stats.verified_pages,
            epoch.stats.total.as_micros(),
            epoch.stats.limit.as_micros(),
            epoch.stats.nonempty,
            epoch.stats.proved,
            epoch.stats.ranking.as_micros(),
            epoch.stats.build.as_micros(),
            epoch.stats.activation_family.map(|d| d.as_micros()),
            epoch.stats.test.as_micros(),
            epoch.stats.dispatch.as_micros(),
            epoch.stats.extract.as_micros(),
            epoch.stats.setup.as_micros(),
        );
    }
    epoch.stats.setup += epoch.budget.charge(start, Instant::now());
    epoch.stats.total = epoch.budget.spent;
    if let Some(mut t) = timing
        && let Some(f) = t.timeline.frame.as_mut()
    {
        f.terrain_filter = Some(epoch.stats)
    }
}
impl Epoch {
    fn coverage_left(&self) -> Duration {
        (self.budget.limit / 3).saturating_sub(self.stats.build + self.stats.ranking)
    }
    fn terrain_drawn(&mut self, family: usize, id: MainEntity, source: &Source, deadline: Instant) {
        let start = Instant::now();
        if start >= deadline {
            return;
        }
        if self.pages.contains_key(&id) {
            self.activate(family, id, deadline);
        } else if !self.coverage_left().is_zero()
            && let Some(p) = self.projection
        {
            let score = priority::score(
                p,
                source.bounds,
                source.terrain.geometry.indices.len(),
                &self.probes,
            );
            self.pending[family].push((score, Reverse(id)));
            self.stats.ranking += start.elapsed();
        }
    }
    fn certify_pending(
        &mut self,
        family: usize,
        sources: &HashMap<MainEntity, Source>,
        deadline: Instant,
    ) {
        let Some(p) = self.projection else { return };
        while !self.pending[family].is_empty() {
            let start = Instant::now();
            let left = self.coverage_left();
            if left.is_zero() {
                self.pending[family].clear();
                break;
            }
            if start >= deadline {
                break;
            }
            let (_, Reverse(id)) = self.pending[family].pop().unwrap();
            self.stats.ranking += start.elapsed();
            if !self.pages.contains_key(&id) {
                let source = &sources[&id];
                let stop = start
                    .checked_add(left)
                    .map_or(deadline, |d| deadline.min(d));
                let g = &source.terrain.geometry;
                let build = Instant::now();
                let coverage =
                    self.grid
                        .certify(p, &g.positions, &g.indices, &source.topology, stop);
                self.stats.build += build.elapsed();
                match &coverage {
                    Some(c) => {
                        self.stats.completed += 1;
                        self.stats.nonempty += u32::from(!c.is_empty());
                    }
                    None => self.stats.exhausted += 1,
                }
                self.pages.insert(
                    id,
                    Ready {
                        coverage,
                        active: 0,
                    },
                );
            }
            self.activate(family, id, deadline);
        }
    }
    fn activate(&mut self, family: usize, id: MainEntity, deadline: Instant) {
        let start = Instant::now();
        let page = self.pages.get_mut(&id).unwrap();
        if page.active & (1 << family) == 0
            && let Some(c) = &page.coverage
            && self.grid.activate(family, c, || Instant::now() < deadline)
        {
            page.active |= 1 << family;
            self.stats.activated[family] += 1;
        }
        let elapsed = start.elapsed();
        self.stats.activation += elapsed;
        self.stats.activation_family[family] += elapsed;
    }
    fn hidden(
        &mut self,
        phase: usize,
        id: MainEntity,
        bounds: [Vec3; 2],
        deadline: Instant,
    ) -> bool {
        let family = phase / 2;
        if !self.grid.has_depth[family] {
            return false;
        }
        self.stats.tested[phase] += 1;
        let start = self.timed.then(Instant::now);
        let p = self.bounds_projection.as_ref().unwrap();
        let rect = self.projected.entry(id).or_insert_with(|| p.bounds(bounds));
        let hidden =
            rect.is_some_and(|(r, z)| self.grid.hidden(family, r, z, || Instant::now() < deadline));
        if let Some(start) = start {
            self.stats.test += start.elapsed();
        }
        self.stats.proved[phase] += u32::from(hidden);
        hidden
    }
    fn end_draw_work(&mut self, phase: usize, start: Instant, enabled: &AtomicU8) -> Duration {
        let elapsed = self.budget.charge(start, Instant::now());
        if self
            .budget
            .remaining(self.budget.draw_ceiling(phase))
            .is_zero()
        {
            enabled.fetch_and(!(1 << phase), Ordering::Relaxed);
        }
        elapsed
    }
    fn terrain_cost(&self) -> Duration {
        self.stats.build + self.stats.ranking + self.stats.activation
    }
}
impl<P: CameraPhase + CachedRenderPipelinePhaseItem> BinnedMeshDraw<P> for Filter {
    fn active(&self, world: &World, view: Entity) -> bool {
        let start = Instant::now();
        let rt = world.resource::<Runtime>();
        let mut epoch = rt.epoch.lock().unwrap();
        let elapsed = epoch.end_draw_work(P::INDEX, start, &rt.enabled);
        epoch.stats.setup += elapsed;
        rt.view == Some(view) && rt.enabled.load(Ordering::Relaxed) & (1 << P::INDEX) != 0
    }
    fn draw<'w>(
        &self,
        stock: &mut dyn Draw<P>,
        world: &'w World,
        pass: &mut TrackedRenderPass<'w>,
        view: Entity,
        item: &P,
    ) -> Result<bool, DrawError> {
        let bit = 1 << P::INDEX;
        let start = Instant::now();
        let rt = world.resource::<Runtime>();
        let id = item.main_entity();
        let mut skip = false;
        let mut terrain = None;
        {
            let mut e = rt.epoch.lock().unwrap();
            let mut terrain_cost = Duration::ZERO;
            e.stats.calls[P::INDEX] += 1;
            if (item.draw_function() == self.standard
                || Some(item.draw_function()) == self.alternate)
                && matches!(item.extra_index(), PhaseItemExtraIndex::None)
                && let Some(deadline) = e.budget.deadline(start, e.budget.draw_ceiling(P::INDEX))
            {
                if let Some(&bounds) = rt.groups.get(&id) {
                    if !e.pending[P::INDEX / 2].is_empty() {
                        let previous = e.terrain_cost();
                        e.certify_pending(P::INDEX / 2, &rt.pages, deadline);
                        terrain_cost = e.terrain_cost() - previous;
                    }
                    // Readiness and material lookups are needed only for a
                    // candidate which the current terrain could actually hide.
                    if e.hidden(P::INDEX, id, bounds, deadline)
                        && let Some((instances, render_mesh)) = ready_group(world, id)
                        && compatible_pipeline(world, item, false)
                        && Instant::now() < deadline
                    {
                        skip = true;
                        e.stats.filtered[P::INDEX] += 1;
                        if e.timed
                            && let RenderMeshBufferInfo::Indexed { count, .. } =
                                render_mesh.buffer_info
                        {
                            e.stats.triangles[P::INDEX] +=
                                u64::from(count / 3) * u64::from(instances);
                        }
                    }
                } else if matches!(P::INDEX, 0 | 2)
                    && item.batch_range().len() == 1
                    && let Some(page) = rt.pages.get(&id)
                    && terrain_binding_matches(world, id, &page.terrain)
                    && compatible_pipeline(world, item, true)
                {
                    terrain = Some(page);
                }
            }
            let elapsed = e.end_draw_work(P::INDEX, start, &rt.enabled);
            e.stats.dispatch += elapsed.saturating_sub(terrain_cost);
        }
        if skip {
            return Ok(rt.enabled.load(Ordering::Relaxed) & bit != 0);
        }
        if let Some(page) = terrain
            && rt.enabled.load(Ordering::Relaxed) & bit != 0
        {
            if !stock.draw_and_report(world, pass, view, item)? {
                return Ok(true);
            }
            let start = Instant::now();
            let mut e = rt.epoch.lock().unwrap();
            let previous = e.terrain_cost();
            if let Some(deadline) = e.budget.deadline(start, e.budget.draw_ceiling(P::INDEX)) {
                e.terrain_drawn(P::INDEX / 2, id, page, deadline);
            }
            let elapsed = e.end_draw_work(P::INDEX, start, &rt.enabled);
            let terrain_cost = e.terrain_cost() - previous;
            e.stats.dispatch += elapsed.saturating_sub(terrain_cost);
        } else {
            stock.draw(world, pass, view, item)?;
        }
        Ok(rt.enabled.load(Ordering::Relaxed) & bit != 0)
    }
}

fn ready_group(world: &World, id: MainEntity) -> Option<(u32, &RenderMesh)> {
    let mesh = world.resource::<RenderMeshInstances>().mesh_asset_id(id)?;
    let count = world
        .resource::<StaticMeshInstanceBuffers>()
        .instance_count(id, mesh)?;
    let material = world
        .resource::<RenderMaterialInstances>()
        .instances
        .get(&id)?;
    let rendered = world.resource::<RenderAssets<RenderMesh>>().get(mesh)?;
    (material.asset_id.type_id() == TypeId::of::<StandardMaterial>()
        && !rendered.has_morph_targets()
        && !rendered.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX))
    .then_some((count, rendered))
}

fn terrain_binding_matches(world: &World, id: MainEntity, draw: &TerrainDraw) -> bool {
    let mesh = world.resource::<RenderMeshInstances>().mesh_asset_id(id);
    let material = world
        .resource::<RenderMaterialInstances>()
        .instances
        .get(&id);
    let asset = world.resource::<RenderAssets<RenderMesh>>().get(draw.mesh);
    mesh == Some(draw.mesh) && material.is_some_and(|m| m.asset_id == draw.key.material.untyped())
        && asset.is_some_and(|m| matches!(m.buffer_info,
            RenderMeshBufferInfo::Indexed { count, .. } if count as usize == draw.geometry.indices.len()))
}

fn unbiased_reverse_depth(compare: Option<CompareFunction>, bias: DepthBiasState) -> bool {
    matches!(
        compare,
        Some(CompareFunction::Greater | CompareFunction::GreaterEqual)
    ) && bias.constant == 0
        && bias.slope_scale == 0.
        && bias.clamp == 0.
}

fn compatible_pipeline<P: CachedRenderPipelinePhaseItem>(
    world: &World,
    item: &P,
    occluder: bool,
) -> bool {
    let cache = world.resource::<PipelineCache>();
    let id = item.cached_pipeline();
    if cache.get_render_pipeline(id).is_none() {
        return false;
    }
    let descriptor = cache.get_render_pipeline_descriptor(id);
    let Some(depth) = &descriptor.depth_stencil else {
        return false;
    };
    // Validate the pipeline bound by SetItemPipeline. A material edit may
    // already be extracted while this phase still references an earlier key.
    unbiased_reverse_depth(depth.depth_compare, depth.bias)
        && !depth.stencil.is_enabled()
        && (!occluder
            || (depth.depth_write_enabled == Some(true)
                && descriptor.primitive.topology == PrimitiveTopology::TriangleList
                && descriptor.primitive.polygon_mode == PolygonMode::Fill
                && descriptor.primitive.front_face == FrontFace::Ccw
                && descriptor.primitive.cull_mode == Some(Face::Back)
                && descriptor.multisample.mask == u64::MAX
                && !descriptor.multisample.alpha_to_coverage_enabled))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranked_receipts_cannot_leak_across_families_or_certify_after_expiry() {
        let p = Projection {
            matrix: Mat4::IDENTITY,
            size: UVec2::splat(64),
        };
        let mut e = Epoch {
            projection: Some(p),
            ..default()
        };
        e.budget.limit = Duration::from_secs(1);
        let id = MainEntity::from(Entity::from_bits(1));
        e.pending[1].push((1, Reverse(id)));
        let sources = HashMap::new();
        e.certify_pending(0, &sources, Instant::now() + Duration::from_secs(1));
        assert_eq!(e.pending[1].len(), 1);
        e.certify_pending(1, &sources, Instant::now());
        assert_eq!(e.pending[1].len(), 1);
        e.stats.ranking = e.budget.limit / 3;
        e.certify_pending(1, &sources, Instant::now() + Duration::from_secs(1));
        assert!(e.pending[1].is_empty() && e.pages.is_empty());
        assert_eq!(e.grid.has_depth, [false; 2]);
    }
    #[test]
    fn hardware_depth_bias_or_unconditional_depth_test_cannot_hide_a_group() {
        let unbiased = DepthBiasState::default();
        assert!(unbiased_reverse_depth(
            Some(CompareFunction::GreaterEqual),
            unbiased
        ));
        assert!(!unbiased_reverse_depth(
            Some(CompareFunction::Always),
            unbiased
        ));
        assert!(!unbiased_reverse_depth(
            Some(CompareFunction::Greater),
            DepthBiasState {
                constant: 1,
                ..unbiased
            }
        ));
        assert!(!unbiased_reverse_depth(
            Some(CompareFunction::Greater),
            DepthBiasState {
                slope_scale: 1.,
                ..unbiased
            }
        ));
    }
    #[test]
    fn interrupted_current_view_scan_recovers_and_never_admits_a_previous_camera() {
        let first: Vec<_> = (0..96).collect();
        let mut cursor = 0;
        let mut seen = Vec::new();
        let mut clock = 0;
        scan_visible(
            &first,
            &mut cursor,
            || {
                clock += 1;
                clock == 1
            },
            |&id| seen.push(id),
        );
        assert_eq!(seen, first[..32]);
        seen.clear();
        let second: Vec<_> = (200..296).collect();
        scan_visible(&second, &mut cursor, || false, |&id| seen.push(id));
        assert!(seen.is_empty());
        scan_visible(&second, &mut cursor, || true, |&id| seen.push(id));
        assert_eq!(seen[0], 232);
        seen.sort_unstable();
        assert_eq!(seen, second);
    }
    #[test]
    fn asset_event_overflow_rejects_shared_old_meshes_and_recovers_on_republication() {
        let old = Instant::now();
        let lost = old + Duration::from_millis(1);
        let new = lost + Duration::from_millis(1);
        assert!(!source_observed([old, new, new], [Some(lost), None, None]));
        assert!(!source_observed([new, old, new], [None, Some(lost), None]));
        assert!(source_observed(
            [old, new, new],
            [None, Some(lost), Some(lost)]
        ));
        assert!(source_observed([new; 3], [Some(lost); 3]));
    }
}
