use super::*;

/// Only the current cooked main room may own inactive coarse surfaces.
#[derive(Default)]
pub(super) struct RetainedCoarse {
    pub(super) limit: u64,
    pub(super) bytes: u64,
    owner: Option<(Arc<str>, Entity, u64, Weak<PageSource>)>,
    pages: BTreeMap<Cell, (u64, Allocation)>,
    oldest: BTreeSet<(u64, Cell)>,
    sequence: u64,
    pub(super) flushing: bool,
}

impl RetainedCoarse {
    pub(super) fn same_owner(&self, room: &Room) -> bool {
        self.owner.as_ref().is_some_and(|(_, root, rev, source)| {
            *root == room.root
                && *rev == room.revision
                && source.ptr_eq(&Arc::downgrade(&room.source))
        })
    }

    pub(super) fn current(&self, rooms: &BTreeMap<Arc<str>, Room>, stream: &Stream) -> bool {
        self.owner.as_ref().is_none_or(|(name, _, _, _)| {
            rooms.get(name).is_some_and(|room| {
                room.main
                    && room.allowed
                    && !room.failed
                    && room.edits.pristine()
                    && self.same_owner(room)
                    && !stream.terrain_changes.contains_key(name.as_ref())
                    && stream.owns_terrain(name, room.root, room.revision, &room.source)
            })
        })
    }

    fn victim(&self, rooms: &BTreeMap<Arc<str>, Room>) -> Option<Cell> {
        // At most two 3x3 cores can be protected. Other entries stay in LRU order.
        let cores = self
            .owner
            .as_ref()
            .and_then(|(name, ..)| rooms.get(name))
            .map(|r| r.cores);
        self.oldest.iter().find_map(|&(_, coord)| {
            (self.flushing || !cores.is_some_and(|c| c.contains(coord))).then_some(coord)
        })
    }

    fn remove(&mut self, coord: Cell) -> Allocation {
        let (sequence, a) = self.pages.remove(&coord).expect("retained coarse page");
        self.oldest.remove(&(sequence, coord));
        self.bytes -= a.request.cost.gpu;
        if self.pages.is_empty() {
            self.owner = None;
            self.flushing = false;
        }
        a
    }
}

impl TerrainStream {
    pub(crate) fn with_retained_coarse_bytes(mut self, bytes: u64) -> Self {
        self.retained_coarse.limit = bytes.min(self.budgets.gpu_bytes);
        self
    }

    pub(super) fn cache_hit(&self, room: &Room, coord: Cell) -> bool {
        room.main
            && room.allowed
            && !room.failed
            && room.edits.pristine()
            && !self.retained_coarse.flushing
            && self.retained_coarse.same_owner(room)
            && self.retained_coarse.pages.contains_key(&coord)
    }

    pub(super) fn release_idle_coarse(&mut self) -> io::Result<bool> {
        let Some(coord) = self.retained_coarse.victim(&self.rooms) else {
            return Ok(false);
        };
        let a = self.retained_coarse.remove(coord);
        self.retire(a, "retire_retained")?;
        Ok(true)
    }

    pub(super) fn reclaim_idle_for(
        &mut self,
        required_free: u64,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> io::Result<()> {
        if self.retained_coarse.bytes == 0
            || required_free > self.budgets.gpu_bytes
            || self.retired.len() >= RETIREMENT_BACKLOG
        {
            return Ok(());
        }
        let pending: u64 = self.retired.iter().map(|r| r.request.cost.gpu).sum();
        let free_after_release = self.budgets.gpu_bytes - self.reserved + pending;
        self.drain_idle_coarse(required_free.saturating_sub(free_after_release), budget)
    }

    pub(super) fn drain_idle_coarse(
        &mut self,
        bytes: u64,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> io::Result<()> {
        let target = self.retained_coarse.bytes.saturating_sub(bytes);
        while self.retained_coarse.bytes > target && self.retired.len() < RETIREMENT_BACKLOG {
            let Some(step) = budget.run(|| Some(self.release_idle_coarse())) else {
                self.needs_work = true;
                break;
            };
            if !step? {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn retain_or_retire_coarse(
        &mut self,
        a: Allocation,
        stream: &Stream,
    ) -> io::Result<()> {
        let r = &a.request;
        let room = &self.rooms[&r.space];
        let cache = &self.retained_coarse;
        if r.cost.gpu > cache.limit
            || r.edit_epoch != 0
            || !room.edits.pristine()
            || !room.main
            || !room.allowed
            || room.failed
            || !room.source.is_cooked()
            || !room.source.local()
            || cache.flushing
            || room.root != r.root
            || room.revision != r.revision
            || !stream.owns_terrain(&r.space, r.root, r.revision, &room.source)
            || stream.terrain_changes.contains_key(r.space.as_ref())
            || (cache.owner.is_some() && !cache.same_owner(room))
        {
            return self.retire(a, "retire");
        }
        let source = Arc::downgrade(&room.source);
        // One charged eviction can replace one LRU entry. If several would be required,
        // retire the outgoing draw normally and leave the existing inactive set intact.
        let shortage = self
            .retained_coarse
            .bytes
            .saturating_sub(self.retained_coarse.limit - r.cost.gpu);
        if shortage > 0 {
            let victim = self
                .retained_coarse
                .victim(&self.rooms)
                .filter(|coord| self.retained_coarse.pages[coord].1.request.cost.gpu >= shortage);
            let Some(coord) = victim else {
                return self.retire(a, "retire");
            };
            let old = self.retained_coarse.remove(coord);
            self.retire(old, "retire_retained")?;
        }
        self.retained_coarse.bytes += r.cost.gpu;
        let evidence = self.note(
            "retain",
            r,
            Some(a.buffers.surface.material.id()),
            0,
            a.buffers.counts,
        );
        let cache = &mut self.retained_coarse;
        cache
            .owner
            .get_or_insert_with(|| (r.space.clone(), r.root, r.revision, source));
        cache.sequence += 1;
        cache.oldest.insert((cache.sequence, r.coord));
        let previous = cache.pages.insert(r.coord, (cache.sequence, a));
        debug_assert!(previous.is_none());
        evidence
    }

    pub(super) fn attach_cached(
        &mut self,
        coord: Cell,
        stream: &mut Stream,
        commands: &mut Commands,
        early: bool,
    ) -> io::Result<()> {
        let a = self.retained_coarse.remove(coord);
        self.needs_work = true;
        self.attach_page(a, stream, commands, early)
    }

    pub(super) fn serve_cached(
        &mut self,
        r: &Request,
        stream: &mut Stream,
        commands: &mut Commands,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> io::Result<Option<bool>> {
        let room = &self.rooms[&r.space];
        if !self.cache_hit(room, r.coord)
            || stream.terrain_changes.contains_key(r.space.as_ref())
            || !stream.owns_terrain(&r.space, r.root, r.revision, &room.source)
        {
            return Ok(None);
        }
        let Some(done) = budget.run(|| Some(self.attach_cached(r.coord, stream, commands, false)))
        else {
            self.needs_work = true;
            return Ok(Some(false));
        };
        done?;
        Ok(Some(true))
    }
}
