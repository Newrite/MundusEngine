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

impl From<NodeTierPayload> for ResourceFingerprint {
    fn from(body: NodeTierPayload) -> Self {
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
    publication: Option<SlabPublicationWitness>,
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
            publication: None,
        }
    }

    pub(crate) fn with_publication_witness(
        mut self,
        private_root: [u8; 32],
        placement_index: ResourceFingerprint,
        selection: [u8; 32],
        manifest: ResourceFingerprint,
    ) -> Self {
        self.publication = Some(SlabPublicationWitness {
            cell: self.receipt.cell,
            private_root,
            placement_index,
            selection,
            manifest,
        });
        self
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
    publications: Arc<[SlabPublicationWitness]>,
}

#[derive(Clone, Copy)]
pub(crate) struct SlabPublicationWitness {
    cell: [i128; 2],
    pub(crate) private_root: [u8; 32],
    pub(crate) placement_index: ResourceFingerprint,
    pub(crate) selection: [u8; 32],
    pub(crate) manifest: ResourceFingerprint,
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
        let publications = slabs.iter().filter_map(|slab| slab.publication).collect();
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
            publications,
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

    /// Borrow the exact current slabs in the order used by the draw runs.
    pub fn resolve_slabs<'a>(
        &self,
        slabs: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    ) -> Result<Option<Vec<&'a NodeTierSlab>>, WorldError> {
        self.slabs()
            .iter()
            .map(|receipt| {
                let node = HlodNode::new(HlodLevel::Cell256, receipt.cell)?;
                Ok(slabs.get(&node).map(Arc::as_ref).filter(|slab| {
                    slab.receipt() == receipt && slab.packet().matches_request(self.request())
                }))
            })
            .collect()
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

    pub(crate) fn publication_witness(&self, cell: [i128; 2]) -> Option<SlabPublicationWitness> {
        self.publications
            .iter()
            .copied()
            .find(|proof| proof.cell == cell)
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

    pub(crate) fn from_prepared(
        node: HlodNode,
        request: HlodRequest,
        record: TierRecord,
        world: &str,
        space: &str,
        available: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        grant: NodeTierGrant,
    ) -> Result<Self, WorldError> {
        if record.width_meters != node.level().width_meters()
            || record.xz != node.xz()
            || record.world != world
            || record.space != space
        {
            return Err(invalid("prepared HLOD tier has a foreign address or scope"));
        }
        let (children, mut slabs) = prepared_children(node, request, world, space, available)?;
        slabs.sort_unstable_by_key(|slab| slab.receipt().cell);
        if !slabs.iter().map(|slab| slab.receipt()).eq(&record.slabs) {
            return Err(invalid("prepared HLOD tier has a foreign slab roster"));
        }
        let rows = slabs
            .iter()
            .try_fold(0u32, |count, slab| count.checked_add(slab.receipt().rows))
            .ok_or_else(|| invalid("prepared HLOD tier row count overflow"))?;
        if record.children != children || record.membership != roll_up(node, children, rows)? {
            return Err(invalid("prepared HLOD tier has invalid child membership"));
        }
        let plan = Self {
            node,
            request,
            record: Arc::new(record),
            donors: slab_donors(&slabs)?,
            publications: slabs.iter().filter_map(|slab| slab.publication).collect(),
        };
        plan.admit(grant)?;
        validate_prepared_runs(&plan, &slabs)?;
        Ok(plan)
    }
}

fn prepared_children<'a>(
    node: HlodNode,
    request: HlodRequest,
    world: &str,
    space: &str,
    available: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
) -> Result<([NodeChildMembership; 4], Vec<&'a NodeTierSlab>), WorldError> {
    let mut slabs = Vec::new();
    let children = prepared_membership(node, request, world, space, available, &mut slabs)?;
    Ok((children, slabs))
}

fn prepared_membership<'a>(
    node: HlodNode,
    request: HlodRequest,
    world: &str,
    space: &str,
    available: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    slabs: &mut Vec<&'a NodeTierSlab>,
) -> Result<[NodeChildMembership; 4], WorldError> {
    if node.level() == HlodLevel::Cell256 {
        let slab = available
            .get(&node)
            .filter(|slab| {
                let packet = slab.packet();
                packet.parent() == node
                    && packet.matches_request(request)
                    && packet.world == world
                    && packet.space == space
            })
            .ok_or_else(|| invalid("prepared HLOD tier requires its current slab"))?;
        slabs.push(slab.as_ref());
        return Ok(std::array::from_fn(|i| {
            slab.packet().children()[i].membership
        }));
    }
    let nodes = node
        .children()
        .filter(|_| matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024))
        .ok_or_else(|| invalid("prepared HLOD tier requires a 256–1024 m node"))?;
    let mut children = [NodeChildMembership::Empty; 4];
    for (index, child) in nodes.into_iter().enumerate() {
        let start = slabs.len();
        let members = prepared_membership(child, request, world, space, available, slabs)?;
        let rows = slabs[start..]
            .iter()
            .try_fold(0u32, |count, slab| count.checked_add(slab.receipt().rows))
            .ok_or_else(|| invalid("prepared HLOD tier child row count overflow"))?;
        children[index] = roll_up(child, members, rows)?;
    }
    Ok(children)
}

fn validate_prepared_runs(plan: &NodeTierPlan, slabs: &[&NodeTierSlab]) -> Result<(), WorldError> {
    if !plan.draws().is_sorted_by(|a, b| a.binding < b.binding) {
        return Err(invalid("prepared HLOD tier draw bindings are unordered"));
    }
    let mut partitions = vec![Vec::new(); slabs.len()];
    let mut bounds = None;
    for draw in plan.draws() {
        validate_id(&draw.binding.mesh)?;
        if draw.binding.mesh_body.len == 0
            || draw.binding.indices.get() % 3 != 0
            || draw.runs.is_empty()
            || !draw
                .runs
                .is_sorted_by(|a, b| (a.slab, a.rows.start) < (b.slab, b.rows.start))
        {
            return Err(invalid("invalid prepared HLOD tier draw"));
        }
        let mut extent = None;
        for run in &draw.runs {
            let index = run.slab as usize;
            let packet = slabs
                .get(index)
                .ok_or_else(|| invalid("prepared HLOD tier run references a foreign slab"))?
                .packet();
            let buckets = packet.buckets();
            let bucket = buckets
                .get(buckets.partition_point(|bucket| bucket.parent.rows.end <= run.rows.start));
            if run.rows.is_empty()
                || bucket.is_none_or(|bucket| {
                    run.rows.start < bucket.parent.rows.start
                        || run.rows.end > bucket.parent.rows.end
                        || bucket.material_fingerprint != draw.binding.material
                        || bucket.parent.bounds != Some(run.bounds)
                })
            {
                return Err(invalid("prepared HLOD tier run disagrees with its slab"));
            }
            partitions[index].push(run.rows.clone());
            extent = union(extent, Some(run.bounds));
        }
        if extent != Some(draw.bounds) {
            return Err(invalid(
                "prepared HLOD tier draw bounds disagree with its runs",
            ));
        }
        bounds = union(bounds, extent);
    }
    if bounds != plan.bounds() {
        return Err(invalid("prepared HLOD tier bounds disagree with its draws"));
    }
    for (partition, slab) in partitions.iter_mut().zip(slabs) {
        partition.sort_unstable_by_key(|run| run.start);
        let covered = partition
            .iter()
            .try_fold(0, |start, run| (start == run.start).then_some(run.end));
        if covered != Some(slab.receipt().rows) {
            return Err(invalid("prepared HLOD tier runs do not partition the slab"));
        }
    }
    Ok(())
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
