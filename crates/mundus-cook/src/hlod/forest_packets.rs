//! Authored CPU forest packet reconciliation for an already accepted effective source.

use std::io::ErrorKind;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::Path;

use mundus_vfs::{DeltaPublishStats, Mount, Vfs};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::donors::{DonorRecipe, DonorResolver};
use mundus_world::hlod::node_packet::codec::{
    self, NodePacketIdentity, NodePacketReadGrant, NodePacketSource,
};
use mundus_world::hlod::node_packet::{NodePacket, NodePacketGrant, NodePacketRecipe};
use mundus_world::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodReadBudget, HlodRequest};
use mundus_world::{PlacementPages, WorldError};
use serde::Deserialize;

use super::{EditorSourceGrant, invalid, io, json, keyed};

pub const POLICY_KEY: &str = "settings/forest-node-packets.json";
const VERSION: u32 = 1;
const POLICY_BYTES: u64 = 1 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    world: String,
    space: String,
    profile: String,
    bases: GroupPlacementBases,
    mesh_lod: u32,
    startup_parents: Vec<[i128; 2]>,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    metadata_bytes: NonZeroU64,
    product_bytes: NonZeroU64,
    staged_product_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
    source_payload_bytes: NonZeroU64,
    working_bytes: NonZeroU64,
    max_rows_per_node: NonZeroU32,
    jobs_per_window: NonZeroUsize,
    editor_source: Option<EditorSourceGrant>,
}

pub struct ForestPacketPolicy {
    target: HlodProductTarget,
    bases: GroupPlacementBases,
    mesh_lod: u32,
    startup_parents: Vec<HlodNode>,
    limits: Limits,
}

impl ForestPacketPolicy {
    pub fn read_optional(vfs: &Vfs) -> Result<Option<Self>, WorldError> {
        Self::read_optional_from(vfs, true)
    }

    /// Like the compact editor recipe, a present authored overlay wins over
    /// the editor's loose world source. The cooker still requires packed pages.
    pub fn read_editor_optional(
        source: &Vfs,
        loose_root: Option<&Path>,
    ) -> Result<Option<Self>, WorldError> {
        if let Some(root) = loose_root {
            let mount = Mount::loose(root).map_err(|error| io(POLICY_KEY, error))?;
            if let Some(policy) = Self::read_optional_from(&Vfs::new(vec![mount]), false)? {
                return Ok(Some(policy));
            }
        }
        Self::read_optional_from(source, false)
    }

    fn read_optional_from(vfs: &Vfs, require_packed: bool) -> Result<Option<Self>, WorldError> {
        let len = match vfs.resource_len(POLICY_KEY) {
            Ok(len) => len,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(POLICY_KEY, error)),
        };
        if require_packed && !vfs.is_packed_snapshot() {
            return Err(invalid(
                "forest node packet policy requires an immutable packed source",
            ));
        }
        if len > POLICY_BYTES {
            return Err(WorldError::ReadGrant {
                key: POLICY_KEY.into(),
                required_bytes: len,
                available_bytes: POLICY_BYTES,
            });
        }
        let bytes = vfs
            .read_range_exact_measured(POLICY_KEY, 0..len, len)
            .map_err(|error| io(POLICY_KEY, error))?;
        Self::from_bytes(&bytes.bytes).map(Some)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let Header { version } =
            serde_json::from_slice(bytes).map_err(|error| json(POLICY_KEY, error))?;
        if version != VERSION {
            return Err(WorldError::Version {
                record: POLICY_KEY,
                found: version,
                expected: VERSION,
            });
        }
        let record: Record =
            serde_json::from_slice(bytes).map_err(|error| json(POLICY_KEY, error))?;
        let mut startup_parents = record
            .startup_parents
            .into_iter()
            .map(|xz| HlodNode::new(HlodLevel::Cell256, xz))
            .collect::<Result<Vec<_>, _>>()?;
        startup_parents.sort_unstable();
        if startup_parents.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("duplicate forest startup parent"));
        }
        let recipe = keyed(
            "mundus-cook:forest-node-packets:v1",
            &(record.version, codec::FORMAT_VERSION, record.mesh_lod),
        )?;
        Ok(Self {
            target: HlodProductTarget {
                world: record.world,
                space: record.space,
                profile: record.profile,
                recipe,
            },
            bases: record.bases,
            mesh_lod: record.mesh_lod,
            startup_parents,
            limits: record.limits,
        })
    }

    pub fn target(&self) -> &HlodProductTarget {
        &self.target
    }

    pub fn startup_parents(&self) -> &[HlodNode] {
        &self.startup_parents
    }

    pub fn includes_base(&self, base: &str) -> bool {
        self.bases.contains(base)
    }

    pub fn editor_source_grant(&self) -> Option<EditorSourceGrant> {
        self.limits.editor_source
    }

    fn publication_grant(&self) -> HlodPublicationGrant {
        HlodPublicationGrant {
            metadata_bytes: self.limits.metadata_bytes.get(),
            product_bytes: self.limits.product_bytes.get(),
            staged_product_bytes: self.limits.staged_product_bytes.get(),
            write_bytes: self.limits.write_bytes.get(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ForestPacketNode {
    pub parent: HlodNode,
    pub rows: usize,
    pub identity: NodePacketIdentity,
}

pub struct ForestPacketReport {
    pub request: HlodRequest,
    pub hits: usize,
    pub nodes: Vec<ForestPacketNode>,
    pub placement_payload_bytes: u64,
    pub publication: Option<DeltaPublishStats>,
}

/// Reopen an exact requested set against an immutable room, cook only misses,
/// and verify the complete CPU product set after an atomic publication.
/// The cheap generation predicate is used throughout, including under pack locks.
/// The source owner can revalidate file witnesses once before publication.
pub fn reconcile(
    pages: &PlacementPages,
    policy: &ForestPacketPolicy,
    parents: &[HlodNode],
    output: &Path,
    request: HlodRequest,
    current: impl Fn() -> bool,
    before_publish: impl FnOnce() -> bool,
) -> Result<ForestPacketReport, WorldError> {
    if !parents.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(invalid("forest requested parents must be strictly ordered"));
    }
    let plan_bytes = (size_of::<ForestPacketNode>() + size_of::<HlodNode>()) as u64;
    if parents.len() as u64 > policy.limits.metadata_bytes.get() / plan_bytes {
        return Err(invalid(
            "forest requested parents exceed the metadata grant",
        ));
    }
    require_current(&current)?;
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages,
        resolver: &resolver,
        recipe: NodePacketRecipe {
            donor: DonorRecipe {
                name: "forest-node-packet",
                version: VERSION,
                profile: &policy.target.profile,
                tier: policy.mesh_lod,
            },
            bases: &policy.bases,
        },
    };
    let open = || {
        HlodProductService::open_node_packets_if_current(
            output,
            policy.target.clone(),
            policy.publication_grant(),
            &current,
        )
    };
    let select = |_: &str| Some(policy.mesh_lod as usize);
    let read = NodePacketReadGrant {
        product_bytes: policy.limits.product_bytes.get(),
        max_rows: policy.limits.max_rows_per_node.get(),
        working_bytes: policy.limits.working_bytes.get(),
    };
    let store = open()?;
    let mut nodes = Vec::new();
    let mut missed = Vec::new();
    for &parent in parents {
        require_current(&current)?;
        match store.reopen(source, parent, request, read, select)? {
            Some(packet) => nodes.push(summarize(&packet)),
            None => missed.push(parent),
        }
    }
    let hits = nodes.len();
    let mut payloads = HlodReadBudget::new(policy.limits.source_payload_bytes.get());
    let publication = if missed.is_empty() {
        None
    } else {
        let mut batch = store.prepare_batch(source, request, missed)?;
        while batch.pending() != 0 {
            batch.advance(
                policy.limits.jobs_per_window.get(),
                select,
                &current,
                |parent| {
                    NodePacket::build(
                        pages,
                        &resolver,
                        parent,
                        request,
                        source.recipe,
                        select,
                        NodePacketGrant {
                            shard_reads: &mut payloads,
                            max_rows: read.max_rows,
                        },
                    )
                },
            )?;
        }
        let prepared = batch.finish()?;
        require_current(&current)?;
        if !before_publish() {
            return Err(invalid("forest packet source changed before publication"));
        }
        let committed = prepared.publish_if_current(request, &current)?;
        let store = open()?;
        nodes.clear();
        for &parent in parents {
            require_current(&current)?;
            let packet = store
                .reopen(source, parent, request, read, select)?
                .ok_or_else(|| invalid("current forest packet missing after publication"))?;
            nodes.push(summarize(&packet));
        }
        Some(committed.stats)
    };
    require_current(&current)?;
    Ok(ForestPacketReport {
        request,
        nodes,
        hits,
        placement_payload_bytes: payloads.used_bytes(),
        publication,
    })
}

fn summarize(packet: &NodePacket) -> ForestPacketNode {
    ForestPacketNode {
        parent: packet.parent(),
        rows: packet.members().len(),
        identity: codec::identity(packet),
    }
}

fn require_current(current: &impl Fn() -> bool) -> Result<(), WorldError> {
    if current() {
        Ok(())
    } else {
        Err(invalid("forest packet request was withdrawn"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forest_policy_is_optional_and_demand_does_not_rekey_packet_products() {
        assert!(
            ForestPacketPolicy::read_optional(&Vfs::new(vec![]))
                .unwrap()
                .is_none()
        );
        let mut record = serde_json::json!({
            "version": 1,
            "world": "world",
            "space": "coast",
            "profile": "forest",
            "bases": ["oak-crown", "oak-trunk"],
            "mesh_lod": 2,
            "startup_parents": [[3, 1], [-4, 6]],
            "limits": {
                "metadata_bytes": 65536,
                "product_bytes": 262144,
                "staged_product_bytes": 1048576,
                "write_bytes": 2097152,
                "source_payload_bytes": 1048576,
                "working_bytes": 2097152,
                "max_rows_per_node": 4096,
                "jobs_per_window": 1
            }
        });
        let parse = |record: &serde_json::Value| {
            ForestPacketPolicy::from_bytes(&serde_json::to_vec(record).unwrap())
        };
        let original = parse(&record).unwrap();
        assert_eq!(original.startup_parents()[0].xz(), [-4, 6]);
        record["startup_parents"] = serde_json::json!([[2, 1]]);
        record["bases"] = serde_json::json!(["oak-crown", "oak-trunk", "fir-crown"]);
        assert_eq!(parse(&record).unwrap().target(), original.target());
        record["startup_parents"] = serde_json::json!([[2, 1], [2, 1]]);
        assert!(parse(&record).is_err());
        record["version"] = serde_json::json!(0);
        assert!(matches!(
            parse(&record),
            Err(WorldError::Version { found: 0, .. })
        ));
    }
}
