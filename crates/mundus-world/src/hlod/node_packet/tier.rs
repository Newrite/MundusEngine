//! Draw layouts for 256, 512 and 1024 m forest tiers over canonical 256 m pose slabs.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use mundus_vfs::ResourceFingerprint;
use serde::{Deserialize, Serialize};

use super::{DonorSelection, NodeChildMembership, NodePacket, codec, donors_are_current, union};
use crate::hlod::{HlodLevel, HlodNode, HlodRequest};
use crate::{Bounds, Record, WorldError, decode, invalid, validate_id};

/// Capacity for a requested node, independent of the full world's size.
#[derive(Clone, Copy)]
pub struct NodeTierGrant {
    pub max_rows: u32,
    pub max_runs: u32,
    pub record_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTierPayload {
    pub len: u64,
    pub digest: [u8; 32],
}

impl From<ResourceFingerprint> for NodeTierPayload {
    fn from(body: ResourceFingerprint) -> Self {
        Self {
            len: body.len,
            digest: body.digest,
        }
    }
}

/// One effective derived mesh variant and its exact material binding.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTierBinding {
    pub mesh: String,
    pub variant_lod: u32,
    pub mesh_body: NodeTierPayload,
    pub material: [u8; 32],
    pub indices: NonZeroU32,
}

/// Verified by the caller against the current authored derived geometry record.
pub struct NodeTierVariant {
    pub binding: NodeTierBinding,
    pub local_bounds: Bounds,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTierRun {
    /// Index into [`NodeTierPlan::slabs`].
    pub slab: u8,
    pub rows: Range<u32>,
    /// Conservative lower-bucket envelope for culling and batching this run.
    pub bounds: Bounds,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTierDraw {
    pub binding: NodeTierBinding,
    pub bounds: Bounds,
    pub runs: Vec<NodeTierRun>,
}

/// This v1 lower packet was reopened against the current source and exact body.
/// The caller can share it across all levels and views with an Arc.
pub struct NodeTierSlab {
    packet: Arc<NodePacket>,
    receipt: NodeTierSlabReceipt,
}

impl NodeTierSlab {
    pub(crate) fn reopened(packet: NodePacket, layout: ResourceFingerprint) -> Self {
        let receipt = NodeTierSlabReceipt {
            cell: packet.parent().xz(),
            rows: packet.members().len() as u32,
            membership: codec::identity(&packet).placements,
            layout: layout.into(),
        };
        Self {
            packet: Arc::new(packet),
            receipt,
        }
    }

    pub fn packet(&self) -> &NodePacket {
        &self.packet
    }

    pub fn packet_arc(&self) -> &Arc<NodePacket> {
        &self.packet
    }

    pub fn receipt(&self) -> &NodeTierSlabReceipt {
        &self.receipt
    }
}

/// The semantic coverage and physical row layout identities are independent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTierSlabReceipt {
    pub cell: [i128; 2],
    pub rows: u32,
    pub membership: [u8; 32],
    pub layout: NodeTierPayload,
}

/// A missing child is unavailable. An explicitly empty current child still
/// supplies its validated plan, including the exact lower slab roster.
pub enum NodeTierInputs<'a> {
    Slab(&'a NodeTierSlab),
    Children {
        children: [&'a NodeTierPlan; 4],
        slabs: &'a [&'a NodeTierSlab],
    },
}

#[derive(Clone)]
pub struct NodeTierPlan {
    node: HlodNode,
    request: HlodRequest,
    record: Arc<TierRecord>,
    donors: Arc<[SlabDonor]>,
}

struct SlabDonor {
    base: String,
    lod: usize,
    proof: [u8; 32],
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TierRecord {
    version: u32,
    pub(crate) world: String,
    pub(crate) space: String,
    width_meters: u32,
    xz: [i128; 2],
    children: [NodeChildMembership; 4],
    membership: NodeChildMembership,
    bounds: Option<Bounds>,
    slabs: Vec<NodeTierSlabReceipt>,
    draws: Vec<NodeTierDraw>,
}

impl Record for TierRecord {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "HLOD node tier";

    fn version(&self) -> u32 {
        self.version
    }
}

impl NodeTierPlan {
    pub fn build(
        node: HlodNode,
        request: HlodRequest,
        inputs: NodeTierInputs<'_>,
        grant: NodeTierGrant,
        binding_for_base: impl FnMut(&str, HlodLevel) -> Option<NodeTierVariant>,
    ) -> Result<Self, WorldError> {
        let (mut slabs, children) = tier_inputs(node, request, inputs)?;
        slabs.sort_unstable_by_key(|slab| slab.receipt.cell);
        let first = slabs[0];
        let world = &first.packet.world;
        let space = &first.packet.space;
        let mut rows = 0u32;
        for slab in &slabs {
            if &slab.packet.world != world
                || &slab.packet.space != space
                || slab.packet.request() != request
            {
                return Err(invalid("HLOD tier includes a foreign or stale slab"));
            }
            rows = rows
                .checked_add(slab.receipt.rows)
                .filter(|&rows| rows <= grant.max_rows)
                .ok_or_else(|| invalid("HLOD tier exceeds its row grant"))?;
        }
        let membership = roll_up(node, children, rows)?;
        let donors = slab_donors(&slabs)?;
        let draws = build_draws(node.level(), &slabs, grant, binding_for_base)?;
        let bounds = draws
            .iter()
            .fold(None, |bounds, draw| union(bounds, Some(draw.bounds)));
        let record = TierRecord {
            version: TierRecord::CURRENT_VERSION,
            world: world.clone(),
            space: space.clone(),
            width_meters: node.level().width_meters(),
            xz: node.xz(),
            children,
            membership,
            bounds,
            slabs: slabs.into_iter().map(|slab| slab.receipt).collect(),
            draws,
        };
        Ok(Self {
            node,
            request,
            record: Arc::new(record),
            donors,
        })
    }

    pub fn node(&self) -> HlodNode {
        self.node
    }
    pub fn request(&self) -> HlodRequest {
        self.request
    }

    /// Exact authenticated layout equivalence across independently opened windows.
    pub fn same_layout(&self, other: &Self) -> bool {
        self.node == other.node
            && self.request == other.request
            && (Arc::ptr_eq(&self.record, &other.record) || self.record == other.record)
    }
    pub fn membership(&self) -> NodeChildMembership {
        self.record.membership
    }
    pub fn children(&self) -> &[NodeChildMembership; 4] {
        &self.record.children
    }
    pub fn slabs(&self) -> &[NodeTierSlabReceipt] {
        &self.record.slabs
    }
    pub fn draws(&self) -> &[NodeTierDraw] {
        &self.record.draws
    }

    pub fn bounds(&self) -> Option<Bounds> {
        self.record.bounds
    }

    /// An expected plan is built once from the requested lower coverage. A
    /// stored plan can be admitted only if its validated current layout is exact.
    pub fn decode_current(
        bytes: &[u8],
        expected: &Self,
        grant: NodeTierGrant,
    ) -> Result<Option<Self>, WorldError> {
        expected.admit(grant)?;
        if bytes.len() as u64 > grant.record_bytes {
            return Err(invalid("HLOD tier record exceeds its byte grant"));
        }
        expected.validate_record(decode(bytes)?)
    }

    pub(crate) fn record(&self) -> &TierRecord {
        &self.record
    }

    pub(crate) fn lower_donors_are_current(
        &self,
        source: codec::NodePacketSource<'_>,
    ) -> Result<bool, WorldError> {
        let roster: Vec<_> = self
            .donors
            .iter()
            .map(|donor| DonorSelection {
                base: &donor.base,
                mesh_lod: donor.lod,
                texture_first_mip: 0,
            })
            .collect();
        donors_are_current(
            source.resolver,
            source.recipe.donor,
            &roster,
            self.donors
                .iter()
                .map(|donor| (donor.base.as_str(), donor.proof)),
        )
    }

    pub(crate) fn admit(&self, grant: NodeTierGrant) -> Result<(), WorldError> {
        let rows = match self.membership() {
            NodeChildMembership::Empty => 0,
            NodeChildMembership::Members { rows, .. } => rows.get(),
        };
        if rows > grant.max_rows {
            return Err(invalid("HLOD tier exceeds its row grant"));
        }
        let runs: usize = self.draws().iter().map(|draw| draw.runs.len()).sum();
        if runs > grant.max_runs as usize {
            return Err(invalid("HLOD tier exceeds its run grant"));
        }
        Ok(())
    }

    pub(crate) fn validate_record(&self, record: TierRecord) -> Result<Option<Self>, WorldError> {
        if record.width_meters != self.record.width_meters
            || record.xz != self.record.xz
            || record.world != self.record.world
            || record.space != self.record.space
        {
            return Err(invalid("HLOD tier record has a foreign address or scope"));
        }
        Ok((record == *self.record).then(|| self.clone()))
    }
}

fn slab_donors(slabs: &[&NodeTierSlab]) -> Result<Arc<[SlabDonor]>, WorldError> {
    let mut proofs = BTreeMap::new();
    for slab in slabs {
        for base in slab.packet().bases() {
            let lod = slab.packet().buckets()[base.bucket as usize].mesh_lod;
            let proof = (lod, base.donor_fingerprint);
            if proofs
                .insert(base.id.as_str(), proof)
                .is_some_and(|previous| previous != proof)
            {
                return Err(invalid("HLOD tier slabs disagree on their canonical donor"));
            }
        }
    }
    Ok(proofs
        .into_iter()
        .map(|(base, (lod, proof))| SlabDonor {
            base: base.into(),
            lod,
            proof,
        })
        .collect::<Vec<_>>()
        .into())
}

fn tier_inputs<'a>(
    node: HlodNode,
    request: HlodRequest,
    inputs: NodeTierInputs<'a>,
) -> Result<(Vec<&'a NodeTierSlab>, [NodeChildMembership; 4]), WorldError> {
    match inputs {
        NodeTierInputs::Slab(slab)
            if node.level() == HlodLevel::Cell256 && slab.packet.parent() == node =>
        {
            Ok((
                vec![slab],
                std::array::from_fn(|i| slab.packet.children()[i].membership),
            ))
        }
        NodeTierInputs::Children { children, slabs }
            if matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024) =>
        {
            let nodes = node.children().expect("upper HLOD tier has children");
            if children
                .iter()
                .zip(nodes)
                .any(|(child, node)| child.node() != node || child.request() != request)
            {
                return Err(invalid("HLOD tier includes a foreign or stale child"));
            }
            let mut expected = children
                .iter()
                .flat_map(|child| child.slabs())
                .collect::<Vec<_>>();
            if expected.len() != slabs.len() {
                return Err(invalid("HLOD tier lacks its complete child slab roster"));
            }
            let first = slabs[0].packet();
            if children
                .iter()
                .any(|child| child.record.world != first.world || child.record.space != first.space)
            {
                return Err(invalid("HLOD tier includes a foreign child scope"));
            }
            expected.sort_unstable_by_key(|slab| slab.cell);
            let mut actual = slabs.iter().map(|slab| slab.receipt()).collect::<Vec<_>>();
            actual.sort_unstable_by_key(|slab| slab.cell);
            if actual != expected {
                return Err(invalid("HLOD tier child slab layout changed"));
            }
            Ok((slabs.to_vec(), children.map(NodeTierPlan::membership)))
        }
        _ => Err(invalid(
            "HLOD tier requires its aligned slab or complete children",
        )),
    }
}

fn roll_up(
    node: HlodNode,
    children: [NodeChildMembership; 4],
    rows: u32,
) -> Result<NodeChildMembership, WorldError> {
    let mut count = 0u32;
    let mut hash = blake3::Hasher::new_derive_key("mundus-world:hlod-tier-membership:v1");
    hash.update(&node.level().width_meters().to_le_bytes());
    for axis in node.xz() {
        hash.update(&axis.to_le_bytes());
    }
    for child in children {
        match child {
            NodeChildMembership::Empty => {
                hash.update(&0u32.to_le_bytes());
            }
            NodeChildMembership::Members { rows, fingerprint } => {
                count = count
                    .checked_add(rows.get())
                    .ok_or_else(|| invalid("HLOD tier child count overflow"))?;
                hash.update(&rows.get().to_le_bytes());
                hash.update(&fingerprint);
            }
        }
    }
    if count != rows {
        return Err(invalid("HLOD tier child and slab member counts differ"));
    }
    Ok(
        NonZeroU32::new(rows).map_or(NodeChildMembership::Empty, |rows| {
            NodeChildMembership::Members {
                rows,
                fingerprint: *hash.finalize().as_bytes(),
            }
        }),
    )
}

fn build_draws(
    level: HlodLevel,
    slabs: &[&NodeTierSlab],
    grant: NodeTierGrant,
    mut binding_for_base: impl FnMut(&str, HlodLevel) -> Option<NodeTierVariant>,
) -> Result<Vec<NodeTierDraw>, WorldError> {
    let mut buckets = BTreeMap::<NodeTierBinding, (Bounds, Vec<NodeTierRun>)>::new();
    let mut variants = BTreeMap::<&str, NodeTierVariant>::new();
    let mut runs = 0u32;
    for (slab_index, slab) in slabs.iter().enumerate() {
        let packet = slab.packet();
        for base in packet.bases() {
            if !variants.contains_key(base.id.as_str()) {
                let variant = binding_for_base(&base.id, level)
                    .ok_or_else(|| invalid(format!("missing HLOD tier binding for {}", base.id)))?;
                validate_id(&variant.binding.mesh)?;
                if variant.binding.mesh_body.len == 0 || variant.binding.indices.get() % 3 != 0 {
                    return Err(invalid("invalid HLOD tier mesh binding"));
                }
                variants.insert(&base.id, variant);
            }
            let variant = &variants[base.id.as_str()];
            let source = &packet.buckets()[base.bucket as usize];
            if variant.local_bounds != source.mesh.bounds
                || variant.binding.material != source.material_fingerprint
            {
                return Err(invalid(format!(
                    "HLOD tier changes the source envelope or material of {}",
                    base.id
                )));
            }
        }
        let bindings: Vec<_> = packet
            .bases()
            .iter()
            .map(|base| &variants[base.id.as_str()].binding)
            .collect();
        for source in packet.buckets() {
            let mut next = source.parent.rows.start;
            let end = source.parent.rows.end;
            let bounds = source
                .parent
                .bounds
                .expect("validated slab bucket has members");
            let at = |row: u32| bindings[packet.members()[row as usize].base as usize];
            while next < end {
                let first = next;
                let binding = at(first);
                next += 1;
                while next < end && at(next) == binding {
                    next += 1;
                }
                runs = runs
                    .checked_add(1)
                    .filter(|&runs| runs <= grant.max_runs)
                    .ok_or_else(|| invalid("HLOD tier exceeds its run grant"))?;
                let (extent, ranges) = buckets
                    .entry(binding.clone())
                    .or_insert_with(|| (bounds, Vec::new()));
                *extent = union(Some(*extent), Some(bounds)).expect("two occupied bounds");
                ranges.push(NodeTierRun {
                    slab: slab_index as u8,
                    rows: first..next,
                    bounds,
                });
            }
        }
    }
    Ok(buckets
        .into_iter()
        .map(|(binding, (bounds, runs))| NodeTierDraw {
            binding,
            bounds,
            runs,
        })
        .collect())
}
