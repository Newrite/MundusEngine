//! Prepared near products that currently have no draw. The room root and
//! source own them for the same lifetime as active pages. Keeping a grass
//! entity hidden also preserves its render-only field maps.
use super::*;

/// One lookup by terrain address on reuse, one oldest entry on reclamation.
/// An allocation never holds a second lease when it moves between these indices.
pub(super) struct ParkedPages<K, V> {
    values: BTreeMap<K, (u64, V)>,
    age: BTreeSet<(u64, K)>,
}

impl<K, V> Default for ParkedPages<K, V> {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            age: BTreeSet::new(),
        }
    }
}

impl<K: Ord + Copy, V> ParkedPages<K, V> {
    pub(super) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.values.contains_key(key)
    }
    pub(super) fn insert(&mut self, key: K, value: V, frame: u64) {
        assert!(
            !self.values.contains_key(&key),
            "duplicate parked terrain owner"
        );
        self.age.insert((frame, key));
        self.values.insert(key, (frame, value));
    }
    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        let (frame, value) = self.values.remove(key)?;
        self.age.remove(&(frame, *key));
        Some(value)
    }
    pub(super) fn oldest(&self) -> Option<(u64, K)> {
        self.age.first().copied()
    }
    pub(super) fn pop_oldest(&mut self) -> Option<V> {
        let (_, key) = self.oldest()?;
        self.remove(&key)
    }
    #[cfg(feature = "render-debug")]
    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.values.values().map(|(_, value)| value)
    }

    pub(super) fn into_values(self) -> impl Iterator<Item = V> {
        self.values.into_values().map(|(_, v)| v)
    }
}

pub(super) struct Parked {
    pub(super) allocation: Allocation,
    pub(super) grass: Option<Entity>,
}

impl TerrainStream {
    pub(super) fn can_park(&self, space: &str) -> bool {
        let room = &self.rooms[space];
        self.samples.account.is_some()
            && !self.samples.pressured()
            && room.source.local()
            && room.revision_committed()
    }

    fn park(
        &mut self,
        allocation: Allocation,
        grass: Option<Entity>,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let r = &allocation.request;
        self.note(
            "park",
            r,
            Some(allocation.buffers.surface.material.id()),
            0,
            allocation.buffers.counts,
        )?;
        let room = self.rooms.get_mut(&r.space).unwrap();
        if let Some(entity) = grass {
            commands
                .entity(entity)
                .insert((ChildOf(room.root), Visibility::Hidden));
        }
        room.dormant
            .insert((r.coord, r.lod), Parked { allocation, grass }, self.frame);
        Ok(())
    }

    pub(super) fn park_page(
        &mut self,
        space: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let room = self.rooms.get_mut(space).unwrap();
        room.near_changed = true;
        let page = room.pages.remove(&index).unwrap();
        stream.unbind_coarse(space, page.entity);
        if let Some(fine) = page.fine {
            self.park(fine.allocation, fine.grass_entity, commands)?;
        }
        commands.entity(page.entity).despawn();
        self.park(page.coarse, None, commands)
    }

    pub(super) fn park_detail(
        &mut self,
        space: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let page = self
            .rooms
            .get_mut(space)
            .unwrap()
            .pages
            .get_mut(&index)
            .unwrap();
        let fine = page.fine.take().unwrap();
        let buffer = &page.coarse.buffers.surface;
        commands.entity(page.entity).insert(buffer.draw());
        if page.visible {
            buffer.rebind(space, page.entity, stream);
        }
        self.park(fine.allocation, fine.grass_entity, commands)
    }

    pub(super) fn restore_parked(
        &mut self,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<bool> {
        let radius = self.radius();
        for main in [true, false] {
            let next = self
                .rooms
                .iter()
                .filter(|(_, r)| {
                    r.main == main
                        && r.allowed
                        && !r.failed
                        && r.revision_committed()
                        && !r.dormant.is_empty()
                })
                .find_map(|(name, room)| {
                    let mandatory = room
                        .cores
                        .coords(&room.source)
                        .map(|c| (c, TerrainLod::Coarse));
                    let key = mandatory
                        .into_iter()
                        .find(|k| room.dormant.contains_key(k))
                        .or_else(|| {
                            if self.samples.pressured() {
                                return None;
                            }
                            let eye = room.source.center(room.eye?);
                            let near = room.source.window(eye, 2).map(|c| (c, TerrainLod::Coarse));
                            near.into_iter()
                                .find(|k| room.dormant.contains_key(k))
                                .or_else(|| {
                                    if !room.ready {
                                        return None;
                                    }
                                    room.detail_candidates(radius)
                                        .into_iter()
                                        .map(|(_, i)| {
                                            (room.pages[&i].coarse.request.coord, TerrainLod::Fine)
                                        })
                                        .find(|k| room.dormant.contains_key(k))
                                })
                        })?;
                    Some((name.clone(), key))
                });
            if let Some((name, key)) = next {
                let parked = self
                    .rooms
                    .get_mut(&name)
                    .unwrap()
                    .dormant
                    .remove(&key)
                    .unwrap();
                self.note(
                    "reuse",
                    &parked.allocation.request,
                    Some(parked.allocation.buffers.surface.material.id()),
                    0,
                    parked.allocation.buffers.counts,
                )?;
                self.attach(parked.allocation, stream, commands)?;
                if let Some(grass) = parked.grass {
                    let room = self.rooms.get_mut(&name).unwrap();
                    let index = room.source.index(key.0).unwrap();
                    let page = room.pages.get_mut(&index).unwrap();
                    commands
                        .entity(grass)
                        .insert((ChildOf(page.entity), Visibility::Inherited));
                    page.fine.as_mut().unwrap().grass_entity = Some(grass);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn discard_parked(&mut self, parked: Parked) -> io::Result<()> {
        self.discarded_grass.extend(parked.grass);
        self.retire(parked.allocation, "retire")
    }

    pub(super) fn invalidate_parked(
        &mut self,
        name: &str,
        dirty: &BTreeSet<Cell>,
    ) -> io::Result<()> {
        for &coord in dirty {
            for lod in [TerrainLod::Fine, TerrainLod::Coarse] {
                if let Some(p) = self
                    .rooms
                    .get_mut(name)
                    .unwrap()
                    .dormant
                    .remove(&(coord, lod))
                {
                    self.discard_parked(p)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn retire_one_parked(&mut self) -> io::Result<bool> {
        // Inspect one candidate per room. Never scan the entire retained terrain on a frame.
        let victim = self
            .rooms
            .iter()
            .filter_map(|(name, r)| {
                let (frame, key) = r.dormant.oldest()?;
                Some((frame, name.clone(), key))
            })
            .min();
        let Some((_, name, key)) = victim else {
            return Ok(false);
        };
        let p = self
            .rooms
            .get_mut(&name)
            .unwrap()
            .dormant
            .remove(&key)
            .unwrap();
        self.discard_parked(p)?;
        Ok(true)
    }
}
