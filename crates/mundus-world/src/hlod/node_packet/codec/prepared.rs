//! Demand decoding against a startup-checked donor table and packet receipts.

use std::collections::BTreeMap;

use super::super::GroupPlacementBases;
use super::*;

/// Donor bindings resolved once against the effective startup content. The
/// immutable values are shared by all prepared packets for one room.
pub struct PreparedNodeBindings {
    pub(crate) world: String,
    pub(crate) space: String,
    authored_bases: GroupPlacementBases,
    bases: Vec<NodePacketBase>,
    buckets: Vec<NodePacketBucket>,
}

impl PreparedNodeBindings {
    pub fn new(
        source: NodePacketSource<'_>,
        select_lod: impl FnMut(&str) -> Option<usize>,
    ) -> Result<Self, WorldError> {
        if !source.resolver.matches_packed_placements(source.pages) {
            return Err(invalid(
                "prepared packets require the current packed source",
            ));
        }
        let names: BTreeSet<_> = source
            .pages
            .pages()
            .iter()
            .flat_map(|page| &page.bases)
            .filter(|base| source.recipe.bases.contains(base))
            .map(String::as_str)
            .collect();
        let (bases, buckets) = resolve_bindings(source.resolver, source.recipe, names, select_lod)?
            .ok_or_else(|| invalid("prepared packets have an unsupported donor"))?;
        Ok(Self {
            world: source.pages.source().1.id.clone(),
            space: source.pages.space().id.clone(),
            authored_bases: source.recipe.bases.clone(),
            bases,
            buckets,
        })
    }

    pub(crate) fn reopen(
        &self,
        proof: NodePacketProof<'_>,
        memberships: [NodeChildMembership; 4],
        bytes: &[u8],
        grant: NodePacketReadGrant,
        request: HlodRequest,
    ) -> Result<NodePacket, WorldError> {
        let (mut input, dimensions) = read_header(bytes, proof.parent, proof.body, grant)?;
        let bindings = read_bindings(&mut input, dimensions.bases)?;
        let mut remapped_buckets = BTreeMap::new();
        let mut bases = reserved(dimensions.bases)?;
        let mut buckets = reserved(dimensions.buckets)?;
        for (name, expected_bucket) in bindings {
            let index = self
                .bases
                .binary_search_by(|base| base.id.as_str().cmp(name))
                .map_err(|_| invalid("prepared packet references an unknown donor"))?;
            let template = &self.bases[index];
            let bucket = *remapped_buckets.entry(template.bucket).or_insert_with(|| {
                let index = buckets.len() as u32;
                buckets.push(self.buckets[template.bucket as usize].clone());
                index
            });
            if bucket != expected_bucket {
                return Err(invalid("prepared packet donor layout mismatch"));
            }
            bases.push(NodePacketBase {
                bucket,
                ..template.clone()
            });
        }
        if buckets.len() != dimensions.buckets as usize {
            return Err(invalid("prepared packet bucket count mismatch"));
        }
        read_spans(&mut input, &mut buckets, dimensions.rows)?;
        let (members, poses) = read_rows(&mut input, &bases, dimensions.rows)?;
        let nodes = children_of(proof.parent)?;
        let packet = NodePacket {
            request,
            world: self.world.clone(),
            space: self.space.clone(),
            parent: proof.parent,
            authored_bases: self.authored_bases.clone(),
            shards: proof.shards.to_vec(),
            children: std::array::from_fn(|i| NodeChildReceipt {
                node: nodes[i],
                membership: memberships[i],
            }),
            buckets,
            bases,
            poses,
            members,
        };
        packet.validate()?;
        if identity(&packet) != proof.identity {
            return Err(invalid("prepared packet semantic identity mismatch"));
        }
        Ok(packet)
    }
}
