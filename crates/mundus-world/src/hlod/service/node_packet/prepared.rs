//! Locators for the records checked and sealed during forest preprocessing.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::hlod::node_packet::NodeChildMembership;
use crate::hlod::node_packet::codec::PreparedNodeBindings;

use super::super::retained_body;
use super::*;

/// Exact immutable packet and layout checked by the startup producer. Leaf
/// membership comes from that check instead of re-hashing poses during reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedSlabReceipt {
    marker: NodeTierPayload,
    slab: NodeTierSlabReceipt,
    children: [NodeChildMembership; 4],
}

impl PreparedSlabReceipt {
    /// A slab retained from the same sealed source can be reused by layout
    /// identity. The caller checks its live request separately.
    pub fn matches(&self, slab: &NodeTierSlab) -> bool {
        &self.slab == slab.receipt()
            && slab
                .packet()
                .children()
                .iter()
                .map(|child| child.membership)
                .eq(self.children)
    }
}

/// The checked bytes of one ready tier at its canonical node address.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedTierReceipt {
    body: NodeTierPayload,
}

impl NodePacketReader {
    /// Seal an already checked slab against the exact catalog that will serve it.
    pub fn prepared_slab_receipt(
        &self,
        slab: &NodeTierSlab,
    ) -> Result<PreparedSlabReceipt, WorldError> {
        let packet = slab.packet();
        let node = packet.parent();
        let (marker, body) = self.keys(node)?;
        let (identity, manifest) = self
            .manifest(&marker, node, self.grant.metadata_bytes)?
            .ok_or_else(|| invalid("prepared forest slab lacks its packet receipt"))?;
        if manifest.target != self.target
            || manifest.identity != codec::identity(packet)
            || manifest.body != prepared_body(slab.receipt().layout)
            || fingerprint(&self.derived, &body)? != Some(manifest.body)
            || !manifest
                .shards
                .iter()
                .zip(packet.shards())
                .all(|(sealed, current)| {
                    sealed.id == current.page.shard && sealed.body == current.body.into()
                })
            || manifest.shards.len() != packet.shards().len()
        {
            return Err(invalid(
                "prepared forest slab does not match its packet receipt",
            ));
        }
        Ok(PreparedSlabReceipt {
            marker: ResourceFingerprint::from(identity).into(),
            slab: *slab.receipt(),
            children: std::array::from_fn(|i| packet.children()[i].membership),
        })
    }

    /// Seal a tier after its current dependency closure has been authenticated.
    pub fn prepared_tier_receipt(
        &self,
        plan: &NodeTierPlan,
        grant: NodeTierGrant,
    ) -> Result<PreparedTierReceipt, WorldError> {
        self.require_tier_scope(plan)?;
        plan.admit(grant)?;
        let key = self.tier_key(plan.node())?;
        let (body, stored) = read_receipt::<TierRecord>(
            &self.derived,
            &key,
            self.grant.metadata_bytes.min(grant.record_bytes),
        )?
        .ok_or_else(|| invalid("prepared forest tier is missing its record"))?;
        if &stored != plan.record() {
            return Err(invalid(
                "prepared forest tier differs from its checked plan",
            ));
        }
        Ok(PreparedTierReceipt {
            body: ResourceFingerprint::from(body).into(),
        })
    }

    /// A warm seal checks packed identities and backing lengths without decoding.
    pub fn prepared_slab_is_present(
        &self,
        node: HlodNode,
        receipt: &PreparedSlabReceipt,
    ) -> Result<bool, WorldError> {
        self.prepared_slab_presence(node, receipt, retained_body)
    }

    /// During publication, distinguish a superseded receipt from damaged backing.
    pub fn checked_prepared_slab_is_present(
        &self,
        node: HlodNode,
        receipt: &PreparedSlabReceipt,
    ) -> Result<bool, WorldError> {
        self.prepared_slab_presence(node, receipt, checked_prepared_body)
    }

    fn prepared_slab_presence(
        &self,
        node: HlodNode,
        receipt: &PreparedSlabReceipt,
        check: impl Fn(&Vfs, &str, Body) -> Result<bool, WorldError>,
    ) -> Result<bool, WorldError> {
        let (marker, body) = self.keys(node)?;
        Ok(receipt.slab.cell == node.xz()
            && check(&self.derived, &marker, prepared_body(receipt.marker))?
            && check(&self.derived, &body, prepared_body(receipt.slab.layout))?)
    }

    pub fn prepared_tier_is_present(
        &self,
        node: HlodNode,
        receipt: &PreparedTierReceipt,
    ) -> Result<bool, WorldError> {
        retained_body(
            &self.derived,
            &self.tier_key(node)?,
            prepared_body(receipt.body),
        )
    }

    pub fn checked_prepared_tier_is_present(
        &self,
        node: HlodNode,
        receipt: &PreparedTierReceipt,
    ) -> Result<bool, WorldError> {
        checked_prepared_body(
            &self.derived,
            &self.tier_key(node)?,
            prepared_body(receipt.body),
        )
    }

    /// Decode one demanded slab without source-placement reads, donor resolution or
    /// reconstruction of the checked child membership and geometry bounds.
    pub fn load_prepared_slab(
        &self,
        node: HlodNode,
        receipt: &PreparedSlabReceipt,
        bindings: &PreparedNodeBindings,
        request: HlodRequest,
        mut grant: NodePacketReadGrant,
    ) -> Result<NodeTierSlab, WorldError> {
        if receipt.slab.cell != node.xz()
            || bindings.world != self.target.world
            || bindings.space != self.target.space
        {
            return Err(invalid("prepared forest slab has a foreign scope"));
        }
        let (marker, body) = self.keys(node)?;
        let (identity, manifest) = self
            .manifest(&marker, node, self.grant.metadata_bytes)?
            .ok_or_else(|| invalid("prepared forest slab lost its packet receipt"))?;
        if identity != prepared_body(receipt.marker)
            || manifest.target != self.target
            || manifest.identity.placements != receipt.slab.membership
            || manifest.body != prepared_body(receipt.slab.layout)
        {
            return Err(invalid("prepared forest slab changed in its sealed store"));
        }
        grant.product_bytes = grant.product_bytes.min(self.grant.product_bytes);
        let bytes = read_body(
            &self.derived,
            &body,
            manifest.body,
            grant.product_bytes.min(grant.working_bytes),
        )?;
        let shards = manifest
            .shards
            .iter()
            .map(|shard| PlacementShardProvenance {
                page: PlacementPageId {
                    cell: node.xz(),
                    shard: shard.id,
                },
                body: shard.body.into(),
            })
            .collect::<Vec<_>>();
        let packet = bindings.reopen(
            NodePacketProof {
                parent: node,
                shards: &shards,
                selection: manifest.selection,
                identity: manifest.identity,
                body: manifest.body.into(),
            },
            receipt.children,
            &bytes,
            grant,
            request,
        )?;
        let slab = NodeTierSlab::reopened(packet, manifest.body.into());
        if !receipt.matches(&slab) {
            return Err(invalid(
                "prepared forest slab layout disagrees with its seal",
            ));
        }
        Ok(slab)
    }

    /// Decode a sealed tier against the acquired slabs, without building draw lists.
    pub fn load_prepared_tier(
        &self,
        node: HlodNode,
        receipt: &PreparedTierReceipt,
        request: HlodRequest,
        grant: NodeTierGrant,
        available: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    ) -> Result<NodeTierPlan, WorldError> {
        let key = self.tier_key(node)?;
        let body = prepared_body(receipt.body);
        let bytes = read_body(
            &self.derived,
            &key,
            body,
            self.grant.metadata_bytes.min(grant.record_bytes),
        )?;
        if Body::of(&bytes) != body {
            return Err(invalid("prepared forest tier body digest mismatch"));
        }
        NodeTierPlan::from_prepared(
            node,
            request,
            decode(&bytes)?,
            &self.target.world,
            &self.target.space,
            available,
            grant,
        )
    }
}

fn checked_prepared_body(derived: &Vfs, key: &str, expected: Body) -> Result<bool, WorldError> {
    if fingerprint(derived, key)? != Some(expected) {
        return Ok(false);
    }
    let length = derived
        .resource_len(key)
        .map_err(|error| resource_io(key, error))?;
    if length != expected.len {
        return Err(resource_io(
            key,
            io::Error::new(io::ErrorKind::InvalidData, "prepared body length changed"),
        ));
    }
    Ok(true)
}

fn prepared_body(body: NodeTierPayload) -> Body {
    ResourceFingerprint::from(body).into()
}
