//! Per-parent derived receipts and atomic packet publication.
//!
//! The receipt owns a CAS for this parent under the target's node-packet prefix. A
//! node update still replaces the pack catalog, so a bulk cook should batch work or
//! use bounded pack partitions.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use mundus_vfs::{DeltaPublication, DeltaPublishStats, Mount, ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use super::{
    Body, HlodProductService, HlodProductTarget, HlodPublicationGrant, ProductWriter, ensure_stage,
    fingerprint, open_derived, publish_staged_delta, retained_body, stage_file,
};
use crate::hlod::node_packet::NodePacket;
use crate::hlod::node_packet::codec::{
    self, NodePacketIdentity, NodePacketProof, NodePacketReadGrant, NodePacketSource,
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
    derived: Vfs,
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
    fn open_with(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
        open_mount: impl FnOnce(&Path) -> io::Result<Mount>,
    ) -> Result<Self, WorldError> {
        let prefix = format!("{}/node-packets/256", target.prefix()?);
        let derived = open_derived(output, open_mount)?;
        Ok(Self {
            output: output.into(),
            derived,
            target,
            prefix,
            grant,
        })
    }

    /// Read one parent receipt and, if its shard proof is current, one bounded product.
    /// The resulting packet binds the caller's live request to that immutable source.
    pub fn reopen(
        &self,
        source: NodePacketSource<'_>,
        parent: HlodNode,
        request: HlodRequest,
        mut grant: NodePacketReadGrant,
        select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<Option<NodePacket>, WorldError> {
        self.require_source(source)?;
        let (marker, product) = self.keys(parent)?;
        let Some((_, manifest)) = self.manifest(&marker, parent)? else {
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
        codec::reopen_current(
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
        )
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
        self.require_source(source)?;
        if !current() || !packet.matches_request(request) {
            return Err(invalid("HLOD node publication request changed"));
        }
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
        let parent = packet.parent();
        let identity = codec::identity(packet);
        let (marker, product) = self.keys(parent)?;
        let prior = self.manifest(&marker, parent)?;
        let previous = prior.as_ref().map(|(_, manifest)| manifest);
        let mut stage = None;
        let mut changed = Vec::new();
        let mut retained = None;
        if let Some(previous) = previous.filter(|prior| prior.identity == identity)
            && retained_body(&self.derived, &product, previous.body)?
        {
            retained = Some(previous.body);
        }
        let body = match retained {
            Some(body) => body,
            None => {
                let path = stage_file(ensure_stage(&mut stage)?, &product)?;
                let limit = self
                    .grant
                    .product_bytes
                    .min(self.grant.staged_product_bytes);
                let mut writer = ProductWriter::new(path, limit);
                let mut buffered = BufWriter::new(&mut writer);
                codec::write(packet, &mut buffered, limit)?;
                buffered
                    .flush()
                    .map_err(|error| resource_io(&product, error))?;
                drop(buffered);
                changed.push(product.as_str());
                writer
                    .complete()
                    .map_err(|error| resource_io(&product, error))?
            }
        };
        let manifest = NodeManifest {
            version: NodeManifest::CURRENT_VERSION,
            target: self.target.clone(),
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
        if !changed.is_empty() || previous != Some(&manifest) {
            let file = stage_file(ensure_stage(&mut stage)?, &marker)?;
            let mut writer = ProductWriter::new(file, self.grant.metadata_bytes);
            serde_json::to_writer(&mut writer, &manifest).map_err(|source| WorldError::Json {
                record: NodeManifest::NAME,
                source,
            })?;
            writer
                .complete()
                .map_err(|error| resource_io(&marker, error))?;
            changed.push(marker.as_str());
        }
        let stats = publish_staged_delta(
            stage.as_ref(),
            &self.output,
            DeltaPublication {
                marker: &marker,
                expected_marker: prior.map(|(body, _)| body.into()),
                changed: &changed,
                removed: &[],
                max_written_bytes: self.grant.write_bytes,
            },
            Some(&current),
        )?;
        Ok(PublishedNodePacket {
            request,
            identity,
            body: body.into(),
            reused_body: retained.is_some(),
            stats,
        })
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

    fn manifest(
        &self,
        key: &str,
        parent: HlodNode,
    ) -> Result<Option<(Body, NodeManifest)>, WorldError> {
        let Some(body) = fingerprint(&self.derived, key)? else {
            return Ok(None);
        };
        let bytes = read_body(&self.derived, key, body, self.grant.metadata_bytes)?;
        if Body::of(&bytes) != body {
            return Err(invalid("HLOD node packet receipt body digest mismatch"));
        }
        let manifest: NodeManifest = decode(&bytes)?;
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
