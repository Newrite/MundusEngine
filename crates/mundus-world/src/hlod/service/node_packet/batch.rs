use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use mundus_vfs::{DeltaPublication, PublicationGuard};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::hlod::forest_canopy::{
    CanopyCatalogueRecord, CanopyProduct, CanopyRecord, ForestCanopyBuild, ForestCanopyMesh,
    ForestCanopyRegionBuild,
};
use crate::hlod::forest_geometry::ForestGeometry;
use crate::hlod::forest_visual::{CATALOGUE_KEY, product_key};
use crate::hlod::node_packet::tier::{
    NodeTierGrant, NodeTierPlan, NodeTierSlabReceipt, TierRecord,
};

use super::super::{
    DeltaGuard, ProductWriter, ensure_stage, publish_staged_delta, retained_body, stage_file,
};
use super::{
    Body, DeltaPublishStats, HlodLevel, HlodNode, HlodProductTarget, HlodRequest, NodeManifest,
    NodePacket, NodePacketIdentity, NodePacketReader, NodePacketSource, NodePacketStore, Record,
    ResourceFingerprint, Shard, WorldError, codec, invalid, read_receipt, resource_io,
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
    catalog_digest: Option<[u8; 32]>,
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

pub struct PublishedCanopies {
    pub processed: usize,
    pub serialization: Duration,
    pub writing: Duration,
    pub stats: DeltaPublishStats,
}

pub struct PublishedCanopyCatalogue {
    pub construction: Duration,
    pub serialization: Duration,
    pub writing: Duration,
    pub stats: DeltaPublishStats,
}

impl NodePacketStore {
    /// Publish the prepared dependency inventory after each referenced product
    /// has been completed. The optional visual catalogue travels in the same
    /// immutable index as its inventory.
    pub fn publish_forest_preparation(
        &self,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        inventory: &[u8],
        visual_catalogue: Option<&[u8]>,
        canopy_catalogue: Option<&[u8]>,
        guard: PublicationGuard<'_>,
    ) -> Result<DeltaPublishStats, WorldError> {
        let mut batch = self.prepare_batch(source, request, [])?;
        let key = self.forest_preparation_key()?;
        let mut records = vec![(key, inventory)];
        if let Some(catalogue) = visual_catalogue {
            records.push((CATALOGUE_KEY.into(), catalogue));
        }
        if let Some(catalogue) = canopy_catalogue {
            records.push((self.canopy_catalogue_key()?, catalogue));
        }
        for (key, bytes) in records {
            if retained_body(&self.derived, &key, Body::of(bytes))? {
                continue;
            }
            let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &key)?;
            file.write_all(bytes)
                .map_err(|error| resource_io(&key, error))?;
            batch.prepared.changed.push(key);
        }
        Ok(batch.finish()?.publish_guarded(request, guard)?.stats)
    }

    /// Publish content-addressed visual bodies prepared for the current
    /// forest store. The sealed inventory is written separately and last.
    pub fn publish_prepared_visual(
        &self,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        product: [u8; 32],
        bytes: &[u8],
        guard: PublicationGuard<'_>,
    ) -> Result<DeltaPublishStats, WorldError> {
        let key = product_key(product);
        if retained_body(&self.derived, &key, Body::of(bytes))? {
            return Ok(DeltaPublishStats::default());
        }
        let mut batch = self.prepare_batch(source, request, [])?;
        let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &key)?;
        file.write_all(bytes)
            .map_err(|error| resource_io(&key, error))?;
        batch.prepared.changed.push(key);
        Ok(batch.finish()?.publish_guarded(request, guard)?.stats)
    }

    /// Publish standalone coverage after the cooker finishes the region or
    /// world. The v2 fit receipts and position bodies remain immutable inputs.
    pub fn publish_canopy_catalogue(
        &self,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        regions: Vec<ForestCanopyRegionBuild>,
        replace: Option<HlodNode>,
        max_bytes: u64,
        guard: PublicationGuard<'_>,
    ) -> Result<PublishedCanopyCatalogue, WorldError> {
        let before = Instant::now();
        let key = self.canopy_catalogue_key()?;
        let mut batch = self.prepare_batch(source, request, [])?;
        let record = self.build_canopy_catalogue(source, regions, replace, max_bytes)?;
        let construction = before.elapsed();
        let before = Instant::now();
        let bytes = encode_canopy_catalogue(&record, max_bytes)?;
        let body = Body::of(&bytes);
        let serialization = before.elapsed();
        let before = Instant::now();
        if retained_body(&self.derived, &key, body)? {
            return Ok(PublishedCanopyCatalogue {
                construction,
                serialization,
                writing: before.elapsed(),
                stats: batch.finish()?.publish_guarded(request, guard)?.stats,
            });
        }
        let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &key)?;
        file.write_all(&bytes)
            .map_err(|error| resource_io(&key, error))?;
        batch.prepared.changed.push(key);
        let stats = batch.finish()?.publish_guarded(request, guard)?.stats;
        Ok(PublishedCanopyCatalogue {
            construction,
            serialization,
            writing: before.elapsed(),
            stats,
        })
    }

    /// Commit the largest grant-admitted prefix against current ordinary tiers.
    /// Every existing body outside this prefix keeps its immutable shard address.
    pub fn publish_canopies<'p>(
        &self,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        geometry: &ForestGeometry,
        tier_snapshot: &NodePacketReader,
        recipe: ResourceFingerprint,
        outcomes: impl IntoIterator<Item = (&'p NodeTierPlan, Option<&'p ForestCanopyBuild>)>,
        grant: NodeTierGrant,
        publication: PublicationGuard<'_>,
    ) -> Result<PublishedCanopies, WorldError> {
        if !publication.is_current() || self.canopy_recipe(source, geometry)? != Some(recipe) {
            return Err(invalid("canopy publication requires its current recipe"));
        }
        let mut batch = self.prepare_batch(source, request, [])?;
        let mut processed = 0;
        let mut serialization = Duration::ZERO;
        let mut writing = Duration::ZERO;
        let mut staged = BTreeSet::new();
        let marker_bytes = serde_json::to_vec(&batch.next_marker()?)
            .map_err(|source| WorldError::Json {
                record: Publication::NAME,
                source,
            })?
            .len() as u64;
        for (plan, canopy) in outcomes {
            if !publication.is_current() || plan.request() != request || !staged.insert(plan.node())
            {
                return Err(invalid(
                    "canopy publication requires distinct current ordinary tiers",
                ));
            }
            if !self.has_current_canopy_tier(source, plan, grant)? {
                if self.target == tier_snapshot.target
                    && matches!(
                        (self.reader.private_catalog, tier_snapshot.private_catalog),
                        (Some(current), Some(prior))
                            if current.root == prior.root && current.digest != prior.digest
                    )
                    && tier_snapshot.reopen_tier(source, plan, grant)?.is_some()
                {
                    return Err(resource_io(
                        &self.tier_key(plan.node())?,
                        std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "validated ordinary tier was superseded before canopy publication",
                        ),
                    ));
                }
                return Err(invalid(
                    "canopy publication requires a verified ordinary tier",
                ));
            }
            let (key, mesh_key) = self.canopy_keys(plan.node())?;
            let before = Instant::now();
            let (mesh_bytes, proxy) = if let Some(canopy) = canopy {
                let (bytes, bounds) = canopy.mesh.encode(self.grant.product_bytes)?;
                let body = Body::of(&bytes);
                let mesh = ForestCanopyMesh {
                    key: mesh_key.clone(),
                    body: ResourceFingerprint::from(body).into(),
                    vertices: canopy.mesh.positions.len() as u32,
                    indices: canopy.mesh.indices.len() as u32,
                    origin: canopy.origin,
                    bounds,
                };
                (
                    Some((bytes, body)),
                    Some(CanopyProduct {
                        mesh,
                        quality: canopy.quality,
                        source_draws: canopy.source_draws.clone(),
                    }),
                )
            } else {
                (None, None)
            };
            let record = CanopyRecord::new(plan, geometry, recipe, proxy)?;
            let record = serde_json::to_vec(&record).map_err(|source| WorldError::Json {
                record: CanopyRecord::NAME,
                source,
            })?;
            let record_bytes = record.len() as u64;
            if record_bytes > grant.record_bytes {
                return Err(invalid("canopy receipt exceeds its record byte grant"));
            }
            serialization += before.elapsed();

            let before = Instant::now();
            let mut changed_mesh = None;
            if let Some((bytes, body)) = mesh_bytes {
                if !retained_body(&self.derived, &mesh_key, body)? {
                    changed_mesh = Some(bytes);
                }
            }
            let product_bytes = changed_mesh.as_ref().map_or(0, |bytes| bytes.len() as u64);
            let stage_bytes = batch.staged_product_bytes.saturating_add(product_bytes);
            let metadata_bytes = self.grant.metadata_bytes - batch.write_metadata;
            let staged_bytes = metadata_bytes
                .saturating_add(record_bytes)
                .saturating_add(stage_bytes);
            if stage_bytes > self.grant.staged_product_bytes
                || record_bytes.saturating_add(marker_bytes) > batch.write_metadata
                || staged_bytes.saturating_add(marker_bytes) > self.grant.write_bytes
            {
                if processed == 0 {
                    return Err(invalid(
                        "canopy outcome exceeds the publication batch grant",
                    ));
                }
                break;
            }
            if let Some(bytes) = changed_mesh {
                let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &mesh_key)?;
                file.write_all(&bytes)
                    .map_err(|error| resource_io(&mesh_key, error))?;
                batch.prepared.changed.push(mesh_key);
                batch.staged_product_bytes = stage_bytes;
            } else if canopy.is_none() && super::fingerprint(&self.derived, &mesh_key)?.is_some() {
                batch.prepared.removed.push(mesh_key);
            }
            if !retained_body(&self.derived, &key, Body::of(&record))? {
                let mut file = stage_file(ensure_stage(&mut batch.prepared.stage)?, &key)?;
                file.write_all(&record)
                    .map_err(|error| resource_io(&key, error))?;
                batch.prepared.changed.push(key);
                batch.write_metadata -= record_bytes;
            }
            writing += before.elapsed();
            processed += 1;
        }
        let before = Instant::now();
        let stats = batch.finish()?.publish_guarded(request, publication)?.stats;
        writing += before.elapsed();
        Ok(PublishedCanopies {
            processed,
            serialization,
            writing,
            stats,
        })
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
        self.publish_tiers(
            source,
            plans,
            request,
            grant,
            PublicationGuard::request_only(&current),
        )
    }

    pub fn publish_tiers<'p>(
        &self,
        source: NodePacketSource<'_>,
        plans: impl IntoIterator<Item = &'p NodeTierPlan>,
        request: HlodRequest,
        grant: NodeTierGrant,
        publication: PublicationGuard<'_>,
    ) -> Result<DeltaPublishStats, WorldError> {
        let mut batch = self.prepare_batch(source, request, [])?;
        let mut staged = BTreeSet::new();
        let mut slabs = BTreeMap::new();
        for plan in plans {
            if !staged.insert(plan.node()) {
                return Err(invalid("duplicate node in HLOD tier publication"));
            }
            batch.stage_tier(plan, grant, &mut slabs, &|| publication.is_current())?;
        }
        Ok(batch.finish()?.publish_guarded(request, publication)?.stats)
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
                catalog_digest: self.catalog_digest(),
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

impl super::NodePacketReader {
    pub fn encode_full_canopy_catalogue(
        &self,
        source: NodePacketSource<'_>,
        regions: impl IntoIterator<Item = ForestCanopyRegionBuild>,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Duration), WorldError> {
        let before = Instant::now();
        let record =
            self.build_canopy_catalogue(source, regions.into_iter().collect(), None, max_bytes)?;
        let construction = before.elapsed();
        Ok((encode_canopy_catalogue(&record, max_bytes)?, construction))
    }

    fn build_canopy_catalogue(
        &self,
        source: NodePacketSource<'_>,
        regions: Vec<ForestCanopyRegionBuild>,
        replace: Option<HlodNode>,
        max_bytes: u64,
    ) -> Result<CanopyCatalogueRecord, WorldError> {
        let recipe = self
            .canopy_recipe_fingerprint(source)?
            .ok_or_else(|| invalid("canopy catalogue requires its current recipe"))?;
        let mut record = if replace.is_some() {
            read_receipt::<CanopyCatalogueRecord>(
                &self.derived,
                &self.canopy_catalogue_key()?,
                max_bytes,
            )?
            .map(|(_, record)| record)
            .filter(|record| record.target == self.target && record.recipe == recipe.into())
        } else {
            None
        }
        .unwrap_or_else(|| CanopyCatalogueRecord::new(self.target.clone(), recipe));
        record.update(regions, replace)?;
        Ok(record)
    }

    fn forest_preparation_key(&self) -> Result<String, WorldError> {
        Ok(format!("{}/prepared-forest.json", self.target.prefix()?))
    }

    pub fn forest_preparation_bytes(&self, max_bytes: u64) -> Result<Option<Vec<u8>>, WorldError> {
        let key = self.forest_preparation_key()?;
        let Some(body) = super::fingerprint(&self.derived, &key)? else {
            return Ok(None);
        };
        if !retained_body(&self.derived, &key, body)? {
            return Ok(None);
        }
        super::read_body(&self.derived, &key, body, max_bytes).map(Some)
    }

    pub fn prepared_product_snapshot(&self) -> &super::Vfs {
        &self.derived
    }
}

fn encode_canopy_catalogue(
    record: &CanopyCatalogueRecord,
    max_bytes: u64,
) -> Result<Vec<u8>, WorldError> {
    let bytes = serde_json::to_vec(record).map_err(|source| WorldError::Json {
        record: CanopyCatalogueRecord::NAME,
        source,
    })?;
    if bytes.len() as u64 > max_bytes {
        return Err(invalid("canopy catalogue exceeds its publication grant"));
    }
    Ok(bytes)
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
                std::collections::btree_map::Entry::Vacant(entry) => {
                    if !self.store.tier_slab_is_current(
                        self.source,
                        slab,
                        &mut self.read_metadata,
                    )? {
                        let node = HlodNode::new(HlodLevel::Cell256, slab.cell)?;
                        let (marker, _) = self.store.keys(node)?;
                        if let Some(proof) = plan.publication_witness(slab.cell)
                            && self
                                .store
                                .reader
                                .private_catalog
                                .is_some_and(|catalogue| catalogue.root == proof.private_root)
                            && proof.placement_index == self.source.pages.index_fingerprint()
                            && proof.selection == codec::selection_identity(self.source, node)?
                            && super::fingerprint(&self.store.derived, &marker)?
                                != Some(proof.manifest.into())
                        {
                            return Err(resource_io(
                                &marker,
                                std::io::Error::new(
                                    std::io::ErrorKind::WouldBlock,
                                    "validated lower slab was replaced before tier publication",
                                ),
                            ));
                        }
                        return Err(invalid(
                            "HLOD tier publication refers to a stale lower slab",
                        ));
                    }
                    entry.insert(*slab);
                }
                std::collections::btree_map::Entry::Occupied(_) => {
                    return Err(invalid(
                        "HLOD tier publication supplied inconsistent lower slabs",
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
        if !self.prepared.changed.is_empty() || !self.prepared.removed.is_empty() {
            let next = self.next_marker()?;
            let marker = self.prepared.marker.clone();
            self.prepared
                .stage_record(&marker, &next, self.write_metadata)?;
            self.prepared.changed.push(marker);
        }
        Ok(self.prepared)
    }

    fn next_marker(&self) -> Result<Publication, WorldError> {
        Ok(Publication {
            version: Publication::CURRENT_VERSION,
            target: self.store.target.clone(),
            revision: self
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid("HLOD node packet publication revision exhausted"))?,
        })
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
        self.publish_guarded(request, PublicationGuard::request_only(&current))
    }

    pub fn publish_guarded(
        self,
        request: HlodRequest,
        guard: PublicationGuard<'_>,
    ) -> Result<PublishedNodePacketBatch, WorldError> {
        if request != self.request || !guard.is_current() {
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
            // The current catalog can contain an entire offline regional cook.
            // Per-window writes pay for new bodies and catalog growth.
            DeltaGuard::PrivateCatalog(self.catalog_digest, guard),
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
