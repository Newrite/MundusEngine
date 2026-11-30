//! Cook a sun-independent regional shadow surface from canonical forest slabs.

mod donors;
mod memory;
mod occupancy;
mod projection;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use glam::DVec3;
use mundus_vfs::{PublicationGuard, ResourceFingerprint, Vfs};
use mundus_world::WorldError;
use mundus_world::hlod::HlodNode;
use mundus_world::hlod::forest_canopy::{
    FOREST_CANOPY_RECIPE_BYTES, FOREST_CANOPY_RECIPE_KEY, ForestCanopyBuild, ForestCanopyOutcome,
    ForestCanopyQuality,
};
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::service::{
    HlodPublicationGrant,
    node_packet::{NodePacketStore, PublishedCanopies},
};
use serde::Deserialize;

use super::{ForestTierPolicy, ForestTierReport, invalid, io};
pub use occupancy::Representation;

const NAME: &str = "forest canopy recipe";
const RECIPE_VERSION: u32 = 2;

pub struct ForestCanopyRecipe {
    fingerprint: ResourceFingerprint,
    record: Recipe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    #[serde(rename = "version")]
    _version: u32,
    cell_meters: [f64; 3],
    fine_cell_scale: f64,
    crown_radius_scale: f64,
    sample_spacing_meters: f64,
    min_world_units_per_texel: f64,
    max_missing_coverage: f64,
    max_added_coverage: f64,
    max_filled_gap_fraction: f64,
    max_receiver_coverage_rmse: f64,
    min_triangle_reduction: f64,
    /// Degrees east of the +Z axis and degrees above the horizon.
    held_out_angles_degrees: Vec<[f64; 2]>,
    donor_read_bytes: NonZeroU64,
    max_cells: NonZeroUsize,
    max_cell_tests: NonZeroU64,
    max_raster_pixels: NonZeroUsize,
    max_projection_work: NonZeroU64,
    max_mesh_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
}

impl ForestCanopyRecipe {
    pub fn read_optional(vfs: &Vfs) -> Result<Option<Self>, WorldError> {
        let key = FOREST_CANOPY_RECIPE_KEY;
        let receipt = match vfs.resource_fingerprint(key, FOREST_CANOPY_RECIPE_BYTES) {
            Ok(read) => read.fingerprint,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(key, error)),
        };
        if receipt.len > FOREST_CANOPY_RECIPE_BYTES {
            return Err(invalid("forest canopy recipe exceeds its byte grant"));
        }
        let bytes = vfs
            .read_range_exact_measured(key, 0..receipt.len, receipt.len)
            .map_err(|error| io(key, error))?
            .bytes;
        let recipe = Self::from_bytes(&bytes)?;
        if recipe.fingerprint != receipt {
            return Err(invalid("forest canopy recipe changed during its read"));
        }
        Ok(Some(recipe))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        if bytes.len() as u64 > FOREST_CANOPY_RECIPE_BYTES {
            return Err(invalid("forest canopy recipe exceeds its byte grant"));
        }
        let record: Recipe = crate::decode_versioned_json(bytes, NAME, RECIPE_VERSION)?;
        record.validate()?;
        Ok(Self {
            fingerprint: ResourceFingerprint::from_bytes(bytes),
            record,
        })
    }

    pub fn publication_grant(&self, ordinary: HlodPublicationGrant) -> HlodPublicationGrant {
        HlodPublicationGrant {
            product_bytes: self.record.max_mesh_bytes.get(),
            staged_product_bytes: self.record.max_mesh_bytes.get(),
            write_bytes: self.record.write_bytes.get(),
            ..ordinary
        }
    }

    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.fingerprint
    }

    /// Incremental host staging bound for one authenticated node job. The
    /// caller already owns the canonical slabs and current tier plan.
    pub fn working_bytes(
        &self,
        plan: &NodeTierPlan,
        slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    ) -> Option<u64> {
        let Ok(Some(slabs)) = plan.resolve_slabs(slabs) else {
            return None;
        };
        memory::working_bytes(plan, &slabs, &self.record)
    }
}

impl Recipe {
    fn sample_cell_meters(&self) -> f64 {
        self.cell_meters.into_iter().fold(f64::INFINITY, f64::min) * self.fine_cell_scale * 0.5
    }

    fn validate(&self) -> Result<(), WorldError> {
        let positive = |n: f64| n.is_finite() && n > 0.0;
        let limits = [
            self.max_missing_coverage,
            self.max_added_coverage,
            self.max_filled_gap_fraction,
            self.max_receiver_coverage_rmse,
            self.min_triangle_reduction,
        ];
        let angles = &self.held_out_angles_degrees;
        if !(self.cell_meters.into_iter().all(positive)
            && positive(self.fine_cell_scale)
            && self.fine_cell_scale < 1.0
            && positive(self.sample_cell_meters())
            && positive(self.crown_radius_scale)
            && positive(self.sample_spacing_meters)
            && self.min_world_units_per_texel.is_finite()
            && self.min_world_units_per_texel >= self.sample_spacing_meters
            && limits.into_iter().all(|n| (0.0..1.0).contains(&n))
            && u32::try_from(angles.len()).is_ok()
            && angles.len() >= 4
            && angles.iter().all(|&[azimuth, elevation]| {
                (0.0..360.0).contains(&azimuth) && (0.0..=90.0).contains(&elevation)
            })
            && self.write_bytes > self.max_mesh_bytes)
        {
            return Err(invalid("invalid forest canopy recipe"));
        }
        let elevation = self.elevation();
        if elevation[0] > 10.0
            || elevation[1] < 30.0
            || !angles.iter().any(|a| {
                angles.iter().any(|b| {
                    a[1] <= 10.0 && b[1] <= 10.0 && (a[0] - b[0]).to_radians().sin().abs() >= 0.2
                })
            })
        {
            return Err(invalid(
                "canopy holdout requires independent low-sun and elevated rays",
            ));
        }
        Ok(())
    }

    fn elevation(&self) -> [f64; 2] {
        self.held_out_angles_degrees
            .iter()
            .fold([90.0, 0.0], |[min, max], &[_, elevation]| {
                [min.min(elevation), max.max(elevation)]
            })
    }

    fn mesh_triangle_limit(&self, ordinary_triangles: u64) -> u64 {
        (ordinary_triangles as f64 * (1.0 - self.min_triangle_reduction)) as u64
    }
}

#[derive(Default, Debug)]
pub struct ForestCanopyDiagnostics {
    pub source_poses: u64,
    pub source_triangles: u64,
    pub source_alpha_triangles: u64,
    pub covered_tier_triangles: u64,
    pub tier_total_triangles: u64,
    pub candidates: Vec<ForestCanopyCandidate>,
    pub selected: Option<Representation>,
}

#[derive(Debug)]
pub struct ForestCanopyCandidate {
    pub representation: Representation,
    pub occupied_cells: usize,
    pub triangles: usize,
    pub held_out: Option<ForestCanopyHoldout>,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct ForestCanopyHoldout {
    pub worst_missing_coverage: f64,
    pub worst_added_coverage: f64,
    pub worst_filled_gap_fraction: f64,
    pub worst_receiver_coverage_rmse: f64,
}

impl ForestCanopyHoldout {
    fn passes(self, recipe: &Recipe) -> bool {
        self.worst_missing_coverage <= recipe.max_missing_coverage
            && self.worst_added_coverage <= recipe.max_added_coverage
            && self.worst_filled_gap_fraction <= recipe.max_filled_gap_fraction
            && self.worst_receiver_coverage_rmse <= recipe.max_receiver_coverage_rmse
    }
}

/// Fit only against the supplied immutable ordinary tier and pose slabs.
pub(in crate::hlod) fn fit_node(
    source: NodePacketSource<'_>,
    report: &ForestTierReport,
    plan: &NodeTierPlan,
    slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    recipe: &ForestCanopyRecipe,
    current: &impl Fn() -> bool,
) -> Result<Option<ForestCanopyBuild>, WorldError> {
    if !current() || plan.request() != report.request {
        return Err(invalid("canopy tier request changed"));
    }
    let canonical = plan
        .resolve_slabs(slabs)?
        .ok_or_else(|| invalid("canopy requires each current canonical slab"))?;
    let (vfs, _) = source.pages.source();
    let mut diagnostics = ForestCanopyDiagnostics::default();
    fit(
        vfs,
        plan,
        &canonical,
        &report.geometry,
        &recipe.record,
        &mut diagnostics,
        current,
    )
}

pub(in crate::hlod) fn publish_fits<'a>(
    policy: &ForestTierPolicy,
    source: NodePacketSource<'_>,
    report: &ForestTierReport,
    recipe: &ForestCanopyRecipe,
    fits: &[(&'a NodeTierPlan, Option<ForestCanopyBuild>)],
    open_store: impl Fn() -> Result<NodePacketStore, WorldError>,
    current: &impl Fn() -> bool,
    verify_source: &impl Fn() -> bool,
) -> Result<(Vec<ForestCanopyOutcome>, Vec<PublishedCanopies>), WorldError> {
    let grant = policy.node_tier_grant();
    let geometry = &report.geometry;
    let mut writes = Vec::new();
    let mut outcomes = Vec::with_capacity(fits.len());
    let mut readback = None;
    let mut offset = 0;
    while offset < fits.len() {
        // A canonical writer may publish while these bytes are staged. Keep
        // each fit and reauthenticate it against the new predecessor on retry.
        let write = retry_publication(current, || {
            let store = match readback.take() {
                Some(store) => store,
                None => open_store()?,
            };
            if !verify_source() {
                return Err(invalid("canopy source changed before publication"));
            }
            store.publish_canopies(
                source,
                report.request,
                geometry,
                &report.reader,
                recipe.fingerprint,
                fits[offset..]
                    .iter()
                    .map(|(plan, fit)| (*plan, fit.as_ref())),
                grant,
                PublicationGuard::new(current, verify_source),
            )
        })?;
        let end = offset + write.processed;
        let store = open_store()?;
        for (plan, _) in &fits[offset..end] {
            if !current() {
                return Err(invalid("canopy request changed during readback"));
            }
            let outcome = store.prepared_canopy_outcome(source, plan, geometry, grant)?;
            let Some(outcome) = outcome else {
                if store.catalog_digest() != write.stats.catalog_digest() {
                    return Err(io(
                        &format!("forest canopy {:?}", plan.node()),
                        std::io::Error::new(
                            ErrorKind::WouldBlock,
                            "canopy outcome superseded before publication readback",
                        ),
                    ));
                }
                return Err(invalid(
                    "canopy outcome missing from its published snapshot",
                ));
            };
            outcomes.push(outcome);
        }
        // A later prefix can change the catalogue digest. Check each committed
        // prefix against its own generation and reuse that store for staging.
        readback = Some(store);
        offset = end;
        writes.push(write);
    }
    Ok((outcomes, writes))
}

fn retry_publication<T>(
    current: &impl Fn() -> bool,
    mut attempt: impl FnMut() -> Result<T, WorldError>,
) -> Result<T, WorldError> {
    // Preserve the worker's existing backoff if contention persists. Each
    // local retry uses the same host staging reservation as the first attempt.
    let mut retries = 3;
    loop {
        if !current() {
            return Err(invalid("canopy tier request changed before publication"));
        }
        match attempt() {
            Err(WorldError::Io { ref source, .. })
                if retries > 0 && source.kind() == ErrorKind::WouldBlock =>
            {
                retries -= 1;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod publication_tests {
    use std::{cell::Cell, io::Error};

    use super::*;

    fn predecessor_changed() -> WorldError {
        io("publication.json", Error::from(ErrorKind::WouldBlock))
    }

    #[test]
    fn predecessor_conflict_retries_publication_of_the_same_build() {
        let payload = [1, 2, 3];
        let mut attempts = 0;
        let committed = retry_publication(&|| true, || {
            attempts += 1;
            if attempts == 1 {
                return Err(predecessor_changed());
            }
            Ok(&payload)
        })
        .unwrap();
        assert!(std::ptr::eq(committed, &payload));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn persistent_contention_leaves_the_caller_its_backoff_error() {
        let mut attempts = 0;
        let result = retry_publication(&|| true, || -> Result<(), WorldError> {
            attempts += 1;
            Err(predecessor_changed())
        });
        assert!(
            matches!(result, Err(WorldError::Io { source, .. }) if source.kind() == ErrorKind::WouldBlock)
        );
        assert_eq!(attempts, 4);
    }

    #[test]
    fn expired_request_stops_before_retrying_a_publication() {
        let current = Cell::new(true);
        let result = retry_publication(&|| current.get(), || -> Result<(), WorldError> {
            assert!(current.replace(false));
            Err(predecessor_changed())
        });
        assert!(matches!(result, Err(WorldError::Invalid(_))));
    }

    #[test]
    fn a_competing_source_superseding_canopy_readback_is_retryable() {
        canopy_publication_race(1);
    }

    #[test]
    fn a_competing_source_superseding_the_canopy_prerequisite_is_retryable() {
        canopy_publication_race(0);
    }

    #[test]
    fn authored_tier_cannot_witness_canopy_supersession() {
        foreign_tier_cannot_witness_canopy_supersession(true);
    }

    #[test]
    fn other_private_store_cannot_witness_canopy_supersession() {
        foreign_tier_cannot_witness_canopy_supersession(false);
    }

    fn foreign_tier_cannot_witness_canopy_supersession(authored_witness: bool) {
        use mundus_vfs::Mount;
        use mundus_world::hlod::donors::DonorResolver;
        use mundus_world::hlod::service::{HlodProductService, node_packet::NodePacketReader};
        use mundus_world::hlod::{HlodLevel, HlodRequest};

        use crate::hlod::forest_preprocess::{ForestPreprocess, ForestPreprocessOptions};

        let directory = tempfile::tempdir().unwrap();
        let (original, moved, lower, tiers) =
            super::super::tests::packed_portal_forest_sources(directory.path());
        let node = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
        let request = HlodRequest {
            source_generation: 1,
            sequence: 1,
        };
        let original_store = directory.path().join("original-store");
        let destination = directory.path().join("destination");
        let prepare = |pages, output| {
            ForestPreprocess::validate(
                pages,
                &lower,
                &tiers,
                output,
                ForestPreprocessOptions {
                    canopy: false,
                    visual: false,
                    host_budget_bytes: 0,
                    selected: Some(node),
                },
                &|| true,
            )
            .unwrap()
            .generate(request, &|| true)
            .unwrap()
            .window
            .unwrap()
            .1
        };
        let prior = prepare(&original, &original_store);
        let replacement = prepare(&moved, &destination);
        let (assets, world) = original.source();
        let resolver = DonorResolver::new(assets, world);
        let source = NodePacketSource {
            pages: &original,
            resolver: &resolver,
            recipe: lower.node_packet_recipe(),
        };
        let recipe = ForestCanopyRecipe::read_optional(assets).unwrap().unwrap();
        let publication_grant =
            recipe.publication_grant(tiers.publication_grant(lower.publication_grant()));
        let authored = NodePacketReader::new(
            Vfs::new(vec![Mount::packed(&original_store).unwrap()]),
            lower.target().clone(),
            publication_grant,
        )
        .unwrap();
        let store = HlodProductService::open_node_packets(
            &destination,
            lower.target().clone(),
            publication_grant,
        )
        .unwrap();
        let grant = tiers.node_tier_grant();
        let plan = &prior.plans[&node];
        assert_ne!(plan.slabs(), replacement.plans[&node].slabs());
        assert_eq!(authored.catalog_digest(), None);
        assert!(!store.has_current_canopy_tier(source, plan, grant).unwrap());
        let catalogue = std::fs::read(destination.join("active.idx")).unwrap();
        let witness = if authored_witness {
            &authored
        } else {
            &prior.reader
        };
        assert_ne!(store.catalog_digest(), witness.catalog_digest());
        assert!(witness.reopen_tier(source, plan, grant).unwrap().is_some());
        let Err(error) = store.publish_canopies(
            source,
            request,
            &prior.geometry,
            witness,
            recipe.fingerprint,
            [(plan, None)],
            grant,
            PublicationGuard::request_only(&|| true),
        ) else {
            panic!("accepted foreign tier as a current dependency");
        };
        assert!(matches!(error, WorldError::Invalid(_)), "{error:?}");
        assert_eq!(
            std::fs::read(destination.join("active.idx")).unwrap(),
            catalogue
        );
    }

    fn canopy_publication_race(interpose_at: usize) {
        use mundus_world::hlod::donors::DonorResolver;
        use mundus_world::hlod::service::HlodProductService;
        use mundus_world::hlod::{HlodLevel, HlodRequest};

        use crate::hlod::forest_preprocess::{ForestPreprocess, ForestPreprocessOptions};

        let dir = tempfile::tempdir().unwrap();
        let (first, second, lower, tiers) =
            super::super::tests::packed_portal_forest_sources(dir.path());
        let output = dir.path().join("shared");
        let node = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
        let request = |source_generation| HlodRequest {
            source_generation,
            sequence: 1,
        };
        let prep = |pages, request| {
            ForestPreprocess::validate(
                pages,
                &lower,
                &tiers,
                &output,
                ForestPreprocessOptions {
                    canopy: false,
                    visual: false,
                    host_budget_bytes: 0,
                    selected: Some(node),
                },
                &|| true,
            )?
            .generate(request, &|| true)
        };
        let recipe = ForestCanopyRecipe::read_optional(first.source().0)
            .unwrap()
            .unwrap();
        let resolver_a = DonorResolver::new(first.source().0, first.source().1);
        let resolver_b = DonorResolver::new(second.source().0, second.source().1);
        let source_a = NodePacketSource {
            pages: &first,
            resolver: &resolver_a,
            recipe: lower.node_packet_recipe(),
        };
        let source_b = NodePacketSource {
            pages: &second,
            resolver: &resolver_b,
            recipe: lower.node_packet_recipe(),
        };
        let grant = tiers.node_tier_grant();
        let open = || {
            HlodProductService::open_node_packets(
                &output,
                lower.target().clone(),
                recipe.publication_grant(tiers.publication_grant(lower.publication_grant())),
            )
        };
        let (_, a) = prep(&first, request(1)).unwrap().window.unwrap();
        let opens = Cell::new(0);
        let race = || {
            if opens.replace(opens.get() + 1) == interpose_at {
                let captured = open()?;
                let outcome = captured.prepared_canopy_outcome(
                    source_a,
                    &a.plans[&node],
                    &a.geometry,
                    grant,
                )?;
                if interpose_at == 1 {
                    assert!(matches!(outcome, Some(ForestCanopyOutcome::Declined)));
                } else {
                    assert!(outcome.is_none());
                    assert!(captured.has_current_canopy_tier(source_a, &a.plans[&node], grant)?);
                }
                let (_, b) = prep(&second, request(2))?.window.unwrap();
                assert_ne!(a.plans[&node].slabs(), b.plans[&node].slabs());
                let written = open()?.publish_canopies(
                    source_b,
                    b.request,
                    &b.geometry,
                    &b.reader,
                    recipe.fingerprint,
                    [(&b.plans[&node], None)],
                    grant,
                    PublicationGuard::new(&|| true, &|| true),
                )?;
                assert_ne!(written.stats.catalog_digest(), captured.catalog_digest());
                let current = open()?;
                assert!(
                    current
                        .prepared_canopy_outcome(source_a, &a.plans[&node], &a.geometry, grant)?
                        .is_none()
                );
                assert!(matches!(
                    current.prepared_canopy_outcome(
                        source_b,
                        &b.plans[&node],
                        &b.geometry,
                        grant
                    )?,
                    Some(ForestCanopyOutcome::Declined)
                ));
            }
            open()
        };
        let result = publish_fits(
            &tiers,
            source_a,
            &a,
            &recipe,
            &[(&a.plans[&node], None)],
            race,
            &|| true,
            &|| true,
        );
        assert!(
            matches!(result, Err(WorldError::Io { source, .. }) if source.kind() == ErrorKind::WouldBlock)
        );
        let (_, recovered) = prep(&first, request(3)).unwrap().window.unwrap();
        let (outcomes, _) = publish_fits(
            &tiers,
            source_a,
            &recovered,
            &recipe,
            &[(&recovered.plans[&node], None)],
            open,
            &|| true,
            &|| true,
        )
        .unwrap();
        assert!(matches!(&outcomes[..], [ForestCanopyOutcome::Declined]));
    }
}

fn fit(
    vfs: &Vfs,
    plan: &NodeTierPlan,
    slabs: &[&NodeTierSlab],
    geometry: &mundus_world::hlod::forest_geometry::ForestGeometry,
    recipe: &Recipe,
    diagnostics: &mut ForestCanopyDiagnostics,
    current: &impl Fn() -> bool,
) -> Result<Option<ForestCanopyBuild>, WorldError> {
    let Some(bounds) = plan.bounds() else {
        return Ok(None);
    };
    let [x, z] = plan.node().xz();
    let width = f64::from(plan.node().level().width_meters());
    let origin = [
        (x as f64 * width) as f32,
        bounds.min[1].floor(),
        (z as f64 * width) as f32,
    ];
    let anchor = DVec3::from_array(origin.map(f64::from));
    let donors = donors::load(vfs, plan, slabs, geometry, recipe, diagnostics, current)?;
    if donors.is_empty() || !current() {
        return Ok(None);
    }
    let mut candidates = occupancy::build(&donors, anchor, recipe, diagnostics, current)?;
    let results = projection::holdout(&donors, &candidates, anchor, bounds, recipe, current);
    diagnostics.candidates = candidates
        .iter()
        .zip(&results)
        .map(|(candidate, &held_out)| ForestCanopyCandidate {
            representation: candidate.representation,
            occupied_cells: candidate.occupied_cells,
            triangles: candidate.mesh.indices.len() / 3,
            held_out,
        })
        .collect();
    let Some((selected, held_out)) = results.into_iter().enumerate().find_map(|(id, held_out)| {
        held_out
            .filter(|result| result.passes(recipe))
            .map(|result| (id, result))
    }) else {
        return Ok(None);
    };
    let candidate = candidates.swap_remove(selected);
    diagnostics.selected = Some(candidate.representation);
    let quality = ForestCanopyQuality {
        sample_spacing_meters: recipe.sample_spacing_meters,
        directions: recipe.held_out_angles_degrees.len() as u32,
        worst_missing_coverage: held_out.worst_missing_coverage,
        worst_added_coverage: held_out.worst_added_coverage,
        min_world_units_per_texel: recipe.min_world_units_per_texel,
        light_elevation_degrees: recipe.elevation(),
    };
    Ok(Some(ForestCanopyBuild {
        mesh: candidate.mesh,
        origin,
        quality,
        source_draws: donors.iter().map(|donor| donor.draw).collect(),
    }))
}
