use crate::hlod::forest_canopy::{
    CanopyRecord, FOREST_CANOPY_RECIPE_BYTES, FOREST_CANOPY_RECIPE_KEY, ForestCanopyMeshData,
    ForestCanopyOutcome, ForestCanopyProxy,
};
use crate::hlod::forest_geometry::ForestGeometry;

use super::*;

impl NodePacketStore {
    pub fn reopen_canopy(
        &self,
        source: NodePacketSource<'_>,
        plan: &NodeTierPlan,
        geometry: &ForestGeometry,
        grant: NodeTierGrant,
    ) -> Result<Option<ForestCanopyProxy>, WorldError> {
        Ok(
            match self.reopen_canopy_outcome(source, plan, geometry, grant)? {
                Some(ForestCanopyOutcome::Ready(proxy)) => Some(proxy),
                _ => None,
            },
        )
    }

    pub fn reopen_canopy_outcome(
        &self,
        source: NodePacketSource<'_>,
        plan: &NodeTierPlan,
        geometry: &ForestGeometry,
        grant: NodeTierGrant,
    ) -> Result<Option<ForestCanopyOutcome>, WorldError> {
        self.require_source(source)?;
        self.require_tier_scope(plan)?;
        let Some(recipe) = self.canopy_recipe(source, geometry)? else {
            return Ok(None);
        };
        let (key, mesh_key) = self.canopy_keys(plan.node())?;
        let Some((body, record)) = read_receipt::<CanopyRecord>(
            &self.derived,
            &key,
            grant.record_bytes.min(self.grant.metadata_bytes),
        )?
        else {
            return Ok(None);
        };
        let Some(outcome) = record.reopen(plan, geometry, recipe, body.into())? else {
            return Ok(None);
        };
        if let ForestCanopyOutcome::Ready(proxy) = &outcome {
            let mesh = &proxy.mesh;
            if mesh.key != mesh_key
                || fingerprint(&self.derived, &mesh.key)?
                    != Some(Body {
                        len: mesh.body.len,
                        digest: mesh.body.digest,
                    })
            {
                return Err(invalid(
                    "canopy mesh has a foreign address or catalog receipt",
                ));
            }
        }
        if self.reopen_tier(source, plan, grant)?.is_none() {
            return Ok(None);
        }
        Ok(Some(outcome))
    }

    pub fn read_canopy_mesh(
        &self,
        proxy: &ForestCanopyProxy,
        max_bytes: u64,
    ) -> Result<ForestCanopyMeshData, WorldError> {
        let mesh = &proxy.mesh;
        let (record_key, mesh_key) = self.canopy_keys(proxy.node())?;
        if mesh.key != mesh_key
            || fingerprint(&self.derived, &record_key)? != Some(proxy.fingerprint().into())
        {
            return Err(invalid("canopy proxy is foreign to this store snapshot"));
        }
        let body = Body {
            len: mesh.body.len,
            digest: mesh.body.digest,
        };
        let bytes = read_body(&self.derived, &mesh.key, body, max_bytes)?;
        if Body::of(&bytes) != body {
            return Err(invalid("canopy mesh body digest mismatch"));
        }
        ForestCanopyMeshData::decode(mesh, &bytes)
    }

    pub(super) fn canopy_keys(&self, node: HlodNode) -> Result<(String, String), WorldError> {
        let [x, z] = node.xz();
        let meters = node.level().width_meters();
        let prefix = format!("{}/node-tiers/{meters}/{x}/{z}", self.target.prefix()?);
        Ok((
            format!("{prefix}/canopy.json"),
            format!("{prefix}/canopy.bin"),
        ))
    }

    pub(super) fn canopy_recipe(
        &self,
        source: NodePacketSource<'_>,
        geometry: &ForestGeometry,
    ) -> Result<Option<ResourceFingerprint>, WorldError> {
        let (vfs, world) = source.pages.source();
        let Some(recipe) = fingerprint(vfs, FOREST_CANOPY_RECIPE_KEY)? else {
            return Ok(None);
        };
        if recipe.len > FOREST_CANOPY_RECIPE_BYTES || !geometry.matches_placement_source(vfs, world)
        {
            return Err(invalid(
                "forest canopy recipe or geometry is foreign to the source",
            ));
        }
        Ok(Some(recipe.into()))
    }
}
