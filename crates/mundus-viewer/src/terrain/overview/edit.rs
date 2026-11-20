use super::*;
use crate::terrain::{
    TerrainStream,
    live::{Owner, Product},
};
use mundus_world::TerrainGeometrySnapshot;

impl TerrainStream {
    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }
    pub(crate) fn overview_reservation(&self) -> (u64, u64) {
        (
            self.overview.ledger.reserved,
            self.overview.ledger.budget.gpu_bytes,
        )
    }
    pub(crate) fn overview_binding(
        &self,
        space: &str,
        tile: TerrainTile,
    ) -> Option<(Entity, AssetId<Mesh>, u8)> {
        let cut = &self.overview.rooms.get(space)?.1;
        // A proposal can carry a second stitch mask for the same spatial tile.
        cut.assets
            .range(
                CoverTile {
                    tile,
                    stitch_mask: 0,
                }..=CoverTile {
                    tile,
                    stitch_mask: 15,
                },
            )
            .find_map(|(k, a)| Some((a.entity?, a.buffer.mesh.id(), k.stitch_mask)))
    }
}

impl Overview {
    pub(in crate::terrain) fn has_room_content(&self, space: &str, root: Entity) -> bool {
        self.rooms
            .get(space)
            .is_some_and(|(r, c)| *r == root && (!c.assets.is_empty() || c.proposal.is_some()))
            || self.jobs.iter().any(|job| job.ticket.root == root)
    }
    pub(in crate::terrain) fn edit_owners(
        &self,
        space: &str,
        room: &Room,
        owners: &mut BTreeMap<Product, Owner>,
    ) {
        if let Some((_, cut)) = self.rooms.get(space) {
            for key in cut
                .active
                .iter()
                .filter(|key| room.live.dirty.contains(&key.tile))
            {
                let a = &cut.assets[key];
                owners.insert(
                    Product::Far(*key),
                    Owner {
                        mesh: a.buffer.mesh.id(),
                        digest: a.ticket.digest.expect("editor tile snapshot"),
                        cost: room
                            .source
                            .overview_cost(key.tile)
                            .expect("active tile has a reservation"),
                    },
                );
            }
        }
    }
    pub(in crate::terrain) fn reserve_edit(&mut self, bytes: u64) {
        self.ledger.reserved += bytes;
    }
    pub(in crate::terrain) fn release_edit_queue(&mut self, bytes: u64) {
        self.ledger.reserved -= bytes;
    }
    pub(in crate::terrain) fn has_worker_slot(&self) -> bool {
        self.reading_jobs() < MAX_READ_JOBS
    }
    pub(in crate::terrain) fn edit_inflight(&self, root: Entity) -> bool {
        self.jobs
            .iter()
            .any(|j| !j.stale && j.ticket.root == root && j.ticket.edit_epoch != 0)
    }
    pub(in crate::terrain) fn edit_failed(&self, root: Entity) -> bool {
        self.edit_failed.contains(&root)
    }
    pub(in crate::terrain) fn staged_edit(
        &self,
        root: Entity,
        key: CoverTile,
    ) -> Option<AssetId<Mesh>> {
        self.edit_ready
            .get(&(root, key))
            .map(|a| a.buffer.mesh.id())
    }
    pub(in crate::terrain) fn start_edit(
        &mut self,
        space: &Arc<str>,
        room: &Room,
        key: CoverTile,
        snapshot: Arc<TerrainGeometrySnapshot>,
        vfs: &Arc<Vfs>,
        delay: Duration,
    ) -> io::Result<()> {
        let old = &self.rooms[space].1.assets[&key];
        let ticket = Ticket {
            cost: room
                .source
                .overview_cost(key.tile)
                .expect("active tile has a reservation"),
            edit_epoch: room.live.epoch,
            digest: Some(snapshot.source_hash()),
            view: if room.main { "main" } else { "portal" },
            ..old.ticket.clone()
        };
        self.spawn(ticket, room, vfs, delay, Some(Ok(snapshot)))
    }
    pub(in crate::terrain) fn discard_edit(&mut self, root: Entity) -> io::Result<usize> {
        self.edit_failed.remove(&root);
        let mut count = 0;
        for job in &mut self.jobs {
            if !job.stale && job.ticket.root == root && job.ticket.edit_epoch != 0 {
                job.stale = true;
                count += 1;
            }
        }
        let keys: Vec<_> = self
            .edit_ready
            .keys()
            .filter(|(r, _)| *r == root)
            .copied()
            .collect();
        count += keys.len();
        for k in keys {
            let a = self.edit_ready.remove(&k).unwrap();
            self.ledger.retire(a)?;
        }
        Ok(count)
    }
    pub(in crate::terrain) fn replace_edit(
        &mut self,
        space: &str,
        root: Entity,
        key: CoverTile,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let cut = &mut self.rooms.get_mut(space).unwrap().1;
        let mut new = self
            .edit_ready
            .remove(&(root, key))
            .expect("confirmed replacement");
        let old = cut.assets.get_mut(&key).expect("current owner");
        new.entity = old.entity;
        if let Some(entity) = new.entity {
            new.compact_entity = old.compact_entity.take();
            new.buffer.bind_compact(
                &mut new.compact_entity,
                entity,
                stream.layers(space),
                commands,
            );
            self.ledger
                .note("hide", &old.ticket, Some(old.buffer.mesh.id()), 0)?;
            commands
                .entity(entity)
                .insert((Mesh3d(new.buffer.mesh.clone()), new.bounds));
            stream.bind_terrain_lod(space, entity, new.buffer.mesh.id());
            self.ledger
                .note("show", &new.ticket, Some(new.buffer.mesh.id()), 0)?;
        }
        self.ledger.retire(std::mem::replace(old, new))
    }
    pub(in crate::terrain) fn edit_candidates(
        &self,
        space: &str,
        dirty: &BTreeSet<TerrainTile>,
        keys: &mut BTreeSet<Product>,
    ) {
        let Some((root, cut)) = self.rooms.get(space) else {
            return;
        };
        keys.extend(
            cut.assets
                .keys()
                .filter(|k| !cut.active.contains(k) && dirty.contains(&k.tile))
                .copied()
                .map(Product::Far),
        );
        keys.extend(
            self.jobs
                .iter()
                .filter(|j| {
                    !j.stale
                        && j.ticket.root == *root
                        && j.ticket.edit_epoch == 0
                        && dirty.contains(&j.ticket.key.tile)
                })
                .map(|j| Product::Far(j.ticket.key)),
        );
    }

    /// Unpublished topology may still be carrying the previously committed source.
    pub(in crate::terrain) fn invalidate_topology(
        &mut self,
        space: &Arc<str>,
        verified: &BTreeMap<Product, [u8; 32]>,
    ) -> io::Result<()> {
        let Some((root, mut cut)) = self.rooms.remove(space) else {
            return Ok(());
        };
        let mut invalidated = false;
        for job in &mut self.jobs {
            if job.ticket.root == root
                && job.ticket.edit_epoch == 0
                && verified
                    .get(&Product::Far(job.ticket.key))
                    .is_some_and(|&digest| Some(digest) != job.ticket.digest)
            {
                job.stale = true;
                invalidated = true;
            }
        }
        let keys: Vec<_> = cut
            .assets
            .iter()
            .filter(|(k, a)| {
                !cut.active.contains(k)
                    && verified
                        .get(&Product::Far(**k))
                        .is_some_and(|&digest| Some(digest) != a.ticket.digest)
            })
            .map(|(k, _)| *k)
            .collect();
        for k in keys {
            self.ledger.retire(cut.assets.remove(&k).unwrap())?;
            invalidated = true;
        }
        if invalidated {
            self.cancel_queue(&mut cut);
            cut.driver = None;
        }
        self.rooms.insert(space.clone(), (root, cut));
        Ok(())
    }
}
