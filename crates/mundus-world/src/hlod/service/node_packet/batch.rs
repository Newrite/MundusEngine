use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use mundus_vfs::DeltaPublication;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::hlod::forest_canopy::{
    CanopyCatalogueRecord, CanopyProduct, CanopyRecord, ForestCanopyBuild, ForestCanopyMesh,
    ForestCanopyRegionBuild,
};
use crate::hlod::forest_geometry::ForestGeometry;
use crate::hlod::node_packet::tier::{
    NodeTierGrant, NodeTierPlan, NodeTierSlabReceipt, TierRecord,
};

use super::super::{ProductWriter, ensure_stage, publish_staged_delta, retained_body, stage_file};
use super::{
    Body, DeltaPublishStats, HlodLevel, HlodNode, HlodProductTarget, HlodRequest, NodeManifest,
    NodePacket, NodePacketIdentity, NodePacketSource, NodePacketStore, Record, ResourceFingerprint,
    Shard, WorldError, codec, invalid, read_receipt, resource_io,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    version: u32,
    target: HlodProductTarget,
    revision: u64,
}

impl Record for Publication {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "HLOD node packet publication marker";

    fn version(&self) -> u32 {
        self.version
    }
}

/// An exact, sorted set of parents to stage against one effective source cut.
pub struct NodePacketBatch<'a> {
    store: &'a NodePacketStore,
    source: NodePacketSource<'a>,
    pending: VecDeque<HlodNode>,
    revision: u64,
    read_metadata: u64,
    write_metadata: u64,
    staged_product_bytes: u64,
    failed: bool,
    prepared: PreparedNodePacketBatch,
}

/// Owned private staging, ready for one I/O-worker publication.
pub struct PreparedNodePacketBatch {
    output: PathBuf,
    marker: String,
    predecessor: Option<Body>,
    stage: Option<TempDir>,
    changed: Vec<String>,
    removed: Vec<String>,
    entries: Vec<PublishedNodePacketEntry>,
    request: HlodRequest,
    write_bytes: u64,
}

pub struct PublishedNodePacketEntry {
    pub parent: HlodNode,
    pub identity: NodePacketIdentity,
    pub body: ResourceFingerprint,
    pub reused_body: bool,
}

pub struct PublishedNodePacketBatch {
    /// Recheck the live request before handing any member of the batch to a consumer.
    pub request: HlodRequest,
    pub entries: Vec<PublishedNodePacketEntry>,
    pub stats: DeltaPublishStats,
}

impl NodePacketStore {
    /// Publish standalone coverage after the cooker finishes the region or
    /// world. The v2 fit receipts and position bodies remain immutable inputs.
    pub fn publish_canopy_catalogue_if_current(
        &self,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        regions: Vec<ForestCanopyRegionBuild>,
        replace: Option<HlodNode>,
        max_bytes: u64,
        current: impl Fn() -> bool,
    ) -> Result<DeltaPublishStats, WorldError> {
        let recipe = self
            .canopy_recipe_fingerprint(source)?
            .ok_or_else(|| invalid("canopy catalogue requires its current recipe"))?;
        let key = self.canopy_catalogue_key()?;
        let mut batch = self.prepare_batch(source, request, [])?;
        let mut record = if replace.is_some() {
            read_receipt::<CanopyCatalogueRecord>(&self.derived, &key, max_bytes)?
                .map(|(_, record)| record)
                .filter(|record| record.target == self.target && record.recipe == recipe.into())
        } else {
            None
        }
        .unwrap_or_else(|| CanopyCatalogueRecord::new(self.target.clone(), recipe));
        record.update(regions, replace)?;
        let body = batch.prepared.stage_record_body(&key, &record, max_bytes)?;
        if super::fingerprint(&self.derived, &key)? == Some(body) {
            return Ok(DeltaPublishStats::default());
        }
        batch.prepared.changed.push(key);
        Ok(batch.finish()?.publish_if_current(request, current)?.stats)
    }

    /// Commit one optional canopy outcome against an already published ordinary tier.
    pub fn publish_canopy_if_current(
        &self,
        source: NodePacketSource<'_>,
        plan: &NodeTierPlan,
        geometry: &ForestGeometry,
        recipe: ResourceFingerprint,
        canopy: Option<&ForestCanopyBuild>,
        grant: NodeTierGrant,
        current: impl Fn() -> bool,
    ) -> Result<DeltaPublishStats, WorldError> {
        let request = plan.request();
        if !current()
            || self.canopy_recipe(source, geometry)? != Some(recipe)
            || !self.has_current_canopy_tier(source, plan, grant)?
        {
            return Err(invalid(
                "canopy publication requires its current ordinary tier and recipe",
            ));
        }
        let mut batch = self.prepare_batch(source, request, [])?;
        let (key, mesh_key) = self.canopy_keys(plan.node())?;
        let limit = self
            .grant
            .product_bytes
            .min(self.grant.staged_product_bytes);
        let proxy = if let Some(canopy) = canopy {
            let (bytes, bounds) = canopy.mesh.encode(limit)?;
            let body = Body::of(&bytes);
            let mesh = ForestCanopyMesh {
                key: mesh_key.clone(),
                body: ResourceFingerprint::from(body).into(),
                vertices: canopy.mesh.positions.len() as u32,
                indices: canopy.mesh.indices.len() as u32,
                origin: canopy.origin,
                bounds,
            };
            if super::fingerprint(&self.derived, &mesh_key)? != Some(body) {
                let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &mesh_key)?;
                file.write_all(&bytes)
                    .map_err(|error| resource_io(&mesh_key, error))?;
                batch.prepared.changed.push(mesh_key);
            }
            Some(CanopyProduct {
                mesh,
                quality: canopy.quality,
                source_draws: canopy.source_draws.clone(),
            })
        } else {
            if super::fingerprint(&self.derived, &mesh_key)?.is_some() {
                batch.prepared.removed.push(mesh_key);
            }
            None
        };
        let record = CanopyRecord::new(plan, geometry, recipe, proxy)?;
        let bytes = batch.prepared.stage_record(
            &key,
            &record,
            grant.record_bytes.min(batch.write_metadata),
        )?;
        batch.write_metadata -= bytes;
        batch.prepared.changed.push(key);
        Ok(batch.finish()?.publish_if_current(request, current)?.stats)
    }

    /// Publish the selected tier plans with one CAS on the existing node-packet
    /// publication marker. Their exact lower slabs must already be current.
    pub fn publish_tiers_if_current<'p>(
        &self,
        source: NodePacketSource<'_>,
        plans: impl IntoIterator<Item = &'p NodeTierPlan>,
        request: HlodRequest,
        grant: NodeTierGrant,
        current: impl Fn() -> bool,
    ) -> Result<DeltaPublishStats, WorldError> {
        let mut batch = self.prepare_batch(source, request, [])?;
        let mut staged = BTreeSet::new();
        let mut slabs = BTreeMap::new();
        for plan in plans {
            if !staged.insert(plan.node()) {
                return Err(invalid("duplicate node in HLOD tier publication"));
            }
            batch.stage_tier(plan, grant, &mut slabs, &current)?;
        }
        Ok(batch.finish()?.publish_if_current(request, current)?.stats)
    }

    pub fn prepare_batch<'a>(
        &'a self,
        source: NodePacketSource<'a>,
        request: HlodRequest,
        parents: impl IntoIterator<Item = HlodNode>,
    ) -> Result<NodePacketBatch<'a>, WorldError> {
        self.require_source(source)?;
        if !source.resolver.matches_packed_placements(source.pages) {
            return Err(invalid(
                "HLOD node batch requires the current packed source",
            ));
        }
        let marker = format!("{}/publication.json", self.prefix);
        let prior = read_receipt::<Publication>(&self.derived, &marker, self.grant.metadata_bytes)?;
        if let Some((_, record)) = &prior
            && (!record.target.same_owner(&self.target) || record.revision == 0)
        {
            return Err(invalid("invalid HLOD node packet publication marker"));
        }
        let (predecessor, revision) =
            prior.map_or((None, 0), |(body, record)| (Some(body), record.revision));
        let read_metadata = self.grant.metadata_bytes - predecessor.map_or(0, |body| body.len);
        let mut parents = collect_parents(parents, self.grant.metadata_bytes)?;
        parents.sort_unstable();
        if parents.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("duplicate parent in HLOD node batch"));
        }
        Ok(NodePacketBatch {
            store: self,
            source,
            pending: parents.into(),
            revision,
            read_metadata,
            write_metadata: self.grant.metadata_bytes,
            staged_product_bytes: 0,
            failed: false,
            prepared: PreparedNodePacketBatch {
                output: self.output.clone(),
                marker,
                predecessor,
                stage: None,
                changed: Vec::new(),
                removed: Vec::new(),
                entries: Vec::new(),
                request,
                write_bytes: self.grant.write_bytes,
            },
        })
    }
}

impl NodePacketBatch<'_> {
    fn stage_tier(
        &mut self,
        plan: &NodeTierPlan,
        grant: NodeTierGrant,
        slabs: &mut BTreeMap<[i128; 2], NodeTierSlabReceipt>,
        current: &impl Fn() -> bool,
    ) -> Result<(), WorldError> {
        if !current() || plan.request() != self.prepared.request {
            return Err(invalid("HLOD tier publication request changed"));
        }
        self.store.require_tier_scope(plan)?;
        plan.admit(grant)?;
        if !plan.lower_donors_are_current(self.source)? {
            return Err(invalid(
                "HLOD tier publication refers to stale lower donors",
            ));
        }
        for slab in plan.slabs() {
            match slabs.entry(slab.cell) {
                std::collections::btree_map::Entry::Occupied(entry) if entry.get() == slab => {}
                std::collections::btree_map::Entry::Vacant(entry)
                    if self.store.tier_slab_is_current(
                        self.source,
                        slab,
                        &mut self.read_metadata,
                    )? =>
                {
                    entry.insert(*slab);
                }
                _ => {
                    return Err(invalid(
                        "HLOD tier publication refers to a stale lower slab",
                    ));
                }
            }
        }
        let key = self.store.tier_key(plan.node())?;
        if let Some((body, previous)) = read_receipt::<TierRecord>(
            &self.store.derived,
            &key,
            self.read_metadata.min(grant.record_bytes),
        )? {
            self.read_metadata -= body.len;
            if plan.validate_record(previous)?.is_some() {
                return Ok(());
            }
        }
        let bytes = self.prepared.stage_record(
            &key,
            plan.record(),
            self.write_metadata.min(grant.record_bytes),
        )?;
        self.write_metadata -= bytes;
        self.prepared.changed.push(key);
        Ok(())
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Stage at most this window's job grant, retaining only disk staging and receipts
    /// between windows. The caller supplies the per-node source/decode grant to produce.
    pub fn advance(
        &mut self,
        max_jobs: usize,
        mut select_lod: impl FnMut(&str) -> Option<usize>,
        current: impl Fn() -> bool,
        mut produce: impl FnMut(HlodNode) -> Result<NodePacket, WorldError>,
    ) -> Result<usize, WorldError> {
        if self.failed {
            return Err(invalid("HLOD node batch already failed"));
        }
        let admitted = self.pending().min(max_jobs);
        for _ in 0..admitted {
            let parent = *self.pending.front().expect("admitted pending parent");
            let result = if current() {
                produce(parent)
                    .and_then(|packet| self.stage_next(&packet, &mut select_lod, &current))
            } else {
                Err(invalid("HLOD node publication request changed"))
            };
            if let Err(error) = result {
                self.failed = true;
                self.prepared.stage.take();
                return Err(error);
            }
        }
        Ok(admitted)
    }

    pub(super) fn stage_next(
        &mut self,
        packet: &NodePacket,
        select_lod: impl FnMut(&str) -> Option<usize>,
        current: &impl Fn() -> bool,
    ) -> Result<(), WorldError> {
        let request = self.prepared.request;
        if !current() || !packet.matches_request(request) {
            return Err(invalid("HLOD node publication request changed"));
        }
        let parent = packet.parent();
        if self.pending.front() != Some(&parent) {
            return Err(invalid(
                "HLOD node batch producer returned a different parent",
            ));
        }
        let source = self.source;
        if !packet.dependencies_are_current(
            source.pages,
            source.resolver,
            source.recipe,
            select_lod,
        )? {
            return Err(invalid(
                "HLOD node packet source changed before publication",
            ));
        }
        let identity = codec::identity(packet);
        let (marker, product) = self.store.keys(parent)?;
        let prior = self.store.manifest(&marker, parent, self.read_metadata)?;
        if let Some((body, _)) = &prior {
            self.read_metadata -= body.len;
        }
        let previous = prior.as_ref().map(|(_, receipt)| receipt);
        let mut retained = None;
        if let Some(old) = previous.filter(|old| old.identity == identity)
            && retained_body(&self.store.derived, &product, old.body)?
        {
            retained = Some(old.body);
        }
        let body = match retained {
            Some(body) => body,
            None => self.stage_product(product, packet)?,
        };
        let receipt = NodeManifest {
            version: NodeManifest::CURRENT_VERSION,
            target: self.store.target.clone(),
            parent: parent.xz(),
            selection: codec::selection_identity(source, parent)?,
            identity,
            shards: packet
                .shards()
                .iter()
                .map(|shard| Shard {
                    id: shard.page.shard,
                    body: shard.body.into(),
                })
                .collect(),
            body,
        };
        if retained.is_none() || previous != Some(&receipt) {
            let size = self
                .prepared
                .stage_record(&marker, &receipt, self.write_metadata)?;
            self.write_metadata -= size;
            self.prepared.changed.push(marker);
        }
        self.prepared.entries.push(PublishedNodePacketEntry {
            parent,
            identity,
            body: body.into(),
            reused_body: retained.is_some(),
        });
        self.pending.pop_front();
        Ok(())
    }

    fn stage_product(&mut self, key: String, packet: &NodePacket) -> Result<Body, WorldError> {
        let limit = self
            .store
            .grant
            .product_bytes
            .min(self.store.grant.staged_product_bytes - self.staged_product_bytes);
        let file = stage_file(ensure_stage(&mut self.prepared.stage)?, &key)?;
        let mut writer = ProductWriter::new(file, limit);
        let mut output = BufWriter::new(&mut writer);
        codec::write(packet, &mut output, limit)?;
        output.flush().map_err(|error| resource_io(&key, error))?;
        drop(output);
        let body = writer
            .complete()
            .map_err(|error| resource_io(&key, error))?;
        self.staged_product_bytes += body.len;
        self.prepared.changed.push(key);
        Ok(body)
    }

    pub fn finish(mut self) -> Result<PreparedNodePacketBatch, WorldError> {
        if self.failed || !self.pending.is_empty() {
            return Err(invalid("HLOD node batch is incomplete"));
        }
        if !self.prepared.changed.is_empty() {
            let next = Publication {
                version: Publication::CURRENT_VERSION,
                target: self.store.target.clone(),
                revision: self
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| invalid("HLOD node packet publication revision exhausted"))?,
            };
            let marker = self.prepared.marker.clone();
            self.prepared
                .stage_record(&marker, &next, self.write_metadata)?;
            self.prepared.changed.push(marker);
        }
        Ok(self.prepared)
    }
}

impl PreparedNodePacketBatch {
    fn stage_record<R: Record>(
        &mut self,
        key: &str,
        record: &R,
        limit: u64,
    ) -> Result<u64, WorldError> {
        Ok(self.stage_record_body(key, record, limit)?.len)
    }

    fn stage_record_body<R: Record>(
        &mut self,
        key: &str,
        record: &R,
        limit: u64,
    ) -> Result<Body, WorldError> {
        let file = stage_file(ensure_stage(&mut self.stage)?, key)?;
        let mut writer = ProductWriter::new(file, limit);
        serde_json::to_writer(&mut writer, record).map_err(|source| WorldError::Json {
            record: R::NAME,
            source,
        })?;
        writer.complete().map_err(|error| resource_io(key, error))
    }

    pub fn publish_if_current(
        self,
        request: HlodRequest,
        current: impl Fn() -> bool,
    ) -> Result<PublishedNodePacketBatch, WorldError> {
        if request != self.request || !current() {
            return Err(invalid("HLOD node publication request changed"));
        }
        let changed: Vec<_> = self.changed.iter().map(String::as_str).collect();
        let removed: Vec<_> = self.removed.iter().map(String::as_str).collect();
        let stats = publish_staged_delta(
            self.stage.as_ref(),
            &self.output,
            DeltaPublication {
                marker: &self.marker,
                expected_marker: self.predecessor.map(Into::into),
                changed: &changed,
                removed: &removed,
                aliases: &[],
                max_written_bytes: self.write_bytes,
            },
            Some(&current),
            // The current catalog can contain an entire offline regional cook.
            // Per-window writes pay for new bodies and catalog growth.
            true,
        )?;
        Ok(PublishedNodePacketBatch {
            request,
            entries: self.entries,
            stats,
        })
    }
}

fn collect_parents(
    parents: impl IntoIterator<Item = HlodNode>,
    metadata_bytes: u64,
) -> Result<Vec<HlodNode>, WorldError> {
    let mut plan = Vec::new();
    let parent_bytes = (size_of::<HlodNode>() + size_of::<PublishedNodePacketEntry>()) as u64;
    let max_parents = metadata_bytes / parent_bytes;
    for parent in parents {
        if parent.level() != HlodLevel::Cell256 {
            return Err(invalid("HLOD node batch requires 256 m parents"));
        }
        if plan.len() as u64 >= max_parents {
            return Err(invalid("HLOD node batch plan exceeds its metadata grant"));
        }
        plan.try_reserve(1)
            .map_err(|error| invalid(format!("allocate HLOD node batch: {error}")))?;
        plan.push(parent);
    }
    Ok(plan)
}
