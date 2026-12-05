//! Shared incremental compiler for exact and generated rigid caster streams.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    error::Error,
    ffi::OsString,
    fs,
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use mundus_vfs::{DeltaPublication, Mount, Vfs, publish_delta_if_current};
use mundus_world::{
    LodCategories, MeshAsset, MeshGeometry, MeshVertex, NativeWorld, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
    shadow_geometry::{
        ShadowLayout, ShadowProduct, ShadowRecipe, SourceRaster, far_vegetation_slots,
    },
};

pub type CompileError = Box<dyn Error + Send + Sync>;
pub use mundus_world::shadow_geometry::ShadowMeshSource;
mod generated;
mod offline;
pub use offline::{
    PreparedForestCasters, PreparedRegisteredCasters, prewarm, prewarm_forest, prewarm_registered,
};
#[cfg(test)]
mod tests;
const STORE_MARKER: &str = "shadow-geometry/store-v3";
const STORE_BYTES: &[u8] = b"mundus private rigid shadow geometry v3\n";
pub const SHADOW_CACHE_DIRECTORY: &str = "shadow-geometry-v3";

/// Aggregate work limits per reconciliation. Packed integrity block reads count in full.
#[derive(Clone, Copy, Debug)]
pub struct ShadowWork {
    pub source_bytes: u64,
    pub product_header_bytes: u64,
    pub staged_bytes: u64,
    /// Peak compiler scratch, excluding a caller's captured source buffer.
    pub working_bytes: u64,
    /// Includes the VFS transaction catalog.
    pub publish_bytes: u64,
}

impl ShadowWork {
    /// Bounds one recipe before opening source payloads or invoking the compiler.
    /// The staged bound includes a potential private store marker. Publication
    /// depends on the caller's predecessor catalog and is granted separately.
    pub fn for_asset(mesh: &MeshAsset, layout: ShadowLayout, far_vegetation: bool) -> Option<Self> {
        let source_len = mesh.byte_len()?;
        let header = u64::try_from(ShadowRecipe::header_len_for(mesh)).ok()?;
        let mut source_bytes = 0u64;
        let mut staged = header;
        let mut peak = 0u64;
        let cooked_layout = layout.stride() as u64;
        for (level, tier) in mesh.lods.iter().enumerate() {
            let range = mesh.range(level)?;
            let read = Vfs::range_read_bound(range.clone(), source_len)?;
            let read_buffer = Vfs::range_read_memory_bound(range, source_len)?;
            source_bytes = source_bytes.checked_add(read)?;
            let vertices = u64::from(tier.vertices);
            let indices = u64::from(tier.indices);
            let exact = vertices
                .min(indices)
                .checked_mul(cooked_layout)?
                .checked_add(indices.checked_mul(4)?)?;
            staged = staged.checked_add(exact)?;
            let decoded = vertices
                .checked_mul(size_of::<MeshVertex>() as u64 + 16)?
                .checked_add(indices.checked_mul(4)?)?;
            let remap_slot = size_of::<([u32; 5], u32)>() as u64 + 1;
            let remap = decoded
                .checked_add(vertices.min(indices).checked_mul(4 * remap_slot)?)?
                .checked_add(exact.checked_mul(2)?)?;
            let read_and_decode = read_buffer
                .output_bytes
                .checked_add(read_buffer.verification_scratch_bytes)?
                .checked_add(decoded)?;
            let mut tier_peak = remap.max(read_and_decode);
            if layout.generated_source(mesh, far_vegetation) == Some(level) {
                // A generated candidate must save both index work and backing bytes.
                staged = staged.checked_add(exact)?;
                let generated = exact
                    .checked_mul(2)?
                    .checked_add(generated::working_bytes(vertices.min(indices), indices)?)?;
                tier_peak = tier_peak.max(generated);
            }
            peak = peak.max(tier_peak);
        }
        Some(Self {
            source_bytes,
            product_header_bytes: Vfs::range_read_bound(0..header, staged)?,
            staged_bytes: staged.checked_add(STORE_BYTES.len() as u64)?,
            working_bytes: peak
                .checked_add(header.checked_mul(2)?)?
                .checked_add(8192)?,
            publish_bytes: 0,
        })
    }
}

#[derive(Default, Debug)]
pub struct ShadowBuild {
    pub built: usize,
    pub reused: usize,
    pub source_bytes: u64,
    pub staged_bytes: u64,
    /// Includes packed integrity blocks touched while validating product headers.
    pub product_header_bytes_read: u64,
    pub budget_skipped: usize,
    pub generated: usize,
    pub reused_generated: usize,
    pub generated_source_triangles: u64,
    pub generated_triangles: u64,
    pub max_generated_surface_error: f32,
    pub max_generated_meshopt_error: f64,
}

pub struct ShadowCompiler {
    source: Vfs,
    world: Arc<NativeWorld>,
    meshes: BTreeMap<String, usize>,
    forest: BTreeSet<usize>,
}

impl ShadowCompiler {
    pub fn open(source: Vfs, world_grant: u64) -> Result<Self, CompileError> {
        if !source.is_packed_snapshot() {
            return Err("shadow compiler requires an immutable effective source".into());
        }
        let len = source.resource_len(WORLD_INDEX_KEY)?;
        if len > world_grant {
            return Err("shadow world metadata exceeds read grant".into());
        }
        let canonical = Arc::new(WorldIndex::from_bytes(
            &source
                .read_range_exact_measured(WORLD_INDEX_KEY, 0..len, len)?
                .bytes,
        )?);
        let world = crate::records::cooked_world_view(&source, &canonical)?;
        if world.representation != WorldRepresentation::Cooked {
            return Err("shadow compiler requires a cooked world".into());
        }
        let meshes = world
            .meshes()
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.clone(), i))
            .collect();
        let categories = LodCategories::read(&world, |key| source.read(key))?;
        let forest = categories
            .as_ref()
            .map_or_else(BTreeSet::new, |categories| {
                far_vegetation_slots(&world, categories)
            });
        Ok(Self {
            source,
            world,
            meshes,
            forest,
        })
    }

    /// All supported registered stock bases, coalesced by mesh and depth layout.
    pub fn selections(&self) -> BTreeSet<(&str, ShadowLayout)> {
        self.world
            .bases()
            .iter()
            .enumerate()
            .flat_map(|(slot, _)| self.world.draw_parts(slot))
            .flat_map(|part| {
                std::iter::once(0)
                    .chain(part.lod_materials.keys().copied())
                    .filter_map(|level| ShadowLayout::for_lod(part, level).ok())
            })
            .filter(|(id, _)| self.world.meshes()[self.meshes[*id]].skin.is_none())
            .collect()
    }

    pub fn recipe(
        &self,
        mesh_id: &str,
        layout: ShadowLayout,
    ) -> Result<Result<ShadowRecipe<'_>, SourceRaster>, CompileError> {
        let index = self
            .meshes
            .get(mesh_id)
            .ok_or_else(|| format!("unknown shadow source mesh {mesh_id}"))?;
        Ok(ShadowRecipe::resolve(
            &self.source,
            &self.world.meshes()[*index],
            layout,
            self.forest.contains(index),
        )?
        .ok_or(SourceRaster::Deformed))
    }

    /// Resolve an explicitly supplied compatible stream before the private cache.
    pub fn lookup(
        &self,
        recipe: &ShadowRecipe<'_>,
        cache: &ShadowCache,
        read_grant: u64,
    ) -> Result<Option<ShadowProduct>, CompileError> {
        if !recipe.matches_source(&self.source) {
            return Err("shadow recipe belongs to another source snapshot".into());
        }
        cache.lookup_recipe(recipe, read_grant)
    }

    /// One worker transaction, with exact source raster remaining usable throughout.
    /// Re-open and retry a superseded writer after a WouldBlock error. Fence live
    /// installation with the request generation in the caller.
    pub fn reconcile<'a>(
        &self,
        cache: &mut ShadowCache,
        selections: impl IntoIterator<Item = (&'a str, ShadowLayout)>,
        grant: ShadowWork,
        current: impl Fn() -> bool,
    ) -> Result<ShadowBuild, CompileError> {
        let mut planned = BTreeMap::new();
        for (id, layout) in selections {
            check_current(&current)?;
            let Ok(recipe) = self.recipe(id, layout)? else {
                continue;
            };
            planned.entry(recipe.key()).or_insert(recipe);
        }
        cache.reconcile_recipes(planned, &[], grant, current)
    }
}

pub struct ShadowCache {
    path: PathBuf,
    snapshot: Option<Vfs>,
}

impl ShadowCache {
    /// Resolve a single demanded asset from a captured or immutable packed source.
    pub fn lookup_asset(
        &self,
        source: &ShadowMeshSource,
        layout: ShadowLayout,
        read_grant: u64,
    ) -> Result<Option<ShadowProduct>, CompileError> {
        self.lookup_recipe(&source.recipe(layout), read_grant)
    }

    fn lookup_recipe(
        &self,
        recipe: &ShadowRecipe<'_>,
        read_grant: u64,
    ) -> Result<Option<ShadowProduct>, CompileError> {
        if let Some(authored) = recipe.authored_products()
            && let Some(product) = recipe.lookup(authored, read_grant)?
        {
            return Ok(Some(product));
        }
        match &self.snapshot {
            Some(store) => Ok(recipe.lookup(store, read_grant)?),
            None => Ok(None),
        }
    }

    pub fn reconcile_asset(
        &mut self,
        source: &ShadowMeshSource,
        layout: ShadowLayout,
        grant: ShadowWork,
        current: impl Fn() -> bool,
    ) -> Result<ShadowBuild, CompileError> {
        let recipe = source.recipe(layout);
        self.reconcile_recipes([(recipe.key(), recipe)], &[], grant, current)
    }

    fn reconcile_recipes<'a>(
        &mut self,
        planned: impl IntoIterator<Item = (String, ShadowRecipe<'a>)>,
        prewarmed: &[ShadowCache],
        grant: ShadowWork,
        current: impl Fn() -> bool,
    ) -> Result<ShadowBuild, CompileError> {
        self.reconcile_with_products(planned, prewarmed, grant, current, None)
    }

    fn reconcile_with_products<'a>(
        &mut self,
        planned: impl IntoIterator<Item = (String, ShadowRecipe<'a>)>,
        prewarmed: &[ShadowCache],
        grant: ShadowWork,
        current: impl Fn() -> bool,
        mut accepted: Option<&mut BTreeMap<String, Option<Arc<ShadowProduct>>>>,
    ) -> Result<ShadowBuild, CompileError> {
        let mut stats = ShadowBuild::default();
        let mut header_grant = grant.product_header_bytes;
        let mut stage = None;
        let mut changed = Vec::new();
        let mut built_recipes = Vec::new();
        for (key, recipe) in planned {
            check_current(&current)?;
            // Missing keys cost no payload I/O. A hit reads just its bounded header.
            let mut existing = self.lookup_recipe(&recipe, header_grant)?;
            for cache in prewarmed {
                if existing.is_some() {
                    break;
                }
                existing = cache.lookup_recipe(&recipe, header_grant)?;
            }
            if let Some(product) = existing {
                let bytes = product.header_read_bound();
                header_grant -= bytes;
                stats.product_header_bytes_read += bytes;
                stats.reused += 1;
                stats.reused_generated += usize::from(product.generated_tier().is_some());
                if let Some(products) = accepted.as_deref_mut() {
                    products.insert(key, Some(Arc::new(product)));
                }
                continue;
            }
            let work = recipe_work(&recipe)?;
            if let Some(products) = accepted.as_deref_mut()
                && work.working_bytes > grant.working_bytes
            {
                eprintln!(
                    "mundus_startup event=compact_registered_caster_skipped mesh={} recipe={} reason=host_grant required_bytes={} granted_bytes={}",
                    recipe.mesh().id,
                    key,
                    work.working_bytes,
                    grant.working_bytes,
                );
                stats.budget_skipped += 1;
                products.insert(key, None);
                continue;
            }
            let stage = match &stage {
                Some(stage) => stage,
                None => stage.insert(
                    tempfile::Builder::new()
                        .prefix(".shadow-geometry-")
                        .tempdir_in(self.path.parent().unwrap())?,
                ),
            };
            let mut out = BufWriter::new(crate::staged_file(stage.path(), &key)?);
            let size = compile(&recipe, &mut out, work, grant, &mut stats, &current)?;
            out.flush()?;
            stats.staged_bytes += size;
            stats.built += 1;
            if accepted.is_some() {
                built_recipes.push(recipe);
            }
            changed.push(key);
        }
        let Some(stage) = stage else {
            check_current(&current)?;
            return Ok(stats);
        };
        if self.snapshot.is_none() {
            if STORE_BYTES.len() as u64 > grant.staged_bytes - stats.staged_bytes {
                return Err("shadow store marker exceeds staging grant".into());
            }
            crate::staged_file(stage.path(), STORE_MARKER)?.write_all(STORE_BYTES)?;
            stats.staged_bytes += STORE_BYTES.len() as u64;
            changed.push(STORE_MARKER.to_owned());
        }
        let keys: Vec<_> = changed.iter().map(String::as_str).collect();
        // The first publication must atomically establish ownership of this private pack.
        let marker = if self.snapshot.is_none() {
            STORE_MARKER
        } else {
            keys[0]
        };
        publish_delta_if_current(
            &Vfs::new(vec![Mount::loose(stage.path())?]),
            &self.path,
            DeltaPublication {
                marker,
                expected_marker: None,
                changed: &keys,
                removed: &[],
                aliases: &[],
                max_written_bytes: grant.publish_bytes,
            },
            &current,
        )?;
        self.refresh(&current)?;
        if let Some(products) = accepted {
            for recipe in built_recipes {
                check_current(&current)?;
                let product = self
                    .lookup_recipe(&recipe, header_grant)?
                    .ok_or("published shadow recipe is missing")?;
                let bytes = product.header_read_bound();
                header_grant -= bytes;
                stats.product_header_bytes_read += bytes;
                products.insert(recipe.key(), Some(Arc::new(product)));
            }
        }
        check_current(&current)?;
        Ok(stats)
    }
    pub fn open<'a>(
        path: &Path,
        authored_roots: impl IntoIterator<Item = &'a Path>,
        current: impl Fn() -> bool,
    ) -> Result<Self, CompileError> {
        let path = crate::hlod::dedicated_output(path, authored_roots)?;
        let mut cache = Self {
            path,
            snapshot: None,
        };
        cache.refresh(&current)?;
        Ok(cache)
    }

    fn refresh(&mut self, current: &impl Fn() -> bool) -> Result<(), CompileError> {
        let mount = match Mount::packed_if_current(&self.path, current) {
            Ok(mount) => mount,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.snapshot = None;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let store = Vfs::new(vec![mount]);
        if store.resource_len(STORE_MARKER).ok() != Some(STORE_BYTES.len() as u64)
            || store.read(STORE_MARKER)? != STORE_BYTES
        {
            return Err(
                "unrecognized shadow geometry store, expected the current v3 format".into(),
            );
        }
        self.snapshot = Some(store);
        Ok(())
    }

    pub fn beside(base_pack: &Path) -> Result<PathBuf, CompileError> {
        let mut name = OsString::from(base_pack.file_name().ok_or("expected a named base pack")?);
        name.push(".");
        name.push(SHADOW_CACHE_DIRECTORY);
        Ok(base_pack.with_file_name(name))
    }
}

fn check_current(current: &impl Fn() -> bool) -> io::Result<()> {
    if !current() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "shadow source request was revoked",
        ));
    }
    Ok(())
}

fn recipe_work(recipe: &ShadowRecipe<'_>) -> Result<ShadowWork, CompileError> {
    ShadowWork::for_asset(
        recipe.mesh(),
        recipe.layout(),
        recipe.generated_source().is_some_and(|level| level > 0),
    )
    .ok_or_else(|| "shadow compile size overflow".into())
}

fn compile(
    recipe: &ShadowRecipe<'_>,
    out: &mut BufWriter<fs::File>,
    work: ShadowWork,
    grant: ShadowWork,
    stats: &mut ShadowBuild,
    current: &impl Fn() -> bool,
) -> Result<u64, CompileError> {
    let mesh = recipe.mesh();
    let layout = recipe.layout();
    if work.working_bytes > grant.working_bytes {
        return Err("shadow compile scratch exceeds working grant".into());
    }
    if recipe.authored_products().is_some()
        && work.source_bytes > grant.source_bytes - stats.source_bytes
    {
        return Err("shadow source read exceeds work grant".into());
    }
    let header_len = recipe.header_len();
    let mut size = header_len as u64;
    let available = grant.staged_bytes - stats.staged_bytes;
    if work.staged_bytes - STORE_BYTES.len() as u64 > available {
        return Err("shadow recipe exceeds staging grant".into());
    }
    out.seek(SeekFrom::Start(size))?;
    let mut counts = Vec::with_capacity(mesh.lods.len());
    let mut generated_tier = None;
    for (level, lod) in mesh.lods.iter().enumerate() {
        check_current(current)?;
        let (geometry, read) =
            recipe.decode_source_tier(level, grant.source_bytes - stats.source_bytes)?;
        stats.source_bytes += read;
        let (vertices, indices) = remap(layout, geometry);
        let count = u32::try_from(vertices.len() / layout.stride())?;
        let bytes = vertices.len() as u64 + u64::from(lod.indices) * 4;
        if bytes > available - size {
            return Err("shadow stream exceeds staging grant".into());
        }
        out.write_all(&vertices)?;
        for &index in &indices {
            out.write_all(&index.to_le_bytes())?;
        }
        counts.push(count);
        size += bytes;
        if recipe.generated_source() == Some(level)
            && let Some(candidate) =
                generated::generate(&vertices, &indices, mesh.bounds, level != 0, current)?
        {
            let tier = candidate.tier;
            let bytes =
                u64::from(tier.vertices) * layout.stride() as u64 + u64::from(tier.indices) * 4;
            if bytes > available - size {
                return Err("generated shadow stream exceeds staging grant".into());
            }
            for position in candidate.positions {
                for component in position {
                    out.write_all(&component.to_le_bytes())?;
                }
            }
            for index in candidate.indices {
                out.write_all(&index.to_le_bytes())?;
            }
            size += bytes;
            stats.generated += 1;
            stats.generated_source_triangles += u64::from(lod.indices / 3);
            stats.generated_triangles += u64::from(tier.indices / 3);
            stats.max_generated_surface_error =
                stats.max_generated_surface_error.max(tier.surface_error);
            stats.max_generated_meshopt_error = stats
                .max_generated_meshopt_error
                .max(candidate.meshopt_error);
            generated_tier = Some(tier);
        }
    }
    out.seek(SeekFrom::Start(0))?;
    out.write_all(&recipe.header(&counts, generated_tier)?)?;
    Ok(size)
}

fn remap(layout: ShadowLayout, mut geometry: MeshGeometry) -> (Vec<u8>, Vec<u32>) {
    let mut unique = HashMap::new();
    let mut bytes = Vec::new();
    for index in &mut geometry.indices {
        let v = geometry.vertices[*index as usize];
        let uv = match layout {
            ShadowLayout::Position => [0.; 2],
            ShadowLayout::PositionUv => v.uv,
        };
        let words = [v.position[0], v.position[1], v.position[2], uv[0], uv[1]].map(f32::to_bits);
        *index = *unique.entry(words).or_insert_with(|| {
            let remapped = (bytes.len() / layout.stride()) as u32;
            for word in &words[..layout.stride() / 4] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            remapped
        });
    }
    (bytes, geometry.indices)
}
