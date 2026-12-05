use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use mundus_vfs::{
    DeltaPublication, DeltaPublishStats, Mount, PublicationGuard, publish_delta,
    publish_delta_guarded, publish_delta_if_current, repair_private_delta,
    repair_private_delta_guarded, repair_private_delta_if_current,
};

use super::*;
use crate::placement_overrides::{
    PlacementChange, PlacementChanges, PlacementOverridePlan, PlacementSource,
    ResidentPlacementOverrides,
};

pub(super) mod persistent;

// Fenced owners are checked at transaction boundaries. Only a withdrawable
// worker's predicate can run repeatedly while a VFS lock is held.
#[derive(Clone, Copy)]
enum SourceRequest<'a> {
    Fenced(&'a dyn Fn() -> bool),
    Withdrawable(&'a dyn Fn() -> bool),
    Guarded(PublicationGuard<'a>),
}

impl SourceRequest<'_> {
    fn is_current(self) -> bool {
        match self {
            Self::Fenced(current) | Self::Withdrawable(current) => current(),
            Self::Guarded(guard) => guard.is_current(),
        }
    }

    fn mount(self, directory: &Path) -> io::Result<Mount> {
        match self {
            Self::Fenced(_) => Mount::packed(directory),
            Self::Withdrawable(current) => Mount::packed_if_current(directory, current),
            Self::Guarded(guard) => Mount::packed_if_current(directory, || guard.is_current()),
        }
    }

    fn packed(self, directory: &Path) -> Result<Vfs, WorldError> {
        pack_vfs(self.mount(directory))
    }

    fn publish(
        self,
        staged: &Vfs,
        directory: &Path,
        delta: DeltaPublication<'_>,
    ) -> io::Result<DeltaPublishStats> {
        match self {
            Self::Fenced(_) => publish_delta(staged, directory, delta),
            Self::Withdrawable(current) => {
                publish_delta_if_current(staged, directory, delta, current)
            }
            Self::Guarded(guard) => publish_delta_guarded(staged, directory, delta, guard),
        }
    }

    fn repair(
        self,
        staged: &Vfs,
        directory: &Path,
        delta: DeltaPublication<'_>,
    ) -> io::Result<DeltaPublishStats> {
        match self {
            Self::Fenced(_) => repair_private_delta(staged, directory, delta),
            Self::Withdrawable(current) => {
                repair_private_delta_if_current(staged, directory, delta, current)
            }
            Self::Guarded(guard) => repair_private_delta_guarded(staged, directory, delta, guard),
        }
    }
}

/// Separate limits for existing placement bodies, temporary staged payloads and final
/// immutable pack writes (which include the catalog). Index metadata is read separately.
pub struct PlacementPublishBudget {
    pub read_body_bytes: u64,
    pub staged_bytes: u64,
    pub published_bytes: u64,
}

/// An already seeded, privately writable page pack. The current, complete resident
/// placement source establishes the ID locator once. Changing the authoritative base or
/// assets requires a freshly verified owner. The caller fences source edits while publishing.
pub struct PlacementPagePublisher<'a> {
    overrides: ResidentPlacementOverrides<'a>,
    store: Store,
}

struct Store {
    directory: PathBuf,
    pages: Arc<PlacementPages>,
    homes: HashMap<String, [i128; 2]>,
    source: [ResourceFingerprint; 2],
    marker: Option<ResourceFingerprint>,
}

impl<'a> PlacementPagePublisher<'a> {
    pub fn open(
        assets: &Vfs,
        directory: &Path,
        world: Arc<NativeWorld>,
        overrides: ResidentPlacementOverrides<'a>,
        max_read_bytes: u64,
    ) -> Result<Self, WorldError> {
        if !assets.is_packed_snapshot() {
            return Err(invalid(
                "local placement publication requires immutable world assets",
            ));
        }
        let directory = directory
            .canonicalize()
            .map_err(|e| resource_io("placement page pack", e))?;
        let bodies = packed(&directory)?;
        let (base_world, space) = overrides.scope();
        if !std::ptr::eq(base_world, world.as_ref()) {
            return Err(invalid("placement resolver refers to a different world"));
        }
        let mut remaining = max_read_bytes;
        let world_fp = world.authenticate_source_header(assets, &mut remaining)?;
        let (mut canonical, scene_fp) =
            match world.read_projected_scene(assets, &space.id, &mut remaining)? {
                Some((scene, _)) => (
                    scene,
                    world
                        .prepared_scene_fingerprint(&space.id)
                        .expect("prepared scene has a stored fingerprint"),
                ),
                None => {
                    let (bytes, fingerprint) = asset(assets, &space.scene, &mut remaining)?;
                    (SpaceScene::from_bytes(&bytes)?, fingerprint)
                }
            };
        if !overrides.matches_base(&canonical) {
            return Err(invalid(
                "placement resolver differs from its current base scene",
            ));
        }
        let pages = PlacementPages::read_from(assets, &bodies, world, &space.id)?;
        canonical.placements = Vec::new();
        admit(
            &mut remaining,
            &environment_key(&pages.prefix),
            pages.environment_byte_len(),
        )?;
        if pages.read_source_metadata()? != canonical {
            return Err(invalid(
                "placement page environment or metadata differs from its current base",
            ));
        }
        drop(canonical);
        let source = [world_fp, scene_fp];
        let key = owner_key(&pages);
        let marker = match bodies.resource_fingerprint(&key, 0) {
            Ok(read) => {
                let bytes = owner_bytes(
                    &source,
                    pages.index_fingerprint,
                    overrides.revisions(),
                    overrides.winner_stamp(None),
                );
                if read.fingerprint != ResourceFingerprint::from_bytes(&bytes) {
                    return Err(invalid("placement page owner source or winners changed"));
                }
                Some(read.fingerprint)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(resource_io(&key, e)),
        };
        let mut expected: HashMap<_, _> = overrides
            .effective_rows()
            .map(|p| (p.id.as_str(), p))
            .collect();
        let mut homes = HashMap::with_capacity(expected.len());
        for page in pages.pages() {
            for row in read_page(&pages, page, &mut remaining)? {
                if expected.remove(row.id.as_str()) != Some(&row) {
                    return Err(invalid(
                        "current placement ID or contents disagree with page pack",
                    ));
                }
                homes.insert(row.id, page.id.cell);
            }
        }
        if !expected.is_empty() {
            return Err(invalid(
                "current placement source is missing from page pack",
            ));
        }
        drop(expected);
        Ok(Self {
            overrides,
            store: Store {
                directory,
                pages: Arc::new(pages),
                homes,
                source,
                marker,
            },
        })
    }

    pub fn pages(&self) -> &Arc<PlacementPages> {
        &self.store.pages
    }
    pub fn overrides(&self) -> &ResidentPlacementOverrides<'a> {
        &self.overrides
    }

    /// Publish a sealed plan from this resolver while holding the current source
    /// revision. Retained packed readers continue to see their original index.
    pub fn publish(
        &mut self,
        plan: PlacementOverridePlan,
        current_source: impl Fn() -> PlacementSource,
        budget: PlacementPublishBudget,
    ) -> Result<(PlacementChanges, DeltaPublishStats), WorldError> {
        let winners = self.overrides.winner_stamp(Some(&plan));
        let live = current_source();
        let source = self.store.source;
        let owner = owner_key(&self.store.pages);
        self.overrides.commit_with(plan, live, |edits| {
            self.store.publish(
                edits,
                budget,
                SourceRequest::Fenced(&|| current_source() == live),
                BTreeMap::new(),
                &owner,
                |index| {
                    Ok(
                        owner_bytes(&source, index, (live.base, Some(live.mounts)), winners)
                            .to_vec(),
                    )
                },
            )
        })
    }
}

impl Store {
    fn publish(
        &mut self,
        edits: &PlacementChanges,
        budget: PlacementPublishBudget,
        current: SourceRequest<'_>,
        mut loaded: BTreeMap<[i128; 2], BTreeMap<String, Placement>>,
        owner: &str,
        owner_bytes: impl FnOnce(ResourceFingerprint) -> Result<Vec<u8>, WorldError>,
    ) -> Result<DeltaPublishStats, WorldError> {
        let pages = &self.pages;
        let expected = pages.index_fingerprint;
        if edits.world != pages.world.id || edits.space != pages.space().id {
            return Err(invalid("stale placement page predecessor or scope"));
        }
        let mut seen = BTreeSet::new();
        let mut cells = BTreeMap::<_, Vec<&PlacementChange>>::new();
        for edit in &edits.changes {
            validate_id(&edit.id)?;
            let old = edit.old_cell();
            let new = edit.new_cell();
            if !seen.insert(&edit.id)
                || self.homes.get(&edit.id).copied() != old
                || (old.is_none() && new.is_none())
                || edit
                    .before
                    .iter()
                    .chain(&edit.after)
                    .any(|p| p.id != edit.id)
            {
                return Err(invalid("duplicate or stale stable-ID placement edit"));
            }
            if let Some(cell) = old {
                cells.entry(cell).or_default().push(edit);
            }
            if let Some(cell) = new.filter(|_| new != old) {
                cells.entry(cell).or_default().push(edit);
            }
        }
        let stage = tempfile::tempdir().map_err(|e| resource_io("placement page stage", e))?;
        let mut stage_remaining = budget.staged_bytes;
        let mut read_remaining = budget.read_body_bytes;
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        let mut descriptors = Vec::new();
        for (&cell, edits) in &cells {
            // Select storage shards by their home cell. Geometry envelopes may cross it.
            let first = pages.pages().partition_point(|p| p.id.cell < cell);
            let old = &pages.pages()[first..];
            let old = &old[..old.partition_point(|p| p.id.cell == cell)];
            let mut rows = match loaded.remove(&cell) {
                Some(rows) => rows,
                None => load_cell(pages, old, &mut read_remaining)?,
            };
            for &edit in edits {
                if edit.old_cell() == Some(cell)
                    && rows.remove(&edit.id).as_ref() != edit.before.as_ref()
                {
                    return Err(invalid(
                        "placement edit predecessor differs from its stored row",
                    ));
                }
                if let Some(after) = edit
                    .after
                    .as_ref()
                    .filter(|_| edit.new_cell() == Some(cell))
                {
                    if rows.insert(edit.id.clone(), after.clone()).is_some() {
                        return Err(invalid(
                            "placement edit conflicts with an occupied stable ID",
                        ));
                    }
                }
            }
            let mut rows: Vec<_> = rows.values().collect();
            let shard_count = rows.len().div_ceil(PAGE_ROWS);
            encode_cell(
                &pages.prefix,
                cell,
                &mut rows,
                &pages.world,
                pages.space(),
                &pages.geometry,
                |page, key, bytes, _| {
                    if old
                        .get(page.id.shard as usize)
                        .is_none_or(|p| p.payload_digest() != page.payload_digest())
                    {
                        stage_bytes(stage.path(), key, bytes, &mut stage_remaining)?;
                        changed.push(key.to_owned());
                    }
                    descriptors.push(page);
                    Ok(())
                },
            )?;
            removed.extend(old.iter().skip(shard_count).map(|p| pages.page_key(p.id)));
        }
        let marker = index_key(&pages.prefix);
        let (next, next_marker) = if changed.is_empty() && removed.is_empty() {
            (None, expected)
        } else {
            let mut next = pages.index.clone();
            next.pages.retain(|p| !cells.contains_key(&p.id.cell));
            next.pages.extend(descriptors);
            next.pages.sort_unstable_by_key(|p| p.id);
            next.placement_count = next
                .pages
                .iter()
                .try_fold(0u64, |total, page| {
                    total.checked_add(page.placement_count as u64)
                })
                .ok_or_else(|| invalid("placement count overflow"))?;
            next.geometry = page_geometry(&pages.world, &pages.geometry, &next.pages)?;
            next.validate(&pages.world, pages.space(), &pages.geometry)?;
            let bytes = encode(&next)?;
            stage_bytes(stage.path(), &marker, &bytes, &mut stage_remaining)?;
            changed.push(marker.clone());
            (Some(next), ResourceFingerprint::from_bytes(&bytes))
        };
        let bytes = owner_bytes(next_marker)?;
        let next_owner = ResourceFingerprint::from_bytes(&bytes);
        if Some(next_owner) != self.marker {
            stage_bytes(stage.path(), &owner, &bytes, &mut stage_remaining)?;
            changed.push(owner.to_owned());
        }
        let staged = Vfs::new(vec![
            Mount::loose(stage.path()).map_err(|e| resource_io(&marker, e))?,
        ]);
        if !current.is_current() {
            return Err(invalid("placement source changed before page publication"));
        }
        let stats = current
            .publish(
                &staged,
                &self.directory,
                DeltaPublication {
                    marker: &owner,
                    expected_marker: self.marker,
                    changed: &changed.iter().map(String::as_str).collect::<Vec<_>>(),
                    removed: &removed.iter().map(String::as_str).collect::<Vec<_>>(),
                    aliases: &[],
                    max_written_bytes: budget.published_bytes,
                },
            )
            .map_err(|e| resource_io(&marker, e))?;
        if Some(next_owner) != self.marker {
            let bodies = current.packed(&self.directory)?;
            let published = bodies
                .resource_fingerprint(&owner, 0)
                .map_err(|e| resource_io(&owner, e))?
                .fingerprint;
            if published != next_owner {
                return Err(invalid(
                    "published placement page index was superseded before reopening",
                ));
            }
            if let Some(next) = next {
                self.pages = Arc::new(PlacementPages {
                    assets: pages.assets.clone(),
                    bodies,
                    world: pages.world.clone(),
                    space_slot: pages.space_slot,
                    prefix: pages.prefix.clone(),
                    geometry: pages.geometry.clone(),
                    private_environment: pages.private_environment,
                    index: next,
                    index_fingerprint: next_marker,
                });
            }
            self.marker = Some(next_owner);
            for edit in &edits.changes {
                if let Some(cell) = edit.new_cell() {
                    self.homes.insert(edit.id.clone(), cell);
                } else {
                    self.homes.remove(&edit.id);
                }
            }
        }
        Ok(stats)
    }
}

fn load_cell(
    pages: &PlacementPages,
    old: &[PlacementPage],
    remaining: &mut u64,
) -> Result<BTreeMap<String, Placement>, WorldError> {
    let mut rows = BTreeMap::new();
    for page in old {
        for row in read_page(pages, page, remaining)? {
            if rows.insert(row.id.clone(), row).is_some() {
                return Err(invalid("duplicate stable ID in current placement cell"));
            }
        }
    }
    Ok(rows)
}

fn owner_key(pages: &PlacementPages) -> String {
    format!("{}/owner-v1.bin", pages.prefix)
}

fn owner_bytes(
    source: &[ResourceFingerprint; 2],
    index: ResourceFingerprint,
    revisions: (u64, Option<u64>),
    winners: [u8; 32],
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("mundus.placement-page-publisher/v1");
    for fp in source.iter().chain([&index]) {
        hash.update(&fp.len.to_le_bytes());
        hash.update(&fp.digest);
    }
    hash.update(&revisions.0.to_le_bytes());
    if let Some(mounts) = revisions.1 {
        hash.update(&mounts.to_le_bytes());
    }
    *hash.update(&winners).finalize().as_bytes()
}

fn admit(remaining: &mut u64, key: &str, bytes: u64) -> Result<(), WorldError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| WorldError::ReadGrant {
            key: key.into(),
            required_bytes: bytes,
            available_bytes: *remaining,
        })?;
    Ok(())
}

fn asset(
    vfs: &Vfs,
    key: &str,
    remaining: &mut u64,
) -> Result<(Vec<u8>, ResourceFingerprint), WorldError> {
    let fp = vfs
        .resource_fingerprint(key, 0)
        .map_err(|e| resource_io(key, e))?
        .fingerprint;
    admit(remaining, key, fp.len)?;
    let read = vfs
        .read_range_exact_measured(key, 0..fp.len, fp.len)
        .map_err(|e| resource_io(key, e))?;
    Ok((read.bytes, fp))
}

fn packed(directory: &Path) -> Result<Vfs, WorldError> {
    pack_vfs(Mount::packed(directory))
}

fn pack_vfs(mount: io::Result<Mount>) -> Result<Vfs, WorldError> {
    mount
        .map(|m| Vfs::new(vec![m]))
        .map_err(|e| resource_io("placement page pack", e))
}

fn read_page(
    pages: &PlacementPages,
    page: &PlacementPage,
    remaining: &mut u64,
) -> Result<Vec<Placement>, WorldError> {
    admit(remaining, &pages.page_key(page.id), page.byte_len())?;
    pages.read_page(page.id)
}

fn stage_bytes(
    directory: &Path,
    key: &str,
    bytes: &[u8],
    remaining: &mut u64,
) -> Result<(), WorldError> {
    *remaining = remaining
        .checked_sub(bytes.len() as u64)
        .ok_or_else(|| invalid("placement page staging exceeds write budget"))?;
    let path = directory.join(key);
    fs::create_dir_all(path.parent().unwrap())
        .and_then(|()| fs::write(path, bytes))
        .map_err(|e| resource_io(key, e))
}

#[cfg(test)]
mod tests;
