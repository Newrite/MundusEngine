//! Current packed asset variants shared by forest HLOD consumers.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use super::donors::{
    DonorCoverage, DonorMaterial, DonorRecipe, DonorResolver, DonorSelection, ResolvedDonor,
};
use super::node_packet::NodePacketBucket;
use super::node_packet::tier::{NodeTierBinding, NodeTierPayload};
use super::selection::HlodDistanceBands;
use super::{HlodLevel, HlodReadBudget};
use crate::{
    BaseAlpha, Bounds, MeshAsset, TextureAsset, WorldError, WorldIndex, WorldRepresentation,
    invalid, resource_io, validate_id,
};

/// The derived manifest embeds the current mesh and texture descriptors.
pub const FOREST_GEOMETRY_VERSION: u32 = 5;
const FOREST_RECIPE_VERSION: u32 = 2;
pub const FOREST_SOURCE_LOD: usize = 2;
pub const FOREST_RECIPE_BYTES: u64 = 1 << 20;
pub const FOREST_SPATIAL_BANDS_KEY: &str = "settings/forest-spatial-bands.json";
const FOREST_SPATIAL_BANDS_BYTES: u64 = 64 << 10;
pub const FAR_FOREST_LEVELS: [HlodLevel; 3] =
    [HlodLevel::Cell256, HlodLevel::Cell512, HlodLevel::Cell1024];

pub fn far_forest_level(width_meters: u32) -> Option<HlodLevel> {
    FAR_FOREST_LEVELS
        .into_iter()
        .find(|level| level.width_meters() == width_meters)
}

pub fn forest_distance_bands(
    vfs: &Vfs,
) -> Result<Option<(ForestGeometryFingerprint, HlodDistanceBands)>, WorldError> {
    let Some(body) = forest_distance_bands_fingerprint(vfs)? else {
        return Ok(None);
    };
    let bytes = read_record(vfs, FOREST_SPATIAL_BANDS_KEY, body.len)?;
    let bands = HlodDistanceBands::from_bytes(&bytes)?;
    Ok(Some((body, bands)))
}

fn forest_distance_bands_fingerprint(
    vfs: &Vfs,
) -> Result<Option<ForestGeometryFingerprint>, WorldError> {
    let body = match vfs.resource_fingerprint(FOREST_SPATIAL_BANDS_KEY, 0) {
        Ok(read) => read.fingerprint,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(resource_io(FOREST_SPATIAL_BANDS_KEY, error)),
    };
    if body.len > FOREST_SPATIAL_BANDS_BYTES {
        return Err(grant_error(
            FOREST_SPATIAL_BANDS_KEY,
            body.len,
            FOREST_SPATIAL_BANDS_BYTES,
        ));
    }
    Ok(Some(body.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryRecipe {
    pub version: u32,
    pub world: String,
    pub profile: String,
    #[serde(default)]
    pub visual_quality: ForestVisualQuality,
    pub assets: Vec<ForestGeometrySelection>,
    pub limits: ForestGeometryLimits,
}

/// Camera projection and allowed silhouette displacement at the tier's exit distance.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestVisualQuality {
    pub focal_pixels: f64,
    pub max_silhouette_pixels: f64,
}

impl Default for ForestVisualQuality {
    fn default() -> Self {
        Self {
            // 1440p at 45 degrees vertical field of view, rounded up.
            focal_pixels: 1740.0,
            max_silhouette_pixels: 1.25,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometrySelection {
    pub base: String,
    /// A Cell128 derivative of the same LOD2 donor, only for opaque materials.
    pub opaque_128_components: Option<NonZeroUsize>,
    /// Nested whole component counts for Cell256, Cell512, and Cell1024.
    pub components: [NonZeroUsize; 3],
}

impl ForestGeometrySelection {
    /// Spatial cell, authored LOD, and retained component count in fine-to-coarse order.
    pub fn levels(&self) -> impl Iterator<Item = (HlodLevel, usize, usize)> {
        self.opaque_128_components
            .into_iter()
            .map(|count| (HlodLevel::Cell128, FOREST_SOURCE_LOD, count.get()))
            .chain(
                FAR_FOREST_LEVELS
                    .into_iter()
                    .zip(self.components)
                    .enumerate()
                    .map(|(index, (level, count))| {
                        (level, FOREST_SOURCE_LOD + 1 + index, count.get())
                    }),
            )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryLimits {
    pub max_assets: NonZeroUsize,
    pub max_components_per_asset: NonZeroUsize,
    pub max_triangles_per_asset: NonZeroUsize,
    pub source_bytes: NonZeroU64,
    pub world_bytes: NonZeroU64,
    pub analysis_bytes_per_asset: NonZeroU64,
    pub staged_bytes: NonZeroU64,
    pub write_bytes: NonZeroU64,
}

impl ForestGeometryRecipe {
    pub fn decode(bytes: &[u8]) -> Result<Self, WorldError> {
        const RECORD: &str = "forest geometry recipe";
        let recipe: Self = serde_json::from_slice(bytes).map_err(|source| WorldError::Json {
            record: RECORD,
            source,
        })?;
        if recipe.version != FOREST_RECIPE_VERSION {
            return Err(WorldError::Version {
                record: RECORD,
                found: recipe.version,
                expected: FOREST_RECIPE_VERSION,
            });
        }
        validate_id(&recipe.world)?;
        validate_id(&recipe.profile)?;
        let visual = recipe.visual_quality;
        if !visual.focal_pixels.is_finite()
            || visual.focal_pixels <= 0.0
            || !visual.max_silhouette_pixels.is_finite()
            || visual.max_silhouette_pixels <= 0.0
        {
            return Err(invalid(
                "invalid forest visual projection or silhouette budget",
            ));
        }
        if recipe.assets.is_empty() || recipe.assets.len() > recipe.limits.max_assets.get() {
            return Err(invalid(
                "forest geometry recipe exceeds its asset grant or is empty",
            ));
        }
        let mut bases = BTreeSet::new();
        for selection in &recipe.assets {
            validate_id(&selection.base)?;
            let [fine, mid, coarse] = selection.components;
            if !bases.insert(&selection.base)
                || fine.get() > recipe.limits.max_components_per_asset.get()
                || !(fine > mid && mid > coarse)
                || selection.opaque_128_components.is_some_and(|near| {
                    near <= fine || near.get() > recipe.limits.max_components_per_asset.get()
                })
            {
                return Err(invalid(format!(
                    "invalid forest geometry selection for {}",
                    selection.base
                )));
            }
        }
        Ok(recipe)
    }

    /// Resolve the recipe's complete LOD2 surfaces from the effective packed
    /// snapshot using catalog fingerprints, with no payload reads granted.
    pub fn resolve_donors<'world>(
        &self,
        vfs: &'world Vfs,
        world: &'world WorldIndex,
    ) -> Result<DonorCoverage<'world, '_>, WorldError> {
        DonorResolver::new(vfs, world).resolve(
            DonorMaterial::FullSurface,
            DonorRecipe {
                name: "forest-far-geometry",
                version: FOREST_GEOMETRY_VERSION,
                profile: &self.profile,
                tier: FOREST_SOURCE_LOD as u32,
            },
            self.assets.iter().map(|selection| DonorSelection {
                base: &selection.base,
                mesh_lod: FOREST_SOURCE_LOD,
                texture_first_mip: 0,
            }),
            &mut HlodReadBudget::new(0),
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryManifest {
    pub version: u32,
    pub world: String,
    pub profile: String,
    pub recipe: ForestGeometryFingerprint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_bands: Option<ForestGeometryFingerprint>,
    pub assets: Vec<ForestGeometryAsset>,
    pub source_payload_bytes: u64,
}

impl ForestGeometryManifest {
    pub fn decode(bytes: &[u8]) -> Result<Self, WorldError> {
        crate::decode(bytes)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryAsset {
    pub base: String,
    pub source_mesh: String,
    pub source_lod: usize,
    pub source_geometry: [u8; 32],
    pub source_material: [u8; 32],
    pub source_mesh_body: ForestGeometryFingerprint,
    pub source_triangles: usize,
    pub source_bounds: Bounds,
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub texture: Option<ForestGeometryTexture>,
    pub mesh: MeshAsset,
    pub mesh_body: ForestGeometryFingerprint,
    pub levels: Vec<ForestGeometryLevel>,
}

impl ForestGeometryAsset {
    /// Verify one retained asset against its exact effective donor, current
    /// selection, and winning packed derived mesh body before reusing it.
    pub fn validate_current(
        &self,
        vfs: &Vfs,
        recipe: &ForestGeometryRecipe,
        selection: &ForestGeometrySelection,
        donor: &ResolvedDonor<'_>,
    ) -> Result<(), WorldError> {
        self.validate_receipt(recipe, selection, donor)?;
        if fingerprint(vfs, &self.mesh.key)? != self.mesh_body.resource() {
            return Err(invalid(format!(
                "stale or invalid forest geometry body {}",
                self.mesh.key
            )));
        }
        Ok(())
    }

    /// Validate newly produced metadata before publication. The producer must
    /// still validate each encoded level and fingerprint the actual body.
    pub fn validate_receipt(
        &self,
        recipe: &ForestGeometryRecipe,
        selection: &ForestGeometrySelection,
        donor: &ResolvedDonor<'_>,
    ) -> Result<(), WorldError> {
        if self.base != selection.base
            || self.source_triangles > recipe.limits.max_triangles_per_asset.get()
            || (selection.opaque_128_components.is_some() && !donor.material().alpha.is_opaque())
        {
            return Err(invalid(format!(
                "forest geometry donor {} exceeds or differs from its selection",
                self.base
            )));
        }
        let namespace = format!("forest-geometry/{}/{}", recipe.world, recipe.profile);
        validate_asset(self, donor, &namespace, &recipe.profile, selection)
    }

    /// Reuse the packet's placements and existing material only when both name
    /// the same effective source. Bases sharing a bucket must all agree on the variant.
    pub fn matches_bucket(&self, bucket: &NodePacketBucket) -> bool {
        self.source_mesh == bucket.mesh.id
            && self.source_lod == bucket.mesh_lod
            && self.source_mesh_body.resource() == bucket.mesh_body
            && self.source_bounds == bucket.mesh.bounds
            && self.source_material == bucket.material_fingerprint
            && self.color == bucket.color
            && self.alpha == bucket.alpha
            && self
                .texture
                .as_ref()
                .map(|tex| (&tex.asset, tex.body.resource()))
                == bucket.texture.as_ref().map(|(asset, body)| (asset, *body))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryTexture {
    pub asset: TextureAsset,
    pub body: ForestGeometryFingerprint,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryLevel {
    pub cell_meters: u32,
    pub authored_lod: usize,
    pub variant_lod: usize,
    /// Authored component target. Connected meshes may use simplification instead.
    pub components: usize,
    pub triangles: usize,
    /// Offline diagnostic bound relative to original ordinary LOD 0.
    pub source_error_m: f32,
    pub coverage: ForestGeometryCoverage,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryCoverage {
    pub views: usize,
    pub pixels_per_axis: usize,
    pub worst_iou_with_source_lod2: f64,
    pub mean_iou_with_source_lod2: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestGeometryFingerprint {
    pub len: u64,
    pub digest: [u8; 32],
}

impl ForestGeometryFingerprint {
    pub fn resource(self) -> ResourceFingerprint {
        ResourceFingerprint {
            len: self.len,
            digest: self.digest,
        }
    }
}

impl From<ResourceFingerprint> for ForestGeometryFingerprint {
    fn from(value: ResourceFingerprint) -> Self {
        Self {
            len: value.len,
            digest: value.digest,
        }
    }
}

pub struct ForestGeometry {
    vfs: Arc<Vfs>,
    world: Arc<WorldIndex>,
    manifest: ResourceFingerprint,
    assets: Vec<ForestGeometryAsset>,
}

pub struct ForestGeometryVariant<'a> {
    pub ordinal: usize,
    pub asset: &'a ForestGeometryAsset,
    pub level: &'a ForestGeometryLevel,
}

impl ForestGeometry {
    /// Open the authored profile against the effective recipe and packed donors.
    /// The grant covers both metadata records. Mesh and texture bodies are not read.
    pub fn open(
        vfs: Arc<Vfs>,
        world: Arc<WorldIndex>,
        profile: &str,
        recipe_key: &str,
        max_record_bytes: u64,
    ) -> Result<Option<Self>, WorldError> {
        validate_id(profile)?;
        validate_id(&world.id)?;
        let namespace = format!("forest-geometry/{}/{profile}", world.id);
        let key = format!("{namespace}/index.json");
        let manifest_body = match vfs.resource_fingerprint(&key, 0) {
            Ok(read) => read.fingerprint,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(resource_io(&key, error)),
        };
        if !vfs.is_packed_snapshot() || world.representation != WorldRepresentation::Cooked {
            return Err(invalid(
                "forest geometry requires an immutable packed cooked world",
            ));
        }
        let recipe_body = fingerprint(&vfs, recipe_key)?;
        let remaining = max_record_bytes
            .checked_sub(manifest_body.len)
            .ok_or_else(|| grant_error(&key, manifest_body.len, max_record_bytes))?;
        let recipe_grant = remaining.min(FOREST_RECIPE_BYTES);
        if recipe_body.len > recipe_grant {
            return Err(grant_error(recipe_key, recipe_body.len, recipe_grant));
        }
        let recipe =
            ForestGeometryRecipe::decode(&read_record(&vfs, recipe_key, recipe_body.len)?)?;
        let bytes = read_record(&vfs, &key, manifest_body.len)?;
        let mut manifest = ForestGeometryManifest::decode(&bytes)?;
        if manifest.world != world.id
            || recipe.world != world.id
            || recipe.profile != profile
            || manifest.profile != profile
            || manifest.recipe.resource() != recipe_body
            || manifest.distance_bands != forest_distance_bands_fingerprint(&vfs)?
            || manifest.assets.len() != recipe.assets.len()
            || manifest.source_payload_bytes > recipe.limits.source_bytes.get()
        {
            return Err(invalid(
                "forest geometry manifest does not match the effective recipe",
            ));
        }

        manifest.assets.sort_unstable_by(|a, b| a.base.cmp(&b.base));
        let mut selections: BTreeMap<_, _> = recipe
            .assets
            .iter()
            .map(|selection| (selection.base.as_str(), selection))
            .collect();
        let coverage = recipe.resolve_donors(&vfs, &world)?;
        let DonorCoverage::Resolved(donors) = coverage else {
            return Err(invalid("forest geometry has unsupported effective donors"));
        };
        let mut staged_remaining = recipe
            .limits
            .staged_bytes
            .get()
            .checked_sub(manifest_body.len)
            .ok_or_else(|| {
                grant_error(&key, manifest_body.len, recipe.limits.staged_bytes.get())
            })?;
        for (asset, donor) in manifest.assets.iter().zip(donors.inputs()) {
            let selection = selections.remove(asset.base.as_str()).ok_or_else(|| {
                invalid(format!("unexpected forest geometry base {}", asset.base))
            })?;
            asset.validate_current(&vfs, &recipe, selection, donor)?;
            staged_remaining = staged_remaining
                .checked_sub(asset.mesh_body.len)
                .ok_or_else(|| {
                    grant_error(&asset.mesh.key, asset.mesh_body.len, staged_remaining)
                })?;
        }
        Ok(Some(Self {
            vfs,
            world,
            manifest: manifest_body,
            assets: manifest.assets,
        }))
    }

    pub fn matches_source(&self, vfs: &Arc<Vfs>, world: &Arc<WorldIndex>) -> bool {
        Arc::ptr_eq(vfs, &self.vfs) && Arc::ptr_eq(world, &self.world)
    }

    pub fn matches_placement_source(&self, vfs: &Vfs, world: &Arc<WorldIndex>) -> bool {
        Arc::ptr_eq(world, &self.world) && self.vfs.shares_packed_snapshot(vfs)
    }

    pub fn assets(&self) -> &[ForestGeometryAsset] {
        &self.assets
    }

    /// Find the asset named by the mesh, material, and body identity of a tier draw.
    pub fn asset_for_binding(&self, binding: &NodeTierBinding) -> Option<&ForestGeometryAsset> {
        self.assets.iter().find(|asset| {
            asset.mesh.id == binding.mesh
                && asset.source_material == binding.material
                && NodeTierPayload::from(asset.mesh_body.resource()) == binding.mesh_body
        })
    }

    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.manifest
    }

    pub fn variant(&self, base: &str, level: HlodLevel) -> Option<ForestGeometryVariant<'_>> {
        let ordinal = self
            .assets
            .binary_search_by(|asset| asset.base.as_str().cmp(base))
            .ok()?;
        let asset = &self.assets[ordinal];
        let level = asset
            .levels
            .iter()
            .find(|tier| tier.cell_meters == level.width_meters())?;
        Some(ForestGeometryVariant {
            ordinal,
            asset,
            level,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_vfs::Mount;
    use std::path::PathBuf;

    #[test]
    #[ignore = "requires the Coastal packs and the regenerated recipe and far-geometry overlays"]
    fn forest_geometry_reopens_current_packed_variants() {
        let authored = PathBuf::from(
            std::env::var_os("MUNDUS_FOREST_FAR_PACKS")
                .expect("source-pack, recipe-pack and far-pack directory"),
        );
        let mounts = ["source-pack", "recipe-pack", "far-pack"]
            .map(|path| Mount::packed(&authored.join(path)).unwrap());
        let vfs = Arc::new(Vfs::new(mounts.to_vec()));
        let world =
            Arc::new(WorldIndex::from_bytes(&vfs.read(crate::WORLD_INDEX_KEY).unwrap()).unwrap());
        let key = "settings/forest-far-lods.json";
        let profile = "forest-far";
        let manifest = "forest-geometry/coastal-highlands/forest-far/index.json";
        let grant = vfs.resource_len(key).unwrap() + vfs.resource_len(manifest).unwrap();
        let open =
            |vfs: Arc<Vfs>, grant| ForestGeometry::open(vfs, world.clone(), profile, key, grant);
        assert!(matches!(
            open(vfs.clone(), grant - 1),
            Err(WorldError::ReadGrant { .. })
        ));
        let geometry = open(vfs.clone(), grant).unwrap().unwrap();
        assert!(geometry.matches_source(&vfs, &world));
        assert_eq!(geometry.assets().len(), 12);
        assert!(
            geometry
                .variant("valley-oak-crown", HlodLevel::Cell128)
                .is_none()
        );
        let near_trunk = geometry
            .variant("valley-oak-trunk", HlodLevel::Cell128)
            .unwrap();
        assert_eq!(near_trunk.asset.source_lod, 2);
        assert_eq!(near_trunk.level.authored_lod, 2);
        assert_eq!(near_trunk.level.triangles, 114);
        assert_eq!(near_trunk.asset.alpha, BaseAlpha::Opaque {});
        let crown_material = world
            .base_objects
            .iter()
            .find(|base| base.id == "valley-oak-crown")
            .unwrap()
            .material_at(FOREST_SOURCE_LOD);
        let mut previous_crown_triangles = usize::MAX;
        for (ordinal, level) in FAR_FOREST_LEVELS.into_iter().enumerate() {
            let crown = geometry.variant("valley-oak-crown", level).unwrap();
            assert_eq!(crown.asset.alpha, crown_material.alpha);
            assert!(crown.level.triangles <= crown.asset.source_triangles);
            assert!(crown.level.triangles <= previous_crown_triangles);
            assert_eq!(crown.level.authored_lod, FOREST_SOURCE_LOD + 1 + ordinal);
            assert_eq!(crown.asset.mesh.bounds, crown.asset.source_bounds);
            previous_crown_triangles = crown.level.triangles;
            let trunk = geometry.variant("valley-oak-trunk", level).unwrap();
            assert_eq!(trunk.asset.alpha, BaseAlpha::Opaque {});
            assert_eq!(trunk.level.authored_lod, crown.level.authored_lod);
            assert_eq!(trunk.level.variant_lod, ordinal + 1);
        }
        assert!(
            open(Arc::new(Vfs::new(mounts[..2].to_vec())), grant)
                .unwrap()
                .is_none()
        );

        let stale = |resource: &str, bytes: Vec<u8>| {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("inputs");
            let path = input.join(resource);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            let output = dir.path().join("pack");
            mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&input).unwrap()]), &output).unwrap();
            let mut mounts = mounts.to_vec();
            mounts.push(Mount::packed(&output).unwrap());
            let result = open(Arc::new(Vfs::new(mounts)), grant);
            drop(dir);
            result
        };
        let derived = geometry
            .variant("valley-oak-crown", HlodLevel::Cell256)
            .unwrap()
            .asset;
        for replacement in [
            &derived.mesh.key,
            &derived.texture.as_ref().unwrap().asset.key,
        ] {
            let mut changed = vfs.read(replacement).unwrap();
            changed[0] ^= 1;
            assert!(matches!(
                stale(replacement, changed),
                Err(WorldError::Invalid(_))
            ));
        }
        let mut outdated = ForestGeometryManifest::decode(&vfs.read(manifest).unwrap()).unwrap();
        outdated.version = FOREST_GEOMETRY_VERSION - 1;
        assert!(matches!(
            stale(manifest, serde_json::to_vec_pretty(&outdated).unwrap()),
            Err(WorldError::Version { .. })
        ));
    }
}

fn validate_asset(
    asset: &ForestGeometryAsset,
    donor: &ResolvedDonor<'_>,
    namespace: &str,
    profile: &str,
    selection: &ForestGeometrySelection,
) -> Result<(), WorldError> {
    let source = donor.mesh();
    let base = donor.base();
    let material = donor.material();
    let expected_texture = donor.texture().map(|tex| (tex.asset, tex.payload.resource));
    let recorded_texture = asset
        .texture
        .as_ref()
        .map(|tex| (&tex.asset, tex.body.resource()));
    if asset.base != base.id
        || asset.source_mesh != source.asset.id
        || asset.source_lod != FOREST_SOURCE_LOD
        || asset.source_geometry != donor.geometry_fingerprint()
        || asset.source_material != donor.material_fingerprint()
        || asset.source_mesh_body.resource() != source.payload.resource
        || asset.source_triangles != (source.lod.indices / 3) as usize
        || asset.source_bounds != source.asset.bounds
        || asset.color != material.color
        || asset.alpha != material.alpha
        || recorded_texture != expected_texture
    {
        return Err(invalid(format!(
            "stale forest geometry donor {}",
            asset.base
        )));
    }
    let mesh = &asset.mesh;
    mesh.validate()?;
    if mesh.id != format!("{profile}-{}-far", asset.base)
        || mesh.key != format!("{namespace}/{}.mesh", asset.base)
        || mesh.skin.is_some()
        || mesh.tangents != source.asset.tangents
        || mesh.bounds != asset.source_bounds
        || asset.levels.len() != selection.levels().count()
        || mesh.lods.len() > asset.levels.len()
        || mesh.byte_len() != Some(asset.mesh_body.len)
    {
        return Err(invalid(format!(
            "stale or invalid forest geometry body {}",
            mesh.key
        )));
    }
    let mut previous_variant = None;
    let mut previous_indices = source.lod.indices;
    let mut previous_error = source.lod.error;
    let mut previous_coverage = None;
    for (i, (level, (cell, authored_lod, components))) in
        asset.levels.iter().zip(selection.levels()).enumerate()
    {
        let Some(lod) = mesh.lods.get(level.variant_lod) else {
            return Err(invalid(format!(
                "missing forest geometry range for tier {i} of {}",
                asset.base
            )));
        };
        let extends_ranges = previous_variant != Some(level.variant_lod);
        let coverage = &level.coverage;
        let valid_range = if i == 0 {
            level.variant_lod == 0
                && (lod.indices < source.lod.indices
                    || lod.indices == source.lod.indices
                        && lod.vertices == source.lod.vertices
                        && level.source_error_m == source.lod.error
                        && coverage.worst_iou_with_source_lod2 == 1.0)
        } else if extends_ranges {
            previous_variant == level.variant_lod.checked_sub(1) && lod.indices < previous_indices
        } else {
            lod.indices == previous_indices
                && level.source_error_m == previous_error
                && Some(coverage) == previous_coverage
        };
        if level.cell_meters != cell.width_meters()
            || level.authored_lod != authored_lod
            || !valid_range
            || level.components != components
            || level.triangles != (lod.indices / 3) as usize
            || !level.source_error_m.is_finite()
            || level.source_error_m < previous_error
            || coverage.views == 0
            || coverage.pixels_per_axis == 0
            || !(0.0 < coverage.worst_iou_with_source_lod2
                && coverage.worst_iou_with_source_lod2 <= coverage.mean_iou_with_source_lod2
                && coverage.mean_iou_with_source_lod2 <= 1.0)
        {
            return Err(invalid(format!(
                "invalid forest geometry tier {i} for {}",
                asset.base
            )));
        }
        previous_variant = Some(level.variant_lod);
        previous_indices = lod.indices;
        previous_error = level.source_error_m;
        previous_coverage = Some(coverage);
    }
    if previous_variant != mesh.lods.len().checked_sub(1) {
        return Err(invalid(format!(
            "unused forest geometry range for {}",
            asset.base
        )));
    }
    Ok(())
}

fn fingerprint(vfs: &Vfs, key: &str) -> Result<ResourceFingerprint, WorldError> {
    vfs.resource_fingerprint(key, 0)
        .map(|read| read.fingerprint)
        .map_err(|error| resource_io(key, error))
}

fn read_record(vfs: &Vfs, key: &str, len: u64) -> Result<Vec<u8>, WorldError> {
    vfs.read_range_exact_measured(key, 0..len, len)
        .map(|read| read.bytes)
        .map_err(|error| resource_io(key, error))
}

impl crate::Record for ForestGeometryManifest {
    const CURRENT_VERSION: u32 = FOREST_GEOMETRY_VERSION;
    const NAME: &'static str = "forest geometry manifest";
    fn version(&self) -> u32 {
        self.version
    }
}

fn grant_error(key: &str, required_bytes: u64, available_bytes: u64) -> WorldError {
    WorldError::ReadGrant {
        key: key.to_string(),
        required_bytes,
        available_bytes,
    }
}
