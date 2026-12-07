use super::{
    Buffer, Cell, Cost, Gpu, PageAssets, RetiredSurface, Room, SurfaceMaterial,
    cover::{CoverTile, select_cover},
    in_radius,
};
use crate::{geometry::handle_text, residency::Budgets, stream::Stream};
use bevy::{
    camera::visibility::NoFrustumCulling,
    prelude::*,
    render::{
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use mundus_world::{TerrainLayout, TerrainTile};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_READ_JOBS: usize = 8;
const MAX_UPLOAD_JOBS: usize = 8;
// Level three always splits within eight base pages of the proposal's center.
const MOTION_CENTER_RADIUS: u32 = 8;
mod edit;

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct Ticket {
    edit_epoch: u64,
    digest: Option<[u8; 32]>,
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
    surface: RetiredSurface,
    ticket: Ticket,
    id: AssetId<SurfaceMaterial>,
    confirmed_bytes: u64,
}

enum Stage {
    Reading(Task<super::page::OverviewRead>),
    Uploading {
        buffer: Buffer,
        result: Option<Result<(), String>>,
    },
}

struct Job {
    sample_lease: Option<super::Lease>,
    ticket: Ticket,
    stage: Stage,
    stale: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Detail {
    Root,
    Near,
    Refined,
}

#[derive(Default)]
struct Cut {
    // A confirmed root can replace the entire refined cut under pressure.
    // It owns no draw while dormant. Editing its source invalidates it.
    dormant_root: Option<Allocation>,
    dormant: super::retention::ParkedPages<CoverTile, Allocation>,
    active: BTreeSet<CoverTile>,
    // Only allocator-confirmed meshes enter this map. Common keys keep their handles.
    assets: BTreeMap<CoverTile, Allocation>,
    proposal: Option<Proposal>,
    driver: Option<(Cell, Detail)>,
    motion_eye: Option<Vec2>,
    motion_heading: Option<Vec2>,
    generation: u64,
    published_generation: Option<u64>,
}

struct Proposal {
    keys: BTreeSet<CoverTile>,
    waiting: VecDeque<(CoverTile, Cost)>,
    queued_bytes: u64,
    sample_bytes: u64,
    sample_leases: BTreeMap<CoverTile, super::Lease>,
    admitted: bool,
    held_at: Option<(u64, u64)>,
    oversize: bool,
    last_progress: Option<Instant>,
}

impl Cut {
    fn detail(&self, root: CoverTile, pressure: bool, main: bool, revealing: bool) -> Detail {
        if self.active.is_empty() {
            return Detail::Root;
        }
        if main && (revealing || pressure) {
            return Detail::Near;
        }
        if pressure
            && (self.dormant_root.is_some()
                || self.active.len() == 1 && self.active.contains(&root))
        {
            return Detail::Root;
        }
        Detail::Refined
    }

    fn observe_motion(
        &mut self,
        room: &Room,
        frame: u64,
        read_only: bool,
        revealing: bool,
    ) -> bool {
        let eye = room.eye.filter(|eye| {
            read_only
                && room.main
                && room.allowed
                && (room.ready || revealing)
                && !room.failed
                && !room.source.is_editor()
                && eye.is_finite()
        });
        let previous = std::mem::replace(&mut self.motion_eye, eye);
        let Some((previous, eye)) = previous.zip(eye) else {
            self.motion_heading = None;
            return false;
        };
        let movement = eye - previous;
        let step = room
            .direct_overview_step
            .as_ref()
            .filter(|step| step.frame == frame);
        let Some(step) = step else {
            if movement == Vec2::ZERO {
                return true;
            }
            self.motion_heading = None;
            return false;
        };
        let half_page = room.source.layout.spacing * TerrainLayout::PAGE_CELLS as f32 * 0.5;
        let direct = step.delta.abs().max_element() <= half_page
            && (movement == Vec2::ZERO || (eye == step.proposed && movement == step.delta));
        let continuing = direct
            && self
                .motion_heading
                .is_none_or(|heading| heading.dot(step.delta) > 0.);
        self.motion_heading = direct.then_some(step.delta);
        continuing
    }

    fn can_finish_near(
        &self,
        center: Cell,
        detail: Detail,
        now: Instant,
        stall_timeout: Duration,
    ) -> bool {
        self.driver.is_some_and(|(anchor, proposed)| {
            proposed == detail && in_radius(center, anchor, MOTION_CENTER_RADIUS)
        }) && self.proposal.as_ref().is_some_and(|p| {
            p.admitted
                && (p.last_progress.is_some_and(|progress| {
                    now.saturating_duration_since(progress) <= stall_timeout
                }) || self.complete())
        })
    }

    fn note_progress(&mut self, key: CoverTile, now: Instant) {
        if let Some(p) = &mut self.proposal
            && p.keys.contains(&key)
        {
            p.last_progress = Some(now);
        }
    }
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
        id: Option<AssetId<SurfaceMaterial>>,
        read: u64,
    ) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let tile = t.key.tile;
            let read = if event == "read_unmeasured" {
                String::new()
            } else {
                read.to_string()
            };
            writeln!(
                out,
                "{},{event},{},{},{},{},{},{},{},{},{},{},{read},{},{},{},{},{},,,,,,,,",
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
            write!(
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
            write!(out, ",")?;
            if matches!(event, "publish" | "ownership") {
                write_tile_keys(out, cut.active.iter())?;
                write!(out, ",")?;
                for (i, page) in room.pages.values().filter(|p| p.visible).enumerate() {
                    let [x, z] = page.coarse.request.coord;
                    let separator = if i == 0 { "" } else { "|" };
                    write!(out, "{separator}{x}:{z}")?;
                }
                write!(out, ",")?;
                write_tile_keys(
                    out,
                    cut.assets
                        .iter()
                        .filter(|(_, a)| a.entity.is_some())
                        .map(|(k, _)| k),
                )?;
            } else {
                write!(out, ",,")?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    fn retire(&mut self, allocation: Allocation) -> io::Result<()> {
        let id = allocation.buffer.material.id();
        self.note("retire", &allocation.ticket, Some(id), 0)?;
        self.retired.push(Retired {
            surface: allocation.buffer.retirement(),
            confirmed_bytes: allocation.ticket.cost.gpu,
            ticket: allocation.ticket,
            id,
        });
        Ok(())
    }
}

pub(super) struct Overview {
    pub(super) samples: super::SampleBudget,
    edit_ready: BTreeMap<(Entity, CoverTile), Allocation>,
    edit_failed: BTreeSet<Entity>,
    ledger: Ledger,
    rooms: BTreeMap<Arc<str>, (Entity, Cut)>,
    jobs: Vec<Job>,
    update_time: Instant,
    stall_timeout: Duration,
}

fn write_tile_keys<'a>(
    out: &mut impl Write,
    keys: impl Iterator<Item = &'a CoverTile>,
) -> io::Result<()> {
    for (i, key) in keys.enumerate() {
        let [x, z] = key.tile.coord;
        let separator = if i == 0 { "" } else { "|" };
        write!(
            out,
            "{separator}{}:{x}:{z}:{}",
            key.tile.level, key.stitch_mask
        )?;
    }
    Ok(())
}

fn refined_keys(layout: &mundus_world::TerrainLayout, center: Cell) -> Vec<CoverTile> {
    select_cover(layout, center.map(|v| f64::from(v) + 0.5), 0)
}

fn tile_fields(key: &CoverTile) -> [u32; 4] {
    let [x, z] = key.tile.coord;
    [key.tile.level.into(), x, z, key.stitch_mask.into()]
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartupOverviewState {
    #[default]
    MissingRoom,
    NotApplicable,
    Disabled,
    Pending,
    BudgetHold,
    Unpublished,
    Published,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartupDetail {
    Near,
    #[default]
    Refined,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupOverview {
    pub target_detail: StartupDetail,
    pub overview_state: StartupOverviewState,
    pub generation: Option<u64>,
    pub target: Vec<[u32; 4]>,
    pub active: Vec<[u32; 4]>,
    pub confirmed_owners: usize,
    pub misplaced_near: usize,
    pub overview_gpu_budget: u64,
    pub overview_read_budget: u64,
    pub held_available_bytes: Option<u64>,
    pub held_required_bytes: Option<u64>,
    pub oversize: bool,
}

impl StartupOverview {
    pub(super) fn ready(&self) -> bool {
        match self.overview_state {
            StartupOverviewState::NotApplicable => true,
            StartupOverviewState::Published => {
                self.generation.is_some()
                    && !self.target.is_empty()
                    && self.active == self.target
                    && self.confirmed_owners == self.target.len()
                    && self.misplaced_near == 0
            }
            _ => false,
        }
    }
}

impl Overview {
    pub(super) fn reset_device(&mut self, commands: &mut Commands) -> io::Result<()> {
        for (_, (_, cut)) in std::mem::take(&mut self.rooms) {
            for allocation in cut
                .assets
                .into_values()
                .chain(cut.dormant.into_values())
                .chain(cut.dormant_root)
            {
                if let Some(entity) = allocation.entity {
                    commands.entity(entity).try_despawn();
                }
                self.ledger.retire(allocation)?;
            }
        }
        for allocation in std::mem::take(&mut self.edit_ready).into_values() {
            self.ledger.retire(allocation)?;
        }
        self.edit_failed.clear();
        for mut job in std::mem::take(&mut self.jobs) {
            match job.stage {
                Stage::Reading(_) => {
                    job.stale = true;
                    self.jobs.push(job);
                }
                Stage::Uploading { buffer, result } => {
                    self.ledger.retired.push(Retired {
                        id: buffer.material.id(),
                        surface: buffer.retirement(),
                        confirmed_bytes: if matches!(result, Some(Ok(()))) {
                            job.ticket.cost.gpu
                        } else {
                            0
                        },
                        ticket: job.ticket,
                    });
                }
            }
        }
        self.ledger.reserved = self
            .ledger
            .retired
            .iter()
            .map(|r| r.ticket.cost.gpu)
            .sum::<u64>()
            + self.jobs.iter().map(|j| j.ticket.cost.gpu).sum::<u64>();
        self.ledger.confirmed = self.ledger.retired.iter().map(|r| r.confirmed_bytes).sum();
        self.ledger.reading = self.jobs.iter().map(|j| j.ticket.cost.read).sum();
        Ok(())
    }

    pub(super) fn revoke_retired(&mut self, mut revoke: impl FnMut(&mut RetiredSurface)) {
        for retired in &mut self.ledger.retired {
            revoke(&mut retired.surface);
        }
    }

    #[cfg(feature = "render-debug")]
    pub(super) fn diagnostic_generation(&self, space: &str) -> Option<u64> {
        self.rooms.get(space)?.1.published_generation
    }

    #[cfg(feature = "render-debug")]
    pub(super) fn diagnostic_pages(&self, space: &str, out: &mut Vec<super::diagnostics::Page>) {
        use super::diagnostics::{Address, Page, Residency};
        let Some((_, cut)) = self.rooms.get(space) else { return };
        let resident = cut.assets.values()
            .chain(cut.dormant_root.iter())
            .chain(cut.dormant.values());
        for allocation in resident {
            let ticket = &allocation.ticket;
            let [level, x, z, stitch_mask] = tile_fields(&ticket.key);
            let residency = match allocation.entity {
                Some(entity) => Residency::Bound(entity, true),
                None => Residency::Resident,
            };
            out.push(Page::resident(
                Address { kind: "overview", coord: [x, z], level: Some(level), stitch_mask },
                residency, &allocation.buffer, ticket.generation, ticket.edit_epoch, ticket.cost.gpu,
                ticket.digest,
            ));
        }
    }

    pub(super) fn shadow_witnesses(
        &self,
        space: &str,
        out: &mut Vec<(Entity, AssetId<Mesh>, String)>,
    ) {
        if let Some((_, cut)) = self.rooms.get(space) {
            for key in &cut.active {
                if let Some(a) = cut.assets.get(key)
                    && let Some(entity) = a.entity
                {
                    out.push((
                        entity,
                        a.buffer.geometry.handle.id(),
                        format!(
                            "far:{:?}:{}:{:?}",
                            tile_fields(key),
                            a.ticket.edit_epoch,
                            a.ticket.digest
                        ),
                    ));
                }
            }
        }
    }

    pub(super) fn startup_coverage(
        &self,
        space: &str,
        room: &Room,
        center: Cell,
        required: StartupDetail,
    ) -> StartupOverview {
        let mut status = StartupOverview {
            target_detail: required,
            overview_gpu_budget: self.ledger.budget.gpu_bytes,
            overview_read_budget: self.ledger.budget.read_bytes,
            ..default()
        };
        if !room.source.local() {
            status.overview_state = StartupOverviewState::NotApplicable;
            return status;
        }
        status.target = match required {
            StartupDetail::Near => super::cover::initial_cover(&room.source.layout, center),
            StartupDetail::Refined => refined_keys(&room.source.layout, center),
        }
        .iter()
        .map(tile_fields)
        .collect();
        status.target.sort_unstable();
        if self.ledger.budget.gpu_bytes == 0 {
            status.overview_state = StartupOverviewState::Disabled;
            return status;
        }
        let Some((_, cut)) = self.rooms.get(space).filter(|(root, _)| *root == room.root) else {
            status.overview_state = StartupOverviewState::Pending;
            return status;
        };
        status.generation = cut.published_generation;
        status.active = cut.active.iter().map(tile_fields).collect();
        status.misplaced_near = room
            .pages
            .values()
            .filter(|p| p.visible != cut.near_owns(p.coarse.request.coord))
            .count();
        status.confirmed_owners = cut
            .active
            .iter()
            .filter(|&key| {
                let near = (key.tile.level == 0)
                    .then(|| room.page(key.tile.coord))
                    .flatten();
                cut.assets.get(key).is_some_and(|a| match near {
                    Some(draw) => draw.visible && a.entity.is_none(),
                    None => a.entity.is_some(),
                })
            })
            .count();
        if required == StartupDetail::Near && self.initial_near_visible(space, room, center) {
            if status.target != status.active {
                let mut refined: Vec<_> = refined_keys(&room.source.layout, center)
                    .iter()
                    .map(tile_fields)
                    .collect();
                refined.sort_unstable();
                if refined == status.active {
                    status.target_detail = StartupDetail::Refined;
                    status.target = refined;
                }
            }
            if status.target == status.active && status.generation.is_some() {
                // The independently verified initial cut can remain drawable
                // while an optional far proposal builds. Settled captures still
                // require their complete, fully refined target and no proposal.
                status.overview_state = StartupOverviewState::Published;
                return status;
            }
        }
        status.overview_state = if let Some(p) = &cut.proposal {
            if let Some((available, required)) = p.held_at.filter(|_| !p.admitted) {
                status.held_available_bytes = Some(available);
                status.held_required_bytes = Some(required);
            }
            status.oversize = p.oversize;
            if status.held_available_bytes.is_some() {
                StartupOverviewState::BudgetHold
            } else {
                StartupOverviewState::Pending
            }
        } else if status.target == status.active && status.generation.is_some() {
            StartupOverviewState::Published
        } else {
            StartupOverviewState::Unpublished
        };
        status
    }

    pub(super) fn has_published_cover(&self, space: &str, root: Entity) -> bool {
        self.rooms
            .get(space)
            .is_some_and(|(owner, cut)| *owner == root && !cut.active.is_empty())
    }

    pub(super) fn initial_near_visible(&self, space: &str, room: &Room, center: Cell) -> bool {
        let cut = self
            .rooms
            .get(space)
            .filter(|(root, _)| *root == room.root)
            .map(|(_, cut)| cut);
        room.source.window(center, 1).all(|coord| {
            room.page(coord).is_some_and(|p| p.visible)
                && cut.is_none_or(|cut| cut.near_owns(coord))
        })
    }

    pub(super) fn initial_cover_available(&self, space: &str, room: &Room) -> bool {
        if !room.source.local() || self.ledger.budget.gpu_bytes == 0 {
            return true;
        }
        self.rooms.get(space).is_some_and(|(root, cut)| {
            *root == room.root
                && (!cut.active.is_empty()
                    || cut
                        .proposal
                        .as_ref()
                        .is_none_or(|p| !p.admitted && p.held_at.is_some()))
        })
    }

    pub(super) fn invalidate_dormant(
        &mut self,
        space: &str,
        dirty: &BTreeSet<Cell>,
        depth: u8,
    ) -> io::Result<()> {
        if let Some((_, cut)) = self.rooms.get_mut(space)
            && !cut.dormant.is_empty()
        {
            // An edited base page affects only its ancestor chain and stitch variants.
            for &cell in dirty {
                for level in 0..=depth {
                    let tile = TerrainTile {
                        level,
                        coord: cell.map(|c| c >> level),
                    };
                    for stitch_mask in 0..16 {
                        if let Some(old) = cut.dormant.remove(&CoverTile { tile, stitch_mask }) {
                            self.ledger.retire(old)?;
                        }
                    }
                }
            }
        }
        if let Some(root) = self
            .rooms
            .get_mut(space)
            .and_then(|(_, cut)| cut.dormant_root.take())
        {
            self.ledger.retire(root)?;
        }
        Ok(())
    }

    pub(super) fn new(budget: Budgets, dir: Option<&Path>) -> io::Result<Self> {
        let trace = dir.map(|dir| -> io::Result<_> {
            let mut out = BufWriter::new(File::create(dir.join("terrain_overview.csv"))?);
            writeln!(out, "frame,event,space,view,generation,level,tile_x,tile_z,stitch_mask,material_handle,tile_gpu_bytes,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_confirmed_bytes,read_reserved_bytes,gpu_budget,read_budget,active_tiles,target_tiles,visible_near,visible_overview,resident_near,active_keys,near_keys,overview_keys")?;
            Ok(out)
        }).transpose()?;
        Ok(Self {
            samples: Default::default(),
            edit_ready: default(),
            edit_failed: default(),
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
            update_time: Instant::now(),
            stall_timeout: Duration::from_millis(
                crate::config::DEFAULT_TERRAIN_OVERVIEW_STALL_TIMEOUT_MS.get(),
            ),
        })
    }

    pub(super) fn ray_page_at<'a>(
        &'a self,
        space: &Arc<str>,
        room: &Room,
        coord: Cell,
    ) -> Option<super::ray::TerrainRayPage<'a>> {
        let (root, cut) = self.rooms.get(space)?;
        if *root != room.root {
            return None;
        }
        for level in 0..=room.source.layout.overview_root()?.level {
            let tile = TerrainTile {
                level,
                coord: coord.map(|v| v >> level),
            };
            let start = CoverTile {
                tile,
                stitch_mask: 0,
            };
            let end = CoverTile {
                tile,
                stitch_mask: u8::MAX,
            };
            if let Some(key) = cut.active.range(start..=end).next() {
                let allocation = cut.assets.get(key)?;
                allocation.entity?;
                return Some(super::ray::TerrainRayPage::new(
                    space,
                    room,
                    super::ray::TerrainRayTile::Overview {
                        tile,
                        stitch_mask: key.stitch_mask,
                    },
                    allocation.ticket.generation,
                    allocation.ticket.edit_epoch,
                    &allocation.buffer,
                ));
            }
        }
        None
    }

    pub(super) fn set_stall_timeout(&mut self, timeout: Duration) {
        self.stall_timeout = timeout;
    }

    pub(super) fn settled(&self) -> bool {
        self.jobs.is_empty()
            && self.ledger.retired.is_empty()
            && self.rooms.values().all(|(_, cut)| {
                cut.proposal
                    .as_ref()
                    .is_none_or(|proposal| !proposal.admitted)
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
        now: Instant,
        vfs: &Arc<Vfs>,
        delay: Duration,
        device_limit: u64,
        rooms: &mut BTreeMap<Arc<str>, Room>,
        stream: &mut Stream,
        pages: &mut PageAssets,
        commands: &mut Commands,
        editor: Option<&dyn super::TerrainEditorInput>,
    ) -> io::Result<()> {
        if self.ledger.budget.gpu_bytes == 0 {
            return Ok(());
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.terrain_overview").entered();
        self.ledger.frame = frame;
        self.update_time = now;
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
            for allocation in cut
                .assets
                .into_values()
                .chain(cut.dormant.into_values())
                .chain(cut.dormant_root)
            {
                if allocation.entity.is_some() {
                    self.ledger.note(
                        "hide",
                        &allocation.ticket,
                        Some(allocation.buffer.material.id()),
                        0,
                    )?;
                }
                self.ledger.retire(allocation)?;
            }
            for job in &mut self.jobs {
                job.stale |= job.ticket.root == root;
            }
        }
        // A proposal caches its size check until its target changes. Wait for
        // extraction to report this device's limit before proposing a cut.
        if device_limit == 0 {
            return self.poll(pages);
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
                // The main eye waits for initial terrain cover before displaying the
                // room, while the room's GPU readiness needs that eye's pipelines.
                let bootstrap = room.main && center.is_some() && !room.failed;
                let root_key = CoverTile {
                    tile: room.source.layout.overview_root().expect("local layout"),
                    stitch_mask: 0,
                };
                let revealing =
                    bootstrap && !room.ready && !stream.terrain_revealed(space, room.root);
                let mut pressure = self.samples.pressured() && room.live.revision_committed();
                let continuing = match self.rooms.get_mut(space) {
                    Some((_, cut)) => {
                        let wanted = center
                            .map(|c| (c, cut.detail(root_key, pressure, room.main, revealing)));
                        // Claim reusable members of a new floor before choosing
                        // an undemanded tile to release under pressure.
                        if pressure
                            && cut.driver == wanted
                            && let Some(old) = cut.dormant.pop_oldest()
                        {
                            self.ledger.retire(old)?;
                            pressure = self.samples.pressured();
                        }
                        let continuing =
                            cut.observe_motion(room, frame, editor.is_none(), revealing);
                        let detail = cut.detail(root_key, pressure, room.main, revealing);
                        let driver = center.map(|c| (c, detail));
                        if cut.proposal.is_none()
                            && !room.near_changed
                            && cut.driver == driver
                            && !(center.is_none() && pressure && cut.dormant_root.is_some())
                        {
                            continue;
                        }
                        Some(continuing)
                    }
                    None if !(room.ready || bootstrap) || center.is_none() => continue,
                    None => None,
                };
                let mut cut = self
                    .rooms
                    .remove(space)
                    .map(|(_, cut)| cut)
                    .unwrap_or_default();
                let continuing = continuing.unwrap_or_else(|| {
                    cut.observe_motion(room, frame, editor.is_none(), revealing)
                });
                let mut next_after_publish = None;
                if let Some(center) = center {
                    let detail = cut.detail(root_key, pressure, room.main, revealing);
                    let driver = (center, detail);
                    if cut.driver != Some(driver) {
                        if (detail == Detail::Refined || (detail == Detail::Near && revealing))
                            && continuing
                            && cut.can_finish_near(center, detail, now, self.stall_timeout)
                        {
                            // A progressing startup cover stays useful even
                            // when the eye moves out of its guaranteed core.
                            // Publish it atomically before targeting the next core.
                            next_after_publish = Some((center, detail));
                        } else {
                            self.retarget(space, room, &mut cut, center, detail, device_limit)?;
                        }
                    }
                } else {
                    self.abandon(room.root, &mut cut)?;
                    if pressure && let Some(root) = cut.dormant_root.take() {
                        self.ledger.retire(root)?;
                    }
                    for (key, mut a) in std::mem::take(&mut cut.assets) {
                        if let Some(e) = a.entity.take() {
                            self.ledger
                                .note("hide", &a.ticket, Some(a.buffer.material.id()), 0)?;
                            stream.unbind_coarse(space, e);
                            commands.entity(e).despawn();
                        }
                        if !pressure
                            && key == root_key
                            && self.samples.account.is_some()
                            && room.live.revision_committed()
                        {
                            debug_assert!(cut.dormant_root.is_none());
                            cut.dormant_root = Some(a);
                        } else if !pressure
                            && self.samples.account.is_some()
                            && room.live.revision_committed()
                        {
                            cut.dormant.insert(key, a, frame);
                        } else {
                            self.ledger.retire(a)?;
                        }
                    }
                    if !cut.active.is_empty() {
                        room.near_changed = true;
                    }
                    cut.active.clear();
                    cut.published_generation = None;
                    cut.driver = None;
                }
                let bootstrap_cut = cut
                    .driver
                    .is_some_and(|(_, detail)| detail != Detail::Refined);
                let can_publish = room.ready || (bootstrap && bootstrap_cut);
                if can_publish {
                    self.advance(space, room, &mut cut, vfs, delay, editor)?;
                }
                if can_publish && cut.complete() {
                    let proposal = cut.proposal.take().unwrap();
                    for key in cut.active.difference(&proposal.keys) {
                        let mut a = cut.assets.remove(key).unwrap();
                        if let Some(e) = a.entity.take() {
                            self.ledger
                                .note("hide", &a.ticket, Some(a.buffer.material.id()), 0)?;
                            stream.unbind_coarse(space, e);
                            commands.entity(e).despawn();
                        }
                        if *key == root_key
                            && self.samples.account.is_some()
                            && room.live.revision_committed()
                        {
                            debug_assert!(cut.dormant_root.is_none());
                            cut.dormant_root = Some(a);
                        } else if !pressure
                            && self.samples.account.is_some()
                            && room.live.revision_committed()
                        {
                            cut.dormant.insert(*key, a, frame);
                        } else {
                            self.ledger.retire(a)?;
                        }
                    }
                    cut.active = proposal.keys;
                    cut.published_generation = Some(cut.generation);
                    self.bind_draws(space, room, &mut cut, stream, commands)?;
                    self.ledger.cut_event("publish", space, room, &cut)?;
                    if let Some((center, detail)) = next_after_publish {
                        self.retarget(space, room, &mut cut, center, detail, device_limit)?;
                        self.advance(space, room, &mut cut, vfs, delay, editor)?;
                    }
                } else if room.near_changed && (!cut.active.is_empty() || center.is_none()) {
                    self.bind_draws(space, room, &mut cut, stream, commands)?;
                    self.ledger.cut_event("ownership", space, room, &cut)?;
                }
                room.near_changed = false;
                self.rooms.insert(space.clone(), (room.root, cut));
            }
        }
        self.poll(pages)
    }

    fn retarget(
        &mut self,
        space: &str,
        room: &Room,
        cut: &mut Cut,
        center: Cell,
        detail: Detail,
        device_limit: u64,
    ) -> io::Result<()> {
        if detail == Detail::Root
            && let Some(root) = cut.dormant_root.take()
        {
            cut.assets.insert(root.ticket.key, root);
        }
        cut.driver = Some((center, detail));
        let layout = &room.source.layout;
        let keys = match detail {
            Detail::Near => super::cover::initial_cover(layout, center),
            Detail::Refined => refined_keys(layout, center),
            Detail::Root => vec![CoverTile {
                tile: layout.overview_root().expect("local layout"),
                stitch_mask: 0,
            }],
        };
        self.propose(space, room, cut, keys, device_limit)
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
            job.stale |= job.ticket.root == root && job.ticket.edit_epoch == 0;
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
            if job.ticket.edit_epoch == 0
                && job.ticket.root == room.root
                && !keys.contains(&job.ticket.key)
            {
                job.stale = true;
            }
        }
        if keys == cut.active {
            return Ok(());
        }
        let mut waiting = VecDeque::new();
        let mut queued_bytes = 0;
        let mut oversize = false;
        let mut last_progress = None;
        for &key in &keys {
            if let Some(allocation) = cut.dormant.remove(&key) {
                self.ledger.note(
                    "reuse",
                    &allocation.ticket,
                    Some(allocation.buffer.material.id()),
                    0,
                )?;
                cut.assets.insert(key, allocation);
            }
            if cut.assets.contains_key(&key) {
                continue;
            }
            if self.jobs.iter().any(|j| {
                !j.stale
                    && j.ticket.edit_epoch == 0
                    && j.ticket.root == room.root
                    && j.ticket.key == key
            }) {
                last_progress = Some(self.update_time);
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
            sample_bytes: waiting.iter().map(|(_, cost)| cost.sample_bytes()).sum(),
            sample_leases: default(),
            waiting,
            queued_bytes,
            admitted: false,
            held_at: None,
            oversize,
            last_progress,
        });
        self.ledger.cut_event("target", space, room, cut)
    }

    fn reading_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|job| matches!(job.stage, Stage::Reading(_)))
            .count()
    }

    fn advance(
        &mut self,
        space: &Arc<str>,
        room: &Room,
        cut: &mut Cut,
        vfs: &Arc<Vfs>,
        delay: Duration,
        editor: Option<&dyn super::TerrainEditorInput>,
    ) -> io::Result<()> {
        let Some(p) = &mut cut.proposal else {
            return Ok(());
        };
        if !p.admitted {
            let free = self.ledger.budget.gpu_bytes - self.ledger.reserved;
            if !p.oversize
                && p.queued_bytes <= self.ledger.budget.gpu_bytes
                && p.queued_bytes > free
                && self.ledger.retired.is_empty()
            {
                // The existing terrain-wide policy also includes topology.
                // A parked root must yield to an otherwise affordable cohort.
                if let Some(old) = cut.dormant.pop_oldest().or_else(|| {
                    self.rooms
                        .values_mut()
                        .find_map(|(_, other)| other.dormant.pop_oldest())
                }) {
                    self.ledger.retire(old)?;
                } else if let Some(root) = self
                    .rooms
                    .values_mut()
                    .filter(|(_, other)| other.active.is_empty())
                    .find_map(|(_, other)| other.dormant_root.take())
                    .or_else(|| cut.dormant_root.take())
                {
                    self.ledger.retire(root)?;
                }
            }
            if p.oversize || p.queued_bytes > free {
                let hold = (free, p.queued_bytes);
                if p.held_at.replace(hold) != Some(hold) {
                    self.ledger.cut_event("hold", space, room, cut)?;
                }
                return Ok(());
            }
            match self.samples.reserve_cut(
                p.sample_bytes,
                p.waiting.iter().copied(),
                cut.active.is_empty()
                    || (room.main && cut.driver.is_some_and(|(_, detail)| detail == Detail::Near)),
            ) {
                Ok(leases) => p.sample_leases = leases,
                Err(available) => {
                    if self.samples.denied_by_headroom()
                        && self.ledger.retired.is_empty()
                        && let Some(old) = cut.dormant.pop_oldest().or_else(|| {
                            self.rooms
                                .values_mut()
                                .find_map(|(_, other)| other.dormant.pop_oldest())
                        })
                    {
                        self.ledger.retire(old)?;
                    }
                    let hold = (available, p.sample_bytes);
                    if p.held_at.replace(hold) != Some(hold) {
                        self.ledger.cut_event("hold", space, room, cut)?;
                    }
                    return Ok(());
                }
            }
            self.ledger.reserved += p.queued_bytes;
            p.admitted = true;
        }
        for _ in self.reading_jobs()..MAX_READ_JOBS {
            let Some(&(key, cost)) = p.waiting.front() else {
                break;
            };
            if cost.read > self.ledger.budget.read_bytes - self.ledger.reading {
                break;
            }
            p.waiting.pop_front();
            p.queued_bytes -= cost.gpu;
            let product = super::live::Product::Far(key);
            let snapshot = editor
                .filter(|editor| editor.needs_snapshot(space, product.tile()))
                .map(|editor| room.capture(editor, space, product, true));
            let ticket = Ticket {
                digest: snapshot
                    .as_ref()
                    .and_then(|s| s.as_ref().ok())
                    .map(|s| s.source_hash()),
                edit_epoch: 0,
                space: space.clone(),
                root: room.root,
                generation: cut.generation,
                key,
                cost,
                view: if room.main { "main" } else { "portal" },
            };
            self.spawn(
                ticket,
                room,
                vfs,
                delay,
                snapshot,
                p.sample_leases.remove(&key),
            )?;
            p.last_progress = Some(self.update_time);
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        ticket: Ticket,
        room: &Room,
        vfs: &Arc<Vfs>,
        delay: Duration,
        snapshot: Option<Result<Arc<mundus_world::TerrainGeometrySnapshot>, String>>,
        lease: Option<super::Lease>,
    ) -> io::Result<()> {
        self.ledger.reading += ticket.cost.read;
        self.ledger.note("request", &ticket, None, 0)?;
        let (source, space, vfs, key, cost) = (
            room.source.clone(),
            ticket.space.clone(),
            vfs.clone(),
            ticket.key,
            ticket.cost,
        );
        let appearance = room.appearance.clone();
        let ray_sources = room.ray_sources.clone();
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.terrain_overview").entered();
            source.build_overview(
                &vfs,
                &space,
                (key, cost),
                snapshot,
                appearance.as_deref(),
                ray_sources.as_ref(),
            )
        });
        self.jobs.push(Job {
            sample_lease: lease,
            ticket,
            stage: Stage::Reading(task),
            stale: false,
        });
        Ok(())
    }

    fn poll(&mut self, pages: &mut PageAssets) -> io::Result<()> {
        // Preserve admission order so a newer read cannot repeatedly take a freed upload slot.
        self.reap_uploads()?;
        let uploading = self.jobs.len() - self.reading_jobs();
        let mut upload_slots = MAX_UPLOAD_JOBS - uploading;
        let mut i = 0;
        while i < self.jobs.len() {
            let job = &mut self.jobs[i];
            let Stage::Reading(task) = &mut job.stage else {
                i += 1;
                continue;
            };
            // Keep the task and its read reservation until its output can upload.
            // A stale result can be discarded without an upload slot.
            if upload_slots == 0 && !job.stale {
                i += 1;
                continue;
            }
            let Some((result, read)) = block_on(poll_once(task)) else {
                i += 1;
                continue;
            };
            self.ledger.reading -= job.ticket.cost.read;
            let event = if read.is_some() {
                "read"
            } else {
                "read_unmeasured"
            };
            self.ledger
                .note(event, &job.ticket, None, read.unwrap_or_default())?;
            if !job.stale {
                match result {
                    Ok(built) => {
                        self.ledger.reserved -= job.ticket.cost.gpu - built.bytes;
                        job.ticket.cost.gpu = built.bytes;
                        if job.ticket.edit_epoch == 0
                            && let Some((_, cut)) = self.rooms.get_mut(&job.ticket.space)
                        {
                            cut.note_progress(job.ticket.key, self.update_time);
                        }
                        let buffer =
                            pages.surface(built.surface, built.ray, job.sample_lease.take());
                        self.ledger
                            .note("uploaded", &job.ticket, Some(buffer.material.id()), 0)?;
                        job.stage = Stage::Uploading {
                            buffer,
                            result: None,
                        };
                        upload_slots -= 1;
                        i += 1;
                        continue;
                    }
                    Err(error) => {
                        let ticket = job.ticket.clone();
                        self.fail(&ticket, &error)?;
                    }
                }
            }
            let job = self.jobs.remove(i);
            self.ledger.reserved -= job.ticket.cost.gpu;
            self.ledger.note("discard", &job.ticket, None, 0)?;
        }
        Ok(())
    }

    fn reap_uploads(&mut self) -> io::Result<()> {
        let mut i = 0;
        while i < self.jobs.len() {
            if !matches!(
                self.jobs[i].stage,
                Stage::Uploading {
                    result: Some(_),
                    ..
                }
            ) {
                i += 1;
                continue;
            }
            let job = self.jobs.remove(i);
            let Stage::Uploading {
                buffer,
                result: Some(result),
            } = job.stage
            else {
                unreachable!()
            };
            if let Err(error) = result {
                if !job.stale {
                    self.fail(&job.ticket, &error)?;
                }
                self.ledger.retired.push(Retired {
                    id: buffer.material.id(),
                    surface: buffer.retirement(),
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
            } else if allocation.ticket.edit_epoch != 0 {
                self.edit_ready
                    .insert((allocation.ticket.root, allocation.ticket.key), allocation);
            } else {
                let cut = &mut self
                    .rooms
                    .get_mut(&allocation.ticket.space)
                    .expect("live job")
                    .1;
                cut.note_progress(allocation.ticket.key, self.update_time);
                cut.assets.insert(allocation.ticket.key, allocation);
            }
        }
        Ok(())
    }

    fn fail(&mut self, ticket: &Ticket, error: &str) -> io::Result<()> {
        warn!("overview {} {:?}: {error}", ticket.space, ticket.key);
        self.ledger.note("failed", ticket, None, 0)?;
        if ticket.edit_epoch != 0 {
            self.edit_failed.insert(ticket.root);
            return Ok(());
        }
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
                let buffer = &draw
                    .fine
                    .as_ref()
                    .map_or(&draw.coarse, |f| &f.allocation)
                    .buffers
                    .surface;
                commands
                    .entity(draw.entity)
                    .insert((Visibility::Inherited, stream.terrain_layers(space)));
                if stream.bind_coarse(
                    space,
                    draw.entity,
                    buffer.geometry.handle.id(),
                    buffer.material.id().untyped(),
                ) {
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
                    let entity = commands
                        .spawn((
                            ChildOf(room.root),
                            a.buffer.draw(),
                            Transform::IDENTITY,
                            stream.terrain_layers(space),
                        ))
                        .id();
                    stream.tag_editor_terrain(commands, entity);
                    if stream.bind_coarse(
                        space,
                        entity,
                        a.buffer.geometry.handle.id(),
                        a.buffer.material.id().untyped(),
                    ) {
                        commands.entity(entity).insert(NoFrustumCulling);
                    }
                    a.entity = Some(entity);
                    self.ledger
                        .note("show", &a.ticket, Some(a.buffer.material.id()), 0)?;
                }
                (false, Some(entity)) => {
                    stream.unbind_coarse(space, entity);
                    commands.entity(entity).despawn();
                    a.entity = None;
                    self.ledger
                        .note("hide", &a.ticket, Some(a.buffer.material.id()), 0)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        now: Instant,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        gpu: &Gpu,
        released: &mut Vec<super::Lease>,
    ) -> io::Result<()> {
        for job in &mut self.jobs {
            let Stage::Uploading { buffer, result, .. } = &mut job.stage else {
                continue;
            };
            if result.is_some() {
                continue;
            }
            match buffer.ready(gpu, meshes, allocator) {
                Ok(false) => continue,
                Ok(true) => {
                    self.ledger.confirmed += job.ticket.cost.gpu;
                    self.ledger
                        .note("gpu_ready", &job.ticket, Some(buffer.material.id()), 0)?;
                    if !job.stale
                        && job.ticket.edit_epoch == 0
                        && let Some((_, cut)) = self.rooms.get_mut(&job.ticket.space)
                    {
                        cut.note_progress(job.ticket.key, now);
                    }
                    *result = Some(Ok(()));
                }
                Err(error) => *result = Some(Err(error)),
            }
        }
        for i in (0..self.ledger.retired.len()).rev() {
            let id = self.ledger.retired[i].id;
            if self.ledger.retired[i]
                .surface
                .released(gpu, meshes, allocator)
            {
                let r = self.ledger.retired.swap_remove(i);
                released.extend(r.surface.lease);
                self.ledger.reserved -= r.ticket.cost.gpu;
                self.ledger.confirmed -= r.confirmed_bytes;
                self.ledger.note("gpu_release", &r.ticket, Some(id), 0)?;
            }
        }
        Ok(())
    }
}
