//! Versioned CPU node packets. Source proof and live request fences stay out of the body.
//!
//! Little-endian v1 stores a 56-byte header, used base IDs with their bucket indices,
//! four ordered counts and occupied AABBs per bucket, then one stable ID/base/pose list.
//! Byte length is 56 + (8 + ID bytes) per base + (16 + 24 per occupied child) per bucket
//! + (36 + ID bytes) per row. The signed address implies the four children.

use std::collections::BTreeSet;
use std::io::Write;

use serde::{Deserialize, Serialize};

use super::super::donors::recipe_fingerprint;
use super::super::hash_string;
use super::super::placement_contributions::leaf_membership_fingerprint;
use super::{
    Bounds, DonorResolver, HlodLevel, HlodNode, HlodRequest, NodeChildMembership, NodeChildReceipt,
    NodePacket, NodePacketBase, NodePacketBucket, NodePacketMember, NodePacketRecipe, NodeRowSpan,
    NonZeroU32, PlacementPages, PlacementShardProvenance, Pose, ResourceFingerprint, WorldError,
    children_of, invalid, parent_pages, resolve_bindings, shards_are_current, union,
};
use crate::{resource_io, validate_id};

mod prepared;

pub use prepared::PreparedNodeBindings;

const NAME: &str = "HLOD node packet";
const MAGIC: &[u8; 8] = b"MNDNODE\0";
pub const FORMAT_VERSION: u32 = 1;
const HEADER_BYTES: u64 = 56;
const BASE_BYTES: u64 = 8;
const BUCKET_BYTES: u64 = 16;
const BOUNDS_BYTES: u64 = 24;
const ROW_BYTES: u64 = 36;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodePacketIdentity {
    pub placements: [u8; 32],
    pub donors: [u8; 32],
}

#[derive(Clone, Copy)]
pub struct NodePacketSource<'a> {
    pub pages: &'a PlacementPages,
    pub resolver: &'a DonorResolver<'a>,
    pub recipe: NodePacketRecipe<'a>,
}

#[derive(Clone, Copy)]
pub struct NodePacketProof<'a> {
    pub parent: HlodNode,
    pub shards: &'a [PlacementShardProvenance],
    pub selection: [u8; 32],
    pub identity: NodePacketIdentity,
    pub body: ResourceFingerprint,
}

#[derive(Clone, Copy)]
pub struct NodePacketReadGrant {
    pub product_bytes: u64,
    pub max_rows: u32,
    /// Admission for bytes and decoded rows, validation workspace, and binding tables.
    pub working_bytes: u64,
}

pub fn identity(packet: &NodePacket) -> NodePacketIdentity {
    let mut placements = blake3::Hasher::new_derive_key("mundus-world:hlod-node-placement:v1");
    for child in packet.children() {
        for coordinate in child.node.xz() {
            placements.update(&coordinate.to_le_bytes());
        }
        match child.membership {
            NodeChildMembership::Empty => {
                placements.update(&0u32.to_le_bytes());
            }
            NodeChildMembership::Members { rows, fingerprint } => {
                placements.update(&rows.get().to_le_bytes());
                placements.update(&fingerprint);
            }
        }
    }
    NodePacketIdentity {
        placements: *placements.finalize().as_bytes(),
        donors: donor_identity(packet.bases()),
    }
}

fn donor_identity(bases: &[NodePacketBase]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("mundus-world:hlod-node-donors:v1");
    for base in bases {
        hash_string(&mut hash, &base.id);
        hash.update(&base.donor_fingerprint);
    }
    *hash.finalize().as_bytes()
}

/// Write parent address, canonical binding layout, child spans, and a single pose array.
pub fn write(
    packet: &NodePacket,
    output: &mut dyn Write,
    max_bytes: u64,
) -> Result<(), WorldError> {
    packet.validate()?;
    let dimensions = Dimensions::from_packet(packet)?;
    let size = packet
        .bases()
        .iter()
        .map(|base| base.id.len() as u64)
        .chain(packet.members().iter().map(|row| row.id.len() as u64))
        .chain(packet.buckets().iter().map(|bucket| {
            bucket
                .children
                .iter()
                .filter(|span| span.bounds.is_some())
                .count() as u64
                * BOUNDS_BYTES
        }))
        .try_fold(dimensions.fixed_bytes(), u64::checked_add)
        .ok_or_else(|| invalid("HLOD node packet size overflow"))?;
    if size > max_bytes {
        return Err(invalid("HLOD node packet exceeds its product write grant"));
    }
    let mut output = Writer(output);
    output.put(MAGIC)?;
    output.u32(FORMAT_VERSION)?;
    for coordinate in packet.parent().xz() {
        output.put(&coordinate.to_le_bytes())?;
    }
    for count in [dimensions.bases, dimensions.buckets, dimensions.rows] {
        output.u32(count)?;
    }
    for base in packet.bases() {
        output.id(&base.id)?;
        output.u32(base.bucket)?;
    }
    for bucket in packet.buckets() {
        for span in &bucket.children {
            output.u32(span.rows.end - span.rows.start)?;
            if let Some(bounds) = span.bounds {
                output.floats(bounds.min)?;
                output.floats(bounds.max)?;
            }
        }
    }
    for (member, pose) in packet.members().iter().zip(packet.poses()) {
        output.id(&member.id)?;
        output.u32(member.base)?;
        output.floats(pose.translation)?;
        output.floats(pose.rotation)?;
    }
    Ok(())
}

/// Includes every locally authored candidate, including bases absent from the
/// packet rows. The current effective roster can widen without a shard edit.
pub fn selection_identity(
    source: NodePacketSource<'_>,
    parent: HlodNode,
) -> Result<[u8; 32], WorldError> {
    let selected: BTreeSet<_> = parent_pages(source.pages, parent)
        .flat_map(|page| &page.bases)
        .filter(|base| source.recipe.bases.contains(base))
        .collect();
    recipe_fingerprint(
        "mundus-world:hlod-node-selection:v1",
        &(source.recipe.donor, selected),
    )
}

pub(crate) fn placement_inputs_are_current(
    source: NodePacketSource<'_>,
    parent: HlodNode,
    shards: &[PlacementShardProvenance],
    selection: [u8; 32],
) -> Result<bool, WorldError> {
    children_of(parent)?;
    if !source.resolver.matches_packed_placements(source.pages) {
        return Err(invalid(
            "HLOD packet reopen requires the current packed source",
        ));
    }
    Ok(shards_are_current(source.pages, parent, shards)?
        && selection_identity(source, parent)? == selection)
}

/// Open a packet named by a receipt from a private derived store. A current source
/// mismatch yields a cache miss. Invalid body bytes yield an error.
pub fn reopen(
    source: NodePacketSource<'_>,
    proof: NodePacketProof<'_>,
    bytes: &[u8],
    grant: NodePacketReadGrant,
    request: HlodRequest,
    select_lod: impl FnMut(&str) -> Option<usize>,
) -> Result<Option<NodePacket>, WorldError> {
    if !placement_inputs_are_current(source, proof.parent, proof.shards, proof.selection)? {
        return Ok(None);
    }
    reopen_current(source, proof, bytes, grant, request, select_lod)
}

/// Call only after establishing the exact parent shard proof against this source.
pub(crate) fn reopen_current(
    source: NodePacketSource<'_>,
    proof: NodePacketProof<'_>,
    bytes: &[u8],
    grant: NodePacketReadGrant,
    request: HlodRequest,
    select_lod: impl FnMut(&str) -> Option<usize>,
) -> Result<Option<NodePacket>, WorldError> {
    let (mut input, dimensions) = read_header(bytes, proof.parent, proof.body, grant)?;
    let binding_rows = read_bindings(&mut input, dimensions.bases)?;
    let Some((bases, mut buckets)) = resolve_bindings(
        source.resolver,
        source.recipe,
        binding_rows.iter().map(|&(base, _)| base),
        select_lod,
    )?
    else {
        return Ok(None);
    };
    if donor_identity(&bases) != proof.identity.donors {
        return Ok(None);
    }
    if buckets.len() != dimensions.buckets as usize
        || !bases
            .iter()
            .map(|base| (base.id.as_str(), base.bucket))
            .eq(binding_rows)
    {
        return Err(invalid("invalid HLOD node packet binding layout"));
    }
    read_spans(&mut input, &mut buckets, dimensions.rows)?;
    let (members, poses) = read_rows(&mut input, &bases, dimensions.rows)?;
    let children = child_receipts(
        proof.parent,
        &buckets,
        &bases,
        &members,
        &poses,
        source.pages,
    )?;
    let packet = NodePacket {
        request,
        world: source.pages.source().1.id.clone(),
        space: source.pages.space().id.clone(),
        parent: proof.parent,
        authored_bases: source.recipe.bases.clone(),
        shards: proof.shards.to_vec(),
        children,
        buckets,
        bases,
        poses,
        members,
    };
    packet.validate()?;
    if identity(&packet).placements != proof.identity.placements {
        return Err(invalid("HLOD node packet semantic placement mismatch"));
    }
    Ok(Some(packet))
}

fn read_header(
    bytes: &[u8],
    expected_parent: HlodNode,
    body: ResourceFingerprint,
    grant: NodePacketReadGrant,
) -> Result<(Reader<'_>, Dimensions), WorldError> {
    let len = bytes.len() as u64;
    if len > grant.product_bytes || len != body.len {
        return Err(invalid(
            "HLOD node packet exceeds its product read grant or receipt",
        ));
    }
    if blake3::hash(bytes).as_bytes() != &body.digest {
        return Err(invalid("HLOD node packet body digest mismatch"));
    }
    let mut input = Reader(bytes);
    if input.take(MAGIC.len())? != MAGIC {
        return Err(invalid("invalid HLOD node packet header"));
    }
    let found = input.u32()?;
    if found != FORMAT_VERSION {
        return Err(WorldError::Version {
            record: NAME,
            found,
            expected: FORMAT_VERSION,
        });
    }
    let parent = HlodNode::new(
        HlodLevel::Cell256,
        [
            i128::from_le_bytes(input.fixed()?),
            i128::from_le_bytes(input.fixed()?),
        ],
    )?;
    if parent != expected_parent {
        return Err(invalid("HLOD node packet address differs from its receipt"));
    }
    let dimensions = Dimensions::read(&mut input)?;
    dimensions.admit(len, grant)?;
    Ok((input, dimensions))
}

fn read_bindings<'a>(
    input: &mut Reader<'a>,
    count: u32,
) -> Result<Vec<(&'a str, u32)>, WorldError> {
    let mut rows = reserved(count)?;
    for _ in 0..count {
        let id = input.id()?;
        if rows.last().is_some_and(|&(previous, _)| previous >= id) {
            return Err(invalid("unordered HLOD node packet bases"));
        }
        rows.push((id, input.u32()?));
    }
    Ok(rows)
}

fn read_spans(
    input: &mut Reader<'_>,
    buckets: &mut [NodePacketBucket],
    row_count: u32,
) -> Result<(), WorldError> {
    let mut cursor = 0u32;
    for bucket in buckets {
        let first = cursor;
        let mut bounds = None;
        for span in &mut bucket.children {
            let count = input.u32()?;
            let end = cursor
                .checked_add(count)
                .filter(|&end| end <= row_count)
                .ok_or_else(|| invalid("HLOD node span exceeds its row count"))?;
            let child_bounds = if count == 0 {
                None
            } else {
                let extent = Bounds {
                    min: input.floats()?,
                    max: input.floats()?,
                };
                if !(0..3).all(|axis| extent.min[axis] <= extent.max[axis]) {
                    return Err(invalid("inverted HLOD node packet span bounds"));
                }
                Some(extent)
            };
            *span = NodeRowSpan {
                rows: cursor..end,
                bounds: child_bounds,
            };
            cursor = end;
            bounds = union(bounds, child_bounds);
        }
        if cursor == first {
            return Err(invalid("HLOD node packet has an empty bucket"));
        }
        bucket.parent = NodeRowSpan {
            rows: first..cursor,
            bounds,
        };
    }
    if cursor != row_count {
        return Err(invalid("HLOD node packet spans do not cover its rows"));
    }
    Ok(())
}

fn read_rows(
    input: &mut Reader<'_>,
    bases: &[NodePacketBase],
    count: u32,
) -> Result<(Vec<NodePacketMember>, Vec<Pose>), WorldError> {
    let mut poses = reserved(count)?;
    let mut members = reserved(count)?;
    let mut seen = reserved(bases.len() as u32)?;
    seen.resize(bases.len(), false);
    for _ in 0..count {
        let id = input.id()?.to_owned();
        let base = input.u32()?;
        *seen
            .get_mut(base as usize)
            .ok_or_else(|| invalid("HLOD node packet row refers to an unknown base"))? = true;
        poses.push(Pose {
            translation: input.floats()?,
            rotation: input.floats()?,
        });
        members.push(NodePacketMember { id, base });
    }
    if !input.0.is_empty() || seen.contains(&false) {
        return Err(invalid(
            "HLOD node packet has trailing bytes or an unused base",
        ));
    }
    Ok((members, poses))
}

fn child_receipts(
    parent: HlodNode,
    buckets: &[NodePacketBucket],
    bases: &[NodePacketBase],
    members: &[NodePacketMember],
    poses: &[Pose],
    pages: &PlacementPages,
) -> Result<[NodeChildReceipt; 4], WorldError> {
    let mut children = children_of(parent)?.map(|node| NodeChildReceipt {
        node,
        membership: NodeChildMembership::Empty,
    });
    let space = pages.space().bounds;
    for (index, child) in children.iter_mut().enumerate() {
        let count = buckets
            .iter()
            .map(|bucket| {
                let span = &bucket.children[index].rows;
                span.end - span.start
            })
            .sum();
        let Some(rows) = NonZeroU32::new(count) else {
            continue;
        };
        let mut membership = reserved(count)?;
        for bucket in buckets {
            let span = &bucket.children[index];
            for row in span.rows.clone().map(|i| i as usize) {
                let pose = poses[row];
                let bounds = span.bounds.expect("occupied span has bounds");
                if !bucket.mesh.placement_corners(pose)?.all(|corner| {
                    let corner = corner.to_array();
                    bounds.contains(corner) && space.contains(corner)
                }) {
                    return Err(invalid(
                        "HLOD node packet span does not enclose its geometry",
                    ));
                }
                let member = &members[row];
                membership.push((
                    member.id.as_str(),
                    bases[member.base as usize].id.as_str(),
                    pose,
                ));
            }
        }
        membership.sort_unstable_by_key(|row| row.0);
        child.membership = NodeChildMembership::Members {
            rows,
            fingerprint: leaf_membership_fingerprint(child.node, membership.into_iter()),
        };
    }
    Ok(children)
}

fn reserved<T>(count: u32) -> Result<Vec<T>, WorldError> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(count as usize)
        .map_err(|error| invalid(format!("allocate HLOD node packet: {error}")))?;
    Ok(output)
}

struct Dimensions {
    bases: u32,
    buckets: u32,
    rows: u32,
}

impl Dimensions {
    fn from_packet(packet: &NodePacket) -> Result<Self, WorldError> {
        let count =
            |len| u32::try_from(len).map_err(|_| invalid("HLOD node packet exceeds u32 entries"));
        Ok(Self {
            bases: count(packet.bases().len())?,
            buckets: count(packet.buckets().len())?,
            rows: count(packet.members().len())?,
        })
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, WorldError> {
        Ok(Self {
            bases: input.u32()?,
            buckets: input.u32()?,
            rows: input.u32()?,
        })
    }

    fn fixed_bytes(&self) -> u64 {
        HEADER_BYTES
            + u64::from(self.bases) * BASE_BYTES
            + u64::from(self.buckets) * BUCKET_BYTES
            + u64::from(self.rows) * ROW_BYTES
    }

    fn admit(&self, len: u64, grant: NodePacketReadGrant) -> Result<(), WorldError> {
        let working = len
            .saturating_mul(2)
            .saturating_add(u64::from(self.rows) * 192)
            .saturating_add(u64::from(self.bases) * 256)
            .saturating_add(u64::from(self.buckets) * 512);
        if self.buckets > self.bases
            || self.bases > self.rows
            || self.rows > grant.max_rows
            || self.fixed_bytes() > len
            || working > grant.working_bytes
        {
            return Err(invalid(
                "HLOD node packet dimensions exceed its bytes or decode grant",
            ));
        }
        Ok(())
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], WorldError> {
        let (value, tail) = self
            .0
            .split_at_checked(len)
            .ok_or_else(|| invalid("truncated HLOD node packet"))?;
        self.0 = tail;
        Ok(value)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], WorldError> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, WorldError> {
        Ok(u32::from_le_bytes(self.fixed()?))
    }

    fn id(&mut self) -> Result<&'a str, WorldError> {
        let len = self.u32()? as usize;
        let id = std::str::from_utf8(self.take(len)?)
            .map_err(|_| invalid("invalid HLOD node packet ID"))?;
        validate_id(id)?;
        Ok(id)
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N], WorldError> {
        let mut values = [0.0; N];
        for value in &mut values {
            *value = f32::from_bits(self.u32()?);
            if !value.is_finite() {
                return Err(invalid("non-finite HLOD node packet float"));
            }
        }
        Ok(values)
    }
}

struct Writer<'a>(&'a mut dyn Write);

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), WorldError> {
        self.0
            .write_all(bytes)
            .map_err(|error| resource_io(NAME, error))
    }

    fn u32(&mut self, value: u32) -> Result<(), WorldError> {
        self.put(&value.to_le_bytes())
    }

    fn id(&mut self, id: &str) -> Result<(), WorldError> {
        self.u32(u32::try_from(id.len()).map_err(|_| invalid("HLOD node packet ID too long"))?)?;
        self.put(id.as_bytes())
    }

    fn floats<const N: usize>(&mut self, values: [f32; N]) -> Result<(), WorldError> {
        for value in values {
            self.u32(value.to_bits())?;
        }
        Ok(())
    }
}
