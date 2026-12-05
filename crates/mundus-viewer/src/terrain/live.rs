use super::cover::CoverTile;
use super::*;
use mundus_world::{
    Terrain, TerrainGeometrySnapshot, TerrainSample, TerrainSampleChange, TerrainTile,
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Product {
    Near(Cell, TerrainLod),
    Far(CoverTile),
}

impl Product {
    pub(super) fn tile(self) -> TerrainTile {
        match self {
            Self::Near(coord, _) => TerrainTile { coord, level: 0 },
            Self::Far(key) => key.tile,
        }
    }

    fn capture(
        self,
        layout: &mundus_world::TerrainLayout,
        read: impl FnMut(Cell) -> Option<TerrainSample>,
    ) -> Result<TerrainGeometrySnapshot, String> {
        match self {
            Self::Near(coord, lod) => layout.capture_page(coord, lod, read),
            Self::Far(key) if key.tile.level == 0 => {
                layout.capture_page(key.tile.coord, TerrainLod::Coarse, read)
            }
            Self::Far(key) => layout.capture_tile(key.tile, read),
        }
        .map_err(|e| e.to_string())
    }
    fn fields(self) -> (&'static str, u8, Cell, u8) {
        match self {
            Self::Near(c, TerrainLod::Coarse) => ("coarse", 0, c, 0),
            Self::Near(c, TerrainLod::Fine) => ("fine", 0, c, 0),
            Self::Far(k) => ("overview", k.tile.level, k.tile.coord, k.stitch_mask),
        }
    }
}

impl Room {
    pub(super) fn capture(
        &self,
        editor: &dyn TerrainEditorInput,
        space: &str,
        product: Product,
        committed: bool,
    ) -> Result<Arc<TerrainGeometrySnapshot>, String> {
        let terrain = editor
            .terrain(space)
            .ok_or_else(|| format!("missing editor terrain for {space}"))?;
        product
            .capture(&self.source.layout, |c| {
                if committed {
                    self.live.committed(terrain, c)
                } else {
                    terrain.sample(c)
                }
            })
            .map(Arc::new)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Owner {
    pub material: AssetId<SurfaceMaterial>,
    pub digest: Option<[u8; 32]>,
    pub cost: Cost,
}

struct Plan {
    sample_leases: BTreeMap<Product, super::Lease>,
    verified: BTreeMap<Product, [u8; 32]>,
    owners: BTreeMap<Product, Owner>,
    inspect: VecDeque<Product>,
    changed: BTreeMap<Product, [u8; 32]>,
    queued: BTreeMap<Product, Arc<TerrainGeometrySnapshot>>,
    ready: BTreeSet<Product>,
    admitted: bool,
    hold: Option<&'static str>,
}
impl Plan {
    fn new(owners: BTreeMap<Product, Owner>) -> Self {
        Self {
            sample_leases: Default::default(),
            verified: default(),
            inspect: owners.keys().copied().collect(),
            owners,
            changed: default(),
            queued: default(),
            ready: default(),
            admitted: false,
            hold: None,
        }
    }
    fn queued_bytes(&self) -> (u64, u64) {
        let (mut near, mut far) = (0, 0);
        for k in self.queued.keys() {
            let bytes = self.owners[k].cost.gpu;
            match k {
                Product::Near(..) => near += bytes,
                Product::Far(_) => far += bytes,
            }
        }
        (near, far)
    }
}

#[derive(Default)]
pub(super) struct LiveRoom {
    pub epoch: u64,
    published: u64,
    pub phase: EditPhase,
    discarded: u64,
    before: BTreeMap<Cell, TerrainSample>,
    pub(super) dirty: BTreeSet<TerrainTile>,
    plan: Option<Plan>,
    pub staged: BTreeMap<Cell, Allocation>,
}

impl LiveRoom {
    pub(super) fn reset_device(&mut self) {
        // No previous visual survives replacement. New jobs capture the editor's
        // current authoring snapshot, including edits that were still staged.
        *self = Self {
            published: self.epoch,
            epoch: self.epoch,
            ..default()
        };
    }

    pub(super) fn revision_committed(&self) -> bool {
        self.phase == EditPhase::Idle && self.epoch == self.published
    }

    fn committed(&self, terrain: &Terrain, c: Cell) -> Option<TerrainSample> {
        self.before.get(&c).copied().or_else(|| terrain.sample(c))
    }
    pub(super) fn accepts(&self, r: &Request) -> bool {
        r.edit_epoch != 0
            && r.edit_epoch == self.epoch
            && self.phase == EditPhase::Building
            && self.plan.as_ref().is_some_and(|p| p.admitted)
    }
    pub(super) fn waiting_near(&self) -> bool {
        self.plan
            .as_ref()
            .is_some_and(|p| p.admitted && p.queued.keys().any(|k| matches!(k, Product::Near(..))))
    }
    pub(super) fn status(&self, in_flight: bool) -> edit::TerrainEditStatus {
        edit::TerrainEditStatus {
            epoch: self.epoch,
            published: self.published,
            phase: match self.phase {
                EditPhase::Idle => "idle",
                EditPhase::Building => "building",
                EditPhase::Held => "held",
                EditPhase::Failed => "failed",
            },
            discarded: self.discarded,
            in_flight,
        }
    }
    fn apply(
        &mut self,
        epoch: u64,
        pages: BTreeSet<Cell>,
        changes: Vec<TerrainSampleChange>,
        depth: u8,
    ) {
        for c in changes {
            let previous = *self.before.entry(c.coordinate).or_insert(c.before);
            if previous.same_source(c.after) {
                self.before.remove(&c.coordinate);
            }
        }
        for coord in pages {
            for level in 0..=depth {
                self.dirty.insert(TerrainTile {
                    level,
                    coord: coord.map(|x| x >> level),
                });
            }
        }
        self.epoch = epoch;
        self.phase = EditPhase::Building;
    }
}

struct CaptureBudget<C> {
    time: crate::frame_budget::FrameBudget<C>,
    first_room: Option<Arc<str>>,
}

impl<C: FnMut() -> Instant> CaptureBudget<C> {
    fn new(limit: Duration, now: C) -> Self {
        Self {
            time: crate::frame_budget::FrameBudget::new(limit, now),
            first_room: None,
        }
    }

    fn run<T>(&mut self, room: &Arc<str>, capture: impl FnOnce() -> Option<T>) -> Option<T> {
        let result = self.time.run(capture)?;
        if self.first_room.is_none() {
            self.first_room = Some(room.clone());
        }
        Some(result)
    }
}

fn rotate_capture_rooms(names: &mut [Arc<str>], after: Option<&str>) {
    if let Some(after) = after {
        let next = names.partition_point(|name| name.as_ref() <= after);
        if next != names.len() {
            names.rotate_left(next);
        }
    }
}

pub(super) struct Trace {
    edits: BufWriter<File>,
    captures: Option<BufWriter<File>>,
    capture_path: PathBuf,
}

impl Trace {
    fn capture_update(
        &mut self,
        frame: u64,
        limit: Duration,
        spent: Duration,
        snapshots: usize,
    ) -> io::Result<()> {
        let out = match &mut self.captures {
            Some(out) => out,
            empty @ None => {
                let mut out = BufWriter::new(File::create(&self.capture_path)?);
                writeln!(out, "frame,budget_us,spent_ns,snapshots,overrun_ns")?;
                empty.insert(out)
            }
        };
        writeln!(
            out,
            "{frame},{},{},{snapshots},{}",
            limit.as_micros(),
            spent.as_nanos(),
            spent.saturating_sub(limit).as_nanos()
        )
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.edits.flush()?;
        if let Some(out) = &mut self.captures {
            out.flush()?;
        }
        Ok(())
    }
}

pub(super) fn open_trace(dir: Option<&Path>) -> io::Result<Option<Trace>> {
    dir.map(|dir| {
        let mut edits = BufWriter::new(File::create(dir.join("terrain_live_edit.csv"))?);
        writeln!(edits, "frame,event,space,epoch,published,kind,level,x,z,mask,old_handle,new_handle,source_hash,near_reserved,near_budget,overview_reserved,overview_budget,sample_reads")?;
        Ok(Trace {
            edits,
            captures: None,
            capture_path: dir.join("terrain_live_capture.csv"),
        })
    }).transpose()
}

type ProductEvent = (
    Product,
    AssetId<SurfaceMaterial>,
    Option<AssetId<SurfaceMaterial>>,
    [u8; 32],
);

impl TerrainStream {
    fn live_event(
        &mut self,
        name: &str,
        event: &str,
        item: Option<ProductEvent>,
        reads: usize,
    ) -> io::Result<()> {
        let (far, far_limit) = self.overview_reservation();
        let frame = self.frame();
        let Some(trace) = &mut self.live_trace else {
            return Ok(());
        };
        let out = &mut trace.edits;
        let live = &self.rooms[name].live;
        write!(
            out,
            "{},{event},{name},{},{},",
            frame, live.epoch, live.published
        )?;
        if let Some((k, old, new, hash)) = item {
            let (kind, level, [x, z], mask) = k.fields();
            write!(
                out,
                "{kind},{level},{x},{z},{mask},{},{},",
                handle_text(old),
                new.map(handle_text).unwrap_or_default()
            )?;
            for b in hash {
                write!(out, "{b:02x}")?;
            }
        } else {
            write!(out, ",,,,,,,")?;
        }
        writeln!(
            out,
            ",{},{},{far},{far_limit},{reads}",
            self.reserved, self.budgets.gpu_bytes
        )
    }

    pub(super) fn change_live(
        &mut self,
        name: &str,
        epoch: u64,
        pages: BTreeSet<Cell>,
        samples: Vec<TerrainSampleChange>,
    ) -> io::Result<()> {
        self.cancel_live(name)?;
        self.overview.invalidate_dormant(
            name,
            &pages,
            self.rooms[name]
                .source
                .layout
                .overview_root()
                .expect("local layout")
                .level,
        )?;
        self.invalidate_parked(name, &pages)?;
        let room = self.rooms.get_mut(name).unwrap();
        let fresh = room.pages.is_empty()
            && !self
                .job
                .as_ref()
                .is_some_and(|j| j.request.root == room.root)
            && !self.overview.has_room_content(name, room.root);
        if fresh {
            room.live = LiveRoom {
                epoch,
                published: epoch,
                ..default()
            };
            self.live_event(name, "begin", None, 0)?;
            return self.live_event(name, "commit", None, 0);
        }
        room.live.apply(
            epoch,
            pages,
            samples,
            room.source.layout.overview_root().unwrap().level,
        );
        self.needs_work = true;
        self.live_event(name, "begin", None, 0)
    }

    pub(super) fn cancel_live(&mut self, name: &str) -> io::Result<()> {
        let r = self.rooms.get_mut(name).unwrap();
        if !r.source.is_editor() || !r.source.local() {
            return Ok(());
        }
        let plan = r.live.plan.take();
        let staged = std::mem::take(&mut r.live.staged);
        let mut discarded = staged.len() + self.overview.discard_edit(r.root)?;
        if let Some(job) = &mut self.job
            && !job.stale
            && job.request.root == r.root
            && job.request.edit_epoch != 0
        {
            job.stale = true;
            discarded += 1;
        }
        r.live.discarded += discarded as u64;
        if let Some(p) = plan
            && p.admitted
        {
            let (near, far) = p.queued_bytes();
            self.reserved -= near;
            self.overview.release_edit_queue(far);
        }
        for a in staged.into_values() {
            self.retire(a, "discard")?;
        }
        if discarded > 0 {
            self.live_event(name, "discard", None, 0)?;
        }
        Ok(())
    }

    fn live_owners(&self, name: &str) -> BTreeMap<Product, Owner> {
        let room = &self.rooms[name];
        let mut owners = BTreeMap::new();
        for p in room.pages.values() {
            let coord = p.coarse.request.coord;
            if !room.live.dirty.contains(&TerrainTile { level: 0, coord }) {
                continue;
            }
            for a in std::iter::once(&p.coarse).chain(p.fine.as_ref().map(|f| &f.allocation)) {
                owners.insert(
                    Product::Near(coord, a.request.lod),
                    Owner {
                        material: a.buffers.surface.material.id(),
                        digest: a.request.digest,
                        cost: if a.request.lod == TerrainLod::Coarse {
                            room.source.coarse_cost(coord)
                        } else {
                            a.request.cost
                        },
                    },
                );
            }
        }
        self.overview.edit_owners(name, room, &mut owners);
        owners
    }

    pub(super) fn advance_live(
        &mut self,
        editor: &dyn TerrainEditorInput,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.advance_live_with_clock(editor, stream, commands, Instant::now)
    }

    pub(in crate::terrain) fn advance_live_with_clock(
        &mut self,
        editor: &dyn TerrainEditorInput,
        stream: &mut Stream,
        commands: &mut Commands,
        now: impl FnMut() -> Instant,
    ) -> io::Result<()> {
        let mut captures = CaptureBudget::new(
            Duration::from_micros(self.edit_capture_budget_us.get()),
            now,
        );
        let mut names: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, r)| {
                r.live.epoch != r.live.published
                    && (r.live.phase != EditPhase::Failed || r.live.plan.is_some())
            })
            .map(|(s, _)| s.clone())
            .collect();
        // Rotate past the last first spender even when that room is still editing.
        rotate_capture_rooms(&mut names, self.live_capture_after.as_deref());
        for name in names {
            let room = &self.rooms[&name];
            if room.live.phase == EditPhase::Failed || self.overview.edit_failed(room.root) {
                self.cancel_live(&name)?;
                self.rooms.get_mut(&name).unwrap().live.phase = EditPhase::Failed;
                continue;
            }
            let owners = self.live_owners(&name);
            if room.live.plan.as_ref().is_some_and(|p| p.owners != owners) {
                self.cancel_live(&name)?;
                self.live_event(&name, "replan", None, 0)?;
            }
            let room = self.rooms.get_mut(&name).unwrap();
            let mut plan = room.live.plan.take().unwrap_or_else(|| Plan::new(owners));
            if room.live.before.is_empty() {
                plan.inspect.clear();
            }
            let result =
                self.prepare_live(&name, &mut plan, editor, stream, commands, &mut captures);
            if self.rooms[&name].live.epoch != self.rooms[&name].live.published {
                self.rooms.get_mut(&name).unwrap().live.plan = Some(plan);
            }
            result?;
        }
        if let Some(room) = captures.first_room {
            self.live_capture_after = Some(room);
        }
        if captures.time.completed != 0
            && let Some(trace) = &mut self.live_trace
        {
            trace.capture_update(
                self.frame,
                captures.time.limit,
                captures.time.spent,
                captures.time.completed,
            )?;
        }
        Ok(())
    }

    fn capture_live_product(
        &mut self,
        name: &str,
        plan: &mut Plan,
        terrain: &Terrain,
        memo: &mut HashMap<Cell, Option<TerrainSample>>,
        product: Product,
    ) -> io::Result<bool> {
        let reads = memo.len();
        let snapshot = product.capture(&self.rooms[name].source.layout, |c| {
            *memo.entry(c).or_insert_with(|| terrain.sample(c))
        });
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                warn!("terrain edit {name}: {error}");
                self.rooms.get_mut(name).unwrap().live.phase = EditPhase::Failed;
                self.live_event(name, "failed", None, memo.len() - reads)?;
                return Ok(false);
            }
        };
        let hash = snapshot.source_hash();
        plan.verified.insert(product, hash);
        let Some(&old) = plan.owners.get(&product) else {
            self.live_event(name, "verify_pending", None, memo.len() - reads)?;
            return Ok(true);
        };
        // A cached installed product starts with an authenticated pack receipt.
        // Compare its previous samples only when the first edit touches it.
        let mut previous_reads = 0;
        let current = if let Some(digest) = old.digest {
            digest
        } else {
            let room = &self.rooms[name];
            product
                .capture(&room.source.layout, |c| {
                    previous_reads += 1;
                    room.live.committed(terrain, c)
                })
                .map_err(io::Error::other)?
                .source_hash()
        };
        let event = if current == hash {
            "unchanged"
        } else {
            plan.changed.insert(product, hash);
            if !matches!(product, Product::Near(_, TerrainLod::Fine)) {
                plan.queued.insert(product, Arc::new(snapshot));
            }
            "changed"
        };
        self.live_event(
            name,
            event,
            Some((product, old.material, None, hash)),
            memo.len() - reads + previous_reads,
        )?;
        Ok(true)
    }

    fn prepare_live(
        &mut self,
        name: &Arc<str>,
        p: &mut Plan,
        editor: &dyn TerrainEditorInput,
        stream: &mut Stream,
        commands: &mut Commands,
        captures: &mut CaptureBudget<impl FnMut() -> Instant>,
    ) -> io::Result<()> {
        let Some(terrain) = editor.terrain(name) else {
            return Err(io::Error::other("missing live terrain"));
        };
        // Adjacent products in this room's batch share exact source coordinates.
        let mut memo = HashMap::new();
        let room = &self.rooms[name];
        let mut unpublished = BTreeSet::new();
        if !room.live.before.is_empty() {
            self.overview
                .edit_candidates(name, &room.live.dirty, &mut unpublished);
            if let Some(job) = &self.job
                && !job.stale
                && job.request.edit_epoch == 0
                && job.request.root == room.root
                && room.live.dirty.contains(&TerrainTile {
                    level: 0,
                    coord: job.request.coord,
                })
            {
                unpublished.insert(Product::Near(job.request.coord, job.request.lod));
            }
        }
        p.verified
            .retain(|k, _| p.owners.contains_key(k) || unpublished.contains(k));
        let mut pending = unpublished.iter().copied();
        while let Some(result) = captures.run(name, || {
            let k = p
                .inspect
                .pop_front()
                .or_else(|| pending.find(|k| !p.verified.contains_key(k)))?;
            Some(self.capture_live_product(name, p, terrain, &mut memo, k))
        }) {
            if !result? {
                return Ok(());
            }
        }
        if !p.inspect.is_empty() || unpublished.iter().any(|k| !p.verified.contains_key(k)) {
            return Ok(());
        }
        if !p.admitted {
            let (near, far) = p.queued_bytes();
            let (reserved, budget) = self.overview_reservation();
            let hold = if near > self.budgets.gpu_bytes - self.reserved {
                Some("hold_near")
            } else if far > budget - reserved {
                Some("hold_overview")
            } else {
                None
            };
            if let Some(reason) = hold {
                self.rooms.get_mut(name).unwrap().live.phase = EditPhase::Held;
                if p.hold != hold {
                    self.live_event(name, reason, None, 0)?;
                    p.hold = hold;
                }
                return Ok(());
            }
            let members = p.queued.keys().map(|key| (*key, p.owners[key].cost));
            let total = members.clone().map(|(_, cost)| cost.sample_bytes()).sum();
            let Ok(leases) = self.samples.reserve_cut(total, members, true) else {
                self.rooms.get_mut(name).unwrap().live.phase = EditPhase::Held;
                return Ok(());
            };
            p.sample_leases = leases;
            self.reserved += near;
            self.overview.reserve_edit(far);
            p.admitted = true;
            self.rooms.get_mut(name).unwrap().live.phase = EditPhase::Building;
            self.live_event(name, "reserve", None, 0)?;
        }
        let room = &self.rooms[name];
        if self.job.is_none()
            && let Some(k @ Product::Near(coord, _)) = p
                .queued
                .keys()
                .find(|k| matches!(k, Product::Near(..)))
                .copied()
        {
            let mut r = room.page(coord).unwrap().coarse.request.clone();
            r.cost = p.owners[&k].cost;
            r.edit_epoch = room.live.epoch;
            r.view = if room.main { "main" } else { "portal" };
            self.start_snapshot(
                r,
                Some(Ok(p.queued.remove(&k).unwrap())),
                p.sample_leases.remove(&k),
            )?;
        }
        let room = &self.rooms[name];
        if self.overview.has_worker_slot()
            && let Some(k @ Product::Far(key)) = p
                .queued
                .keys()
                .find(|k| matches!(k, Product::Far(_)))
                .copied()
        {
            self.overview.start_edit(
                name,
                room,
                key,
                p.queued.remove(&k).unwrap(),
                &self.vfs,
                self.delay,
                p.sample_leases.remove(&k),
            )?;
        }
        for (&k, &hash) in &p.changed {
            if p.ready.contains(&k) {
                continue;
            }
            let room = &self.rooms[name];
            let id = match k {
                Product::Near(_, TerrainLod::Fine) => {
                    p.ready.insert(k);
                    continue;
                }
                Product::Near(c, TerrainLod::Coarse) => room
                    .live
                    .staged
                    .get(&c)
                    .map(|a| a.buffers.surface.material.id()),
                Product::Far(key) => self.overview.staged_edit(room.root, key),
            };
            if let Some(id) = id {
                p.ready.insert(k);
                self.live_event(
                    name,
                    "gpu_ready",
                    Some((k, p.owners[&k].material, Some(id), hash)),
                    0,
                )?;
            }
        }
        if p.ready.len() == p.changed.len() {
            self.publish_live(name, p, stream, commands)?;
        }
        Ok(())
    }

    fn publish_live(
        &mut self,
        name: &Arc<str>,
        p: &Plan,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        // All owner handles were revalidated in this Update. No ECS extraction can interleave.
        let root = self.rooms[name].root;
        for (&k, &hash) in &p.changed {
            let old = p.owners[&k].material;
            let new = match k {
                Product::Near(coord, TerrainLod::Fine) => {
                    let i = self.rooms[name].source.index(coord).unwrap();
                    self.downgrade(name, i, stream, commands)?;
                    self.rooms[name].pages[&i]
                        .coarse
                        .buffers
                        .surface
                        .material
                        .id()
                }
                Product::Near(coord, TerrainLod::Coarse) => {
                    let r = self.rooms.get_mut(name).unwrap();
                    let a = r.live.staged.remove(&coord).unwrap();
                    let id = a.buffers.surface.material.id();
                    let page = r.pages.get_mut(&r.source.index(coord).unwrap()).unwrap();
                    if page.fine.is_none() {
                        commands
                            .entity(page.entity)
                            .insert(a.buffers.surface.draw());
                        if page.visible {
                            a.buffers.surface.rebind(name, page.entity, stream);
                        }
                    }
                    let mut old = std::mem::replace(&mut page.coarse, a);
                    old.request.edit_epoch = r.live.epoch;
                    let published = page.coarse.request.clone();
                    self.retire(old, "edit_retire")?;
                    self.note("edit_publish", &published, Some(id), 0, default())?;
                    id
                }
                Product::Far(key) => {
                    let id = self.overview.staged_edit(root, key).unwrap();
                    self.overview
                        .replace_edit(name, root, key, stream, commands)?;
                    debug_assert!(
                        self.overview_binding(name, key.tile)
                            .is_none_or(|(_, mesh, mask)| mesh == id && mask == key.stitch_mask)
                    );
                    id
                }
            };
            self.live_event(name, "replace", Some((k, old, Some(new), hash)), 0)?;
        }
        let room = self.rooms.get_mut(name).unwrap();
        if let Some(job) = &mut self.job
            && job.request.root == root
            && p.verified
                .get(&Product::Near(job.request.coord, job.request.lod))
                .is_some_and(|&digest| Some(digest) != job.request.digest)
        {
            job.stale = true;
        }
        self.overview.invalidate_topology(name, &p.verified)?;
        room.live.before.clear();
        room.live.dirty.clear();
        room.live.published = room.live.epoch;
        room.live.phase = EditPhase::Idle;
        self.needs_work = true;
        self.live_event(name, "commit", None, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_queue(
        budget: &mut CaptureBudget<impl FnMut() -> Instant>,
        name: &Arc<str>,
        queue: &mut VecDeque<u64>,
        now: &std::cell::Cell<Instant>,
    ) {
        while budget
            .run(name, || {
                let cost = Duration::from_micros(queue.pop_front()?);
                now.set(now.get() + cost);
                Some(())
            })
            .is_some()
        {}
    }

    #[test]
    fn capture_budget_is_shared_across_room_batches_and_resets_each_update() {
        let now = std::cell::Cell::new(Instant::now());
        let clock = || now.get();
        let limit = Duration::from_micros(1_000);
        let yard: Arc<str> = "yard".into();
        let field: Arc<str> = "field".into();
        let mut yard_queue = VecDeque::from([200, 200]);
        let mut field_queue = VecDeque::from([200, 500, 10, 10]);
        let mut visit = |budget: &mut CaptureBudget<_>| {
            capture_queue(budget, &yard, &mut yard_queue, &now);
            capture_queue(budget, &field, &mut field_queue, &now);
        };

        let mut first = CaptureBudget::new(limit, clock);
        visit(&mut first);
        assert_eq!(
            (first.time.completed, first.time.spent.as_micros()),
            (4, 1_100)
        );

        let mut second = CaptureBudget::new(limit, clock);
        visit(&mut second);
        assert_eq!(
            (second.time.completed, second.time.spent.as_micros()),
            (2, 20)
        );

        let mut third = CaptureBudget::new(limit, clock);
        visit(&mut third);
        assert_eq!((third.time.completed, third.time.spent.as_micros()), (0, 0));
    }

    #[test]
    fn busy_earlier_room_cannot_starve_later_capture_order() {
        let now = std::cell::Cell::new(Instant::now());
        let limit = Duration::from_micros(1_000);
        let mut queues = BTreeMap::from([
            (Arc::<str>::from("east"), VecDeque::from([1_100])),
            (Arc::<str>::from("west"), VecDeque::from([1_100, 1_100])),
        ]);
        let mut after = None;
        for expected in ["east", "west", "east", "west"] {
            queues.get_mut("east").unwrap().push_back(1_100);
            let mut names: Vec<_> = queues.keys().cloned().collect();
            rotate_capture_rooms(&mut names, after.as_deref());
            let mut budget = CaptureBudget::new(limit, || now.get());
            for name in names {
                capture_queue(&mut budget, &name, queues.get_mut(&name).unwrap(), &now);
            }
            assert_eq!(budget.time.completed, 1);
            assert_eq!(budget.first_room.as_deref(), Some(expected));
            after = budget.first_room;
        }
        assert!(!queues["east"].is_empty());
        assert!(queues["west"].is_empty());

        let mut names = [Arc::<str>::from("east"), Arc::<str>::from("yonder")];
        rotate_capture_rooms(&mut names, after.as_deref());
        assert_eq!(names[0].as_ref(), "yonder");
    }
}
