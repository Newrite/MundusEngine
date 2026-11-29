use crate::hlod::forest_canopy::{
    CanopyCatalogueRecord, CanopyRecord, FOREST_CANOPY_RECIPE_BYTES, FOREST_CANOPY_RECIPE_KEY,
    ForestCanopyCatalogue, ForestCanopyMesh, ForestCanopyMeshData, ForestCanopyOutcome,
    ForestCanopyProxy, ForestCanopyRegion,
};
use crate::hlod::forest_geometry::ForestGeometry;

use super::super::retained_body;
use super::*;

impl NodePacketStore {
    /// A canopy outcome may depend on a checked tier shipped with the world.
    /// Its own body and receipt still belong to the private publication store.
    pub fn has_current_canopy_tier(
        &self,
        source: NodePacketSource<'_>,
        plan: &NodeTierPlan,
        grant: NodeTierGrant,
    ) -> Result<bool, WorldError> {
        if self.reopen_tier(source, plan, grant)?.is_some() {
            return Ok(true);
        }
        let (assets, _) = source.pages.source();
        if !assets.is_packed_snapshot() {
            return Ok(false);
        }
        let mounted = NodePacketReader::new(assets.clone(), self.target.clone(), self.grant)?;
        Ok(mounted.reopen_tier(source, plan, grant)?.is_some())
    }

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
        let outcome = self.prepared_canopy_outcome(source, plan, geometry, grant)?;
        if outcome.is_some() && !self.has_current_canopy_tier(source, plan, grant)? {
            return Ok(None);
        }
        Ok(outcome)
    }
}

impl NodePacketReader {
    /// Authenticate a shipped outcome against an ordinary tier already checked
    /// against the effective world and its exact pose slabs.
    pub fn prepared_canopy_outcome(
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
            if mesh.key != mesh_key {
                return Err(invalid("canopy mesh has a foreign address"));
            }
            if !retained_body(
                &self.derived,
                &mesh.key,
                Body {
                    len: mesh.body.len,
                    digest: mesh.body.digest,
                },
            )? {
                return Ok(None);
            }
        }
        Ok(Some(outcome))
    }

    pub fn read_canopy_mesh(
        &self,
        proxy: &ForestCanopyProxy,
        max_bytes: u64,
    ) -> Result<ForestCanopyMeshData, WorldError> {
        let (record_key, _) = self.canopy_keys(proxy.node())?;
        if fingerprint(&self.derived, &record_key)? != Some(proxy.fingerprint().into()) {
            return Err(invalid("canopy proxy is foreign to this store snapshot"));
        }
        self.read_canopy_body(proxy.node(), &proxy.mesh, max_bytes)
    }

    /// Payload length of the standalone catalogue before allocating read space.
    pub fn canopy_catalogue_bytes(&self) -> Result<Option<u64>, WorldError> {
        Ok(fingerprint(&self.derived, &self.canopy_catalogue_key()?)?.map(|body| body.len))
    }

    /// Discover ready regions in one authenticated metadata read. Verify current
    /// donor and placement catalog entries, without loading their payloads.
    pub fn canopy_catalogue(
        &self,
        source: NodePacketSource<'_>,
        max_bytes: u64,
    ) -> Result<Option<ForestCanopyCatalogue>, WorldError> {
        let Some(recipe) = self.canopy_recipe_fingerprint(source)? else {
            return Ok(None);
        };
        let key = self.canopy_catalogue_key()?;
        let Some((_, record)) =
            read_receipt::<CanopyCatalogueRecord>(&self.derived, &key, max_bytes)?
        else {
            return Ok(None);
        };
        if record.target != self.target || record.recipe != recipe.into() {
            return Ok(None);
        }
        record
            .open(source, |node, mesh| {
                let (_, mesh_key) = self.canopy_keys(node)?;
                if mesh.key != mesh_key {
                    return Err(invalid("canopy catalogue names a foreign mesh address"));
                }
                retained_body(
                    &self.derived,
                    &mesh_key,
                    Body {
                        len: mesh.body.len,
                        digest: mesh.body.digest,
                    },
                )
            })
            .map(Some)
    }

    /// Read a region's checked position-only body from the immutable catalogue
    /// snapshot. Its virtual address and resource fingerprint must still agree.
    pub fn read_canopy_region_mesh(
        &self,
        region: &ForestCanopyRegion,
        max_bytes: u64,
    ) -> Result<ForestCanopyMeshData, WorldError> {
        self.read_canopy_body(region.node(), &region.mesh, max_bytes)
    }

    fn read_canopy_body(
        &self,
        node: HlodNode,
        mesh: &ForestCanopyMesh,
        max_bytes: u64,
    ) -> Result<ForestCanopyMeshData, WorldError> {
        let (_, mesh_key) = self.canopy_keys(node)?;
        if mesh.key != mesh_key {
            return Err(invalid("canopy mesh has a foreign address"));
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

    pub(super) fn canopy_catalogue_key(&self) -> Result<String, WorldError> {
        Ok(format!("{}/canopy-catalogue.json", self.target.prefix()?))
    }

    pub(super) fn canopy_keys(&self, node: HlodNode) -> Result<(String, String), WorldError> {
        let [x, z] = node.xz();
        let meters = node.level().width_meters();
        let prefix = format!("{}/canopy-v2/{meters}/{x}/{z}", self.target.prefix()?);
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
        let Some(recipe) = self.canopy_recipe_fingerprint(source)? else {
            return Ok(None);
        };
        if !geometry.matches_placement_source(vfs, world) {
            return Err(invalid(
                "forest canopy recipe or geometry is foreign to the source",
            ));
        }
        Ok(Some(recipe))
    }

    pub(super) fn canopy_recipe_fingerprint(
        &self,
        source: NodePacketSource<'_>,
    ) -> Result<Option<ResourceFingerprint>, WorldError> {
        self.require_source(source)?;
        let Some(recipe) = fingerprint(source.pages.source().0, FOREST_CANOPY_RECIPE_KEY)? else {
            return Ok(None);
        };
        if recipe.len > FOREST_CANOPY_RECIPE_BYTES {
            return Err(invalid("forest canopy recipe exceeds its byte grant"));
        }
        Ok(Some(recipe.into()))
    }
}
