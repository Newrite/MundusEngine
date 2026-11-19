#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};

use crate::{
    Pilot,
    render::Surface,
    stream::{MeshPlacement, Stream},
    texture::{Budgets, TextureView},
    transform,
};
use bevy::{
    app::AppExit,
    asset::RenderAssetUsages,
    mesh::Indices,
    prelude::*,
    render::{
        MainWorld,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::{IndexFormat, PrimitiveTopology},
        renderer::RenderDevice,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_vfs::Vfs;
use mundus_world::{MeshAsset, MeshGeometry, WorldIndex};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    main: Option<usize>,
    portal: Option<usize>,
}
impl Demand {
    fn level(self) -> usize {
        self.main
            .into_iter()
            .chain(self.portal)
            .min()
            .expect("resident mesh")
    }

    fn add(&mut self, main: bool, level: usize) {
        let value = if main {
            &mut self.main
        } else {
            &mut self.portal
        };
        *value = Some(value.map_or(level, |old| old.min(level)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tier {
    slot: usize,
    level: usize,
}

#[derive(Clone, Copy)]
struct Reservation {
    tier: Tier,
    generation: u64,
    bytes: u64,
}

struct Loaded {
    allocation: Reservation,
    mesh: Handle<Mesh>,
}

enum Stage {
    Reading(Task<(io::Result<Mesh>, u64)>),
    Uploading { mesh: Handle<Mesh>, ready: bool },
}

struct Job {
    allocation: Reservation,
    wanted: usize,
    stale: bool,
    stage: Stage,
}

#[derive(Resource)]
pub struct MeshStream {
    vfs: Arc<Vfs>,
    index: Arc<WorldIndex>,
    slots: HashMap<String, usize>,
    demand: BTreeMap<usize, Demand>,
    // One pinned coarse plus at most one selected detail per demanded asset.
    live: BTreeMap<Tier, Loaded>,
    // The asset ID addresses the real render allocation. Dropping strong
    // main-world handles triggers Unused, which Bevy needs to free the slices.
    retired: Vec<(Reservation, AssetId<Mesh>)>,
    job: Option<Job>,
    held: BTreeMap<usize, usize>,
    failed_detail: BTreeMap<usize, usize>,
    budgets: Budgets,
    max_buffer_size: Option<u64>,
    delay: Duration,
    frame: u64,
    generation: u64,
    trace: Option<BufWriter<File>>,
    trace_error: Option<io::Error>,
}

impl MeshStream {
    pub fn new(
        vfs: Arc<Vfs>,
        index: Arc<WorldIndex>,
        budgets: Budgets,
        delay: Duration,
        evidence: Option<&Path>,
    ) -> io::Result<Self> {
        let trace = evidence.map(|dir| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("meshes.csv"))?);
            writeln!(out,"frame,event,mesh,generation,main_lod,portal_lod,lod,start,end,logical_bytes,read_bound,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,mesh_handle,space,placement,base,material_handle,x,y,z,qx,qy,qz,qw")?;
            Ok(out)
        }).transpose()?;
        let slots = index
            .meshes
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.clone(), i))
            .collect();
        Ok(Self {
            vfs,
            index,
            slots,
            demand: default(),
            live: default(),
            retired: default(),
            job: None,
            held: default(),
            failed_detail: default(),
            budgets,
            max_buffer_size: None,
            delay,
            frame: 0,
            generation: 0,
            trace,
            trace_error: None,
        })
    }

    pub fn settled(&self) -> bool {
        self.job.is_none() && self.retired.is_empty()
    }
    pub fn level(&self, id: &str) -> Option<usize> {
        Some(self.active(*self.slots.get(id)?)?.allocation.tier.level)
    }
    pub fn handle(&self, id: &str, level: usize) -> Option<AssetId<Mesh>> {
        Some(
            self.live
                .get(&Tier {
                    slot: *self.slots.get(id)?,
                    level,
                })?
                .mesh
                .id(),
        )
    }
    pub fn budget_held(&self, id: &str) -> bool {
        self.slots
            .get(id)
            .is_some_and(|s| self.held.contains_key(s))
    }
    pub fn released(&self, id: &str) -> bool {
        self.slots.get(id).is_some_and(|slot| {
            !self.demand.contains_key(slot)
                && self.active(*slot).is_none()
                && !self.retired.iter().any(|(r, _)| r.tier.slot == *slot)
                && !self
                    .job
                    .as_ref()
                    .is_some_and(|j| j.allocation.tier.slot == *slot)
        })
    }
    fn active(&self, slot: usize) -> Option<&Loaded> {
        self.live
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .next()
            .map(|(_, l)| l)
    }
    pub fn selected(&self, slot: usize) -> Option<(Tier, &Handle<Mesh>)> {
        let loaded = self.active(slot)?;
        Some((loaded.allocation.tier, &loaded.mesh))
    }
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.trace {
            trace.flush()?;
        }
        Ok(())
    }
    fn coarse(&self, slot: usize) -> usize {
        self.index.meshes[slot].lods.len() - 1
    }

    // Bevy allocates distinct vertex and index buffers for large meshes.
    // Each buffer must fit the adapter independently of the total byte budget.
    fn device_fits(&self, tier: Tier) -> bool {
        let lod = &self.index.meshes[tier.slot].lods[tier.level];
        let vertices = u64::from(lod.vertices) * size_of::<mundus_world::MeshVertex>() as u64;
        let indices = u64::from(lod.indices) * size_of::<u32>() as u64;
        self.max_buffer_size
            .is_some_and(|limit| vertices.max(indices) <= limit)
    }
    fn reserved(&self) -> u64 {
        self.live
            .values()
            .map(|l| l.allocation.bytes)
            .chain(self.retired.iter().map(|(r, _)| r.bytes))
            .chain(self.job.iter().map(|j| j.allocation.bytes))
            .sum()
    }
    fn range_size(&self, tier: Tier) -> (std::ops::Range<u64>, u64, u64) {
        let mesh = &self.index.meshes[tier.slot];
        let range = mesh.range(tier.level).expect("validated mesh range");
        let bytes = range.end - range.start;
        let read_bound =
            Vfs::range_read_bound(range.clone(), mesh.byte_len().expect("validated mesh size"))
                .expect("valid range bound");
        (range, bytes, read_bound)
    }

    fn collect(
        &mut self,
        stream: &Stream,
        pilot: &Pilot,
        surface: &Surface,
        size: UVec2,
    ) -> io::Result<()> {
        let main = TextureView::main(transform(pilot.pose), size);
        let mut next = BTreeMap::<usize, Demand>::new();
        for (name, p) in stream.mesh_subjects() {
            let main_room = name == pilot.space;
            let view = if main_room {
                Some(&main)
            } else {
                surface
                    .texture_view
                    .as_ref()
                    .filter(|(space, v)| space == name && !v.prefetch && surface.active)
                    .map(|(_, view)| view)
            };
            let asset = &self.index.meshes[p.slot];
            let level = view
                .and_then(|v| v.pixels(&p.bounds))
                .map_or(self.coarse(p.slot), |pixels| projected_level(asset, pixels));
            next.entry(p.slot).or_default().add(main_room, level);
        }
        let old = std::mem::replace(&mut self.demand, next);
        let changes: Vec<_> = self
            .demand
            .iter()
            .filter(|(s, d)| old.get(*s) != Some(*d))
            .map(|(&s, d)| (s, d.level()))
            .chain(
                old.keys()
                    .filter(|s| !self.demand.contains_key(s))
                    .map(|&s| (s, self.coarse(s))),
            )
            .collect();
        if changes.is_empty() {
            return Ok(());
        }
        for (slot, level) in changes {
            self.held.remove(&slot);
            self.failed_detail.remove(&slot);
            self.note("demand", Tier { slot, level }, 0, None, 0, None);
        }
        self.check_main_budget()
    }

    fn check_main_budget(&self) -> io::Result<()> {
        let mut total = 0u128;
        for (&slot, demand) in &self.demand {
            if demand.main.is_none() {
                continue;
            }
            let coarse = Tier {
                slot,
                level: self.coarse(slot),
            };
            if let Some(limit) = self.max_buffer_size
                && !self.device_fits(coarse)
            {
                return Err(io::Error::other(format!(
                    "main room mesh {} coarse vertex or index buffer exceeds device max_buffer_size {limit}",
                    self.index.meshes[slot].id
                )));
            }
            let (_, bytes, read) = self.range_size(Tier {
                slot,
                level: self.coarse(slot),
            });
            if read > self.budgets.read_bytes {
                return Err(io::Error::other(format!(
                    "main room mesh {} needs a {read}-byte coarse read, budget {}",
                    self.index.meshes[slot].id, self.budgets.read_bytes
                )));
            }
            total += u128::from(bytes);
        }
        if total > u128::from(self.budgets.gpu_bytes) {
            return Err(io::Error::other(format!(
                "main room coarse meshes need {total} GPU bytes, budget {}",
                self.budgets.gpu_bytes
            )));
        }
        Ok(())
    }

    fn retire(&mut self, loaded: Loaded, event: &str) {
        let r = loaded.allocation;
        let id = loaded.mesh.id();
        self.retired.push((r, id));
        self.note(event, r.tier, r.generation, Some(id), 0, None);
    }

    fn reconcile(&mut self) {
        let remove: Vec<_> = self
            .live
            .keys()
            .copied()
            .filter(|t| {
                self.demand.get(&t.slot).is_none_or(|d| {
                    d.level() == self.coarse(t.slot) && t.level != self.coarse(t.slot)
                })
            })
            .collect();
        for tier in remove {
            let loaded = self.live.remove(&tier).expect("selected allocation");
            let gone = !self.demand.contains_key(&tier.slot);
            self.retire(loaded, if gone { "evict" } else { "retire" });
            if !gone {
                self.note_current(tier.slot, "downgrade");
            }
        }
    }

    fn note_current(&mut self, slot: usize, event: &str) {
        if let Some(l) = self.active(slot) {
            let (r, id) = (l.allocation, l.mesh.id());
            self.note(event, r.tier, r.generation, Some(id), 0, None);
        }
    }

    fn poll(&mut self, meshes: &mut Assets<Mesh>) -> io::Result<()> {
        let Some(mut job) = self.job.take() else {
            return Ok(());
        };
        let r = job.allocation;
        let tier = r.tier;
        // Coarse is required by every consumer, independently of its detail request.
        job.stale |= self
            .demand
            .get(&tier.slot)
            .is_none_or(|d| tier.level != self.coarse(tier.slot) && d.level() != job.wanted);
        match &mut job.stage {
            Stage::Reading(task) => {
                if let Some((result, payload)) = block_on(poll_once(task)) {
                    if job.stale {
                        self.note("discard_read", tier, r.generation, None, payload, None);
                        return Ok(());
                    }
                    let mesh = match result {
                        Ok(mesh) => mesh,
                        Err(error) if tier.level != self.coarse(tier.slot) => {
                            warn!(
                                "mesh {} LOD {} unavailable: {error}",
                                self.index.meshes[tier.slot].id, tier.level
                            );
                            self.note("detail_error", tier, r.generation, None, payload, None);
                            self.failed_detail.insert(tier.slot, job.wanted);
                            return Ok(());
                        }
                        Err(error) => return Err(error),
                    };
                    let handle = meshes.add(mesh);
                    let id = handle.id();
                    job.stage = Stage::Uploading {
                        mesh: handle,
                        ready: false,
                    };
                    self.job = Some(job);
                    self.note("read", tier, r.generation, Some(id), payload, None);
                    return Ok(());
                }
            }
            Stage::Uploading { mesh, ready: true } => {
                let next = Loaded {
                    allocation: r,
                    mesh: mesh.clone(),
                };
                if job.stale {
                    self.retire(next, "discard_gpu");
                    return Ok(());
                }
                let old = self.active(tier.slot).map(|l| l.allocation.tier);
                self.live.insert(tier, next);
                if let Some(previous) = old.filter(|t| t.level != self.coarse(t.slot)) {
                    let l = self.live.remove(&previous).expect("previous detail");
                    self.retire(l, "retire");
                }
                let event = match old {
                    None => "bind",
                    Some(t) if tier.level < t.level => "upgrade",
                    Some(_) => "downgrade",
                };
                self.note_current(tier.slot, event);
                return Ok(());
            }
            Stage::Uploading { .. } => {}
        }
        self.job = Some(job);
        Ok(())
    }

    fn hold(&mut self, tier: Tier) {
        if self.held.insert(tier.slot, tier.level) != Some(tier.level) {
            self.note("budget_hold", tier, 0, None, 0, None);
        }
    }

    fn schedule(&mut self) {
        if self.max_buffer_size.is_none() || self.job.is_some() || !self.retired.is_empty() {
            return;
        }
        let free = self.budgets.gpu_bytes - self.reserved();
        let mut order: Vec<_> = self.demand.iter().map(|(&slot, d)| (slot, *d)).collect();
        order.sort_unstable_by_key(|(slot, d)| {
            (self.active(*slot).is_some(), d.main.is_none(), *slot)
        });
        let mut waiting_for_coarse = false;
        for (slot, d) in order {
            let current = self.active(slot).map(|l| l.allocation.tier);
            let coarse = self.coarse(slot);
            let wanted = if current.is_some() { d.level() } else { coarse };
            if self.failed_detail.get(&slot) == Some(&wanted) {
                continue;
            }
            if current.is_some_and(|t| t.level == wanted) {
                self.held.remove(&slot);
                continue;
            }
            if current.is_some() && waiting_for_coarse {
                self.hold(Tier {
                    slot,
                    level: wanted,
                });
                continue;
            }
            let best = (wanted..=coarse)
                .map(|level| Tier { slot, level })
                .find(|t| {
                    let (_, bytes, read) = self.range_size(*t);
                    bytes <= free
                        && read <= self.budgets.read_bytes
                        && self.device_fits(*t)
                        && !self.live.contains_key(t)
                });
            if current.is_none() && best.is_none() {
                // A new room's coarse takes priority over optional detail. The
                // displaced room can immediately use its pinned coarse handle.
                let (_, bytes, read) = self.range_size(Tier {
                    slot,
                    level: coarse,
                });
                if bytes <= self.budgets.gpu_bytes
                    && read <= self.budgets.read_bytes
                    && self.device_fits(Tier {
                        slot,
                        level: coarse,
                    })
                {
                    waiting_for_coarse = true;
                    if let Some(t) = self
                        .live
                        .keys()
                        .rev()
                        .copied()
                        .find(|t| t.level != self.coarse(t.slot))
                    {
                        self.fall_back(t);
                        return;
                    }
                }
            }
            let Some(tier) = best
                .filter(|best| current.is_none_or(|c| c.level < wanted || best.level < c.level))
            else {
                // A tight transient budget can fit a better detail after its
                // predecessor is freed. The pinned coarse covers the gap.
                if let Some(t) = current.filter(|t| t.level != coarse) {
                    let reclaimed = self.live[&t].allocation.bytes;
                    if t.level < wanted
                        || (wanted..t.level).any(|level| {
                            let (_, bytes, read) = self.range_size(Tier { slot, level });
                            bytes <= free + reclaimed
                                && read <= self.budgets.read_bytes
                                && self.device_fits(Tier { slot, level })
                        })
                    {
                        self.fall_back(t);
                        return;
                    }
                }
                self.hold(Tier {
                    slot,
                    level: wanted,
                });
                continue;
            };
            self.held.remove(&slot);
            self.start(tier, wanted);
            return;
        }
    }

    fn fall_back(&mut self, detail: Tier) {
        let old = self.live.remove(&detail).expect("selected detail");
        self.retire(old, "retire");
        self.note_current(detail.slot, "downgrade");
    }

    fn start(&mut self, tier: Tier, wanted: usize) {
        let (range, bytes, bound) = self.range_size(tier);
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let delay = self.delay;
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let asset = &index.meshes[tier.slot];
            let read = {
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.geometry.read").entered();
                match crate::residency::read_range(
                    &vfs,
                    &asset.key,
                    range,
                    asset.byte_len().expect("validated mesh size"),
                    bound,
                ) {
                    Ok(read) => read,
                    Err(e) => return (Err(e), 0),
                }
            };
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.geometry.decode_mesh").entered();
            let geometry = asset
                .decode_lod(tier.level, &read.bytes)
                .map_err(io::Error::other);
            (geometry.map(render_mesh), read.payload_bytes_read)
        });
        self.generation += 1;
        let allocation = Reservation {
            tier,
            generation: self.generation,
            bytes,
        };
        self.job = Some(Job {
            allocation,
            wanted,
            stale: false,
            stage: Stage::Reading(task),
        });
        self.note("request", tier, allocation.generation, None, 0, None);
    }

    pub fn attached(
        &mut self,
        tier: Tier,
        space: &str,
        p: &MeshPlacement,
        mat: AssetId<StandardMaterial>,
    ) {
        let l = &self.live[&tier];
        self.note(
            "attach",
            tier,
            l.allocation.generation,
            Some(l.mesh.id()),
            0,
            Some((space, p, mat)),
        );
    }

    fn note(
        &mut self,
        event: &str,
        tier: Tier,
        generation: u64,
        mesh: Option<AssetId<Mesh>>,
        read: u64,
        attach: Option<(&str, &MeshPlacement, AssetId<StandardMaterial>)>,
    ) {
        if self.trace.is_none() {
            return;
        }
        let (range, bytes, bound) = self.range_size(tier);
        let reserved = self.reserved();
        let demand = self.demand.get(&tier.slot).copied().unwrap_or_default();
        let number = |x: Option<usize>| x.map(|x| x.to_string()).unwrap_or_default();
        let pose = attach
            .map(|(space, p, mat)| {
                let [x, y, z] = p.record.pose.translation;
                let [qx, qy, qz, qw] = p.record.pose.rotation;
                format!(
                    "{space},{},{},{},{x},{y},{z},{qx},{qy},{qz},{qw}",
                    p.record.id,
                    p.record.base,
                    handle_text(mat)
                )
            })
            .unwrap_or_else(|| ",,,,,,,,,,".into());
        if let Err(e) = writeln!(
            self.trace.as_mut().expect("trace exists"),
            "{},{event},{},{generation},{},{},{},{},{},{bytes},{bound},{read},{reserved},{},{},{},{pose}",
            self.frame,
            self.index.meshes[tier.slot].id,
            number(demand.main),
            number(demand.portal),
            tier.level,
            range.start,
            range.end,
            self.budgets.gpu_bytes,
            self.budgets.read_bytes,
            mesh.map(handle_text).unwrap_or_default()
        ) {
            self.trace_error = Some(e);
        }
    }
}

pub(crate) fn handle_text<A: Asset>(id: AssetId<A>) -> String {
    match id {
        AssetId::Index { index, .. } => index.to_bits().to_string(),
        AssetId::Uuid { uuid } => uuid.to_string(),
    }
}

fn projected_level(asset: &MeshAsset, pixels: u32) -> usize {
    let diameter =
        (Vec3::from_array(asset.bounds.max) - Vec3::from_array(asset.bounds.min)).max_element();
    asset
        .lods
        .iter()
        .rposition(|lod| lod.error * pixels as f32 <= diameter)
        .unwrap_or(0)
}

fn render_mesh(geometry: MeshGeometry) -> Mesh {
    let mut positions = Vec::with_capacity(geometry.vertices.len());
    let mut normals = Vec::with_capacity(geometry.vertices.len());
    let mut uv = Vec::with_capacity(geometry.vertices.len());
    for v in geometry.vertices {
        positions.push(v.position);
        normals.push(v.normal);
        uv.push(v.uv);
    }
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uv)
    .with_inserted_indices(Indices::U32(geometry.indices))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Mesh residency schedules VFS work and updates Bevy render handles"
)]
pub fn update(
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut geometry: ResMut<MeshStream>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.geometry").entered();
    geometry.frame += 1;
    if let Err(err) = geometry
        .collect(&stream, &pilot, &surface, window.physical_size())
        .and_then(|()| {
            geometry.reconcile();
            geometry.poll(&mut meshes)
        })
    {
        error!("mesh streaming: {err}");
        exit.write(AppExit::error());
        return;
    }
    geometry.schedule();
    stream.bind_geometry(&mut geometry, &mut commands);
    if let Some(err) = geometry.trace_error.take() {
        error!("mesh trace: {err}");
        exit.write(AppExit::error());
    }
}

pub fn observe_gpu(
    mut world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    device: Res<RenderDevice>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.geometry").entered();
    let mut stream = world.resource_mut::<MeshStream>();
    let limit = device.limits().max_buffer_size;
    if stream.max_buffer_size.replace(limit) != Some(limit)
        && let Err(error) = stream.check_main_budget()
    {
        error!("mesh streaming: {error}");
        world.write_message(AppExit::error());
        return;
    }
    if let Some(Job {
        allocation,
        stage: Stage::Uploading { mesh, ready: false },
        ..
    }) = &stream.job
    {
        let (r, id) = (*allocation, mesh.id());
        if let (Some(render), Some(vertices), Some(indices)) = (
            meshes.get(id),
            allocator.mesh_vertex_slice(&id),
            allocator.mesh_index_slice(&id),
        ) {
            let lod = &stream.index.meshes[r.tier.slot].lods[r.tier.level];
            if render.vertex_count != lod.vertices
                || !matches!(render.buffer_info,RenderMeshBufferInfo::Indexed {count,index_format:IndexFormat::Uint32} if count==lod.indices)
                || vertices.range.end - vertices.range.start < lod.vertices
                || indices.range.end - indices.range.start < lod.indices
            {
                error!("GPU mesh buffers differ from requested LOD");
                world.write_message(AppExit::error());
                return;
            }
            if let Some(Job {
                stage: Stage::Uploading { ready, .. },
                ..
            }) = &mut stream.job
            {
                *ready = true;
            }
            stream.note("gpu_ready", r.tier, r.generation, Some(id), 0, None);
        }
    }
    for i in (0..stream.retired.len()).rev() {
        let (r, id) = stream.retired[i];
        if meshes.get(id).is_none()
            && allocator.mesh_vertex_slice(&id).is_none()
            && allocator.mesh_index_slice(&id).is_none()
        {
            stream.retired.swap_remove(i);
            stream.note("gpu_release", r.tier, r.generation, Some(id), 0, None);
        }
    }
}
