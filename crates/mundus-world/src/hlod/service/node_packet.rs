//! Per-parent derived receipts and atomic packet publication.
//!
//! The private catalogue and a target's publication marker fence every writer. A bounded batch updates
//! all staged parent receipts and packets in one replacement of the pack catalog.

mod batch;
mod canopy;
mod prepared;

pub use batch::{
    NodePacketBatch, PreparedNodePacketBatch, PublishedCanopies, PublishedCanopyCatalogue,
    PublishedNodePacketBatch, PublishedNodePacketEntry,
};
pub use prepared::{PreparedSlabReceipt, PreparedTierReceipt};

use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use mundus_vfs::{DeltaPublishStats, Mount, PublicationGuard, ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use super::{
    Body, DerivedCatalog, HlodProductService, HlodProductTarget, HlodPublicationGrant, fingerprint,
    open_derived,
};
use crate::hlod::node_packet::NodePacket;
use crate::hlod::node_packet::codec::{
    self, NodePacketIdentity, NodePacketProof, NodePacketReadGrant, NodePacketSource,
};
use crate::hlod::node_packet::tier::{
    NodeTierGrant, NodeTierPayload, NodeTierPlan, NodeTierSlab, NodeTierSlabReceipt, TierRecord,
};
use crate::hlod::placement_contributions::PlacementShardProvenance;
use crate::hlod::{HlodLevel, HlodNode, HlodRequest};
use crate::{PlacementPageId, Record, WorldError, decode, invalid, resource_io};

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct NodeManifest {
    version: u32,
    target: HlodProductTarget,
    parent: [i128; 2],
    selection: [u8; 32],
    identity: NodePacketIdentity,
    shards: Vec<Shard>,
    body: Body,
}

impl Record for NodeManifest {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "HLOD node packet receipt";

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Shard {
    id: u64,
    body: Body,
}

/// An immutable snapshot of a private derived pack. Reopen this store after publishing
/// or losing publication's compare-and-swap. Open authored sources separately.
pub struct NodePacketStore {
    output: PathBuf,
    reader: NodePacketReader,
}

/// Read-only access to canonical packet and tier records in an immutable VFS.
#[derive(Clone)]
pub struct NodePacketReader {
    derived: Vfs,
    private_catalog: Option<DerivedCatalog>,
    target: HlodProductTarget,
    prefix: String,
    grant: HlodPublicationGrant,
}

pub struct PublishedNodePacket {
    /// The caller rechecks this request before accepting a packet for live selection.
    pub request: HlodRequest,
    pub identity: NodePacketIdentity,
    pub body: ResourceFingerprint,
    pub reused_body: bool,
    pub stats: DeltaPublishStats,
}

impl HlodProductService {
    /// Open the derived store without a full placement ingestion or manifest scan.
    pub fn open_node_packets(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
    ) -> Result<NodePacketStore, WorldError> {
        NodePacketStore::open_with(output, target, grant, Mount::packed)
    }

    pub fn open_node_packets_if_current(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
        current: impl Fn() -> bool,
    ) -> Result<NodePacketStore, WorldError> {
        NodePacketStore::open_with(output, target, grant, |path| {
            Mount::packed_if_current(path, current)
        })
    }
}

impl NodePacketStore {
    /// Identifies the exact checked catalogue retained by this store.
    pub fn catalog_digest(&self) -> Option<[u8; 32]> {
        self.reader.catalog_digest()
    }

    pub fn into_reader(self) -> NodePacketReader {
        self.reader
    }

    fn open_with(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
        open_mount: impl FnOnce(&Path) -> io::Result<Mount>,
    ) -> Result<Self, WorldError> {
        let (derived, private_catalog) = open_derived(output, open_mount)?;
        let mut reader = NodePacketReader::new(derived, target, grant)?;
        reader.private_catalog = private_catalog;
        Ok(Self {
            output: output.into(),
            reader,
        })
    }

    /// Stage exactly one current packet and its authority receipt. A source shard edit
    /// with unchanged selected rows and donors replaces only the receipt.
    pub fn publish_if_current(
        &self,
        source: NodePacketSource<'_>,
        packet: &NodePacket,
        request: HlodRequest,
        select_lod: impl FnMut(&str) -> Option<usize>,
        current: impl Fn() -> bool,
    ) -> Result<PublishedNodePacket, WorldError> {
        self.publish_guarded(
            source,
            packet,
            request,
            select_lod,
            PublicationGuard::request_only(&current),
        )
    }

    pub fn publish_guarded(
        &self,
        source: NodePacketSource<'_>,
        packet: &NodePacket,
        request: HlodRequest,
        select_lod: impl FnMut(&str) -> Option<usize>,
        guard: PublicationGuard<'_>,
    ) -> Result<PublishedNodePacket, WorldError> {
        let mut batch = self.prepare_batch(source, request, [packet.parent()])?;
        batch.stage_next(packet, select_lod, &|| guard.is_current())?;
        let mut published = batch.finish()?.publish_guarded(request, guard)?;
        let entry = published
            .entries
            .pop()
            .expect("one requested parent committed");
        Ok(PublishedNodePacket {
            request,
            identity: entry.identity,
            body: entry.body,
            reused_body: entry.reused_body,
            stats: published.stats,
        })
    }
}

impl Deref for NodePacketStore {
    type Target = NodePacketReader;

    fn deref(&self) -> &Self::Target {
        &self.reader
    }
}

impl NodePacketReader {
    pub fn new(
        derived: Vfs,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
    ) -> Result<Self, WorldError> {
        let prefix = format!("{}/node-packets/256", target.prefix()?);
        Ok(Self {
            derived,
            private_catalog: None,
            target,
            prefix,
            grant,
        })
    }

    /// Exact catalogue digest for a reader opened through the private store.
    /// Authored readers may span several catalogues and have no single digest.
    pub fn catalog_digest(&self) -> Option<[u8; 32]> {
        self.private_catalog.map(|catalogue| catalogue.digest)
    }

    /// Read one parent receipt and, if its shard proof is current, one bounded product.
    /// The resulting packet binds the caller's live request to that immutable source.
    pub fn reopen(
        &self,
        source: NodePacketSource<'_>,
        parent: HlodNode,
        request: HlodRequest,
        grant: NodePacketReadGrant,
        select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<Option<NodePacket>, WorldError> {
        Ok(self
            .reopen_with_layout(source, parent, request, grant, select_lod)?
            .map(|(packet, _, _, _)| packet))
    }

    /// A lower slab carries the authenticated body layout identity in addition to
    /// the packet's exact semantic membership proof.
    pub fn reopen_tier_slab(
        &self,
        source: NodePacketSource<'_>,
        parent: HlodNode,
        request: HlodRequest,
        grant: NodePacketReadGrant,
        select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<Option<NodeTierSlab>, WorldError> {
        Ok(self
            .reopen_with_layout(source, parent, request, grant, select_lod)?
            .map(|(packet, layout, manifest, selection)| {
                let slab = NodeTierSlab::reopened(packet, layout);
                match self.private_catalog {
                    Some(catalogue) => slab.with_publication_witness(
                        catalogue.root,
                        source.pages.index_fingerprint(),
                        selection,
                        manifest,
                    ),
                    None => slab,
                }
            }))
    }

    /// Check the current store's exact layout receipt for a previously verified
    /// slab of the same pinned source and request, without decoding poses again.
    pub fn retained_tier_slab_is_current(
        &self,
        source: NodePacketSource<'_>,
        slab: &NodeTierSlab,
        request: HlodRequest,
    ) -> Result<bool, WorldError> {
        self.require_source(source)?;
        if !slab.packet().matches_request(request) {
            return Ok(false);
        }
        let mut read_metadata = self.grant.metadata_bytes;
        self.tier_slab_is_current(source, slab.receipt(), &mut read_metadata)
    }

    fn reopen_with_layout(
        &self,
        source: NodePacketSource<'_>,
        parent: HlodNode,
        request: HlodRequest,
        mut grant: NodePacketReadGrant,
        select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<
        Option<(
            NodePacket,
            ResourceFingerprint,
            ResourceFingerprint,
            [u8; 32],
        )>,
        WorldError,
    > {
        self.require_source(source)?;
        let (marker, product) = self.keys(parent)?;
        let Some((manifest_body, manifest)) =
            self.manifest(&marker, parent, self.grant.metadata_bytes)?
        else {
            return Ok(None);
        };
        if manifest.target != self.target {
            return Ok(None);
        }
        let shards: Vec<_> = manifest
            .shards
            .iter()
            .map(|shard| PlacementShardProvenance {
                page: PlacementPageId {
                    cell: parent.xz(),
                    shard: shard.id,
                },
                body: shard.body.into(),
            })
            .collect();
        if !codec::placement_inputs_are_current(source, parent, &shards, manifest.selection)? {
            return Ok(None);
        }
        grant.product_bytes = grant.product_bytes.min(self.grant.product_bytes);
        let read = read_body(
            &self.derived,
            &product,
            manifest.body,
            grant.product_bytes.min(grant.working_bytes),
        )?;
        let packet = codec::reopen_current(
            source,
            NodePacketProof {
                parent,
                shards: &shards,
                selection: manifest.selection,
                identity: manifest.identity,
                body: manifest.body.into(),
            },
            &read,
            grant,
            request,
            select_lod,
        )?;
        Ok(packet.map(|packet| {
            (
                packet,
                manifest.body.into(),
                manifest_body.into(),
                manifest.selection,
            )
        }))
    }

    /// Confirm one bounded tier record against a plan derived from the current
    /// canonical slabs, child coverage, and selected derived geometry.
    pub fn reopen_tier(
        &self,
        source: NodePacketSource<'_>,
        expected: &NodeTierPlan,
        grant: NodeTierGrant,
    ) -> Result<Option<NodeTierPlan>, WorldError> {
        self.require_source(source)?;
        self.require_tier_scope(expected)?;
        expected.admit(grant)?;
        let key = self.tier_key(expected.node())?;
        let Some((body, record)) = read_receipt::<TierRecord>(
            &self.derived,
            &key,
            grant.record_bytes.min(self.grant.metadata_bytes),
        )?
        else {
            return Ok(None);
        };
        let Some(plan) = expected.validate_record(record)? else {
            return Ok(None);
        };
        if !plan.lower_donors_are_current(source)? {
            return Ok(None);
        }
        let mut metadata = self.grant.metadata_bytes - body.len;
        for slab in plan.slabs() {
            if !self.tier_slab_is_current(source, slab, &mut metadata)? {
                return Ok(None);
            }
        }
        Ok(Some(plan))
    }

    /// Copy the existing authenticated slab resources into a shipping pack.
    pub fn export_slab(
        &self,
        node: HlodNode,
        mut write: impl FnMut(&str, &[u8]) -> Result<(), WorldError>,
    ) -> Result<(), WorldError> {
        let (marker, product) = self.keys(node)?;
        let Some((receipt, manifest)) = self.manifest(&marker, node, self.grant.metadata_bytes)?
        else {
            return Err(invalid("shipping HLOD slab lacks its current receipt"));
        };
        let bytes = read_body(&self.derived, &marker, receipt, self.grant.metadata_bytes)?;
        write(&marker, &bytes)?;
        let bytes = read_body(
            &self.derived,
            &product,
            manifest.body,
            self.grant.product_bytes,
        )?;
        write(&product, &bytes)
    }

    pub fn has_tier(&self, node: HlodNode) -> bool {
        self.tier_key(node)
            .is_ok_and(|key| self.derived.resource_len(&key).is_ok())
    }

    /// Copy a reconciled tier record in the same format used by the runtime.
    pub fn export_tier(
        &self,
        node: HlodNode,
        write: impl FnOnce(&str, &[u8]) -> Result<(), WorldError>,
    ) -> Result<(), WorldError> {
        let key = self.tier_key(node)?;
        let Some(body) = fingerprint(&self.derived, &key)? else {
            return Err(invalid("shipping HLOD tier lacks its current receipt"));
        };
        let bytes = read_body(&self.derived, &key, body, self.grant.metadata_bytes)?;
        write(&key, &bytes)
    }

    fn require_source(&self, source: NodePacketSource<'_>) -> Result<(), WorldError> {
        if source.pages.source().1.id != self.target.world
            || source.pages.space().id != self.target.space
        {
            return Err(invalid(
                "HLOD node packet source belongs to a different world or space",
            ));
        }
        Ok(())
    }

    fn keys(&self, parent: HlodNode) -> Result<(String, String), WorldError> {
        if parent.level() != HlodLevel::Cell256 {
            return Err(invalid("HLOD node packet store requires a 256 m parent"));
        }
        let [x, z] = parent.xz();
        let key = format!("{}/{x}/{z}", self.prefix);
        Ok((format!("{key}/receipt.json"), format!("{key}/packet.bin")))
    }

    fn tier_key(&self, node: HlodNode) -> Result<String, WorldError> {
        let [x, z] = node.xz();
        let meters = node.level().width_meters();
        Ok(format!(
            "{}/node-tiers/{meters}/{x}/{z}/tier.json",
            self.target.prefix()?
        ))
    }

    fn require_tier_scope(&self, plan: &NodeTierPlan) -> Result<(), WorldError> {
        if plan.record().world != self.target.world || plan.record().space != self.target.space {
            return Err(invalid("HLOD tier belongs to a different world or space"));
        }
        Ok(())
    }

    fn tier_slab_is_current(
        &self,
        source: NodePacketSource<'_>,
        slab: &NodeTierSlabReceipt,
        read_metadata: &mut u64,
    ) -> Result<bool, WorldError> {
        let node = HlodNode::new(HlodLevel::Cell256, slab.cell)?;
        let (marker, product) = self.keys(node)?;
        let Some((body, receipt)) = self.manifest(&marker, node, *read_metadata)? else {
            return Ok(false);
        };
        *read_metadata -= body.len;
        if receipt.target != self.target
            || receipt.identity.placements != slab.membership
            || NodeTierPayload::from(ResourceFingerprint::from(receipt.body)) != slab.layout
            || !super::retained_body(&self.derived, &product, receipt.body)?
        {
            return Ok(false);
        }
        let shards: Vec<_> = receipt
            .shards
            .iter()
            .map(|shard| PlacementShardProvenance {
                page: PlacementPageId {
                    cell: slab.cell,
                    shard: shard.id,
                },
                body: shard.body.into(),
            })
            .collect();
        codec::placement_inputs_are_current(source, node, &shards, receipt.selection)
    }

    fn manifest(
        &self,
        key: &str,
        parent: HlodNode,
        max_bytes: u64,
    ) -> Result<Option<(Body, NodeManifest)>, WorldError> {
        let Some((body, manifest)) = read_receipt::<NodeManifest>(&self.derived, key, max_bytes)?
        else {
            return Ok(None);
        };
        if !manifest.target.same_owner(&self.target)
            || manifest.parent != parent.xz()
            || manifest.body.len == 0
            || manifest.shards.iter().any(|shard| shard.body.len == 0)
            || !manifest
                .shards
                .windows(2)
                .all(|pair| pair[0].id < pair[1].id)
        {
            return Err(invalid("invalid HLOD node packet receipt"));
        }
        Ok(Some((body, manifest)))
    }
}

fn read_receipt<R: Record>(
    derived: &Vfs,
    key: &str,
    max_bytes: u64,
) -> Result<Option<(Body, R)>, WorldError> {
    let Some(body) = fingerprint(derived, key)? else {
        return Ok(None);
    };
    let bytes = read_body(derived, key, body, max_bytes)?;
    if Body::of(&bytes) != body {
        return Err(invalid("HLOD node packet receipt body digest mismatch"));
    }
    Ok(Some((body, decode(&bytes)?)))
}

fn read_body(derived: &Vfs, key: &str, body: Body, max_bytes: u64) -> Result<Vec<u8>, WorldError> {
    if body.len > max_bytes || body.len > isize::MAX as u64 {
        return Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes: body.len,
            available_bytes: max_bytes.min(isize::MAX as u64),
        });
    }
    if fingerprint(derived, key)? != Some(body) {
        return Err(invalid(
            "HLOD node packet disagrees with its catalog receipt",
        ));
    }
    let read = derived
        .read_range_exact_measured(key, 0..body.len, body.len)
        .map_err(|error| resource_io(key, error))?;
    Ok(read.bytes)
}
