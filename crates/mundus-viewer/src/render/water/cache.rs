//! Disk-backed compact donor for one configured placement group.

use std::{error::Error, path::Path, sync::Arc, time::Instant};

use bevy::prelude::*;
use mundus_cook::hlod::{self, HlodCookRecipe, ReopenedHlodProduct};
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::donors::{DonorReadGrant, geometry::GeometryReads};
use mundus_world::hlod::service::{HlodProduct, HlodProductTarget};
use mundus_world::{PlacementPages, hlod::HlodRequest};

use crate::{config::CompactDonorCache, stream::StartupPlacementCut};

const RECIPE_KEY: &str = "settings/compact-planar-hlod.json";

pub(crate) fn read_recipe(
    source: &Vfs,
    recipe_root: Option<&Path>,
) -> Result<HlodCookRecipe, Box<dyn Error>> {
    Ok(HlodCookRecipe::read_overlay(
        source,
        recipe_root,
        RECIPE_KEY,
    )?)
}

pub(crate) struct Startup {
    donor: Result<(CachedDonor, DonorStartupReceipt), String>,
    target: HlodProductTarget,
    source_epoch: blake3::Hash,
    elapsed_ms: f64,
}

struct DonorStartupReceipt {
    built: usize,
    reused: usize,
    decoded_pages: usize,
    placement_bytes: u64,
    source_metadata_bytes: u64,
    build_reads: GeometryReads,
    publication: mundus_vfs::DeltaPublishStats,
}

impl Startup {
    pub(crate) fn prepare(
        cut: &StartupPlacementCut,
        recipe: HlodCookRecipe,
        output: &Path,
        policy: CompactDonorCache,
        current: impl Fn() -> bool,
    ) -> Result<Self, Box<dyn Error>> {
        let start = Instant::now();
        let target = recipe.target()?;
        let (pages, authority) = cut
            .room(&target.space)
            .ok_or("missing sealed compact HLOD room")?;
        let donor = CachedDonor::start(pages, recipe, output, policy, &current)
            .map_err(|error| error.to_string());
        crate::startup::require_current(&current)?;
        Ok(Self {
            donor,
            target,
            source_epoch: blake3::Hash::from_bytes(authority),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }

    pub(crate) fn finish(self) -> Option<CachedDonor> {
        let (donor, receipt, reason) = match self.donor {
            Ok((donor, receipt)) => (Some(donor), Some(receipt), None),
            Err(error) => (None, None, Some(error)),
        };
        let receipt = receipt.as_ref();
        info!(
            world = %self.target.world, space = %self.target.space, profile = %self.target.profile,
            source_epoch = %self.source_epoch, donor_ready = donor.is_some(), ?reason,
            donor_built = receipt.map(|r| r.built), donor_reused = receipt.map(|r| r.reused),
            donor_decoded_pages = receipt.map(|r| r.decoded_pages),
            donor_placement_bytes = receipt.map(|r| r.placement_bytes),
            donor_source_metadata_bytes = receipt.map(|r| r.source_metadata_bytes),
            donor_build_reads = ?receipt.map(|r| &r.build_reads),
            donor_publication = ?receipt.map(|r| &r.publication),
            elapsed_ms = self.elapsed_ms, "compact HLOD prepared current game donor"
        );
        donor
    }
}

#[derive(Resource)]
pub(crate) struct CachedDonor {
    pub(super) policy: CompactDonorCache,
    recipe: HlodCookRecipe,
    pages: Arc<PlacementPages>,
    derived: Vfs,
    key: String,
    product: HlodProduct,
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::hlod::HlodGroupCell;
    use std::{fs, path::PathBuf};

    #[test]
    #[ignore = "requires current Coastal packs in MUNDUS_COASTAL_INPUTS"]
    fn coastal_cache_reopens_current_receipt_without_placement_reads() {
        let root = PathBuf::from(
            std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("Coastal fixture directory"),
        );
        let packs = [root.join("world-pack")];
        let temp = tempfile::tempdir().unwrap();
        let recipes = temp.path().join("recipes");
        let key = recipes.join(RECIPE_KEY);
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        let recipe = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../mundus-cook/tests/fixtures/coastal-shore/hlod-recipe.json");
        fs::copy(recipe, key).unwrap();
        let loose = temp.path().join("policy-loose");
        fs::create_dir_all(loose.join("settings")).unwrap();
        fs::write(
            loose.join("settings/packed-placements.json"),
            r#"{
            "version":1,"budget":{
                "world_bytes":1048576,"source_bytes":268435456,"metadata_bytes":67108864,
                "staged_bytes":268435456,"published_bytes":268435456,
                "max_placements":1000000,"max_override_ids":65536,"max_rooms":4
            }
        }"#,
        )
        .unwrap();
        let policy_pack = temp.path().join("policy-pack");
        mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &policy_pack).unwrap();
        let mounts = packs
            .iter()
            .chain([&policy_pack])
            .map(|pack| Mount::packed(pack).unwrap())
            .collect();
        let source = Arc::new(Vfs::new(mounts));
        let output = temp.path().join("derived");
        let policy = serde_json::from_str(
            r#"{
            "group":{"cell":[37,19]},"reference_bytes":4194304,"read_bytes":33554432,
            "work_bytes":100663296,"gpu_bytes":16777216,"upload_bytes_per_frame":1048576
        }"#,
        )
        .unwrap();
        let authored: Vec<_> = packs
            .iter()
            .map(PathBuf::as_path)
            .chain([recipes.as_path(), policy_pack.as_path()])
            .collect();
        let start = || {
            let recipe = read_recipe(&source, Some(&recipes)).unwrap();
            let placements = crate::placement_startup::Startup::prepare(
                source.clone(),
                &packs[0],
                &authored,
                Some(&output),
                Some(("coastal-highlands", "coastal-highlands")),
                None,
            )
            .unwrap();
            let cut = placements.cut.unwrap();
            let donor = Startup::prepare(
                &cut,
                recipe,
                placements.products.as_deref().unwrap(),
                policy,
                || true,
            )
            .unwrap();
            (cut, donor)
        };
        let (cold_cut, cold) = start();
        let (warm_cut, warm) = start();
        let placement = &warm_cut.receipts["coastal-highlands"];
        assert!(placement.publication.is_none());
        assert_eq!(placement.reads.canonical_scene_bytes, 0);
        assert_eq!(placement.reads.canonical_page_bytes, 0);
        assert_eq!(placement.reads.effective_page_bytes, 0);
        let (pages, _) = warm_cut.room("coastal-highlands").unwrap();
        let (previous_pages, _) = cold_cut.room("coastal-highlands").unwrap();
        let (cold, _) = cold.donor.unwrap();
        let (warm, receipt) = warm.donor.unwrap();
        assert_eq!(receipt.built, 0);
        assert_eq!(receipt.reused, 1);
        assert_eq!(receipt.placement_bytes, 0);
        assert_eq!(warm.product.cell, HlodGroupCell::Cell([37, 19]));
        assert_eq!(cold.product.fingerprint(), warm.product.fingerprint());
        assert!(warm.current_owner(pages, 0, 0));
        assert!(!warm.current_owner(previous_pages, 0, 0));
        assert!(!warm.current_owner(pages, 1, 0));
        assert!(!warm.current_owner(pages, 0, 1));
        let reopened = warm.materialize(pages).unwrap();
        let reads = reopened.geometry.reads();
        assert_eq!(
            reopened.reference_payload_bytes,
            warm.product.fingerprint().len
        );
        assert_eq!(reads.placement_bytes, 0);
        assert_eq!(reads.environment_bytes, 0);
        assert!(reads.mesh_bytes > 0 && reads.terrain_bytes > 0);
    }
}

impl CachedDonor {
    /// Reconcile once before the game starts streaming. The startup generation
    /// owns immutable authoring mounts and a private writable derived pack.
    fn start(
        pages: &Arc<PlacementPages>,
        recipe: HlodCookRecipe,
        output: &Path,
        policy: CompactDonorCache,
        current: impl Fn() -> bool,
    ) -> Result<(Self, DonorStartupReceipt), Box<dyn Error>> {
        let request = HlodRequest {
            source_generation: 1,
            sequence: 1,
        };
        let (store, receipt) = crate::startup::retry_cache_publication(|| {
            let store = recipe.open_store_if_current(output, &current)?;
            let prepared = hlod::prepare_pages(pages, &recipe, &store, request, None)?;
            Ok((store, prepared.publish_if_current(request, None, &current)?))
        })?;
        let published = receipt.publication;
        let startup = DonorStartupReceipt {
            built: published.built,
            reused: published.reused,
            decoded_pages: receipt.decoded_pages,
            placement_bytes: receipt.placement_payload_bytes,
            source_metadata_bytes: receipt.source_metadata_bytes,
            build_reads: receipt.build_reads,
            publication: published.stats,
        };
        let product = published
            .products
            .into_iter()
            .find(|product| product.cell == policy.group)
            .ok_or("compact HLOD policy group has no reconciled product")?;
        let key = store.product_key(product.cell);
        let derived = Vfs::new(vec![Mount::packed_if_current(output, current)?]);
        if derived.resource_fingerprint(&key, 0)?.fingerprint != product.fingerprint() {
            return Err("compact HLOD product changed before mounting the committed pack".into());
        }
        let donor = Self {
            policy,
            recipe,
            pages: pages.clone(),
            derived,
            key,
            product,
        };
        Ok((donor, startup))
    }

    pub(super) fn current_owner(
        &self,
        pages: &PlacementPages,
        placement_revision: u64,
        terrain_revision: u64,
    ) -> bool {
        // A live mutation requires a new effective placement/terrain snapshot.
        placement_revision == 0 && terrain_revision == 0 && std::ptr::eq(pages, self.pages.as_ref())
    }

    pub(super) fn materialize(
        &self,
        pages: &PlacementPages,
    ) -> Result<ReopenedHlodProduct, String> {
        if !std::ptr::eq(pages, self.pages.as_ref()) {
            return Err("compact donor belongs to another effective placement source".into());
        }
        hlod::reopen(
            pages,
            &self.recipe,
            &self.derived,
            &self.key,
            &self.product,
            self.policy.reference_bytes.get(),
            DonorReadGrant {
                max_payload_bytes: self.policy.read_bytes.get(),
                max_buffer_bytes: self.policy.work_bytes.get(),
            },
        )
        .map_err(|error| error.to_string())
    }
}
