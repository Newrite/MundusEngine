//! File-backed compact reference cook for current authoritative packed placements.

pub mod forest_packets;
pub mod forest_preprocess;
pub mod forest_tiers;
pub mod forest_visual;

use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mundus_vfs::{Mount, PublicationGuard, Vfs};
use mundus_world::hlod::donors::geometry::codec::{self, ReferencePlan};
use mundus_world::hlod::donors::geometry::{
    GeometryProduct, GeometryReads, GroupPlacementBases, TerrainAppearance, TerrainDetail,
    TerrainPolicy,
};
use mundus_world::hlod::donors::{
    DonorCoverage, DonorMaterial, DonorReadGrant, DonorRecipe, DonorResolver, DonorSelection,
};
use mundus_world::hlod::service::{
    HlodBuild, HlodProduct, HlodProductInputs, HlodProductService, HlodProductTarget,
    HlodPublicationGrant, HlodPublished,
};
use mundus_world::hlod::{
    HlodGroupCell, HlodPageProgress, HlodPlacementIndex, HlodReadBudget, HlodRequest, HlodScope,
};
use mundus_world::{
    PlacementPages, PlacementResolveBudget, TerrainLod, WORLD_INDEX_KEY, WorldError, WorldIndex,
};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const RECIPE_NAME: &str = "compact-reference";
const RECIPE_RECORD_BYTES: u64 = 64 << 10;

/// A recipe reconciles the full scope owned by its profile. Scope changes
/// withdraw products outside the current scope. Work windows preserve that
/// ownership while staging bounded batches.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HlodCookRecipe {
    version: u32,
    world: String,
    space: String,
    profile: String,
    scope: Scope,
    quality: Quality,
    /// Select authored base IDs and their exact home cells for a placement-only product.
    placement_bases: Option<GroupPlacementBases>,
    terrain: Option<Terrain>,
    limits: Limits,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    min_cell: [i128; 2],
    max_cell: [i128; 2],
    tier: Tier,
}

impl Scope {
    fn terrain_coverage(
        &self,
        pages: &PlacementPages,
        grant: usize,
    ) -> Result<Vec<HlodGroupCell>, WorldError> {
        let Some(layout) = pages.terrain_layout() else {
            return Ok(Vec::new());
        };
        let axis_cells = |cells: [i128; 2]| {
            if self.tier.parents() {
                cells.map(|cell| cell.div_euclid(2))
            } else {
                cells
            }
        };
        let min = axis_cells(self.min_cell);
        let max = axis_cells(self.max_cell);
        let count = (0..2)
            .try_fold(1usize, |product, axis| {
                let extent = max[axis].checked_sub(min[axis])?.checked_add(1)?;
                product.checked_mul(usize::try_from(extent).ok()?)
            })
            .filter(|&count| count <= grant)
            .ok_or_else(|| {
                invalid("HLOD terrain scope exceeds the declared coverage group grant")
            })?;
        let origin = layout.origin.map(f64::from);
        let end: [f64; 2] = std::array::from_fn(|axis| {
            origin[axis] + f64::from(layout.dimensions[axis] - 1) * f64::from(layout.spacing)
        });
        let mut groups = Vec::with_capacity(count);
        for x in min[0]..=max[0] {
            for z in min[1]..=max[1] {
                let group = match self.tier {
                    Tier::Cell => HlodGroupCell::Cell([x, z]),
                    Tier::Parent => HlodGroupCell::Parent([x, z]),
                };
                if let Some(bounds) = group.bounds(pages.space().bounds)
                    && [0, 2].into_iter().enumerate().all(|(grid, world)| {
                        f64::from(bounds.min[world]) < end[grid]
                            && f64::from(bounds.max[world]) > origin[grid]
                    })
                {
                    groups.push(group);
                }
            }
        }
        Ok(groups)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Tier {
    Cell,
    Parent,
}

impl Tier {
    fn includes(self, group: HlodGroupCell) -> bool {
        matches!(
            (self, group),
            (Self::Cell, HlodGroupCell::Cell(_)) | (Self::Parent, HlodGroupCell::Parent(_))
        )
    }

    fn parents(self) -> bool {
        matches!(self, Self::Parent)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    mesh_lod: usize,
    texture_first_mip: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Quality {
    default: Selection,
    #[serde(default)]
    base_overrides: BTreeMap<String, Selection>,
}

impl Quality {
    fn select(&self, base: &str) -> Selection {
        self.base_overrides
            .get(base)
            .copied()
            .unwrap_or(self.default)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Terrain {
    detail: TerrainResolution,
    colors_linear: BTreeMap<u16, [f32; 3]>,
    grass_halo_meters: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerrainResolution {
    Coarse,
    Fine,
    Overview(u8),
}

impl Terrain {
    fn policy(&self) -> Result<TerrainPolicy<'_>, WorldError> {
        let detail = match self.detail {
            TerrainResolution::Coarse => TerrainDetail::Pages(TerrainLod::Coarse),
            TerrainResolution::Fine => TerrainDetail::Pages(TerrainLod::Fine),
            TerrainResolution::Overview(level) => TerrainDetail::Overview(level),
        };
        Ok(TerrainPolicy {
            detail,
            appearance: TerrainAppearance {
                colors_linear: &self.colors_linear,
                grass_halo_meters: self.grass_halo_meters,
                source_fingerprint: keyed("mundus-cook:hlod-terrain-appearance:v1", self)?,
            },
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    source_metadata_bytes: NonZeroU64,
    placement_window_bytes: NonZeroU64,
    active_cell_input_bytes: NonZeroU64,
    build_input_bytes: NonZeroU64,
    build_buffer_bytes: NonZeroU64,
    jobs_per_window: NonZeroUsize,
    terrain_coverage_groups: Option<NonZeroUsize>,
    metadata_bytes: NonZeroU64,
    product_bytes: NonZeroU64,
    staged_product_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
    editor_source: Option<EditorSourceGrant>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorSourceGrant {
    pub world_bytes: NonZeroU64,
    pub provenance_bytes: NonZeroU64,
    pub raw_input_bytes: NonZeroU64,
    pub asset_resources: NonZeroUsize,
    pub placement_source_bytes: NonZeroU64,
    pub placement_metadata_bytes: NonZeroU64,
    pub placement_staged_bytes: NonZeroU64,
    pub placement_write_bytes: NonZeroU64,
    pub placements: NonZeroUsize,
    pub move_records: NonZeroUsize,
}

impl EditorSourceGrant {
    pub fn placement(self) -> PlacementResolveBudget {
        PlacementResolveBudget {
            source_bytes: self.placement_source_bytes.get(),
            metadata_bytes: self.placement_metadata_bytes.get(),
            staged_bytes: self.placement_staged_bytes.get(),
            published_bytes: self.placement_write_bytes.get(),
            max_placements: self.placements.get(),
            max_override_ids: self.move_records.get(),
        }
    }
}

impl HlodCookRecipe {
    pub fn editor_source_grant(&self) -> Option<EditorSourceGrant> {
        self.limits.editor_source
    }

    /// Resolve the optional loose recipe overlay before the effective authored
    /// source. An absent record falls back; a broken override is an error.
    pub fn read_overlay(
        source: &Vfs,
        loose_root: Option<&Path>,
        key: &str,
    ) -> Result<Self, WorldError> {
        if let Some(root) = loose_root {
            let mount = Mount::loose(root).map_err(|source| io(key, source))?;
            match Self::read(&Vfs::new(vec![mount]), key) {
                Err(WorldError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound => {}
                result => return result,
            }
        }
        Self::read(source, key)
    }

    pub fn read(vfs: &Vfs, key: &str) -> Result<Self, WorldError> {
        let bytes = read_record(vfs, key, RECIPE_RECORD_BYTES)?;
        let recipe: Self = crate::decode_versioned_json(&bytes, "HLOD cook recipe", VERSION)?;
        recipe.placement_scope()?;
        if recipe.placement_bases.is_some() && recipe.terrain.is_some() {
            return Err(invalid("HLOD placement groups cannot include terrain"));
        }
        if let Some(terrain) = &recipe.terrain
            && (!terrain.grass_halo_meters.is_finite()
                || terrain.grass_halo_meters < 0.0
                || terrain.colors_linear.is_empty()
                || recipe.limits.terrain_coverage_groups.is_none()
                || terrain
                    .colors_linear
                    .values()
                    .flatten()
                    .any(|&value| !(0.0..=1.0).contains(&value)))
        {
            return Err(invalid("invalid HLOD terrain appearance"));
        }
        Ok(recipe)
    }

    fn placement_scope(&self) -> Result<HlodScope, WorldError> {
        HlodScope::rectangle(
            self.scope.min_cell,
            self.scope.max_cell,
            self.scope.tier.parents(),
        )
    }

    pub fn target(&self) -> Result<HlodProductTarget, WorldError> {
        let recipe = if let Some(bases) = &self.placement_bases {
            // Each group checks the quality settings actually consumed by its donor roster.
            keyed(
                "mundus-cook:hlod-placement-group-reference:v1",
                &(codec::FORMAT_VERSION, self.version, self.scope.tier, bases),
            )?
        } else {
            keyed(
                "mundus-cook:hlod-compact-reference:v1",
                &(
                    codec::FORMAT_VERSION,
                    self.version,
                    self.scope.tier,
                    &self.quality,
                    &self.terrain,
                ),
            )?
        };
        Ok(HlodProductTarget {
            world: self.world.clone(),
            space: self.space.clone(),
            profile: self.profile.clone(),
            recipe,
        })
    }

    pub fn open_store(&self, output: &Path) -> Result<HlodProductService, WorldError> {
        HlodProductService::open(output, self.target()?, self.publication_grant())
    }

    pub fn open_store_if_current(
        &self,
        output: &Path,
        current: impl Fn() -> bool,
    ) -> Result<HlodProductService, WorldError> {
        HlodProductService::open_if_current(
            output,
            self.target()?,
            self.publication_grant(),
            current,
        )
    }

    fn publication_grant(&self) -> HlodPublicationGrant {
        HlodPublicationGrant {
            metadata_bytes: self.limits.metadata_bytes.get(),
            product_bytes: self.limits.product_bytes.get(),
            staged_product_bytes: self.limits.staged_product_bytes.get(),
            write_bytes: self.limits.write_bytes.get(),
        }
    }

    fn donors(&self) -> DonorRecipe<'_> {
        DonorRecipe {
            name: RECIPE_NAME,
            version: VERSION,
            profile: &self.profile,
            tier: u32::from(self.scope.tier.parents()),
        }
    }
}

/// Completed native staging awaiting a current request check in the source owner.
pub struct PreparedHlodCook {
    publication: HlodBuild,
    source_metadata_bytes: u64,
    placement_payload_bytes: u64,
    decoded_pages: usize,
    build_reads: GeometryReads,
}

pub struct HlodCookReceipt {
    pub publication: HlodPublished,
    pub source_metadata_bytes: u64,
    pub placement_payload_bytes: u64,
    pub decoded_pages: usize,
    pub build_reads: GeometryReads,
}

pub struct ReopenedHlodProduct {
    pub geometry: GeometryProduct,
    pub reference_payload_bytes: u64,
}

/// Revalidate a committed product against the live packed source before bounded
/// materialization. The reference read and mesh, texture, and terrain reads share
/// the payload grant. The codec verifies the body against the committed receipt.
pub fn reopen(
    pages: &PlacementPages,
    recipe: &HlodCookRecipe,
    derived: &Vfs,
    key: &str,
    product: &HlodProduct,
    reference_bytes: u64,
    mut grant: DonorReadGrant,
) -> Result<ReopenedHlodProduct, WorldError> {
    if !derived.is_packed_snapshot()
        || pages.source().1.id != recipe.world
        || pages.space().id != recipe.space
        || !recipe.scope.tier.includes(product.cell)
    {
        return Err(invalid(
            "HLOD product does not belong to the current packed recipe owner",
        ));
    }
    let terrain = recipe.terrain.as_ref().map(Terrain::policy).transpose()?;
    let plan = reference_plan(pages, recipe, terrain, product.cell)?;
    if plan.fingerprint() != product.donors
        || recipe.placement_bases.is_some()
            && plan.group_placement_fingerprint()? != Some(product.placements)
    {
        return Err(invalid(
            "HLOD product dependencies changed since publication",
        ));
    }
    let expected = product.fingerprint();
    let available = reference_bytes
        .min(grant.max_payload_bytes)
        .min(grant.max_buffer_bytes);
    if expected.len > available {
        return Err(WorldError::ReadGrant {
            key: key.to_owned(),
            required_bytes: expected.len,
            available_bytes: available,
        });
    }
    let winner = derived
        .resource_fingerprint(key, 0)
        .map_err(|source| io(key, source))?;
    if winner.fingerprint != expected {
        return Err(invalid(
            "HLOD reference winner differs from the committed product",
        ));
    }
    let read = derived
        .read_range_exact_measured(key, 0..expected.len, expected.len)
        .map_err(|source| io(key, source))?;
    grant.max_payload_bytes = grant
        .max_payload_bytes
        .checked_sub(read.payload_bytes_read)
        .ok_or_else(|| invalid("HLOD reference exceeded its payload read grant"))?;
    let geometry = plan.reopen(&read.bytes, expected, reference_bytes, grant)?;
    Ok(ReopenedHlodProduct {
        geometry,
        reference_payload_bytes: read.payload_bytes_read,
    })
}

/// Resolve a writable derived store separately from every authored input root.
/// A new store can be created beneath an existing parent.
pub fn dedicated_output<'a>(
    path: &Path,
    authored_roots: impl IntoIterator<Item = &'a Path>,
) -> std::io::Result<PathBuf> {
    let output = resolve_output_path(path)?;
    check_disjoint_authored_roots(&output, authored_roots, "HLOD derived pack")?;
    Ok(output)
}

/// Canonicalize a writable output, allowing a missing final component.
pub fn resolve_output_path(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let name = path.file_name().ok_or(error)?;
            let parent = path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Ok(parent.canonicalize()?.join(name))
        }
        Err(error) => Err(error),
    }
}

/// Reject overlap in either direction between a resolved output and an input root.
pub fn check_disjoint_authored_roots<'a>(
    output: &Path,
    authored_roots: impl IntoIterator<Item = &'a Path>,
    output_kind: &str,
) -> std::io::Result<()> {
    for input in authored_roots {
        let input = input.canonicalize()?;
        if input.starts_with(output) || output.starts_with(&input) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "{output_kind} {} overlaps authored input {}",
                    output.display(),
                    input.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Select the packed game's private cache namespace consistently from the
/// canonical base pack path. Effective input fingerprints validate the products.
pub fn packed_game_cache_namespace(
    cache_root: &Path,
    base_pack: &Path,
    authored: &[&Path],
) -> std::io::Result<PathBuf> {
    let base = base_pack.canonicalize()?;
    let namespace = blake3::derive_key(
        "mundus.game-placement-cache/v1",
        base.as_os_str().as_encoded_bytes(),
    );
    create_cache_directory(
        &cache_root.join(blake3::Hash::from_bytes(namespace).to_hex().as_str()),
        authored,
    )
}

/// Resolve the canonical forest packet store for a validated game namespace.
pub fn forest_products_in(namespace: &Path, authored: &[&Path]) -> std::io::Result<PathBuf> {
    dedicated_output(
        &namespace.join("forest-node-packets"),
        authored.iter().copied(),
    )
}

/// Resolve the forest store used by the packed game for an explicit cache root.
pub fn forest_product_store(
    cache_root: &Path,
    base_pack: &Path,
    authored: &[&Path],
) -> std::io::Result<PathBuf> {
    let root = create_cache_directory(cache_root, authored)?;
    let namespace = packed_game_cache_namespace(&root, base_pack, authored)?;
    forest_products_in(&namespace, authored)
}

fn create_cache_directory(path: &Path, authored: &[&Path]) -> std::io::Result<PathBuf> {
    let output = dedicated_output(path, authored.iter().copied())?;
    std::fs::create_dir_all(&output)?;
    dedicated_output(&output, authored.iter().copied())
}

impl PreparedHlodCook {
    /// Call in the serialized source owner with the currently selected request.
    pub fn publish(
        self,
        live_request: HlodRequest,
        live_index: Option<&HlodPlacementIndex>,
    ) -> Result<HlodCookReceipt, WorldError> {
        self.publish_with(|publication| publication.publish(live_request, live_index))
    }

    /// Publish on a worker. Only the live owner may install this receipt.
    pub fn publish_if_current(
        self,
        request: HlodRequest,
        predecessor: Option<&HlodPlacementIndex>,
        current: impl Fn() -> bool,
    ) -> Result<HlodCookReceipt, WorldError> {
        self.publish_guarded(
            request,
            predecessor,
            PublicationGuard::request_only(&current),
        )
    }

    pub fn publish_guarded(
        self,
        request: HlodRequest,
        predecessor: Option<&HlodPlacementIndex>,
        guard: PublicationGuard<'_>,
    ) -> Result<HlodCookReceipt, WorldError> {
        self.publish_with(|publication| publication.publish_guarded(request, predecessor, guard))
    }

    fn publish_with(
        self,
        publish: impl FnOnce(HlodBuild) -> Result<HlodPublished, WorldError>,
    ) -> Result<HlodCookReceipt, WorldError> {
        Ok(HlodCookReceipt {
            publication: publish(self.publication)?,
            source_metadata_bytes: self.source_metadata_bytes,
            placement_payload_bytes: self.placement_payload_bytes,
            decoded_pages: self.decoded_pages,
            build_reads: self.build_reads,
        })
    }
}

/// Build only missing or dirty compact reference products from an immutable
/// effective packed snapshot. Its winning placement index must describe the
/// winning page bodies after mod reconciliation. The owner's worker can run
/// this stage before rechecking current authority and publishing.
pub fn prepare(
    source: &Vfs,
    recipe: &HlodCookRecipe,
    store: &HlodProductService,
    request: HlodRequest,
    previous: Option<&HlodPlacementIndex>,
) -> Result<PreparedHlodCook, WorldError> {
    if !source.is_packed_snapshot() || &recipe.target()? != store.target() {
        return Err(invalid(
            "HLOD cook needs the current packed source and its dedicated recipe store",
        ));
    }
    let metadata_limit = recipe.limits.source_metadata_bytes.get();
    let world_bytes = read_record(source, WORLD_INDEX_KEY, metadata_limit)?;
    let world_len = world_bytes.len() as u64;
    let world = Arc::new(WorldIndex::from_bytes(&world_bytes)?);
    drop(world_bytes);
    if world.id != recipe.world {
        return Err(invalid("HLOD cook recipe targets a different world"));
    }
    let pages_key = PlacementPages::index_key(&recipe.world, &recipe.space);
    let pages_len = source
        .resource_len(&pages_key)
        .map_err(|source| io(&pages_key, source))?;
    if pages_len > metadata_limit - world_len {
        return Err(invalid(
            "HLOD placement index exceeds the source metadata grant",
        ));
    }
    let effective = crate::records::cooked_world_view(source, &world)
        .map_err(|error| io("native records", error))?;
    let pages = PlacementPages::read(source, world.clone(), &recipe.space)?;
    pages.set_surface_world(&world, &effective)?;
    let mut prepared = prepare_pages(&pages, recipe, store, request, previous)?;
    prepared.source_metadata_bytes = world_len + pages_len;
    Ok(prepared)
}

/// Start the same cook with the effective page snapshot supplied by its owner.
/// This path does not reopen the source world or scene index.
pub fn prepare_pages(
    pages: &PlacementPages,
    recipe: &HlodCookRecipe,
    store: &HlodProductService,
    request: HlodRequest,
    previous: Option<&HlodPlacementIndex>,
) -> Result<PreparedHlodCook, WorldError> {
    let (source, world) = pages.derived_source();
    if !source.is_packed_snapshot()
        || &recipe.target()? != store.target()
        || world.id != recipe.world
        || pages.space().id != recipe.space
    {
        return Err(invalid(
            "HLOD cook requires the verified effective page and recipe owner",
        ));
    }
    let scope = recipe.placement_scope()?;
    let resolver = DonorResolver::new(source, world);
    let mut ingestion = store.ingest(
        pages,
        scope,
        request,
        previous,
        recipe.limits.active_cell_input_bytes.get(),
        |base, budget| {
            if recipe
                .placement_bases
                .as_ref()
                .is_some_and(|bases| !bases.contains(base))
            {
                // The source index still validates unselected placements. Their
                // donor assets are outside the placement-group build closure.
                return Ok([0; 32]);
            }
            let Selection {
                mesh_lod,
                texture_first_mip,
            } = recipe.quality.select(base);
            let resolved = resolver.resolve(
                DonorMaterial::Albedo,
                recipe.donors(),
                [DonorSelection {
                    base,
                    mesh_lod,
                    texture_first_mip,
                }],
                budget,
            )?;
            match resolved {
                DonorCoverage::Resolved(roster) => Ok(roster.inputs()[0].build_fingerprint()),
                DonorCoverage::Uncovered(gaps) => {
                    Err(invalid(format!("incomplete HLOD source: {gaps:?}")))
                }
            }
        },
    )?;
    let mut placement_payload_bytes = 0;
    let plan = loop {
        let mut budget = HlodReadBudget::new(recipe.limits.placement_window_bytes.get());
        let outcome = ingestion.advance(&mut budget)?;
        add(&mut placement_payload_bytes, budget.used_bytes())?;
        match outcome {
            HlodPageProgress::Complete(plan) => break plan,
            HlodPageProgress::Deferred {
                ingestion: next,
                key,
                required_bytes,
                exceeds_window,
            } => {
                if exceeds_window || budget.used_bytes() == 0 {
                    return Err(WorldError::ReadGrant {
                        key,
                        required_bytes,
                        available_bytes: recipe.limits.placement_window_bytes.get(),
                    });
                }
                ingestion = next;
            }
        }
    };
    let decoded_pages = plan.decoded_pages();
    let terrain = recipe.terrain.as_ref().map(Terrain::policy).transpose()?;
    let coverage = if let Some(grant) = recipe.limits.terrain_coverage_groups
        && terrain.is_some()
    {
        recipe.scope.terrain_coverage(pages, grant.get())?
    } else {
        Vec::new()
    };
    let reference = |cell| reference_plan(pages, recipe, terrain, cell);
    let mut publication = store.prepare_with_inputs(plan, coverage, |id, placements| {
        if !recipe.scope.tier.includes(id.cell) {
            return Ok(None);
        }
        let plan = reference(id.cell)?;
        let placements = if recipe.placement_bases.is_some() {
            let Some(placements) = plan.group_placement_fingerprint()? else {
                return Ok(None);
            };
            placements
        } else {
            placements
        };
        Ok(Some(HlodProductInputs {
            placements,
            donors: plan.fingerprint(),
        }))
    })?;

    let mut build_reads = GeometryReads::default();
    while publication.pending() != 0 {
        publication.advance(recipe.limits.jobs_per_window.get(), |job, writer| {
            let plan = reference(job.id.cell)?;
            if plan.fingerprint() != job.donors
                || recipe.placement_bases.is_some()
                    && plan.group_placement_fingerprint()? != Some(job.placements)
            {
                return Err(invalid("HLOD donor dependencies changed before building"));
            }
            let product = plan.build(DonorReadGrant {
                max_payload_bytes: recipe.limits.build_input_bytes.get(),
                max_buffer_bytes: recipe.limits.build_buffer_bytes.get(),
            })?;
            add_reads(&mut build_reads, product.reads())?;
            plan.write_reference(&product, writer, job.byte_grant)
        })?;
    }
    Ok(PreparedHlodCook {
        publication,
        decoded_pages,
        placement_payload_bytes,
        build_reads,
        source_metadata_bytes: 0,
    })
}

fn reference_plan<'a>(
    pages: &'a PlacementPages,
    recipe: &'a HlodCookRecipe,
    terrain: Option<TerrainPolicy<'a>>,
    cell: HlodGroupCell,
) -> Result<ReferencePlan<'a>, WorldError> {
    let select = |base: &str| {
        let Selection {
            mesh_lod,
            texture_first_mip,
        } = recipe.quality.select(base);
        Some((mesh_lod, texture_first_mip))
    };
    let mut budget = HlodReadBudget::new(0);
    let plan = if let Some(bases) = &recipe.placement_bases {
        codec::plan_group(pages, cell, bases, recipe.donors(), select, &mut budget)?
    } else {
        let bounds = cell.bounds(pages.space().bounds).ok_or_else(|| {
            invalid(format!(
                "HLOD group {cell:?} has no bounds inside its space"
            ))
        })?;
        codec::plan(pages, bounds, recipe.donors(), select, terrain, &mut budget)?
    };
    plan.ok_or_else(|| {
        invalid(format!(
            "incomplete CompactGeometry donor closure for {cell:?}"
        ))
    })
}

fn read_record(vfs: &Vfs, key: &str, grant: u64) -> Result<Vec<u8>, WorldError> {
    let len = vfs.resource_len(key).map_err(|source| io(key, source))?;
    if len > grant {
        return Err(WorldError::ReadGrant {
            key: key.to_owned(),
            required_bytes: len,
            available_bytes: grant,
        });
    }
    vfs.read_range_exact_measured(key, 0..len, len)
        .map(|read| read.bytes)
        .map_err(|source| io(key, source))
}

fn keyed(domain: &'static str, data: &impl Serialize) -> Result<[u8; 32], WorldError> {
    let bytes = serde_json::to_vec(data).map_err(|source| json(domain, source))?;
    Ok(blake3::derive_key(domain, &bytes))
}

fn add(total: &mut u64, bytes: u64) -> Result<(), WorldError> {
    *total = total
        .checked_add(bytes)
        .ok_or_else(|| invalid("HLOD read accounting overflow"))?;
    Ok(())
}

fn add_reads(total: &mut GeometryReads, job: &GeometryReads) -> Result<(), WorldError> {
    add(&mut total.placement_bytes, job.placement_bytes)?;
    add(&mut total.mesh_bytes, job.mesh_bytes)?;
    add(&mut total.texture_bytes, job.texture_bytes)?;
    add(&mut total.terrain_bytes, job.terrain_bytes)?;
    add(&mut total.environment_bytes, job.environment_bytes)?;
    total.buffer_bound_bytes = total.buffer_bound_bytes.max(job.buffer_bound_bytes);
    Ok(())
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}

fn io(key: &str, source: std::io::Error) -> WorldError {
    WorldError::Io {
        key: key.to_owned(),
        source,
    }
}

fn json(record: &'static str, source: serde_json::Error) -> WorldError {
    WorldError::Json { record, source }
}

#[cfg(test)]
mod tests {
    use mundus_vfs::Mount;
    use serde_json::json;

    use super::*;

    #[test]
    fn recipe_is_current_and_budget_changes_do_not_invalidate_products() {
        let root = tempfile::tempdir().unwrap();
        let vfs = Vfs::new(vec![Mount::loose(root.path()).unwrap()]);
        let mut record = json!({
            "version": 1,
            "world": "coastal",
            "space": "outside",
            "profile": "compact-test",
            "scope": { "min_cell": [-1, 1], "max_cell": [0, 2], "tier": "parent" },
            "quality": {
                "default": { "mesh_lod": 2, "texture_first_mip": 1 },
                "base_overrides": { "boulder": { "mesh_lod": 0, "texture_first_mip": 2 } }
            },
            "terrain": { "detail": { "overview": 0 }, "colors_linear": { "7": [0.1, 0.2, 0.3] }, "grass_halo_meters": 4 },
            "limits": {
                "source_metadata_bytes": 1048576, "placement_window_bytes": 1048576,
                "active_cell_input_bytes": 4194304, "build_input_bytes": 16777216,
                "build_buffer_bytes": 33554432, "jobs_per_window": 1, "terrain_coverage_groups": 16,
                "metadata_bytes": 1048576, "product_bytes": 268435456,
                "staged_product_bytes": 268435456, "write_bytes": 536870912
            }
        });
        let read = |record: &serde_json::Value| {
            std::fs::write(root.path().join("recipe.json"), record.to_string()).unwrap();
            HlodCookRecipe::read(&vfs, "recipe.json")
        };
        let baseline = read(&record).unwrap();
        let package = tempfile::tempdir().unwrap();
        mundus_vfs::publish(&vfs, package.path()).unwrap();
        let packed = Vfs::new(vec![Mount::packed(package.path()).unwrap()]);
        let overlay = tempfile::tempdir().unwrap();
        assert_eq!(
            HlodCookRecipe::read_overlay(&packed, Some(overlay.path()), "recipe.json")
                .unwrap()
                .target()
                .unwrap(),
            baseline.target().unwrap(),
        );
        std::fs::write(overlay.path().join("recipe.json"), br#"{"version":0}"#).unwrap();
        assert!(matches!(
            HlodCookRecipe::read_overlay(&packed, Some(overlay.path()), "recipe.json"),
            Err(WorldError::Version {
                record: "HLOD cook recipe",
                found: 0,
                expected: VERSION,
            }),
        ));
        for broken in [
            &br#"{}"#[..],
            br#"{"version":"1"}"#,
            br#"{"version":1,"version":0}"#,
            br#"{"version":0} {}"#,
            br#"{"version":1}"#,
        ] {
            std::fs::write(overlay.path().join("recipe.json"), broken).unwrap();
            assert!(matches!(
                HlodCookRecipe::read_overlay(&packed, Some(overlay.path()), "recipe.json"),
                Err(WorldError::Json {
                    record: "HLOD cook recipe",
                    ..
                }),
            ));
        }
        let mut unknown = record.clone();
        unknown["untagged_field"] = json!(true);
        assert!(matches!(
            read(&unknown),
            Err(WorldError::Json { source, .. }) if source.to_string().contains("unknown field")
        ));
        assert_eq!(baseline.quality.select("boulder").mesh_lod, 0);
        assert_eq!(baseline.quality.select("spruce").mesh_lod, 2);
        record["limits"]["jobs_per_window"] = json!(2);
        record["scope"]["max_cell"] = json!([8, 4]);
        assert_eq!(
            read(&record).unwrap().target().unwrap(),
            baseline.target().unwrap()
        );
        record["quality"]["default"]["mesh_lod"] = json!(1);
        assert_ne!(
            read(&record).unwrap().target().unwrap(),
            baseline.target().unwrap()
        );
        record["placement_bases"] = json!(["spruce"]);
        assert!(read(&record).is_err());
        record["terrain"] = serde_json::Value::Null;
        let group_target = read(&record).unwrap().target().unwrap();
        assert_ne!(group_target, baseline.target().unwrap());
        record["quality"]["base_overrides"]["boulder"]["mesh_lod"] = json!(2);
        assert_eq!(read(&record).unwrap().target().unwrap(), group_target);
        record["placement_bases"] = json!([]);
        assert!(read(&record).is_err());
        record["version"] = json!(0);
        assert!(matches!(
            read(&record),
            Err(WorldError::Version {
                found: 0,
                expected: 1,
                ..
            })
        ));
    }

    #[test]
    fn dedicated_output_rejects_authored_ancestors_and_descendants() {
        let root = tempfile::tempdir().unwrap();
        let authored = root.path().join("source");
        std::fs::create_dir(&authored).unwrap();
        let output = root.path().join("derived");
        assert_eq!(
            dedicated_output(&output, [authored.as_path()]).unwrap(),
            root.path().canonicalize().unwrap().join("derived"),
        );
        assert!(!output.exists());
        for overlapping in [root.path().to_owned(), authored.join("derived")] {
            let error = dedicated_output(&overlapping, [authored.as_path()]).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().starts_with("HLOD derived pack "));
        }
        assert_eq!(
            dedicated_output(&output.join("missing-parent"), [authored.as_path()])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound,
        );
    }

    #[test]
    fn signed_parent_scope_uses_source_cell_footprint_and_clips_space_edges() {
        let space = mundus_world::Bounds {
            min: [-480.0, -100.0, 1000.0],
            max: [800.0, 320.0, 1400.0],
        };
        assert_eq!(
            HlodGroupCell::Parent([-1, 2]).bounds(space),
            Some(mundus_world::Bounds {
                min: [-480.0, -100.0, 1024.0],
                max: [0.0, 320.0, 1400.0],
            }),
        );
        assert_eq!(HlodGroupCell::Parent([-3, 2]).bounds(space), None);
    }
}
