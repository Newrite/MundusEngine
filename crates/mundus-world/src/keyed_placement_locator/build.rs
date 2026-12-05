use super::*;

type CellBindings<'a> = BTreeMap<[i128; 2], BTreeMap<&'a str, &'a PlacementKey>>;

pub(super) struct Inputs<'a> {
    pub(super) world: &'a str,
    pub(super) pages: &'a BTreeMap<String, Arc<PlacementPages>>,
    pub(super) rooms: BTreeMap<&'a str, CellBindings<'a>>,
    buckets: BTreeMap<String, Vec<(&'a PlacementKey, &'a KeyedPlacementBinding)>>,
    bucket_inputs: BTreeMap<String, [u8; 32]>,
    pub(super) authority: [u8; 32],
}

impl<'a> Inputs<'a> {
    pub(super) fn new(
        world: &'a str,
        pages: &'a BTreeMap<String, Arc<PlacementPages>>,
        bindings: &'a BTreeMap<PlacementKey, KeyedPlacementBinding>,
    ) -> Result<Self, WorldError> {
        let mut rooms = BTreeMap::<_, CellBindings<'_>>::new();
        let mut owners = BTreeMap::new();
        let mut buckets = BTreeMap::<_, Vec<_>>::new();
        for (key, binding) in bindings {
            buckets.entry(bucket(key)).or_default().push((key, binding));
            if let KeyedPlacementBinding::Found { room, id, home, .. } = binding {
                validate_id(id)?;
                let reader = pages.get(room).ok_or_else(|| {
                    invalid(format!(
                        "placement {key} has no accepted pages in {world}/{room}"
                    ))
                })?;
                if reader.space().id != *room || reader.source().1.id != world {
                    return Err(invalid(format!(
                        "placement {key}: page owner does not match {world}/{room}"
                    )));
                }
                if let Some(other) = owners.insert((room.as_str(), id.as_str()), key) {
                    return Err(invalid(format!(
                        "placements {key} and {other} share {room}/{id}"
                    )));
                }
                rooms
                    .entry(room.as_str())
                    .or_default()
                    .entry(*home)
                    .or_default()
                    .insert(id.as_str(), key);
            }
        }
        let mut hash =
            blake3::Hasher::new_derive_key("mundus.keyed-placement-locator/authority/v1");
        serde_json::to_writer(&mut hash, world).map_err(|error| invalid(error.to_string()))?;
        for &room in rooms.keys() {
            let stamp = pages[room].index_fingerprint();
            serde_json::to_writer(&mut hash, &(room, stamp.len, stamp.digest))
                .map_err(|error| invalid(error.to_string()))?;
        }
        let mut bucket_inputs = BTreeMap::new();
        for (slot, rows) in &buckets {
            let mut input =
                blake3::Hasher::new_derive_key("mundus.keyed-placement-locator/bindings/v1");
            serde_json::to_writer(&mut input, rows).map_err(|error| invalid(error.to_string()))?;
            let digest = *input.finalize().as_bytes();
            hash.update(slot.as_bytes());
            hash.update(&digest);
            bucket_inputs.insert(slot.clone(), digest);
        }
        Ok(Self {
            world,
            pages,
            rooms,
            buckets,
            bucket_inputs,
            authority: *hash.finalize().as_bytes(),
        })
    }
}

pub(super) struct Build<'a, 'inputs> {
    inputs: &'a Inputs<'inputs>,
    previous: Option<&'a Previous>,
    stats: &'a mut KeyedPlacementLocatorStats,
    grant: &'a mut PreparationGrant,
    pages: BTreeMap<String, Vec<PageReceipt>>,
    affected: BTreeSet<String>,
    updated: BTreeMap<&'inputs PlacementKey, Address>,
    scanned: BTreeSet<(&'inputs str, PlacementPageId)>,
    searched_cells: BTreeSet<(&'inputs str, [i128; 2])>,
    pub(super) predecessor_damaged: bool,
}

impl<'a, 'inputs> Build<'a, 'inputs> {
    pub(super) fn new(
        inputs: &'a Inputs<'inputs>,
        previous: Option<&'a Previous>,
        stats: &'a mut KeyedPlacementLocatorStats,
        grant: &'a mut PreparationGrant,
    ) -> Result<Self, WorldError> {
        if previous.is_some_and(|previous| previous.index.world != inputs.world) {
            return Err(invalid(
                "placement locator directory belongs to another world",
            ));
        }
        let mut affected = BTreeSet::new();
        if let Some(previous) = previous {
            for (slot, receipt) in &previous.index.buckets {
                if inputs.bucket_inputs.get(slot) != Some(&receipt.inputs) {
                    affected.insert(slot.clone());
                }
            }
        }
        for (slot, hash) in &inputs.bucket_inputs {
            if previous
                .and_then(|prior| prior.index.buckets.get(slot))
                .is_none_or(|prior| prior.inputs != *hash)
            {
                affected.insert(slot.clone());
            }
        }
        let mut build = Self {
            inputs,
            previous,
            stats,
            grant,
            pages: BTreeMap::new(),
            affected,
            updated: BTreeMap::new(),
            scanned: BTreeSet::new(),
            searched_cells: BTreeSet::new(),
            predecessor_damaged: false,
        };
        build.collect_pages()?;
        Ok(build)
    }

    fn collect_pages(&mut self) -> Result<(), WorldError> {
        let inputs = self.inputs;
        if let Some(previous) = self.previous {
            for (room, old_pages) in &previous.index.pages {
                let cells = inputs.rooms.get(room.as_str());
                for old in old_pages {
                    if cells
                        .filter(|cells| cells.contains_key(&old.page.cell))
                        .and_then(|_| find_page(&inputs.pages[room], old.page).ok())
                        .is_none_or(|page| !old.matches(page))
                    {
                        self.affected.extend(old.buckets.iter().cloned());
                    }
                }
            }
        }
        for (&room, cells) in &inputs.rooms {
            let mut receipts = Vec::new();
            let old_pages = self
                .previous
                .and_then(|previous| previous.index.pages.get(room))
                .map_or(&[][..], Vec::as_slice);
            for page in cells
                .keys()
                .flat_map(|cell| pages_in_cell(&inputs.pages[room], *cell))
            {
                let old = old_pages
                    .binary_search_by_key(&page.id, |old| old.page)
                    .ok()
                    .map(|index| &old_pages[index]);
                if let Some(old) = old.filter(|old| old.matches(page)) {
                    receipts.push(old.clone());
                } else {
                    let mut receipt = PageReceipt::new(page);
                    self.scan(room, page, &mut receipt)?;
                    self.affected.extend(receipt.buckets.iter().cloned());
                    receipts.push(receipt);
                }
            }
            self.pages.insert(room.into(), receipts);
        }
        Ok(())
    }

    fn scan(
        &mut self,
        room: &'inputs str,
        page: &PlacementPage,
        receipt: &mut PageReceipt,
    ) -> Result<(), WorldError> {
        if !self.scanned.insert((room, page.id)) {
            return Ok(());
        }
        let ids = &self.inputs.rooms[room][&page.id.cell];
        let owner = &self.inputs.pages[room];
        self.grant.read(
            &owner.page_key(page.id),
            page.byte_len(),
            page_memory(page.byte_len(), page.placement_count),
        )?;
        let placements = owner.read_page(page.id)?;
        self.stats.pages_read += 1;
        self.stats.page_read_bytes += page.byte_len();
        for (row, placement) in placements.iter().enumerate() {
            let Some(&key) = ids.get(placement.id.as_str()) else {
                continue;
            };
            let address = Address {
                page: page.id,
                row,
                placement_digest: placement_digest(placement)?,
            };
            if self.updated.insert(key, address).is_some() {
                return Err(invalid(format!(
                    "placement {key} appears more than once in effective room {room}"
                )));
            }
            receipt.buckets.insert(bucket(key));
        }
        Ok(())
    }

    fn unchanged_address<'old>(
        &self,
        old: Option<&'old Entry>,
        room: &str,
        id: &str,
        home: [i128; 2],
    ) -> Option<&'old Address> {
        let Entry::Found {
            room: prior_room,
            id: prior_id,
            address,
            ..
        } = old?
        else {
            return None;
        };
        if prior_room != room || prior_id != id || address.page.cell != home {
            return None;
        }
        let old_pages = self.previous?.index.pages.get(room)?;
        let index = old_pages
            .binary_search_by_key(&address.page, |old| old.page)
            .ok()?;
        let page = find_page(&self.inputs.pages[room], address.page).ok()?;
        old_pages[index].matches(page).then_some(address)
    }

    // A package can establish the first stable key for an existing legacy row.
    // No page bytes change in that case. Resolve the newly tracked member only
    // once, in its accepted home cell, then keep the address persistently.
    fn fill_cell(&mut self, room: &'inputs str, home: [i128; 2]) -> Result<(), WorldError> {
        if !self.searched_cells.insert((room, home)) {
            return Ok(());
        }
        let mut receipts = self.pages.remove(room).expect("known room");
        let start = receipts.partition_point(|receipt| receipt.page.cell < home);
        for (page, receipt) in pages_in_cell(&self.inputs.pages[room], home)
            .iter()
            .zip(&mut receipts[start..])
        {
            self.scan(room, page, receipt)?;
        }
        self.pages.insert(room.to_owned(), receipts);
        Ok(())
    }

    pub(super) fn stage(
        &mut self,
        root: &Path,
    ) -> Result<(Index, Vec<String>, Vec<String>), WorldError> {
        let mut buckets = self
            .previous
            .map_or_else(BTreeMap::new, |prior| prior.index.buckets.clone());
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        for slot in std::mem::take(&mut self.affected) {
            let old = self.read_previous_bucket(&slot)?;
            let inputs = self.inputs;
            let new = inputs
                .buckets
                .get(&slot)
                .map_or(Ok(Vec::new()), |bindings| self.build_bucket(bindings, &old))?;
            self.stats.record_delta(&old, &new);
            self.update_reverse_dependencies(&slot, &old, &new);
            if new.is_empty() {
                if buckets.remove(&slot).is_some() {
                    removed.push(bucket_key(&slot));
                }
                continue;
            }
            let body = if old != new {
                let key = bucket_key(&slot);
                let body = write(root, &key, &new, self.grant.stage_remaining)?;
                self.grant.stage_remaining -= body.len;
                changed.push(key);
                body
            } else {
                buckets[&slot].body
            };
            let mut max_page_bytes = 0;
            let mut max_page_rows = 0;
            for (_, entry) in &new {
                if let Entry::Found { room, address, .. } = entry {
                    let page = find_page(&inputs.pages[room], address.page)?;
                    max_page_bytes = max_page_bytes.max(page.byte_len());
                    max_page_rows = max_page_rows.max(page.placement_count);
                }
            }
            buckets.insert(
                slot.clone(),
                BucketReceipt {
                    body,
                    inputs: inputs.bucket_inputs[&slot],
                    max_page_bytes,
                    max_page_rows,
                },
            );
        }
        self.stats.changed_buckets = changed.len() + removed.len();
        Ok((
            Index {
                version: VERSION,
                world: self.inputs.world.into(),
                authority: self.inputs.authority,
                buckets,
                pages: std::mem::take(&mut self.pages),
            },
            changed,
            removed,
        ))
    }

    fn update_reverse_dependencies(&mut self, slot: &str, old: &Bucket, new: &Bucket) {
        for (_, entry) in old {
            if let Entry::Found { room, address, .. } = entry
                && let Some(receipt) = self.page_receipt_mut(room, address.page)
            {
                receipt.buckets.remove(slot);
            }
        }
        for (_, entry) in new {
            if let Entry::Found { room, address, .. } = entry
                && let Some(receipt) = self.page_receipt_mut(room, address.page)
            {
                if !receipt.buckets.contains(slot) {
                    receipt.buckets.insert(slot.to_owned());
                }
            }
        }
    }

    fn page_receipt_mut(&mut self, room: &str, page: PlacementPageId) -> Option<&mut PageReceipt> {
        let receipts = self.pages.get_mut(room)?;
        let index = receipts
            .binary_search_by_key(&page, |receipt| receipt.page)
            .ok()?;
        Some(&mut receipts[index])
    }

    fn read_previous_bucket(&mut self, slot: &str) -> Result<Bucket, WorldError> {
        if let Some(previous) = self.previous
            && let Some(receipt) = previous.index.buckets.get(slot)
        {
            self.grant.read(
                &bucket_key(slot),
                receipt.body.len,
                bucket_memory(receipt.body.len),
            )?;
            self.stats.buckets_read += 1;
            self.stats.bucket_read_bytes += receipt.body.len;
            return read_bucket(&previous.vfs, slot, receipt, receipt.body.len).inspect_err(
                |error| {
                    self.predecessor_damaged = error.is_damaged_cache_input();
                },
            );
        }
        Ok(Vec::new())
    }

    fn build_bucket(
        &mut self,
        bindings: &[(&'inputs PlacementKey, &'inputs KeyedPlacementBinding)],
        old: &Bucket,
    ) -> Result<Bucket, WorldError> {
        let mut result = Vec::with_capacity(bindings.len());
        for &(key, binding) in bindings {
            let entry = match binding {
                KeyedPlacementBinding::Removed { provider } => Entry::Removed {
                    provider: provider.clone(),
                },
                KeyedPlacementBinding::Found {
                    room,
                    id,
                    home,
                    provider,
                } => {
                    let old = old
                        .binary_search_by(|(candidate, _)| candidate.cmp(key))
                        .ok()
                        .map(|index| &old[index].1);
                    let previous = self.unchanged_address(old, room, id, *home);
                    if let (Some(new), Some(old)) = (self.updated.get(key), previous)
                        && new != old
                    {
                        return Err(invalid(format!(
                            "placement {key} appears in two effective pages"
                        )));
                    }
                    let address = match self.updated.get(key).or(previous) {
                        Some(address) => address.clone(),
                        None => {
                            let room = self
                                .inputs
                                .rooms
                                .get_key_value(room.as_str())
                                .expect("known room")
                                .0;
                            self.fill_cell(room, *home)?;
                            self.updated.get(key).cloned().ok_or_else(|| {
                                invalid(format!(
                                    "placement {key} is absent from {room}/{id} in effective pages"
                                ))
                            })?
                        }
                    };
                    Entry::Found {
                        room: room.clone(),
                        id: id.clone(),
                        provider: provider.clone(),
                        address,
                    }
                }
            };
            result.push((key.clone(), entry));
        }
        Ok(result)
    }
}

impl KeyedPlacementLocatorStats {
    fn record_delta(&mut self, before: &Bucket, after: &Bucket) {
        for (key, new) in after {
            let prior = before
                .binary_search_by(|(candidate, _)| candidate.cmp(key))
                .ok()
                .map(|index| &before[index].1);
            match prior {
                None => self.added_entries += 1,
                Some(old) if old != new => {
                    self.changed_entries += 1;
                    if let (
                        Entry::Found {
                            room: old_room,
                            id: old_id,
                            provider: old_provider,
                            address: a,
                        },
                        Entry::Found {
                            room: new_room,
                            id: new_id,
                            provider: new_provider,
                            address: b,
                        },
                    ) = (old, new)
                        && old_room == new_room
                        && old_id == new_id
                        && old_provider == new_provider
                        && a.placement_digest == b.placement_digest
                        && (a.page != b.page || a.row != b.row)
                    {
                        self.shifted_rows += 1;
                    }
                }
                Some(_) => {}
            }
        }
        for (key, _) in before {
            if after
                .binary_search_by(|(candidate, _)| candidate.cmp(key))
                .is_err()
            {
                self.removed_entries += 1;
            }
        }
    }
}
