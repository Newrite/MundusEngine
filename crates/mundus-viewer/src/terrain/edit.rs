use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub(super) enum EditPhase {
    #[default]
    Idle,
    Building,
    Held,
    Failed,
}

#[derive(Default)]
pub(super) struct Edits {
    epoch: u64,
    published: u64,
    discarded: u64,
    pub(super) phase: EditPhase,
    // A page moves to staged only after render-world confirmation.
    remaining: BTreeSet<[u32; 2]>,
    remaining_gpu: u64,
    sample_leases: BTreeMap<Cell, Lease>,
    pub(super) staged: BTreeMap<[u32; 2], Allocation>,
}

impl Edits {
    pub(super) fn reset_device(&mut self) {
        *self = Self {
            published: self.epoch,
            epoch: self.epoch,
            ..default()
        };
    }

    pub(super) fn contains(&self, coord: [u32; 2]) -> bool {
        self.remaining.contains(&coord) || self.staged.contains_key(&coord)
    }

    pub(super) fn accepts(&self, r: &Request) -> bool {
        self.epoch == r.edit_epoch
            && self.phase == EditPhase::Building
            && self.remaining.contains(&r.coord)
    }

    pub(super) fn pending(&self) -> bool {
        self.phase != EditPhase::Idle
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TerrainEditStatus {
    pub epoch: u64,
    pub published: u64,
    pub phase: &'static str,
    pub discarded: u64,
    pub in_flight: bool,
}

impl TerrainStream {
    pub fn edit_status(&self, space: &str) -> Option<TerrainEditStatus> {
        let room = self.rooms.get(space)?;
        if room.source.local() && room.source.is_editor() {
            return Some(room.live.status(
                self.job.as_ref().is_some_and(|j| {
                    !j.stale && j.request.root == room.root && j.request.edit_epoch != 0
                }) || self.overview.edit_inflight(room.root),
            ));
        }
        let e = &room.edits;
        Some(TerrainEditStatus {
            epoch: e.epoch,
            published: e.published,
            discarded: e.discarded,
            phase: match e.phase {
                EditPhase::Idle => "idle",
                EditPhase::Building => "building",
                EditPhase::Held => "held",
                EditPhase::Failed => "failed",
            },
            in_flight: self.job.as_ref().is_some_and(|j| {
                !j.stale
                    && j.request.root == room.root
                    && j.request.edit_epoch != 0
                    && e.accepts(&j.request)
            }),
        })
    }

    pub fn coarse_binding(&self, space: &str, coord: [u32; 2]) -> Option<AssetId<SurfaceMaterial>> {
        Some(
            self.rooms
                .get(space)?
                .page(coord)?
                .coarse
                .buffers
                .surface
                .material
                .id(),
        )
    }

    pub fn reservation(&self) -> (u64, u64) {
        (self.reserved, self.budgets.gpu_bytes)
    }

    pub(super) fn changed(
        &mut self,
        name: &str,
        epoch: u64,
        mut dirty: BTreeSet<[u32; 2]>,
    ) -> io::Result<()> {
        let Some(room) = self.rooms.get_mut(name) else {
            return Ok(());
        };
        if let Some(job) = &mut self.job
            && job.request.root == room.root
            && (job.request.edit_epoch != 0 || dirty.contains(&job.request.coord))
        {
            job.stale = true;
        }
        if let Some(bootstrap) = &mut room.bootstrap {
            let stale = dirty
                .into_iter()
                .filter_map(|coord| room.source.index(coord))
                .filter_map(|i| bootstrap.invalidate(i))
                .collect::<Vec<_>>();
            room.edits.discarded += stale.len() as u64;
            room.edits.epoch = epoch;
            self.needs_work = true;
            for a in stale {
                self.retire(a, "discard")?;
            }
            return Ok(());
        }
        dirty.retain(|coord| room.page(*coord).is_some());
        dirty.append(&mut room.edits.remaining);
        room.edits.sample_leases.clear();
        let staged = std::mem::take(&mut room.edits.staged);
        dirty.extend(staged.keys().copied());
        room.edits.discarded += staged.len() as u64;
        room.edits.epoch = epoch;
        room.edits.phase = if dirty.is_empty() {
            EditPhase::Idle
        } else {
            EditPhase::Building
        };
        room.edits.remaining_gpu = dirty
            .iter()
            .map(|coord| room.source.coarse_cost(*coord).gpu)
            .sum();
        room.edits.remaining = dirty;
        self.needs_work = true;
        for a in staged.into_values() {
            self.retire(a, "discard")?;
        }
        self.trace_edit_group(name, "edit_dirty")
    }

    fn trace_edit_group(&mut self, name: &str, event: &str) -> io::Result<()> {
        if self.trace.is_none() {
            return Ok(());
        }
        let room = &self.rooms[name];
        let rows: Vec<_> = room
            .edits
            .remaining
            .iter()
            .chain(room.edits.staged.keys())
            .map(|coord| {
                let coarse = &room.page(*coord).expect("dirty resident page").coarse;
                let mut r = coarse.request.clone();
                r.edit_epoch = room.edits.epoch;
                (r, coarse.buffers.surface.material.id())
            })
            .collect();
        for (r, id) in rows {
            self.note(event, &r, Some(id), 0, default())?;
        }
        Ok(())
    }

    pub(super) fn published_bootstrap(&mut self, name: &str) {
        let e = &mut self.rooms.get_mut(name).expect("editing room").edits;
        e.published = e.epoch;
    }

    pub(super) fn record_discard(&mut self, r: &Request) {
        if let Some(room) = self.rooms.get_mut(&r.space)
            && room.root == r.root
            && (r.edit_epoch != 0 || room.edits.contains(r.coord) || room.bootstrap.is_some())
        {
            room.edits.discarded += 1;
        }
    }

    // All these pages are still bound to their previous confirmed allocation.
    pub(super) fn release_staged(&mut self, name: &str) -> io::Result<()> {
        let room = self.rooms.get_mut(name).expect("editing room");
        room.edits.sample_leases.clear();
        let staged = std::mem::take(&mut room.edits.staged);
        for &coord in staged.keys() {
            room.edits.remaining.insert(coord);
            room.edits.remaining_gpu += room.source.coarse_cost(coord).gpu;
        }
        room.edits.discarded += staged.len() as u64;
        for a in staged.into_values() {
            self.retire(a, "discard")?;
        }
        Ok(())
    }

    pub(super) fn fail_edit(&mut self, name: &str) -> io::Result<()> {
        self.rooms.get_mut(name).expect("editing room").edits.phase = EditPhase::Failed;
        self.release_staged(name)
    }

    pub(super) fn forget_edit_page(&mut self, name: &str, coord: [u32; 2]) -> io::Result<()> {
        let room = self.rooms.get_mut(name).expect("editing room");
        let e = &mut room.edits;
        e.sample_leases.remove(&coord);
        if e.remaining.remove(&coord) {
            e.remaining_gpu -= room.source.coarse_cost(coord).gpu;
        }
        let staged = e.staged.remove(&coord);
        if e.remaining.is_empty() && e.staged.is_empty() {
            e.phase = EditPhase::Idle;
        }
        if let Some(a) = staged {
            self.retire(a, "discard")?;
        }
        Ok(())
    }

    pub(super) fn schedule_edits(
        &mut self,
        order: &[Arc<str>],
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
        editor: Option<&dyn TerrainEditorInput>,
    ) -> io::Result<bool> {
        for name in order {
            let room = &self.rooms[name];
            if !room.allowed || room.edits.phase == EditPhase::Failed {
                continue;
            }
            let e = &room.edits;
            let Some(&coord) = e.remaining.first() else {
                continue;
            };
            let mut r = room
                .page(coord)
                .expect("dirty resident page")
                .coarse
                .request
                .clone();
            r.edit_epoch = e.epoch;
            r.view = if room.main { "main" } else { "portal" };

            // Reserve space for the entire seam before starting its next page.
            // The single worker gives an admitted group priority until publication.
            let free = self.budgets.gpu_bytes - self.reserved;
            if e.remaining_gpu > free {
                let retiring: u64 = self.retired.iter().map(|a| a.request.cost.gpu).sum();
                if e.remaining_gpu <= free + retiring {
                    return Ok(true);
                }
                let held = e.phase == EditPhase::Held;
                let shortfall = e.remaining_gpu - (free + retiring);
                let planned = budget.run(|| {
                    let room = &self.rooms[name];
                    let edits = &room.edits;
                    let mut reclaim = 0;
                    let mut victims = Vec::new();
                    for &coord in edits.remaining.iter().chain(edits.staged.keys()) {
                        let index = room.source.index(coord).expect("dirty coordinate");
                        if let Some(fine) = &room.pages[&index].fine {
                            reclaim += fine.allocation.request.cost.gpu;
                            victims.push(index);
                            if reclaim >= shortfall {
                                break;
                            }
                        }
                    }
                    if reclaim < shortfall {
                        return Some(Ok(None));
                    }
                    // A whole seam must be reclaimable before displacing any of its Fine draws.
                    let first = victims.pop().expect("positive reclaim shortfall");
                    Some(
                        self.downgrade(name, first, stream, commands)
                            .map(|()| Some(victims)),
                    )
                });
                let Some(planned) = planned else {
                    self.needs_work = true;
                    return Ok(true);
                };
                if let Some(mut victims) = planned? {
                    while self.retired.len() < RETIREMENT_BACKLOG {
                        let Some(result) = budget.run(|| {
                            let index = victims.pop()?;
                            Some(self.downgrade(name, index, stream, commands))
                        }) else {
                            break;
                        };
                        result?;
                    }
                    if !victims.is_empty() {
                        self.needs_work = true;
                    }
                    return Ok(true);
                }
                if !held {
                    self.rooms.get_mut(name).unwrap().edits.phase = EditPhase::Held;
                    info!(
                        "terrain edit {} in {} waiting for GPU budget",
                        r.edit_epoch, name
                    );
                    self.trace_edit_group(name, "edit_hold")?;
                }
                continue;
            }
            if e.sample_leases.is_empty() && self.samples.account.is_some() {
                let members = e
                    .remaining
                    .iter()
                    .map(|&coord| (coord, room.source.coarse_cost(coord)));
                let total = members.clone().map(|(_, cost)| cost.sample_bytes()).sum();
                let Ok(leases) = self.samples.reserve_cut(total, members, true) else {
                    self.rooms.get_mut(name).unwrap().edits.phase = EditPhase::Held;
                    return Ok(true);
                };
                self.rooms.get_mut(name).unwrap().edits.sample_leases = leases;
            }
            let edits = &mut self.rooms.get_mut(name).unwrap().edits;
            edits.phase = EditPhase::Building;
            let lease = edits.sample_leases.remove(&coord);
            self.start_reserved(r, editor, lease)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn stage_edit(
        &mut self,
        a: Allocation,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let r = a.request.clone();
        let id = a.buffers.surface.material.id();
        self.note("edit_staged", &r, Some(id), 0, a.buffers.counts)?;
        let room = self.rooms.get_mut(&r.space).expect("editing room");
        let reservation = room.source.coarse_cost(r.coord).gpu;
        let e = &mut room.edits;
        let removed = e.remaining.remove(&r.coord);
        debug_assert!(removed);
        e.remaining_gpu -= reservation;
        e.staged.insert(r.coord, a);
        if !e.remaining.is_empty() {
            return Ok(());
        }
        let staged = std::mem::take(&mut e.staged);
        // All buffers have passed RenderMesh and allocator checks. ECS commands
        // for every draw in the group are applied before the next extraction.
        for (coord, a) in staged {
            let room = self.rooms.get_mut(&r.space).expect("editing room");
            let i = room.source.index(coord).expect("dirty coordinate");
            let p = room.pages.get_mut(&i).expect("resident edited page");
            let buffer = &a.buffers.surface;
            let id = buffer.material.id();
            commands.entity(p.entity).insert(buffer.draw());
            buffer.rebind(&r.space, p.entity, stream);
            p.held = false;
            p.failed = false;
            let fine = p.fine.take();
            let mut old = std::mem::replace(&mut p.coarse, a);
            let published = p.coarse.request.clone();
            if let Some(f) = fine {
                if let Some(entity) = f.grass_entity {
                    commands.entity(entity).despawn();
                }
                self.retire(f.allocation, "retire")?;
            }
            old.request.edit_epoch = r.edit_epoch;
            self.retire(old, "edit_retire")?;
            self.note("edit_publish", &published, Some(id), 0, default())?;
        }
        let e = &mut self.rooms.get_mut(&r.space).expect("editing room").edits;
        e.phase = EditPhase::Idle;
        e.published = r.edit_epoch;
        self.needs_work = true;
        Ok(())
    }
}
