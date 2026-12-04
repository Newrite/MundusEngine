use super::*;
use mundus_world::{BaseGeometry, hlod::donors::geometry::GroupPlacementBases};

/// The exact stock caster recipes sealed for a packed forest startup.
pub struct PreparedForestCasters {
    layouts: BTreeMap<String, BTreeSet<ShadowLayout>>,
    stats: ShadowBuild,
}

impl PreparedForestCasters {
    pub fn stats(&self) -> &ShadowBuild {
        &self.stats
    }

    pub fn contains(&self, mesh: &str, layout: ShadowLayout) -> bool {
        self.layouts
            .get(mesh)
            .is_some_and(|layouts| layouts.contains(&layout))
    }
}

/// Prewarm the same packed products used by live workers, in cancellable batches.
/// The ordinary cooker runs this after its independent authored-pack commit.
pub fn prewarm(
    output: &Path,
    authored: &[PathBuf],
    current: impl Fn() -> bool,
) -> Result<ShadowBuild, CompileError> {
    let mounts = authored
        .iter()
        .map(|path| Mount::packed_if_current(path, &current))
        .collect::<io::Result<Vec<_>>>()?;
    let vfs = Vfs::new(mounts);
    let world_bytes = vfs.resource_len(WORLD_INDEX_KEY)?;
    let compiler = ShadowCompiler::open(vfs, world_bytes)?;
    let mut cache = ShadowCache::open(output, authored.iter().map(PathBuf::as_path), &current)?;
    let selections = compiler.selections().into_iter().map(|(id, layout)| {
        let slot = compiler.meshes[id];
        (
            &compiler.world.meshes()[slot],
            layout,
            compiler.forest.contains(&slot),
        )
    });
    prewarm_recipes(
        &compiler.source,
        &mut cache,
        &[],
        selections,
        u64::MAX,
        current,
    )
}

/// Reconcile the supported stock layouts for the effective forest base roster.
/// Mounted overrides and distributed products use the same recipe validation.
pub fn prewarm_forest(
    source: &Vfs,
    world: &NativeWorld,
    bases: &GroupPlacementBases,
    cache: &mut ShadowCache,
    prewarmed: &[ShadowCache],
    host_grant: u64,
    current: impl Fn() -> bool,
) -> Result<PreparedForestCasters, CompileError> {
    check_current(&current)?;
    if !source.is_packed_snapshot() || world.representation != WorldRepresentation::Cooked {
        return Err("forest caster preprocessing requires an immutable cooked source".into());
    }
    let categories = LodCategories::read(world, |key| source.read(key))?;
    let far = categories
        .as_ref()
        .map_or_else(BTreeSet::new, |categories| {
            far_vegetation_slots(world, categories)
        });
    let meshes: BTreeMap<_, _> = world
        .meshes()
        .iter()
        .enumerate()
        .filter(|(_, mesh)| mesh.skin.is_none())
        .map(|(slot, mesh)| (mesh.id.as_str(), slot))
        .collect();
    let mut layouts = BTreeMap::<String, BTreeSet<_>>::new();
    for base in world
        .render_bases()
        .iter()
        .filter(|base| bases.contains(&base.id))
    {
        let BaseGeometry::Mesh { mesh } = &base.geometry else {
            continue;
        };
        let Some(&slot) = meshes.get(mesh.as_str()) else {
            continue;
        };
        let supported = (0..world.meshes()[slot].lods.len())
            .filter_map(|level| ShadowLayout::for_lod(base, level).ok())
            .map(|(_, layout)| layout);
        layouts.entry(mesh.clone()).or_default().extend(supported);
    }
    let selections = layouts.iter().flat_map(|(id, layouts)| {
        let slot = meshes[id.as_str()];
        let mesh = &world.meshes()[slot];
        let far = far.contains(&slot);
        layouts.iter().map(move |&layout| (mesh, layout, far))
    });
    let stats = prewarm_recipes(source, cache, prewarmed, selections, host_grant, current)?;
    Ok(PreparedForestCasters { layouts, stats })
}

fn prewarm_recipes<'a>(
    source: &'a Vfs,
    cache: &mut ShadowCache,
    prewarmed: &[ShadowCache],
    selections: impl IntoIterator<Item = (&'a MeshAsset, ShadowLayout, bool)>,
    host_grant: u64,
    current: impl Fn() -> bool,
) -> Result<ShadowBuild, CompileError> {
    let mut total = ShadowBuild::default();
    let mut selections = selections.into_iter().peekable();
    while selections.peek().is_some() {
        let mut batch = BTreeMap::new();
        let mut work = ShadowWork {
            source_bytes: 0,
            product_header_bytes: 0,
            staged_bytes: STORE_BYTES.len() as u64,
            working_bytes: 0,
            publish_bytes: 0,
        };
        while let Some(&(mesh, layout, far_vegetation)) = selections.peek() {
            check_current(&current)?;
            let source_len = mesh.byte_len().ok_or("shadow mesh length overflow")?;
            // Limit transaction granularity while allowing an individually large asset.
            if !batch.is_empty()
                && (batch.len() >= 256 || work.source_bytes.saturating_add(source_len) > 64 << 20)
            {
                break;
            }
            selections.next();
            let Some(recipe) = ShadowRecipe::resolve(source, mesh, layout, far_vegetation)? else {
                continue;
            };
            let asset = ShadowWork::for_asset(mesh, layout, far_vegetation)
                .ok_or("shadow asset grant overflow")?;
            work.source_bytes = work
                .source_bytes
                .checked_add(asset.source_bytes)
                .ok_or("shadow source grant overflow")?;
            work.staged_bytes = work
                .staged_bytes
                .checked_add(asset.staged_bytes - STORE_BYTES.len() as u64)
                .ok_or("shadow staging grant overflow")?;
            work.product_header_bytes = work
                .product_header_bytes
                .checked_add(asset.product_header_bytes)
                .ok_or("shadow header grant overflow")?;
            work.working_bytes = work.working_bytes.max(asset.working_bytes.min(host_grant));
            batch.entry(recipe.key()).or_insert(recipe);
        }
        // Keep space for the predecessor catalog and added entries, including their
        // key strings and integrity-block digests. The VFS enforces the write limit.
        let catalog_bytes = match fs::metadata(cache.path.join("active.idx")) {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        work.publish_bytes = catalog_bytes
            .saturating_add(work.staged_bytes.saturating_mul(2))
            .saturating_add(1024 * (1 + batch.len() as u64));
        let result = cache.reconcile_recipes(batch, prewarmed, work, &current)?;
        total.reused += result.reused;
        total.built += result.built;
        total.staged_bytes += result.staged_bytes;
        total.source_bytes += result.source_bytes;
        total.generated += result.generated;
        total.reused_generated += result.reused_generated;
        total.generated_source_triangles += result.generated_source_triangles;
        total.generated_triangles += result.generated_triangles;
        total.max_generated_surface_error = total
            .max_generated_surface_error
            .max(result.max_generated_surface_error);
        total.max_generated_meshopt_error = total
            .max_generated_meshopt_error
            .max(result.max_generated_meshopt_error);
    }
    check_current(&current)?;
    Ok(total)
}
