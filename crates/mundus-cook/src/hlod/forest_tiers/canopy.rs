//! Cook a sun-independent opaque canopy from the current canonical forest slabs.

mod donors;
mod memory;
mod occupancy;
mod projection;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use glam::DVec3;
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::WorldError;
use mundus_world::hlod::forest_canopy::{
    FOREST_CANOPY_RECIPE_BYTES, FOREST_CANOPY_RECIPE_KEY, ForestCanopyBuild, ForestCanopyOutcome,
    ForestCanopyQuality,
};
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::service::{HlodPublicationGrant, node_packet::NodePacketStore};
use mundus_world::hlod::{HlodLevel, HlodNode};
use serde::Deserialize;

use super::{ForestTierPolicy, ForestTierReport, invalid, io, json};

const NAME: &str = "forest canopy recipe";

pub struct ForestCanopyRecipe {
    fingerprint: ResourceFingerprint,
    record: Recipe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    version: u32,
    cell_meters: [f64; 3],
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
        let record: Recipe = serde_json::from_slice(bytes).map_err(|error| json(NAME, error))?;
        if record.version != 1 {
            return Err(WorldError::Version {
                record: NAME,
                found: record.version,
                expected: 1,
            });
        }
        record.validate()?;
        Ok(Self {
            fingerprint: ResourceFingerprint {
                len: bytes.len() as u64,
                digest: *blake3::hash(bytes).as_bytes(),
            },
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
        let slabs = checked_slabs(plan, slabs).ok()?;
        memory::working_bytes(plan, &slabs, &self.record)
    }
}

impl Recipe {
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

    fn mesh_triangle_limit(&self, ordinary_alpha_triangles: u64) -> u64 {
        // Round upward so this bound cannot decline a candidate on the
        // numerical boundary. Qualification still compares the exact counts.
        (ordinary_alpha_triangles as f64 * (1.0 - self.min_triangle_reduction)).ceil() as u64
    }
}

pub struct ForestCanopyCooked {
    pub outcome: ForestCanopyOutcome,
    /// Present when the current input had no cached fit or refusal.
    pub cold: Option<ForestCanopyDiagnostics>,
}

#[derive(Default, Debug)]
pub struct ForestCanopyDiagnostics {
    pub source_poses: u64,
    pub source_alpha_triangles: u64,
    pub tier_alpha_triangles: u64,
    pub tier_total_triangles: u64,
    pub occupied_cells: usize,
    pub proxy_triangles: usize,
    pub proxy_vertex_count: usize,
    pub held_out: Option<ForestCanopyHoldout>,
}

#[derive(Default, Debug)]
pub struct ForestCanopyHoldout {
    pub worst_missing_coverage: f64,
    pub worst_added_coverage: f64,
    pub worst_filled_gap_fraction: f64,
    pub worst_receiver_coverage_rmse: f64,
}

/// One independently resumable node job on the existing optional forest tier lane.
pub fn cook_node(
    policy: &ForestTierPolicy,
    source: NodePacketSource<'_>,
    report: &ForestTierReport,
    node: HlodNode,
    slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    recipe: &ForestCanopyRecipe,
    open_store: impl Fn() -> Result<NodePacketStore, WorldError>,
    current: impl Fn() -> bool,
) -> Result<ForestCanopyCooked, WorldError> {
    let plan = report
        .plans
        .get(&node)
        .ok_or_else(|| invalid("canopy requires a current tier plan"))?;
    let grant = policy.limits.node_grant();
    if !current() || plan.request() != report.request {
        return Err(invalid("canopy tier request changed"));
    }
    let store = open_store()?;
    let geometry = &report.geometry;
    if let Some(outcome) = store.reopen_canopy_outcome(source, plan, geometry, grant)? {
        if !current() {
            return Err(invalid("canopy tier request changed during cache lookup"));
        }
        return Ok(ForestCanopyCooked {
            outcome,
            cold: None,
        });
    }
    if store.reopen_tier(source, plan, grant)?.is_none() {
        return Err(invalid("canopy tier no longer published"));
    }
    drop(store);
    let canonical = checked_slabs(plan, slabs)?;
    let (vfs, _) = source.pages.source();
    let mut diagnostics = ForestCanopyDiagnostics::default();
    let build = fit(
        vfs,
        plan,
        &canonical,
        geometry,
        &recipe.record,
        &mut diagnostics,
        &current,
    )?;
    // The fit is pure for this source and recipe. A canonical window can win
    // the shared marker while our publication is staged, so keep the fitted
    // mesh and reauthenticate it against each fresh predecessor.
    let existing = retry_publication(&current, || {
        let store = open_store()?;
        if let Some(outcome) = store.reopen_canopy_outcome(source, plan, geometry, grant)? {
            return Ok(Some(outcome));
        }
        store.publish_canopy_if_current(
            source,
            plan,
            geometry,
            recipe.fingerprint,
            build.as_ref(),
            grant,
            &current,
        )?;
        Ok(None)
    })?;
    drop(build);
    let outcome = match existing {
        Some(outcome) => outcome,
        None => open_store()?
            .reopen_canopy_outcome(source, plan, geometry, grant)?
            .ok_or_else(|| invalid("canopy outcome missing from its published snapshot"))?,
    };
    if !current() {
        return Err(invalid("canopy tier request changed during readback"));
    }
    Ok(ForestCanopyCooked {
        outcome,
        cold: Some(diagnostics),
    })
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
}

fn checked_slabs<'a>(
    plan: &NodeTierPlan,
    slabs: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
) -> Result<Vec<&'a NodeTierSlab>, WorldError> {
    plan.slabs()
        .iter()
        .map(|receipt| {
            let node = HlodNode::new(HlodLevel::Cell256, receipt.cell)?;
            slabs
                .get(&node)
                .map(Arc::as_ref)
                .filter(|slab| {
                    slab.receipt() == receipt && slab.packet().matches_request(plan.request())
                })
                .ok_or_else(|| invalid("canopy requires each current canonical slab"))
        })
        .collect()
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
    let Some(mesh) = occupancy::build(&donors, anchor, recipe, diagnostics, current)? else {
        return Ok(None);
    };
    let tier_triangles = diagnostics.tier_alpha_triangles as f64;
    let triangle_reduction = 1.0 - diagnostics.proxy_triangles as f64 / tier_triangles;
    let Some(held_out) = projection::holdout(&donors, &mesh, anchor, bounds, recipe, current)
    else {
        return Ok(None);
    };
    let quality = ForestCanopyQuality {
        sample_spacing_meters: recipe.sample_spacing_meters,
        directions: recipe.held_out_angles_degrees.len() as u32,
        worst_missing_coverage: held_out.worst_missing_coverage,
        worst_added_coverage: held_out.worst_added_coverage,
        min_world_units_per_texel: recipe.min_world_units_per_texel,
        light_elevation_degrees: recipe.elevation(),
    };
    let admitted = triangle_reduction >= recipe.min_triangle_reduction
        && held_out.worst_missing_coverage <= recipe.max_missing_coverage
        && held_out.worst_added_coverage <= recipe.max_added_coverage
        && held_out.worst_filled_gap_fraction <= recipe.max_filled_gap_fraction
        && held_out.worst_receiver_coverage_rmse <= recipe.max_receiver_coverage_rmse;
    diagnostics.held_out = Some(held_out);
    Ok(admitted.then(|| ForestCanopyBuild {
        mesh,
        origin,
        quality,
        source_draws: donors.iter().map(|donor| donor.draw).collect(),
    }))
}
