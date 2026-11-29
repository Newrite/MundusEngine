//! Shared CPU draw data for a 256 m node and its four 128 m leaves.

pub mod codec;
pub mod tier;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::ops::Range;

use mundus_vfs::ResourceFingerprint;

use super::donors::geometry::GroupPlacementBases;
use super::donors::{DonorCoverage, DonorMaterial, DonorRecipe, DonorResolver, DonorSelection};
use super::placement_contributions::{
    LeafPlacementContribution, PlacementShardContributions, PlacementShardProvenance,
};
use super::{HlodLevel, HlodNode, HlodReadBudget, HlodRequest};
use crate::{
    BaseAlpha, Bounds, MeshAsset, PlacementPage, PlacementPages, Pose, TextureAsset, WorldError,
    invalid,
};

#[derive(Clone, Copy)]
pub struct NodePacketRecipe<'a> {
    pub donor: DonorRecipe<'a>,
    pub bases: &'a GroupPlacementBases,
}

pub struct NodePacketGrant<'a> {
    pub shard_reads: &'a mut HlodReadBudget,
    pub max_rows: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeRowSpan {
    pub rows: Range<u32>,
    /// Full bounds in the shared world coordinate system, including crossing geometry.
    pub bounds: Option<Bounds>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodePacketBucket {
    pub mesh: MeshAsset,
    pub mesh_lod: usize,
    pub mesh_body: ResourceFingerprint,
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub texture: Option<(TextureAsset, ResourceFingerprint)>,
    pub normal: Option<(TextureAsset, ResourceFingerprint)>,
    pub metallic_roughness: Option<(TextureAsset, ResourceFingerprint)>,
    pub material_fingerprint: [u8; 32],
    pub parent: NodeRowSpan,
    /// Child order is the node topology's X-major, Z-minor order.
    pub children: [NodeRowSpan; 4],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodePacketBase {
    pub id: String,
    pub bucket: u32,
    /// Effective authored mesh, material and recipe proof.
    pub donor_fingerprint: [u8; 32],
}

#[derive(Debug, Eq, PartialEq)]
pub struct NodePacketMember {
    pub id: String,
    pub base: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeChildMembership {
    Empty,
    Members {
        rows: NonZeroU32,
        fingerprint: [u8; 32],
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeChildReceipt {
    pub node: HlodNode,
    pub membership: NodeChildMembership,
}

/// One world-space pose list and parallel stable member IDs. Both levels
/// reference these rows. Asset and material bindings are per bucket.
pub struct NodePacket {
    request: HlodRequest,
    world: String,
    space: String,
    parent: HlodNode,
    authored_bases: GroupPlacementBases,
    shards: Vec<PlacementShardProvenance>,
    children: [NodeChildReceipt; 4],
    buckets: Vec<NodePacketBucket>,
    bases: Vec<NodePacketBase>,
    poses: Vec<Pose>,
    members: Vec<NodePacketMember>,
}

impl NodePacket {
    /// Read every current shard of this parent before issuing any child receipt.
    /// Construct the resolver from `pages.source()` and reuse it across packets.
    pub fn build(
        pages: &PlacementPages,
        resolver: &DonorResolver<'_>,
        parent: HlodNode,
        request: HlodRequest,
        recipe: NodePacketRecipe<'_>,
        mut select_lod: impl FnMut(&str) -> Option<usize>,
        grant: NodePacketGrant<'_>,
    ) -> Result<Self, WorldError> {
        if !resolver.matches_packed_placements(pages) {
            return Err(invalid(
                "HLOD node packet requires the current packed placement and donor source",
            ));
        }
        let child_nodes = children_of(parent)?;
        let mut contributions: [Vec<LeafPlacementContribution>; 4] = Default::default();
        let mut shards = Vec::new();
        let mut count = 0u32;
        for page in parent_pages(pages, parent) {
            let shard =
                PlacementShardContributions::read(pages, page.id, recipe.bases, grant.shard_reads)?;
            shards.push(shard.provenance());
            for leaf in shard.into_leaves() {
                let index = child_nodes
                    .iter()
                    .position(|&child| child == leaf.leaf())
                    .ok_or_else(|| invalid("HLOD node packet shard names a foreign child"))?;
                count = count
                    .checked_add(
                        u32::try_from(leaf.placements().len())
                            .map_err(|_| invalid("HLOD node packet row count exceeds u32"))?,
                    )
                    .filter(|&count| count <= grant.max_rows)
                    .ok_or_else(|| invalid("HLOD node packet exceeds its row grant"))?;
                contributions[index].push(leaf);
            }
        }
        let [a, b, c, d] = contributions.map(LeafPlacementContribution::merge);
        let leaves = [a?, b?, c?, d?];
        let children = std::array::from_fn(|i| NodeChildReceipt {
            node: child_nodes[i],
            membership: leaves[i]
                .as_ref()
                .map_or(NodeChildMembership::Empty, |leaf| {
                    NodeChildMembership::Members {
                        rows: NonZeroU32::new(leaf.placements().len() as u32)
                            .expect("admitted nonempty leaf"),
                        fingerprint: leaf.membership_fingerprint(),
                    }
                }),
        });
        let base_ids = leaves
            .iter()
            .flatten()
            .flat_map(LeafPlacementContribution::placements)
            .map(|row| row.base.as_str())
            .collect::<BTreeSet<_>>();
        let (bases, buckets) = resolve_bindings(resolver, recipe, base_ids, &mut select_lod)?
            .ok_or_else(|| invalid("HLOD node packet has an unsupported or unselected donor"))?;
        let mut drafts: Vec<_> = buckets
            .into_iter()
            .map(|bucket| BucketDraft {
                bucket,
                children: Default::default(),
            })
            .collect();

        for (child, leaf) in leaves.into_iter().enumerate() {
            let Some(leaf) = leaf else { continue };
            for row in leaf.into_placements() {
                let base = bases
                    .binary_search_by(|base| base.id.cmp(&row.base))
                    .expect("resolved packet base");
                let bucket = &mut drafts[bases[base].bucket as usize].children[child];
                bucket.bounds = union(bucket.bounds, Some(pages.placement_bounds(&row)?));
                bucket.rows.push((
                    row.pose,
                    NodePacketMember {
                        id: row.id,
                        base: base as u32,
                    },
                ));
            }
        }

        let mut poses = Vec::new();
        let mut members = Vec::new();
        poses
            .try_reserve_exact(count as usize)
            .map_err(|error| invalid(format!("HLOD node packet poses: {error}")))?;
        members
            .try_reserve_exact(count as usize)
            .map_err(|error| invalid(format!("HLOD node packet members: {error}")))?;
        let buckets = drafts
            .into_iter()
            .map(|mut draft| {
                let first = poses.len() as u32;
                let mut bounds = None;
                for (span, child) in draft.bucket.children.iter_mut().zip(draft.children) {
                    let start = poses.len() as u32;
                    for (pose, member) in child.rows {
                        poses.push(pose);
                        members.push(member);
                    }
                    *span = NodeRowSpan {
                        rows: start..poses.len() as u32,
                        bounds: child.bounds,
                    };
                    bounds = union(bounds, child.bounds);
                }
                draft.bucket.parent = NodeRowSpan {
                    rows: first..poses.len() as u32,
                    bounds,
                };
                draft.bucket
            })
            .collect();
        let packet = Self {
            request,
            world: pages.source().1.id.clone(),
            space: pages.space().id.clone(),
            parent,
            authored_bases: recipe.bases.clone(),
            shards,
            children,
            buckets,
            bases,
            poses,
            members,
        };
        packet.validate()?;
        Ok(packet)
    }

    pub fn parent(&self) -> HlodNode {
        self.parent
    }
    pub fn children(&self) -> &[NodeChildReceipt; 4] {
        &self.children
    }
    pub fn buckets(&self) -> &[NodePacketBucket] {
        &self.buckets
    }
    pub fn bases(&self) -> &[NodePacketBase] {
        &self.bases
    }
    pub fn poses(&self) -> &[Pose] {
        &self.poses
    }
    pub fn members(&self) -> &[NodePacketMember] {
        &self.members
    }
    pub fn shards(&self) -> &[PlacementShardProvenance] {
        &self.shards
    }
    pub fn request(&self) -> HlodRequest {
        self.request
    }

    /// The live owner checks this immediately before accepting a staged packet.
    pub fn matches_request(&self, current: HlodRequest) -> bool {
        self.request == current
    }

    /// Check the latest dependencies without decoding placement, mesh or texture bodies.
    /// A successful warm check does not advance the live request fence.
    pub fn dependencies_are_current(
        &self,
        pages: &PlacementPages,
        resolver: &DonorResolver<'_>,
        recipe: NodePacketRecipe<'_>,
        mut select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<bool, WorldError> {
        if !resolver.matches_packed_placements(pages)
            || self.world != pages.source().1.id
            || self.space != pages.space().id
            || &self.authored_bases != recipe.bases
            || !shards_are_current(pages, self.parent, &self.shards)?
        {
            return Ok(false);
        }
        let mut roster = Vec::new();
        for base in &self.bases {
            let Some(mesh_lod) = select_lod(&base.id) else {
                return Ok(false);
            };
            roster.push(DonorSelection {
                base: &base.id,
                mesh_lod,
                texture_first_mip: 0,
            });
        }
        donors_are_current(
            resolver,
            recipe.donor,
            &roster,
            self.bases
                .iter()
                .map(|base| (base.id.as_str(), base.donor_fingerprint)),
        )
    }

    /// Validate a complete row partition before it can be bound to either level.
    pub fn validate(&self) -> Result<(), WorldError> {
        let nodes = children_of(self.parent)?;
        let len = u32::try_from(self.poses.len())
            .map_err(|_| invalid("HLOD packet row count exceeds u32"))?;
        if self.poses.len() != self.members.len()
            || !self.children.iter().map(|leaf| leaf.node).eq(nodes)
        {
            return Err(invalid(
                "HLOD node packet has inconsistent rows or children",
            ));
        }
        let mut seen = BTreeSet::new();
        let mut counts = [0u32; 4];
        let mut cursor = 0;
        for (bucket_id, bucket) in self.buckets.iter().enumerate() {
            let first = cursor;
            let mut bounds = None;
            for (i, span) in bucket.children.iter().enumerate() {
                if span.rows.start != cursor
                    || span.rows.end < cursor
                    || span.rows.end > len
                    || span.rows.is_empty() != span.bounds.is_none()
                {
                    return Err(invalid(
                        "HLOD packet child spans do not continuously partition the rows",
                    ));
                }
                counts[i] += span.rows.end - cursor;
                let indices = cursor as usize..span.rows.end as usize;
                let mut previous = None;
                for (member, pose) in self.members[indices.clone()]
                    .iter()
                    .zip(&self.poses[indices])
                {
                    let [x, _, z] = pose.translation;
                    if !pose.is_valid()
                        || HlodNode::from_world_xz(HlodLevel::Cell128, [x, z])? != nodes[i]
                        || self
                            .bases
                            .get(member.base as usize)
                            .is_none_or(|base| base.bucket as usize != bucket_id)
                        || previous.is_some_and(|id| id >= member.id.as_str())
                        || !seen.insert(member.id.as_str())
                    {
                        return Err(invalid(format!(
                            "HLOD node packet has a duplicate or foreign placement {}",
                            member.id
                        )));
                    }
                    previous = Some(member.id.as_str());
                }
                cursor = span.rows.end;
                bounds = union(bounds, span.bounds);
            }
            if first == cursor
                || bucket.parent.rows != (first..cursor)
                || bucket.parent.bounds != bounds
            {
                return Err(invalid("HLOD packet parent span differs from its children"));
            }
        }
        if cursor != len
            || self
                .children
                .iter()
                .zip(counts)
                .any(|(child, count)| match &child.membership {
                    NodeChildMembership::Empty => count != 0,
                    NodeChildMembership::Members { rows, .. } => rows.get() != count,
                })
        {
            return Err(invalid(
                "HLOD node packet child receipts do not cover its rows",
            ));
        }
        Ok(())
    }
}

fn donors_are_current<'a>(
    resolver: &DonorResolver<'_>,
    recipe: DonorRecipe<'_>,
    roster: &[DonorSelection<'a>],
    mut expected: impl Iterator<Item = (&'a str, [u8; 32])>,
) -> Result<bool, WorldError> {
    if roster.is_empty() {
        return Ok(true);
    }
    let DonorCoverage::Resolved(donors) = resolver.resolve(
        DonorMaterial::FullSurface,
        recipe,
        roster.iter().copied(),
        &mut HlodReadBudget::new(0),
    )?
    else {
        return Ok(false);
    };
    let mut resolved = donors.inputs().iter();
    Ok(expected.all(|(base, fingerprint)| {
        resolved.next().is_some_and(|donor| {
            donor.base().id == base && donor.build_fingerprint() == fingerprint
        })
    }) && resolved.next().is_none())
}

fn resolve_bindings<'a>(
    resolver: &DonorResolver<'_>,
    recipe: NodePacketRecipe<'_>,
    bases: impl IntoIterator<Item = &'a str>,
    mut select_lod: impl FnMut(&str) -> Option<usize>,
) -> Result<Option<(Vec<NodePacketBase>, Vec<NodePacketBucket>)>, WorldError> {
    let mut requests = Vec::new();
    for base in bases {
        if !recipe.bases.contains(base) {
            return Ok(None);
        }
        let Some(mesh_lod) = select_lod(base) else {
            return Ok(None);
        };
        requests.push(DonorSelection {
            base,
            mesh_lod,
            texture_first_mip: 0,
        });
    }
    let mut bases = Vec::new();
    let mut buckets = Vec::new();
    if requests.is_empty() {
        return Ok(Some((bases, buckets)));
    }
    let DonorCoverage::Resolved(donors) = resolver.resolve(
        DonorMaterial::FullSurface,
        recipe.donor,
        requests,
        &mut HlodReadBudget::new(0),
    )?
    else {
        return Ok(None);
    };
    let mut bucket_by_key = BTreeMap::new();
    for donor in donors.inputs() {
        let key = (donor.geometry_fingerprint(), donor.material_fingerprint());
        let bucket = *bucket_by_key.entry(key).or_insert_with(|| {
            let index = buckets.len() as u32;
            buckets.push(NodePacketBucket {
                mesh: donor.mesh().asset.clone(),
                mesh_lod: donor.mesh().level,
                mesh_body: donor.mesh().payload.resource,
                color: donor.material().color,
                alpha: donor.material().alpha,
                texture: donor
                    .texture()
                    .map(|texture| (texture.asset.clone(), texture.payload.resource)),
                normal: donor.normal.map(|(asset, body)| (asset.clone(), body)),
                metallic_roughness: donor
                    .metallic_roughness
                    .map(|(asset, body)| (asset.clone(), body)),
                material_fingerprint: donor.material_fingerprint(),
                parent: empty_span(),
                children: std::array::from_fn(|_| empty_span()),
            });
            index
        });
        bases.push(NodePacketBase {
            id: donor.base().id.clone(),
            bucket,
            donor_fingerprint: donor.build_fingerprint(),
        });
    }
    Ok(Some((bases, buckets)))
}

fn shards_are_current(
    pages: &PlacementPages,
    parent: HlodNode,
    shards: &[PlacementShardProvenance],
) -> Result<bool, WorldError> {
    let mut current = parent_pages(pages, parent);
    for shard in shards {
        if current.next().map(|page| page.id) != Some(shard.page)
            || pages.page_fingerprint(shard.page, 0)?.fingerprint != shard.body
        {
            return Ok(false);
        }
    }
    Ok(current.next().is_none())
}

fn children_of(parent: HlodNode) -> Result<[HlodNode; 4], WorldError> {
    parent
        .children()
        .filter(|_| parent.level() == HlodLevel::Cell256)
        .ok_or_else(|| invalid("HLOD node packets require a 256 m parent"))
}

fn parent_pages(pages: &PlacementPages, parent: HlodNode) -> impl Iterator<Item = &PlacementPage> {
    let cell = parent.xz();
    let pages = pages.pages();
    let start = pages.partition_point(|page| page.id.cell < cell);
    pages[start..]
        .iter()
        .take_while(move |page| page.id.cell == cell)
}

fn empty_span() -> NodeRowSpan {
    NodeRowSpan {
        rows: 0..0,
        bounds: None,
    }
}

pub(super) fn union(left: Option<Bounds>, right: Option<Bounds>) -> Option<Bounds> {
    match (left, right) {
        (Some(a), Some(b)) => Some(Bounds {
            min: std::array::from_fn(|axis| a.min[axis].min(b.min[axis])),
            max: std::array::from_fn(|axis| a.max[axis].max(b.max[axis])),
        }),
        (left, right) => left.or(right),
    }
}

struct BucketDraft {
    bucket: NodePacketBucket,
    children: [ChildDraft; 4],
}

#[derive(Default)]
struct ChildDraft {
    rows: Vec<(Pose, NodePacketMember)>,
    bounds: Option<Bounds>,
}
