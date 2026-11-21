//! Main-camera direct rendering. Only a successful terrain draw in this pass family
//! activates current coverage. Shadow and other camera command registrations stay stock.
use super::{
    connected::{Coverage, Grid, Topology},
    raster::Rect,
    *,
};
use crate::render::gpu_frame_timing::camera_geometry::CameraPhase;
use bevy::{
    core_pipeline::{
        core_3d::{AlphaMask3d, Opaque3d},
        prepass::{AlphaMask3dPrepass, Opaque3dPrepass},
    },
    ecs::{
        query::ROQueryItem,
        system::{ReadOnlySystemParam, SystemParamItem, lifetimeless::SRes},
    },
    pbr::{
        DrawDepthOnlyPrepass, DrawMaterial, DrawPrepass, RenderMaterialInstances,
        RenderMeshInstances, StaticMeshInstanceBuffers,
    },
    render::{
        mesh::{RenderMesh, RenderMeshBufferInfo},
        render_asset::RenderAssets,
        render_phase::{
            DrawFunctions, PhaseItemExtraIndex, RenderCommand, RenderCommandResult,
            RenderCommandState, TrackedRenderPass,
        },
    },
};
use std::{any::TypeId, marker::PhantomData};

#[derive(Default, Clone, Copy)]
pub(in crate::render::gpu_frame_timing) struct Stats {
    pub extract: Duration,
    pub build: Duration,
    pub test: Duration,
    pub completed: u32,
    pub exhausted: u32,
    pub activated: [u32; 2],
    pub tested: [u32; 4],
    pub filtered: [u32; 4],
    pub triangles: [u64; 4],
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
                "{row},{i},{},{},{},{},{},{},{},{},{}",
                self.extract.as_nanos(),
                self.build.as_nanos(),
                self.test.as_nanos(),
                self.completed,
                self.exhausted,
                self.activated[i / 2],
                self.tested[i],
                self.filtered[i],
                self.triangles[i]
            )?;
        }
        Ok(())
    }
}
struct Source {
    terrain: TerrainDraw,
    topology: Topology,
}
struct Ready {
    coverage: Option<Coverage>,
    active: u8,
}
#[derive(Default)]
struct Epoch {
    projection: Option<Projection>,
    grid: Grid,
    pages: HashMap<MainEntity, Ready>,
    projected: HashMap<MainEntity, Option<(Rect, f64)>>,
    remaining: Duration,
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
    groups: HashMap<MainEntity, [Vec3; 2]>,
    modified_assets: std::collections::HashSet<UntypedAssetId>,
    capture_frame: Option<u64>,
    epoch: Mutex<Epoch>,
    extract_cost: Duration,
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
            modified_assets: default(),
            capture_frame: None,
            epoch: default(),
            extract_cost: Duration::ZERO,
        })
        .add_systems(
            ExtractSchedule,
            (
                asset_changes::<Mesh>,
                asset_changes::<Image>,
                asset_changes::<SurfaceMaterial>,
                extract_groups,
                extract_pages,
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
    wrap::<Opaque3d, DrawMaterial>(world);
    wrap::<AlphaMask3d, DrawMaterial>(world);
    wrap::<Opaque3dPrepass, DrawPrepass>(world);
    wrap::<Opaque3dPrepass, DrawDepthOnlyPrepass>(world);
    wrap::<AlphaMask3dPrepass, DrawPrepass>(world);
}
fn wrap<P: CameraPhase, C: RenderCommand<P> + Send + Sync + 'static>(world: &mut World)
where
    C::Param: ReadOnlySystemParam,
{
    let command = RenderCommandState::<P, Filtered<C>>::new(world);
    let mut funcs = world.resource::<DrawFunctions<P>>().write();
    let id = funcs.id::<C>();
    funcs.draw_functions[id.0 as usize] = Box::new(command);
}

type BoundsChanges = (
    With<StaticMeshInstances>,
    With<MeshMaterial3d<StandardMaterial>>,
    Or<(
        Added<StaticMeshInstances>,
        Changed<Aabb>,
        Changed<GlobalTransform>,
        Added<MeshMaterial3d<StandardMaterial>>,
    )>,
);

fn asset_changes<A: Asset>(
    mut rt: ResMut<Runtime>,
    mut changes: Extract<MessageReader<AssetEvent<A>>>,
) {
    let mut unused = Vec::new();
    for event in changes.read() {
        match event {
            AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
                rt.modified_assets.insert(id.untyped());
            }
            AssetEvent::Unused { id } => {
                unused.push(id.untyped());
            }
            _ => {}
        }
    }
    // Assets::remove_dropped emits Unused followed by Removed for the same
    // generation. Retire that generation after processing both messages.
    for id in unused {
        rt.modified_assets.remove(&id);
    }
}
fn extract_groups(
    mut rt: ResMut<Runtime>,
    changed: Extract<Query<(Entity, &GlobalTransform, &Aabb), BoundsChanges>>,
    mut groups: Extract<RemovedComponents<StaticMeshInstances>>,
    mut bounds: Extract<RemovedComponents<Aabb>>,
    mut transforms: Extract<RemovedComponents<GlobalTransform>>,
    mut materials: Extract<RemovedComponents<MeshMaterial3d<StandardMaterial>>>,
) {
    let start = Instant::now();
    for e in groups
        .read()
        .chain(bounds.read())
        .chain(transforms.read())
        .chain(materials.read())
    {
        rt.groups.remove(&e.into());
    }
    for (e, t, b) in &changed {
        if let Some(bounds) = group_bounds(t, b) {
            rt.groups.insert(e.into(), bounds);
        } else {
            rt.groups.remove(&e.into());
        }
    }
    rt.extract_cost = start.elapsed();
}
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
    let limit = rt.budget / 4;
    let mut budget = FrameBudget::new(limit, Instant::now);
    for (parent, e, mesh, mat, t, aabb) in &pages {
        let Some((page, samples)) = current_page(
            &terrain,
            &pilot.space,
            parent,
            mesh,
            mat,
            t,
            aabb,
            &materials,
        ) else {
            continue;
        };
        let id = e.into();
        if [
            mesh.id().untyped(),
            samples.untyped(),
            page.key.material.untyped(),
        ]
        .iter()
        .any(|id| rt.modified_assets.contains(id))
        {
            continue;
        }
        if let Some(previous) = old.remove(&id)
            && previous.terrain.key == page.key
            && previous.terrain.samples == samples
            && previous.terrain.mesh == mesh.id()
        {
            rt.pages.insert(id, previous);
            continue;
        }
        if start.elapsed() >= limit && budget.completed != 0 {
            continue;
        }
        let Some(geometry) = rt.source.capture(&page, &meshes, &mut budget) else {
            continue;
        };
        let topology = Topology::new(&geometry.indices);
        rt.pages.insert(
            id,
            Source {
                terrain: TerrainDraw {
                    key: page.key,
                    mesh: mesh.id(),
                    samples,
                    geometry,
                },
                topology,
            },
        );
    }
    rt.extract_cost += start.elapsed();
}
fn begin(
    mut rt: ResMut<Runtime>,
    timing: Option<Res<Timing>>,
    views: Query<
        (
            Entity,
            &ExtractedView,
            Option<&TemporalJitter>,
            Option<&MainPassResolutionOverride>,
        ),
        With<NoIndirectDrawing>,
    >,
) {
    rt.view = None;
    let current = views
        .iter()
        .find(|(_, v, _, _)| Some(v.retained_view_entity) == rt.camera)
        .and_then(|(e, v, jitter, res)| Some((e, view_projection(v, jitter, res)?)));
    let budget = rt.budget.saturating_sub(rt.extract_cost);
    let extract = rt.extract_cost;
    let capture = rt.capture_frame.is_some();
    rt.view = current.map(|p| p.0);
    let epoch = rt.epoch.get_mut().unwrap();
    epoch.stats = Stats {
        extract,
        ..default()
    };
    epoch.pages.clear();
    epoch.projected.clear();
    epoch.timed = capture
        || timing
            .as_ref()
            .and_then(|t| t.timeline.frame.as_ref())
            .is_some_and(|f| {
                f.first_return || f.row().is_multiple_of(super::super::shadows::CADENCE)
            });
    epoch.remaining = budget;
    epoch.projection = current.map(|p| p.1);
    if let Some((_, p)) = current {
        epoch.grid.begin(p.size);
    }
}
fn finish(mut rt: ResMut<Runtime>, timing: Option<ResMut<Timing>>) {
    let capture_frame = rt.capture_frame;
    let epoch = rt.epoch.get_mut().unwrap();
    if !epoch.timed {
        return;
    }
    if let Some(frame) = capture_frame {
        info!(
            "spawn capture terrain occlusion mesh_frame={frame} completed={} aborted={} tested={:?} filtered={:?} triangles={:?}",
            epoch.stats.completed,
            epoch.stats.exhausted,
            epoch.stats.tested,
            epoch.stats.filtered,
            epoch.stats.triangles
        );
    }
    if let Some(mut t) = timing
        && let Some(f) = t.timeline.frame.as_mut()
    {
        f.terrain_filter = Some(epoch.stats)
    }
}
impl Epoch {
    fn activate(&mut self, family: usize, id: MainEntity, source: &Source) {
        let Some(p) = self.projection else { return };
        if !self.pages.contains_key(&id) {
            if self.remaining.is_zero() {
                return;
            }
            let start = Instant::now();
            let Some(deadline) = start.checked_add(self.remaining) else {
                return;
            };
            let g = &source.terrain.geometry;
            let coverage =
                self.grid
                    .certify(p, &g.positions, &g.indices, &source.topology, deadline);
            let elapsed = start.elapsed();
            self.remaining = self.remaining.saturating_sub(elapsed);
            self.stats.build += elapsed;
            if coverage.is_some() {
                self.stats.completed += 1
            } else {
                self.stats.exhausted += 1;
            }
            self.pages.insert(
                id,
                Ready {
                    coverage,
                    active: 0,
                },
            );
        }
        let page = self.pages.get_mut(&id).unwrap();
        if page.active & (1 << family) == 0
            && let Some(c) = &page.coverage
        {
            self.grid.activate(family, c);
            page.active |= 1 << family;
            self.stats.activated[family] += 1;
        }
    }
    fn hidden(&mut self, phase: usize, id: MainEntity, bounds: [Vec3; 2]) -> bool {
        let family = phase / 2;
        if !self.grid.has_depth[family] {
            return false;
        }
        let t = self.timed.then(Instant::now);
        self.stats.tested[phase] += 1;
        let p = self.projection.unwrap();
        let rect = self.projected.entry(id).or_insert_with(|| {
            p.bounds(std::array::from_fn(|i| {
                Vec3::new(
                    bounds[i & 1].x,
                    bounds[(i >> 1) & 1].y,
                    bounds[(i >> 2) & 1].z,
                )
            }))
        });
        let hidden = rect.is_some_and(|(r, z)| self.grid.hidden(family, r, z));
        if let Some(t) = t {
            self.stats.test += t.elapsed()
        }
        hidden
    }
}
pub(in crate::render::gpu_frame_timing) struct Filtered<C>(PhantomData<C>);
impl<P: CameraPhase, C: RenderCommand<P>> RenderCommand<P> for Filtered<C> {
    type Param = (
        C::Param,
        SRes<Runtime>,
        SRes<RenderMeshInstances>,
        SRes<RenderMaterialInstances>,
        SRes<StaticMeshInstanceBuffers>,
        SRes<RenderAssets<RenderMesh>>,
    );
    type ViewQuery = (C::ViewQuery, Entity);
    type ItemQuery = C::ItemQuery;
    fn render<'w>(
        item: &P,
        (view, entity): ROQueryItem<'w, '_, Self::ViewQuery>,
        object: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        (c, rt, meshes, materials, groups, render): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        if rt.view != Some(entity) || !matches!(item.extra_index(), PhaseItemExtraIndex::None) {
            return C::render(item, view, object, c, pass);
        }
        let id = item.main_entity();
        if let Some(&bounds) = rt.groups.get(&id)
            && let Some(mesh) = meshes.mesh_asset_id(id)
            && let Some(instances) = groups.instance_count(id, mesh)
            && materials
                .instances
                .get(&id)
                .is_some_and(|m| m.asset_id.type_id() == TypeId::of::<StandardMaterial>())
        {
            let mut epoch = rt.epoch.lock().unwrap();
            if epoch.hidden(P::INDEX, id, bounds) {
                epoch.stats.filtered[P::INDEX] += 1;
                if epoch.timed
                    && let Some(mesh) = render.get(mesh)
                    && let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info
                {
                    epoch.stats.triangles[P::INDEX] += u64::from(count / 3) * u64::from(instances);
                }
                return RenderCommandResult::Skip;
            }
        }
        let result = C::render(item, view, object, c, pass);
        // Stock direct, unbatched terrain in this exact family already encoded its
        // draw. Alpha can consume the coverage from that family's opaque stage.
        if matches!(P::INDEX,0|2) && matches!(result,RenderCommandResult::Success) && item.batch_range().len()==1
            && let Some(page)=rt.pages.get(&id) && meshes.mesh_asset_id(id)==Some(page.terrain.mesh)
            && materials.instances.get(&id).is_some_and(|m|m.asset_id==page.terrain.key.material.untyped())
            && render.get(page.terrain.mesh).is_some_and(|mesh|matches!(mesh.buffer_info,RenderMeshBufferInfo::Indexed{count,..} if count as usize==page.terrain.geometry.indices.len())) {
            rt.epoch.lock().unwrap().activate(P::INDEX/2,id,page);
        }
        result
    }
}
