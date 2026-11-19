mod bootstrap;
pub(crate) mod edit;
mod page;
use bootstrap::Bootstrap;
use edit::{EditPhase, Edits};
#[cfg(test)]
mod tests;
use page::{Built, Cost};
pub(crate) use page::{PageData, PageSource};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};

use crate::{
    Pilot, editor::Editor, environment::GrassCounts, geometry::handle_text, render::Surface,
    residency::Budgets, stream::Stream,
};
use bevy::{
    app::AppExit,
    asset::StrongHandle,
    camera::{primitives::Aabb, visibility::NoFrustumCulling},
    pbr::PreparedMaterial,
    prelude::*,
    render::{
        MainWorld,
        erased_render_asset::ErasedRenderAssets,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::IndexFormat,
        renderer::RenderDevice,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use mundus_world::TerrainLod;

#[derive(Clone)]
struct Request {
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
struct Buffer {
    mesh: Handle<Mesh>,
    vertices: u32,
    indices: Option<u32>,
}
impl Buffer {
    fn new(mesh: Mesh, assets: &mut Assets<Mesh>) -> Self {
        Self {
            vertices: mesh.count_vertices() as u32,
            indices: mesh.indices().map(|i| i.len() as u32),
            mesh: assets.add(mesh),
        }
    }
    fn uploaded(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Result<bool, String> {
        let id = self.mesh.id();
        let (Some(render), Some(vertices)) = (meshes.get(id), allocator.mesh_vertex_slice(&id))
        else {
            return Ok(false);
        };
        if render.vertex_count != self.vertices || vertices.range.len() < self.vertices as usize {
            return Err("unexpected terrain vertex allocation".into());
        }
        if let Some(count) = self.indices {
            let Some(slice) = allocator.mesh_index_slice(&id) else {
                return Ok(false);
            };
            if !matches!(render.buffer_info,RenderMeshBufferInfo::Indexed{count:n,index_format:IndexFormat::Uint32} if n==count)
                || slice.range.len() < count as usize
            {
                return Err("unexpected terrain index allocation".into());
            }
        }
        if self.indices.is_none() && !matches!(render.buffer_info, RenderMeshBufferInfo::NonIndexed)
        {
            return Err("unexpected indexed grass allocation".into());
        }
        Ok(true)
    }
}
struct Uploaded {
    surface: Buffer,
    grass: Vec<(Buffer, Handle<StandardMaterial>)>,
    counts: GrassCounts,
}
impl Uploaded {
    fn confirmed(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        materials: &ErasedRenderAssets<PreparedMaterial>,
    ) -> Result<bool, String> {
        let mut ready = self.surface.uploaded(meshes, allocator)?;
        for (grass, material) in &self.grass {
            ready &= materials.get(material.id()).is_some();
            ready &= grass.uploaded(meshes, allocator)?;
        }
        Ok(ready)
    }
}
struct Allocation {
    request: Request,
    buffers: Uploaded,
}
struct Fine {
    allocation: Allocation,
    grass_entities: Vec<Entity>,
}
struct Draw {
    coarse: Allocation,
    fine: Option<Fine>,
    entity: Entity,
    fine_cost: Cost,
    bounds: [Vec2; 2],
    held: bool,
    failed: bool,
}
struct Room {
    root: Entity,
    revision: u64,
    source: Arc<PageSource>,
    material: Handle<StandardMaterial>,
    pages: BTreeMap<usize, Draw>,
    detail_visible: bool,
    eye: Option<Vec2>,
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
        self.eye.is_some_and(|eye| {
            let (required, confirmed) = self.coverage(eye);
            required == confirmed
        })
    }

    fn in_window(&self, coord: [u32; 2]) -> bool {
        !self.source.local()
            || self.eye.is_some_and(|eye| {
                let [x, z] = self.source.center(eye);
                x.abs_diff(coord[0]).max(z.abs_diff(coord[1])) <= 2
            })
    }

    fn next_coarse(&self, prefetch: bool) -> Option<[u32; 2]> {
        if self.source.local() {
            let center = self.source.center(self.eye?);
            return self
                .source
                .window(center, if prefetch { 2 } else { 1 })
                .find(|&coord| self.page(coord).is_none());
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
                if draw.fine.is_none() && !draw.failed && !self.edits.contains(coord) {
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
        self.allowed
            && !self.failed
            && self.root == r.root
            && self.revision == r.revision
            && (r.edit_epoch == 0 || self.edits.accepts(r))
            && self.in_window(r.coord)
            && (r.lod == TerrainLod::Coarse
                || (self.page(r.coord).is_some() && self.distance(r.coord) <= radius))
    }
}
enum Stage {
    Reading(Task<(Result<Built, String>, u64)>),
    Uploading { buffers: Uploaded, ready: bool },
}
struct Job {
    request: Request,
    stale: bool,
    stage: Stage,
}
struct Retired {
    request: Request,
    ids: Vec<AssetId<Mesh>>,
    counts: GrassCounts,
}

#[derive(Resource)]
pub(crate) struct TerrainStream {
    vfs: Arc<Vfs>,
    budgets: Budgets,
    delay: Duration,
    rooms: BTreeMap<Arc<str>, Room>,
    job: Option<Job>,
    retired: Vec<Retired>,
    reserved: u64,
    frame: u64,
    generation: u64,
    device_limit: u64,
    pub radius_override: Option<f32>,
    evaluated_radius: Option<f32>,
    needs_work: bool,
    update_duration: Duration,
    grass_materials: HashMap<[u32; 4], Weak<StrongHandle>>,
    trace: Option<BufWriter<File>>,
}
impl TerrainStream {
    pub fn new(
        vfs: Arc<Vfs>,
        budgets: Budgets,
        delay: Duration,
        evidence: Option<&Path>,
    ) -> io::Result<Self> {
        let trace = evidence.map(|dir| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("terrain.csv"))?);
            writeln!(out, "frame,event,space,page_x,page_z,lod,revision,generation,view,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,mesh_handle,grass_blades,start,end,read_bound,page_gpu_bytes,grass_candidates,grass_meshes,edit_epoch")?;
            Ok(out)
        }).transpose()?;
        Ok(Self {
            vfs,
            budgets,
            delay,
            rooms: default(),
            job: None,
            retired: default(),
            reserved: 0,
            frame: 0,
            generation: 0,
            device_limit: 0,
            radius_override: None,
            evaluated_radius: None,
            needs_work: true,
            update_duration: Duration::ZERO,
            grass_materials: default(),
            trace,
        })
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

    pub(crate) fn covered_at(&self, space: &str, root: Entity, position: Vec3) -> bool {
        self.rooms.get(space).is_some_and(|r| r.root == root)
            && self
                .flight_coverage(space, position)
                .is_some_and(|(need, have)| need == have)
    }

    /// Keep the next core inside the current prefetch window even after a long frame.
    pub(crate) fn limit_step(&self, space: &str, from: Vec3, to: Vec3) -> Vec3 {
        let Some(room) = self.rooms.get(space).filter(|r| r.source.local()) else {
            return to;
        };
        let from_cell = room.source.center(from.xz());
        let to_cell = room.source.center(to.xz());
        if (0..2).all(|i| from_cell[i].abs_diff(to_cell[i]) <= 1) {
            return to;
        }
        let delta = to - from;
        let width = room.source.layout.spacing * mundus_world::TerrainLayout::PAGE_CELLS as f32;
        from + delta * (width / delta.xz().abs().max_element()).min(1.)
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
            && self.retired.is_empty()
            && !self
                .rooms
                .values()
                .any(|r| r.edits.phase == EditPhase::Building)
    }
    pub fn binding(&self, space: &str, coord: [u32; 2]) -> Option<(Entity, AssetId<Mesh>)> {
        let p = self.rooms.get(space)?.page(coord)?;
        let a = p.fine.as_ref().map_or(&p.coarse, |f| &f.allocation);
        Some((p.entity, a.buffers.surface.mesh.id()))
    }
    pub fn grass(&self, space: &str) -> (usize, usize, usize) {
        self.rooms
            .get(space)
            .into_iter()
            .flat_map(|r| r.pages.values())
            .filter_map(|p| p.fine.as_ref())
            .map(|f| f.allocation.buffers.counts)
            .fold((0, 0, 0), |(c, b, m), n| {
                (c + n.candidates, b + n.blades, m + n.meshes)
            })
    }
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.trace {
            trace.flush()?
        }
        Ok(())
    }
    fn radius(&self) -> f32 {
        self.radius_override.unwrap_or(6.5)
    }
    fn note(
        &mut self,
        event: &str,
        r: &Request,
        id: Option<AssetId<Mesh>>,
        read: u64,
        counts: GrassCounts,
    ) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let lod = match r.lod {
                TerrainLod::Coarse => "coarse",
                TerrainLod::Fine => "fine",
            };
            writeln!(
                out,
                "{},{event},{},{},{},{lod},{},{},{},{},{read},{},{},{},{},{},0,{},{},{},{},{},{}",
                self.frame,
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
                counts.blades,
                r.cost.logical,
                r.cost.read,
                r.cost.gpu,
                counts.candidates,
                counts.meshes,
                r.edit_epoch
            )?;
        }
        Ok(())
    }
    fn retire(&mut self, a: Allocation, event: &str) -> io::Result<()> {
        let id = a.buffers.surface.mesh.id();
        let counts = a.buffers.counts;
        let ids = std::iter::once(id)
            .chain(a.buffers.grass.iter().map(|(g, _)| g.mesh.id()))
            .collect();
        self.note(event, &a.request, Some(id), 0, counts)?;
        self.retired.push(Retired {
            request: a.request,
            ids,
            counts,
        });
        Ok(())
    }
    fn sync_rooms(
        &mut self,
        stream: &Stream,
        pilot: &Pilot,
        surface: &Surface,
        materials: &mut Assets<StandardMaterial>,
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
            self.needs_work = true;
            self.grass_materials
                .retain(|_, handle| handle.strong_count() > 0);
        }
        for name in gone {
            let room = self.rooms.remove(&name).expect("removed room");
            if let Some(bootstrap) = room.bootstrap {
                for a in bootstrap.into_allocations() {
                    self.retire(a, "discard")?;
                }
            }
            for (_, a) in room.edits.staged {
                self.retire(a, "discard")?;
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
                self.needs_work = true;
                self.rooms.insert(
                    Arc::from(name),
                    Room {
                        root,
                        revision,
                        source: source.clone(),
                        material: materials.add(StandardMaterial {
                            perceptual_roughness: 0.85,
                            ..default()
                        }),
                        pages: BTreeMap::new(),
                        detail_visible: false,
                        eye: None,
                        main: false,
                        allowed: false,
                        failed: false,
                        ready: false,
                        edits: default(),
                        bootstrap: source.is_editor().then(Bootstrap::default),
                    },
                );
            }
            let room = self.rooms.get_mut(name).expect("registered room");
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
            room.detail_visible = room.main
                || (surface.active
                    && surface
                        .texture_view
                        .as_ref()
                        .is_some_and(|(s, v)| s == name && !v.prefetch));
            room.ready = stream.ready(name);
            self.needs_work |= before != (room.main, room.eye, room.ready, room.detail_visible);
        }
        let main_bytes = self
            .rooms
            .get(pilot.space.as_str())
            .map_or(0, |r| r.source.coverage_gpu);
        for (name, r) in &mut self.rooms {
            let need = r.source.coverage_gpu + if r.main { 0 } else { main_bytes };
            let was_allowed = r.allowed;
            r.allowed = r.revision == stream.revision
                && need <= u128::from(self.budgets.gpu_bytes)
                && r.source.coarse_read <= self.budgets.read_bytes;
            self.needs_work |= was_allowed != r.allowed;
            if r.main && r.revision == stream.revision && !r.allowed {
                return Err(io::Error::other(format!(
                    "terrain {name} coarse coverage requires {} GPU bytes and a {} byte read; budgets {} and {}",
                    r.source.coverage_gpu,
                    r.source.coarse_read,
                    self.budgets.gpu_bytes,
                    self.budgets.read_bytes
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
        for entity in detail.grass_entities {
            commands.entity(entity).despawn();
        }
        let mesh = &page.coarse.buffers.surface.mesh;
        commands.entity(page.entity).insert(Mesh3d(mesh.clone()));
        stream.bind_terrain_lod(space, page.entity, mesh.id());
        let r = page.coarse.request.clone();
        let id = mesh.id();
        self.retire(detail.allocation, "retire")?;
        self.note("downgrade", &r, Some(id), 0, GrassCounts::default())
    }
    fn reconcile(&mut self, stream: &mut Stream, commands: &mut Commands) -> io::Result<()> {
        let radius = self.radius();
        let mut downgrade = None;
        for (name, room) in &mut self.rooms {
            for (&i, p) in &mut room.pages {
                let distance =
                    room.eye
                        .filter(|_| room.detail_visible)
                        .map_or(f32::INFINITY, |eye| {
                            let [min, max] = p.bounds;
                            eye.distance(eye.clamp(min, max))
                        });
                if !room.allowed || distance > radius {
                    if p.fine.is_some() {
                        downgrade = Some((name.clone(), i));
                        break;
                    }
                    p.held = false;
                    p.failed = false;
                }
            }
            if downgrade.is_some() {
                break;
            }
        }
        if let Some((name, i)) = downgrade {
            self.downgrade(&name, i, stream, commands)?;
            self.needs_work = true;
        }
        let suspended: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, r)| !r.allowed && !r.edits.staged.is_empty())
            .map(|(space, _)| space.clone())
            .collect();
        for space in suspended {
            self.release_staged(&space)?;
        }
        let abandoned: Vec<_> = self
            .rooms
            .values_mut()
            .filter(|r| !r.allowed)
            .filter_map(|r| r.bootstrap.as_mut())
            .flat_map(|bootstrap| std::mem::take(bootstrap).into_allocations())
            .collect();
        for a in abandoned {
            self.retire(a, "discard")?;
        }
        // Retire one obsolete surface per update. Editor withdrawal stays atomic.
        let evict = self.rooms.iter().find_map(|(name, room)| {
            if room.revision != stream.revision {
                return None;
            }
            let key = room.pages.iter().rev().find_map(|(&i, p)| {
                ((!room.main && !room.allowed) || !room.in_window(p.coarse.request.coord))
                    .then_some(i)
            })?;
            Some((name.clone(), key))
        });
        if let Some((name, key)) = evict {
            if self.rooms[&name].source.is_editor() {
                self.rooms.get_mut(&name).unwrap().bootstrap = Some(default());
                while let Some((_, page)) = self.rooms.get_mut(&name).unwrap().pages.pop_last() {
                    self.evict(&name, page, stream, commands)?;
                }
            } else {
                let page = self
                    .rooms
                    .get_mut(&name)
                    .unwrap()
                    .pages
                    .remove(&key)
                    .unwrap();
                self.evict(&name, page, stream, commands)?;
            }
            self.needs_work = true;
        }
        Ok(())
    }

    fn evict(
        &mut self,
        name: &str,
        page: Draw,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.forget_edit_page(name, page.coarse.request.coord)?;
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
        let r = a.request.clone();
        let room = self.rooms.get_mut(&r.space).expect("current room");
        let layers = stream.layers(&r.space);
        let mesh = &a.buffers.surface.mesh;
        let id = mesh.id();
        let counts = a.buffers.counts;
        match r.lod {
            TerrainLod::Coarse => {
                let [min, max] = room.source.layout.page_bounds(r.coord).expect("valid page");
                let aabb = Aabb::from_min_max(
                    Vec3::new(min[0], room.source.bounds.min[1], min[1]),
                    Vec3::new(max[0], room.source.bounds.max[1], max[1]),
                );
                let entity = commands
                    .spawn((
                        ChildOf(room.root),
                        Mesh3d(mesh.clone()),
                        MeshMaterial3d(room.material.clone()),
                        Transform::IDENTITY,
                        layers,
                        aabb,
                    ))
                    .id();
                if stream.bind_coarse(&r.space, entity, id, room.material.id()) {
                    commands.entity(entity).insert(NoFrustumCulling);
                }
                let fine_cost = room.source.cost(r.coord, TerrainLod::Fine);
                room.pages.insert(
                    room.source.index(r.coord).expect("valid page"),
                    Draw {
                        coarse: a,
                        fine: None,
                        entity,
                        fine_cost,
                        bounds: [min.into(), max.into()],
                        held: false,
                        failed: false,
                    },
                );
            }
            TerrainLod::Fine => {
                let i = room.source.index(r.coord).expect("valid page");
                let p = room.pages.get_mut(&i).expect("resident page");
                commands.entity(p.entity).insert(Mesh3d(mesh.clone()));
                stream.bind_terrain_lod(&r.space, p.entity, id);
                let grass_entities = a
                    .buffers
                    .grass
                    .iter()
                    .map(|(g, mat)| {
                        commands
                            .spawn((
                                ChildOf(p.entity),
                                Mesh3d(g.mesh.clone()),
                                MeshMaterial3d(mat.clone()),
                                Transform::IDENTITY,
                                layers.clone(),
                            ))
                            .id()
                    })
                    .collect();
                p.fine = Some(Fine {
                    allocation: a,
                    grass_entities,
                });
                p.held = false;
            }
        }
        self.note("attach", &r, Some(id), 0, counts)
    }
    fn poll(
        &mut self,
        stream: &mut Stream,
        meshes: &mut Assets<Mesh>,
        materials: &mut Assets<StandardMaterial>,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let Some(mut job) = self.job.take() else {
            return Ok(());
        };
        let r = &mut job.request;
        job.stale |= self
            .rooms
            .get(&r.space)
            .is_none_or(|room| !room.wants(r, self.radius()));
        match &mut job.stage {
            Stage::Reading(task) => {
                if let Some((result, read)) = block_on(poll_once(task)) {
                    self.note("read", r, None, read, GrassCounts::default())?;
                    if job.stale {
                        self.record_discard(r);
                        self.reserved -= r.cost.gpu;
                        return self.note("discard", r, None, 0, GrassCounts::default());
                    }
                    let built = match result {
                        Ok(b) => b,
                        Err(e) => {
                            self.reserved -= r.cost.gpu;
                            if r.edit_epoch != 0 {
                                warn!("terrain edit {} {:?}: {e}", r.space, r.coord);
                                self.fail_edit(&r.space)?;
                                return self.note("failed", r, None, 0, GrassCounts::default());
                            }
                            let room = self.rooms.get_mut(&r.space).expect("current room");
                            if r.lod == TerrainLod::Coarse {
                                room.failed = true;
                                if room.main {
                                    return Err(io::Error::other(e));
                                }
                            } else {
                                let i = room.source.index(r.coord).expect("current page");
                                room.pages.get_mut(&i).expect("resident page").failed = true;
                            }
                            warn!("terrain {} {:?}: {e}", r.space, r.coord);
                            return self.note("failed", r, None, 0, GrassCounts::default());
                        }
                    };
                    self.reserved -= r.cost.gpu - built.bytes;
                    r.cost.gpu = built.bytes;
                    if built.counts.unrepresentable > 0 {
                        warn!(
                            "terrain {} {:?}: skipped {} unrepresentable grass blades",
                            r.space, r.coord, built.counts.unrepresentable
                        );
                    }
                    job.stage = Stage::Uploading {
                        buffers: Uploaded {
                            surface: Buffer::new(built.mesh, meshes),
                            grass: built
                                .grass
                                .into_iter()
                                .map(|(m, mat)| {
                                    let key =
                                        mat.base_color.to_srgba().to_f32_array().map(f32::to_bits);
                                    let shared = crate::stream::shared_asset(
                                        &mut self.grass_materials,
                                        key,
                                        materials,
                                        || mat,
                                    );
                                    (Buffer::new(m, meshes), shared)
                                })
                                .collect(),
                            counts: built.counts,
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
                return if job.stale {
                    self.record_discard(&a.request);
                    self.retire(a, "discard")
                } else if a.request.edit_epoch != 0 {
                    self.stage_edit(a, stream, commands)
                } else if self.rooms[&a.request.space].bootstrap.is_some() {
                    self.stage_bootstrap(a, stream, commands)
                } else {
                    self.attach(a, stream, commands)
                };
            }
            Stage::Uploading { .. } => {}
        }
        self.job = Some(job);
        Ok(())
    }
    fn start(&mut self, mut r: Request, editor: Option<&Editor>) -> io::Result<()> {
        self.generation += 1;
        r.generation = self.generation;
        self.reserved += r.cost.gpu;
        let source = self.rooms[&r.space].source.clone();
        let snapshot = editor.map(|editor| {
            let terrain = editor
                .world
                .scene(&r.space)
                .and_then(|s| s.terrain.as_ref())
                .ok_or_else(|| format!("editor terrain missing for {}", r.space))?;
            source
                .layout
                .snapshot_page(terrain, r.coord)
                .map_err(|e| e.to_string())
        });
        let (vfs, delay, request) = (self.vfs.clone(), self.delay, r.clone());
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            source.build(vfs, &request, snapshot)
        });
        self.note("request", &r, None, 0, GrassCounts::default())?;
        self.job = Some(Job {
            request: r,
            stale: false,
            stage: Stage::Reading(task),
        });
        Ok(())
    }
    fn schedule(
        &mut self,
        stream: &mut Stream,
        commands: &mut Commands,
        editor: Option<&Editor>,
    ) -> io::Result<()> {
        if self.job.is_some() || self.device_limit == 0 {
            return Ok(());
        }
        let radius = self.radius();
        let mut order: Vec<_> = self.rooms.keys().cloned().collect();
        order.sort_by_key(|name| !self.rooms[name].main);
        if self.rooms.values().any(|room| room.edits.pending()) {
            order.sort_by_key(|name| {
                (
                    self.rooms[name].edits.staged.is_empty(),
                    !self.rooms[name].main,
                )
            });
            if self.schedule_edits(&order, stream, commands, editor)? {
                return Ok(());
            }
            order.sort_by_key(|name| !self.rooms[name].main);
        }
        let free = self.budgets.gpu_bytes - self.reserved;
        // Complete the mandatory coverage of admitted views before admitting detail.
        for (prefetch, name) in [false, true]
            .into_iter()
            .flat_map(|prefetch| order.iter().map(move |name| (prefetch, name)))
        {
            let room = &self.rooms[name];
            if !room.allowed || room.failed || room.edits.pending() {
                continue;
            }
            let Some(coord) = room.next_coarse(prefetch) else {
                continue;
            };
            let r = Request {
                space: name.clone(),
                root: room.root,
                revision: room.revision,
                generation: 0,
                edit_epoch: 0,
                coord,
                lod: TerrainLod::Coarse,
                view: if room.main { "main" } else { "portal" },
                cost: room.source.cost(coord, TerrainLod::Coarse),
            };
            if r.cost.gpu > self.device_limit {
                return Err(io::Error::other(
                    "terrain page exceeds adapter buffer limit",
                ));
            }
            if r.cost.gpu <= free {
                return self.start(r, editor);
            }
            // New coverage may displace optional pages, one confirmed retirement per update.
            let victim = self.rooms.iter().find_map(|(n, r)| {
                Some((
                    n.clone(),
                    *r.pages.iter().find(|(_, p)| p.fine.is_some())?.0,
                ))
            });
            if let Some((n, i)) = victim {
                self.downgrade(&n, i, stream, commands)?;
            }
            return Ok(());
        }
        for name in order {
            let room = &self.rooms[&name];
            if !room.allowed || room.failed || !room.ready {
                continue;
            }
            for (_, i) in room.detail_candidates(radius) {
                let room = self.rooms.get_mut(&name).expect("admitted room");
                let page = room.pages.get_mut(&i).expect("resident page");
                let r = Request {
                    generation: 0,
                    edit_epoch: 0,
                    lod: TerrainLod::Fine,
                    view: if room.main { "main" } else { "portal" },
                    cost: page.fine_cost,
                    ..page.coarse.request.clone()
                };
                if r.cost.read <= self.budgets.read_bytes
                    && r.cost.gpu <= free
                    && r.cost.gpu <= self.device_limit
                {
                    page.held = false;
                    return self.start(r, editor);
                }
                if !page.held {
                    page.held = true;
                    self.note("hold", &r, None, 0, GrassCounts::default())?;
                }
            }
        }
        Ok(())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Terrain residency binds the admitted page to its room"
)]
pub(crate) fn update(
    mut terrain: ResMut<TerrainStream>,
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    editor: Option<Res<Editor>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    let start = terrain.trace.is_some().then(std::time::Instant::now);
    terrain.frame += 1;
    let result = (|| -> io::Result<()> {
        let radius = terrain.radius();
        terrain.needs_work |= terrain.evaluated_radius.replace(radius) != Some(radius);
        terrain.sync_rooms(&stream, &pilot, &surface, &mut materials)?;
        for (space, (epoch, dirty)) in std::mem::take(&mut stream.terrain_changes) {
            terrain.changed(&space, epoch, dirty)?;
        }
        if !terrain.needs_work && terrain.job.is_none() {
            return Ok(());
        }
        let changed = std::mem::take(&mut terrain.needs_work);
        if changed {
            terrain.reconcile(&mut stream, &mut commands)?;
        }
        terrain.poll(&mut stream, &mut meshes, &mut materials, &mut commands)?;
        for (space, room) in &terrain.rooms {
            stream.set_coverage(space, room.covered());
        }
        terrain.schedule(&mut stream, &mut commands, editor.as_deref())
    })();
    if let Some(start) = start {
        terrain.update_duration = start.elapsed();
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
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    device: Res<RenderDevice>,
) {
    let mut stream = world.resource_mut::<TerrainStream>();
    let limit = device.limits().max_buffer_size;
    stream.needs_work |= stream.device_limit != limit;
    stream.device_limit = limit;
    let result = (|| -> io::Result<()> {
        if let Some(Job {
            request,
            stage: Stage::Uploading { buffers, ready },
            ..
        }) = &mut stream.job
            && !*ready
        {
            match buffers.confirmed(&meshes, &allocator, &materials) {
                Ok(true) => {
                    *ready = true;
                    let (r, id, counts) =
                        (request.clone(), buffers.surface.mesh.id(), buffers.counts);
                    stream.note("gpu_ready", &r, Some(id), 0, counts)?;
                }
                Ok(false) => {}
                Err(error) if request.edit_epoch != 0 => stream.reject_edit_upload(&error)?,
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        for i in (0..stream.retired.len()).rev() {
            if stream.retired[i].ids.iter().all(|id| {
                meshes.get(*id).is_none()
                    && allocator.mesh_vertex_slice(id).is_none()
                    && allocator.mesh_index_slice(id).is_none()
            }) {
                let old = stream.retired.swap_remove(i);
                stream.reserved -= old.request.cost.gpu;
                stream.needs_work = true;
                stream.note("gpu_release", &old.request, Some(old.ids[0]), 0, old.counts)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        error!("terrain GPU residency: {e}");
        world.write_message(AppExit::error());
    }
}
