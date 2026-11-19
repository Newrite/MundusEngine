use super::{
    Buffer, Cell, Cost, Room,
    cover::{CoverTile, select_cover},
};
use crate::{geometry::handle_text, residency::Budgets, stream::Stream};
use bevy::{
    camera::{primitives::Aabb, visibility::NoFrustumCulling},
    prelude::*,
    render::{
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use mundus_world::TerrainTile;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};

const MAX_JOBS: usize = 8;

#[derive(Clone)]
struct Ticket {
    space: Arc<str>,
    root: Entity,
    generation: u64,
    key: CoverTile,
    cost: Cost,
    view: &'static str,
}

struct Allocation {
    ticket: Ticket,
    buffer: Buffer,
    entity: Option<Entity>,
}

struct Retired {
    ticket: Ticket,
    id: AssetId<Mesh>,
    confirmed_bytes: u64,
}

enum Stage {
    Reading(Task<(Result<(Mesh, u64), String>, u64)>),
    Uploading(Buffer, Option<Result<(), String>>),
}

struct Job {
    ticket: Ticket,
    stage: Stage,
    stale: bool,
}

#[derive(Default)]
struct Cut {
    active: BTreeSet<CoverTile>,
    // Only allocator-confirmed meshes enter this map. Common keys keep their handles.
    assets: BTreeMap<CoverTile, Allocation>,
    proposal: Option<Proposal>,
    driver: Option<(Cell, bool)>,
    generation: u64,
}

struct Proposal {
    keys: BTreeSet<CoverTile>,
    waiting: VecDeque<(CoverTile, Cost)>,
    queued_bytes: u64,
    admitted: bool,
    held_at: Option<u64>,
    oversize: bool,
}

impl Cut {
    fn near_owns(&self, coord: Cell) -> bool {
        self.active.is_empty()
            || self.active.contains(&CoverTile {
                tile: TerrainTile { level: 0, coord },
                stitch_mask: 0,
            })
    }

    fn complete(&self) -> bool {
        self.proposal.as_ref().is_some_and(|p| {
            p.admitted
                && p.waiting.is_empty()
                && p.keys.iter().all(|key| self.assets.contains_key(key))
        })
    }
}

struct Ledger {
    budget: Budgets,
    reserved: u64,
    confirmed: u64,
    reading: u64,
    frame: u64,
    trace: Option<BufWriter<File>>,
    retired: Vec<Retired>,
}

impl Ledger {
    fn note(
        &mut self,
        event: &str,
        t: &Ticket,
        id: Option<AssetId<Mesh>>,
        read: u64,
    ) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let tile = t.key.tile;
            writeln!(
                out,
                "{},{event},{},{},{},{},{},{},{},{},{},{},{read},{},{},{},{},{},,,,,",
                self.frame,
                t.space,
                t.view,
                t.generation,
                tile.level,
                tile.coord[0],
                tile.coord[1],
                t.key.stitch_mask,
                id.map(handle_text).unwrap_or_default(),
                t.cost.gpu,
                t.cost.logical,
                self.reserved,
                self.confirmed,
                self.reading,
                self.budget.gpu_bytes,
                self.budget.read_bytes
            )?;
        }
        Ok(())
    }

    fn cut_event(&mut self, event: &str, space: &str, room: &Room, cut: &Cut) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let visible_near = room.pages.values().filter(|p| p.visible).count();
            let visible_overview = cut.assets.values().filter(|a| a.entity.is_some()).count();
            let view = if room.main { "main" } else { "portal" };
            let desired = cut
                .proposal
                .as_ref()
                .map_or(cut.active.len(), |p| p.keys.len());
            writeln!(
                out,
                "{},{event},{space},{view},{},,,,,,,,,{},{},{},{},{},{},{desired},{visible_near},{visible_overview},{}",
                self.frame,
                cut.generation,
                self.reserved,
                self.confirmed,
                self.reading,
                self.budget.gpu_bytes,
                self.budget.read_bytes,
                cut.active.len(),
                room.pages.len()
            )?;
        }
        Ok(())
    }

    fn retire(&mut self, allocation: Allocation) -> io::Result<()> {
        let id = allocation.buffer.mesh.id();
        self.note("retire", &allocation.ticket, Some(id), 0)?;
        self.retired.push(Retired {
            confirmed_bytes: allocation.ticket.cost.gpu,
            ticket: allocation.ticket,
            id,
        });
        Ok(())
    }
}

pub(super) struct Overview {
    ledger: Ledger,
    rooms: BTreeMap<Arc<str>, (Entity, Cut)>,
    jobs: Vec<Job>,
}

impl Overview {
    pub(super) fn new(budget: Budgets, dir: Option<&Path>) -> io::Result<Self> {
        let trace = dir.map(|dir| -> io::Result<_> {
            let mut out = BufWriter::new(File::create(dir.join("terrain_overview.csv"))?);
            writeln!(out, "frame,event,space,view,generation,level,tile_x,tile_z,stitch_mask,mesh_handle,tile_gpu_bytes,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_confirmed_bytes,read_reserved_bytes,gpu_budget,read_budget,active_tiles,target_tiles,visible_near,visible_overview,resident_near")?;
            Ok(out)
        }).transpose()?;
        Ok(Self {
            ledger: Ledger {
                budget,
                reserved: 0,
                confirmed: 0,
                reading: 0,
                frame: 0,
                trace,
                retired: vec![],
            },
            rooms: default(),
            jobs: vec![],
        })
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if let Some(out) = &mut self.ledger.trace {
            out.flush()?;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Scheduling and publication share the near room's immutable source and current ECS bindings"
    )]
    pub(super) fn update(
        &mut self,
        frame: u64,
        vfs: &Arc<Vfs>,
        delay: Duration,
        device_limit: u64,
        rooms: &mut BTreeMap<Arc<str>, Room>,
        stream: &mut Stream,
        meshes: &mut Assets<Mesh>,
        commands: &mut Commands,
    ) -> io::Result<()> {
        if self.ledger.budget.gpu_bytes == 0 {
            return Ok(());
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.terrain_overview").entered();
        self.ledger.frame = frame;
        // Room roots own draw entities. On replacement, only asset handles need retirement.
        let gone: Vec<_> = self
            .rooms
            .iter()
            .filter(|(s, (root, _))| rooms.get(*s).is_none_or(|r| r.root != *root))
            .map(|(s, _)| s.clone())
            .collect();
        for space in gone {
            let (root, mut cut) = self.rooms.remove(&space).unwrap();
            self.cancel_queue(&mut cut);
            for allocation in cut.assets.into_values() {
                self.ledger.retire(allocation)?;
            }
            for job in &mut self.jobs {
                job.stale |= job.ticket.root == root;
            }
        }
        // The main view gets first claim on available headroom.
        for main in [true, false] {
            for (space, room) in rooms
                .iter_mut()
                .filter(|(_, r)| r.main == main && r.source.local())
            {
                let center = room
                    .eye
                    .filter(|_| room.allowed)
                    .map(|eye| room.source.center(eye));
                if !self.rooms.contains_key(space) && (!room.ready || center.is_none()) {
                    continue;
                }
                if let Some((_, cut)) = self.rooms.get(space) {
                    let refined = !cut.active.is_empty();
                    let driver = center.map(|c| (if refined { c } else { [0, 0] }, refined));
                    if cut.proposal.is_none() && !room.near_changed && cut.driver == driver {
                        continue;
                    }
                }
                let mut cut = self
                    .rooms
                    .remove(space)
                    .map(|(_, cut)| cut)
                    .unwrap_or_default();
                if let Some(center) = center {
                    let refined = !cut.active.is_empty();
                    // Root does not depend on the driver's position.
                    let driver = (if refined { center } else { [0, 0] }, refined);
                    if room.ready && cut.driver != Some(driver) {
                        cut.driver = Some(driver);
                        let layout = &room.source.layout;
                        let keys = if refined {
                            select_cover(layout, center.map(|v| f64::from(v) + 0.5), 0)
                        } else {
                            vec![CoverTile {
                                tile: layout.overview_root().expect("local layout"),
                                stitch_mask: 0,
                            }]
                        };
                        self.propose(space, room, &mut cut, keys, device_limit)?;
                    }
                } else {
                    self.abandon(room.root, &mut cut)?;
                    for (_, mut a) in std::mem::take(&mut cut.assets) {
                        if let Some(e) = a.entity.take() {
                            self.ledger
                                .note("hide", &a.ticket, Some(a.buffer.mesh.id()), 0)?;
                            stream.unbind_coarse(space, e);
                            commands.entity(e).despawn();
                        }
                        self.ledger.retire(a)?;
                    }
                    if !cut.active.is_empty() {
                        room.near_changed = true;
                    }
                    cut.active.clear();
                    cut.driver = None;
                }
                self.advance(space, room, &mut cut, vfs, delay)?;
                if cut.complete() {
                    let proposal = cut.proposal.take().unwrap();
                    for key in cut.active.difference(&proposal.keys) {
                        let mut a = cut.assets.remove(key).unwrap();
                        if let Some(e) = a.entity.take() {
                            self.ledger
                                .note("hide", &a.ticket, Some(a.buffer.mesh.id()), 0)?;
                            stream.unbind_coarse(space, e);
                            commands.entity(e).despawn();
                        }
                        self.ledger.retire(a)?;
                    }
                    cut.active = proposal.keys;
                    self.bind_draws(space, room, &mut cut, stream, commands)?;
                    self.ledger.cut_event("publish", space, room, &cut)?;
                } else if room.near_changed && (!cut.active.is_empty() || center.is_none()) {
                    self.bind_draws(space, room, &mut cut, stream, commands)?;
                    self.ledger.cut_event("ownership", space, room, &cut)?;
                }
                room.near_changed = false;
                self.rooms.insert(space.clone(), (room.root, cut));
            }
        }
        self.poll(meshes)
    }

    fn cancel_queue(&mut self, cut: &mut Cut) {
        if let Some(p) = cut.proposal.take()
            && p.admitted
        {
            self.ledger.reserved -= p.queued_bytes;
        }
    }

    fn abandon(&mut self, root: Entity, cut: &mut Cut) -> io::Result<()> {
        self.cancel_queue(cut);
        for job in &mut self.jobs {
            job.stale |= job.ticket.root == root;
        }
        self.trim_staged(cut, &BTreeSet::new())
    }

    fn trim_staged(&mut self, cut: &mut Cut, keep: &BTreeSet<CoverTile>) -> io::Result<()> {
        let obsolete: Vec<_> = cut
            .assets
            .keys()
            .filter(|k| !cut.active.contains(k) && !keep.contains(k))
            .copied()
            .collect();
        for key in obsolete {
            self.ledger.retire(cut.assets.remove(&key).unwrap())?;
        }
        Ok(())
    }

    fn propose(
        &mut self,
        space: &str,
        room: &Room,
        cut: &mut Cut,
        keys: Vec<CoverTile>,
        device_limit: u64,
    ) -> io::Result<()> {
        let keys: BTreeSet<_> = keys.into_iter().collect();
        self.cancel_queue(cut);
        self.trim_staged(cut, &keys)?;
        cut.generation += 1;
        for job in &mut self.jobs {
            if job.ticket.root == room.root && !keys.contains(&job.ticket.key) {
                job.stale = true;
            }
        }
        if keys == cut.active {
            return Ok(());
        }
        let mut waiting = VecDeque::new();
        let mut queued_bytes = 0;
        let mut oversize = false;
        for &key in &keys {
            if cut.assets.contains_key(&key)
                || self
                    .jobs
                    .iter()
                    .any(|j| !j.stale && j.ticket.root == room.root && j.ticket.key == key)
            {
                continue;
            }
            let Some(cost) = room.source.overview_cost(key.tile) else {
                warn!("unrepresentable overview tile {space} {:?}", key.tile);
                self.abandon(room.root, cut)?;
                self.ledger.cut_event("failed", space, room, cut)?;
                return Ok(());
            };
            oversize |= cost.read > self.ledger.budget.read_bytes || cost.gpu > device_limit;
            queued_bytes += cost.gpu;
            waiting.push_back((key, cost));
        }
        cut.proposal = Some(Proposal {
            keys,
            waiting,
            queued_bytes,
            admitted: false,
            held_at: None,
            oversize,
        });
        self.ledger.cut_event("target", space, room, cut)
    }

    fn advance(
        &mut self,
        space: &Arc<str>,
        room: &Room,
        cut: &mut Cut,
        vfs: &Arc<Vfs>,
        delay: Duration,
    ) -> io::Result<()> {
        let Some(p) = &mut cut.proposal else {
            return Ok(());
        };
        if !p.admitted {
            let free = self.ledger.budget.gpu_bytes - self.ledger.reserved;
            if p.oversize || p.queued_bytes > free {
                if p.held_at.replace(free) != Some(free) {
                    self.ledger.cut_event("hold", space, room, cut)?;
                }
                return Ok(());
            }
            self.ledger.reserved += p.queued_bytes;
            p.admitted = true;
        }
        while let Some(&(key, cost)) = p.waiting.front() {
            if self.jobs.len() >= MAX_JOBS
                || cost.read > self.ledger.budget.read_bytes - self.ledger.reading
            {
                break;
            }
            p.waiting.pop_front();
            p.queued_bytes -= cost.gpu;
            let ticket = Ticket {
                space: space.clone(),
                root: room.root,
                generation: cut.generation,
                key,
                cost,
                view: if room.main { "main" } else { "portal" },
            };
            self.ledger.reading += cost.read;
            self.ledger.note("request", &ticket, None, 0)?;
            let (source, space, vfs) = (room.source.clone(), space.clone(), vfs.clone());
            let task = IoTaskPool::get().spawn(async move {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.terrain_overview").entered();
                source.build_overview(&vfs, &space, key, cost)
            });
            self.jobs.push(Job {
                ticket,
                stage: Stage::Reading(task),
                stale: false,
            });
        }
        Ok(())
    }

    fn poll(&mut self, meshes: &mut Assets<Mesh>) -> io::Result<()> {
        let mut i = 0;
        while i < self.jobs.len() {
            let job = &mut self.jobs[i];
            match &mut job.stage {
                Stage::Reading(task) => {
                    let Some((result, read)) = block_on(poll_once(task)) else {
                        i += 1;
                        continue;
                    };
                    self.ledger.reading -= job.ticket.cost.read;
                    self.ledger.note("read", &job.ticket, None, read)?;
                    if !job.stale {
                        match result {
                            Ok((mesh, bytes)) => {
                                self.ledger.reserved -= job.ticket.cost.gpu - bytes;
                                job.ticket.cost.gpu = bytes;
                                job.stage = Stage::Uploading(Buffer::new(mesh, meshes), None);
                                i += 1;
                                continue;
                            }
                            Err(error) => {
                                let ticket = job.ticket.clone();
                                self.fail(&ticket, &error)?;
                            }
                        }
                    }
                    let job = self.jobs.swap_remove(i);
                    self.ledger.reserved -= job.ticket.cost.gpu;
                    self.ledger.note("discard", &job.ticket, None, 0)?;
                }
                Stage::Uploading(_, None) => i += 1,
                Stage::Uploading(_, Some(_)) => {
                    let job = self.jobs.swap_remove(i);
                    let Stage::Uploading(buffer, Some(result)) = job.stage else {
                        unreachable!()
                    };
                    if let Err(error) = result {
                        if !job.stale {
                            self.fail(&job.ticket, &error)?;
                        }
                        self.ledger.retired.push(Retired {
                            id: buffer.mesh.id(),
                            ticket: job.ticket,
                            confirmed_bytes: 0,
                        });
                        continue;
                    }
                    let allocation = Allocation {
                        ticket: job.ticket,
                        buffer,
                        entity: None,
                    };
                    if job.stale {
                        self.ledger.retire(allocation)?;
                    } else {
                        let cut = &mut self
                            .rooms
                            .get_mut(&allocation.ticket.space)
                            .expect("live job")
                            .1;
                        cut.assets.insert(allocation.ticket.key, allocation);
                    }
                }
            }
        }
        Ok(())
    }

    fn fail(&mut self, ticket: &Ticket, error: &str) -> io::Result<()> {
        warn!("overview {} {:?}: {error}", ticket.space, ticket.key);
        self.ledger.note("failed", ticket, None, 0)?;
        if let Some((root, mut cut)) = self.rooms.remove(&ticket.space) {
            if root == ticket.root {
                self.abandon(root, &mut cut)?;
            }
            self.rooms.insert(ticket.space.clone(), (root, cut));
        }
        Ok(())
    }

    fn bind_draws(
        &mut self,
        space: &str,
        room: &mut Room,
        cut: &mut Cut,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        for draw in room.pages.values_mut() {
            let visible = cut.near_owns(draw.coarse.request.coord);
            if draw.visible == visible {
                continue;
            }
            draw.visible = visible;
            if visible {
                let mesh = draw
                    .fine
                    .as_ref()
                    .map_or(&draw.coarse, |f| &f.allocation)
                    .buffers
                    .surface
                    .mesh
                    .id();
                commands.entity(draw.entity).insert(Visibility::Inherited);
                if stream.bind_coarse(space, draw.entity, mesh, room.material.id()) {
                    commands.entity(draw.entity).insert(NoFrustumCulling);
                }
            } else {
                commands
                    .entity(draw.entity)
                    .insert(Visibility::Hidden)
                    .remove::<NoFrustumCulling>();
                stream.unbind_coarse(space, draw.entity);
            }
        }
        for key in &cut.active {
            let visible = key.tile.level != 0 || room.page(key.tile.coord).is_none();
            let a = cut.assets.get_mut(key).expect("complete GPU cut");
            match (visible, a.entity) {
                (true, None) => {
                    let [first, end] = room
                        .source
                        .layout
                        .tile_page_rect(key.tile)
                        .expect("admitted tile");
                    let [min, _] = room
                        .source
                        .layout
                        .page_bounds(first)
                        .expect("first base page");
                    let [_, max] = room
                        .source
                        .layout
                        .page_bounds(end.map(|x| x - 1))
                        .expect("last base page");
                    let aabb = Aabb::from_min_max(
                        Vec3::new(min[0], room.source.bounds.min[1], min[1]),
                        Vec3::new(max[0], room.source.bounds.max[1], max[1]),
                    );
                    let entity = commands
                        .spawn((
                            ChildOf(room.root),
                            Mesh3d(a.buffer.mesh.clone()),
                            MeshMaterial3d(room.material.clone()),
                            Transform::IDENTITY,
                            stream.layers(space),
                            aabb,
                        ))
                        .id();
                    if stream.bind_coarse(space, entity, a.buffer.mesh.id(), room.material.id()) {
                        commands.entity(entity).insert(NoFrustumCulling);
                    }
                    a.entity = Some(entity);
                    self.ledger
                        .note("show", &a.ticket, Some(a.buffer.mesh.id()), 0)?;
                }
                (false, Some(entity)) => {
                    stream.unbind_coarse(space, entity);
                    commands.entity(entity).despawn();
                    a.entity = None;
                    self.ledger
                        .note("hide", &a.ticket, Some(a.buffer.mesh.id()), 0)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> io::Result<()> {
        for job in &mut self.jobs {
            let Stage::Uploading(buffer, result) = &mut job.stage else {
                continue;
            };
            if result.is_some() {
                continue;
            }
            match buffer.uploaded(meshes, allocator) {
                Ok(false) => continue,
                Ok(true) => {
                    self.ledger.confirmed += job.ticket.cost.gpu;
                    self.ledger
                        .note("gpu_ready", &job.ticket, Some(buffer.mesh.id()), 0)?;
                    *result = Some(Ok(()));
                }
                Err(error) => *result = Some(Err(error)),
            }
        }
        for i in (0..self.ledger.retired.len()).rev() {
            let id = self.ledger.retired[i].id;
            if meshes.get(id).is_none()
                && allocator.mesh_vertex_slice(&id).is_none()
                && allocator.mesh_index_slice(&id).is_none()
            {
                let r = self.ledger.retired.swap_remove(i);
                self.ledger.reserved -= r.ticket.cost.gpu;
                self.ledger.confirmed -= r.confirmed_bytes;
                self.ledger.note("gpu_release", &r.ticket, Some(id), 0)?;
            }
        }
        Ok(())
    }
}
