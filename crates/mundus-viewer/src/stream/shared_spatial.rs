use super::*;
use crate::frame_budget::FrameBudget;
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Revision {
    view: u64,
    placements: u64,
    palette: u64,
    shadow: u64,
}

#[derive(Default)]
pub(super) struct Scan {
    room: Option<Entity>,
    cursor: Cursor,
    started: Option<Revision>,
    finished: Option<Revision>,
    palette: u64,
}

impl Scan {
    pub(super) fn palette_changed(&mut self) {
        self.palette += 1;
    }

    fn set_room(&mut self, room: Option<Entity>) {
        if self.room != room {
            self.room = room;
            self.cursor = Cursor::default();
            self.started = None;
            self.finished = None;
        }
    }
}

#[derive(Default)]
struct Cursor {
    page: Option<PlacementPageId>,
    slot: usize,
    draw: usize,
}

impl Cursor {
    fn next_page(&mut self, room: &Resident) -> bool {
        self.page = room.pages.as_ref().and_then(|pages| match self.page {
            None => pages.resident.first_key_value().map(|(&id, _)| id),
            Some(page) => pages
                .resident
                .range((Excluded(page), Unbounded))
                .next()
                .map(|(&id, _)| id),
        });
        self.slot = 0;
        self.draw = 0;
        self.page.is_some()
    }

    fn next_group(&mut self, slot: usize) {
        self.slot = slot + 1;
        self.draw = 0;
    }
}

#[derive(Default)]
pub(super) struct ScanStats {
    pub(super) steps: usize,
    pub(super) bindings: usize,
    ecs: Duration,
}

pub(crate) fn apply_shared_spatial_lods(world: &mut World) {
    let view = world.resource::<PlacementDemand>().revision;
    let result = world.resource_scope(|world, mut meshes: Mut<MeshStream>| {
        world.resource_scope(|world, mut stream: Mut<Stream>| {
            stream.scan_shared_spatial(&mut meshes, view, world, Instant::now)
        })
    });
    if let Err(error) = result {
        error!("binding shared spatial LODs: {error}");
        world.write_message(AppExit::error());
    }
}

impl Stream {
    pub(super) fn scan_shared_spatial(
        &mut self,
        geometry: &mut MeshStream,
        view: u64,
        world: &mut World,
        clock: impl FnMut() -> Instant,
    ) -> io::Result<ScanStats> {
        let Some((root, shadow, allowance)) = geometry.shared_spatial_scope() else {
            self.shared_spatial.set_room(None);
            return Ok(ScanStats::default());
        };
        let scan = &mut self.shared_spatial;
        scan.set_room(Some(root));
        let revision = Revision {
            view,
            placements: self.placement_revision,
            palette: scan.palette,
            shadow,
        };
        if scan.finished == Some(revision) {
            return Ok(ScanStats::default());
        }
        let Some((name, room)) = self.resident.iter_mut().find(|(_, room)| room.root == root)
        else {
            scan.set_room(None);
            return Ok(ScanStats::default());
        };

        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.shared_spatial").entered();
        let started = Instant::now();
        scan.started.get_or_insert(revision);
        let mut budget = FrameBudget::new(allowance, clock);
        let mut stats = ScanStats::default();
        while let Some(result) = budget.run(|| {
            Some(scan.cursor.step(
                name,
                room,
                geometry,
                world,
                &mut self.draw_lod_trace,
                &mut stats,
            ))
        }) {
            if !result? {
                scan.finished = (scan.started.take() == Some(revision)).then_some(revision);
                scan.cursor = Cursor::default();
                break;
            }
        }
        stats.steps = budget.completed;
        let flush_started = Instant::now();
        if stats.bindings != 0
            && let Some(trace) = &mut self.draw_lod_trace
        {
            trace.flush()?;
        }
        debug!(
            mesh_frame = geometry.frame(),
            steps = stats.steps,
            bindings = stats.bindings,
            allowance_ns = %allowance.as_nanos(),
            work_ns = %budget.spent.as_nanos(),
            ecs_ns = %stats.ecs.as_nanos(),
            receipt_flush_ns = %flush_started.elapsed().as_nanos(),
            stage_ns = %started.elapsed().as_nanos(),
            "shared spatial LOD work"
        );
        Ok(stats)
    }
}

impl Cursor {
    // One charged step visits one draw or advances beyond one group or draw set.
    // View and palette revisions never reset traversal while a room is resident.
    fn step(
        &mut self,
        name: &str,
        room: &mut Resident,
        geometry: &mut MeshStream,
        world: &mut World,
        trace: &mut Option<DrawLodTrace>,
        stats: &mut ScanStats,
    ) -> io::Result<bool> {
        let owner = room.root;
        let draws = match self.page {
            None => Some(&mut room.placements),
            Some(id) => room
                .pages
                .as_mut()
                .and_then(|pages| pages.resident.get_mut(&id))
                .map(|page| &mut page.draws),
        };
        let Some(draws) = draws else {
            return Ok(self.next_page(room));
        };
        let Some((&slot, group)) = draws.mesh_groups.range_mut(self.slot..).next() else {
            return Ok(self.next_page(room));
        };
        if self.slot != slot {
            self.slot = slot;
            self.draw = 0;
        }
        let Some(shared) = geometry
            .shared_spatial_tier(slot, owner)
            .filter(|_| self.draw < group.spatial_count)
        else {
            self.next_group(slot);
            return Ok(true);
        };

        let draw = group.draws[self.draw];
        self.draw += 1;
        if self.draw == group.spatial_count {
            self.next_group(slot);
        }
        let lod = draws
            .static_draws
            .lod(draw)
            .expect("published spatial batch");
        let choices = geometry.spatial_lods(slot);
        let Some(base) = choices.choose(lod.pixels) else {
            return Ok(true);
        };
        let Some(preferred) = choices.prefer_shared(base, lod.pixels, Some(shared)) else {
            return Ok(true);
        };
        let (entity, current, _) = &mut draws.assets[draw];
        if *current != Some(base.1) {
            // Already shared or the mandatory binding hasn't caught up.
            return Ok(true);
        }

        // Only an exact physical base can be replaced. No provisional cache
        // update survives a missing entity or an invalidated mesh handle.
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.shared_mesh_ecs_apply").entered();
        let began = Instant::now();
        let Some(mut physical) = world.get_mut::<Mesh3d>(*entity) else {
            stats.ecs += began.elapsed();
            return Ok(true);
        };
        if physical.id() != base.1 {
            stats.ecs += began.elapsed();
            return Ok(true);
        }
        stats.ecs += began.elapsed();
        let Some(mesh) = geometry.bind_shared_spatial(owner, preferred, name, lod.members.len())
        else {
            return Ok(true);
        };
        let began = Instant::now();
        physical.0 = mesh;
        stats.ecs += began.elapsed();

        *current = Some(preferred.1);
        group.shared_mesh = Some(preferred.1);
        group.shared_draws.insert(draw);
        if let Some(trace) = trace {
            trace.bind(
                geometry,
                name,
                draws.root,
                draw,
                slot,
                preferred.0.level,
                preferred.1,
                lod.members.len(),
            )?;
        }
        stats.bindings += 1;
        Ok(true)
    }
}
