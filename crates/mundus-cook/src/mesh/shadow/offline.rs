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

/// Accepted compact streams for package-registered stock models. The source key
/// identifies the immutable geometry product, independently of surface backing.
pub struct PreparedRegisteredCasters {
    products: BTreeMap<String, RegisteredCaster>,
    stats: ShadowBuild,
}

struct RegisteredCaster {
    source_key: String,
    layouts: BTreeMap<ShadowLayout, Arc<ShadowProduct>>,
}

#[derive(Default)]
struct PendingCasters {
    products: BTreeMap<String, Option<Arc<ShadowProduct>>>,
    addresses: Vec<(String, String, ShadowLayout, String)>,
}

impl PreparedRegisteredCasters {
    pub fn stats(&self) -> &ShadowBuild {
        &self.stats
    }

    pub fn product(&self, mesh: &MeshAsset, layout: ShadowLayout) -> Option<Arc<ShadowProduct>> {
        let accepted = self.products.get(&mesh.id)?;
        if accepted.source_key != mesh.key {
            return None;
        }
        accepted.layouts.get(&layout).cloned()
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
            &compiler.source,
            &compiler.world.meshes()[slot],
            layout,
            compiler.forest.contains(&slot),
        )
    });
    prewarm_recipes(&mut cache, &[], selections, u64::MAX, current, None)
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
    let far = far_slots(world, source)?;
    let meshes: BTreeMap<_, _> = world
        .meshes()
        .iter()
        .enumerate()
        .filter(|(_, mesh)| mesh.skin.is_none())
        .map(|(slot, mesh)| (mesh.id.as_str(), slot))
        .collect();
    let layouts = caster_layouts(world, &meshes, |base| bases.contains(base));
    let selections = layouts.iter().flat_map(|(id, layouts)| {
        let slot = meshes[id.as_str()];
        let mesh = &world.meshes()[slot];
        let far = far.contains(&slot);
        layouts
            .iter()
            .map(move |&layout| (source, mesh, layout, far))
    });
    let stats = prewarm_recipes(cache, prewarmed, selections, host_grant, current, None)?;
    Ok(PreparedForestCasters { layouts, stats })
}

pub fn prewarm_registered(
    source: &Vfs,
    world: &NativeWorld,
    cache: &mut ShadowCache,
    prewarmed: &[ShadowCache],
    host_grant: u64,
    current: impl Fn() -> bool,
    is_registered: impl Fn(&MeshAsset) -> bool,
) -> Result<PreparedRegisteredCasters, CompileError> {
    let meshes: BTreeMap<_, _> = world
        .meshes()
        .iter()
        .enumerate()
        .filter(|(_, mesh)| mesh.skin.is_none() && is_registered(mesh))
        .map(|(slot, mesh)| (mesh.id.as_str(), slot))
        .collect();
    let layouts = caster_layouts(world, &meshes, |_| true);
    let far = far_slots(world, source)?;
    let mut sources = Vec::with_capacity(layouts.len());
    for (id, layouts) in &layouts {
        check_current(&current)?;
        let slot = meshes[id.as_str()];
        let mesh = &world.meshes()[slot];
        let packed = source
            .packed_resource_snapshot(&mesh.key)?
            .ok_or("registered shadow geometry is missing a pinned mesh product")?;
        sources.push((packed, mesh, layouts, far.contains(&slot)));
    }
    let selections = sources.iter().flat_map(|(packed, mesh, layouts, far)| {
        layouts
            .iter()
            .map(move |&layout| (packed, *mesh, layout, *far))
    });
    let mut pending = PendingCasters::default();
    let stats = prewarm_recipes(
        cache,
        prewarmed,
        selections,
        host_grant,
        current,
        Some(&mut pending),
    )?;
    let mut products = BTreeMap::new();
    for (mesh, source_key, layout, key) in pending.addresses {
        let Some(product) = pending
            .products
            .get(&key)
            .ok_or("unsealed registered caster")?
        else {
            continue;
        };
        products
            .entry(mesh)
            .or_insert_with(|| RegisteredCaster {
                source_key,
                layouts: BTreeMap::new(),
            })
            .layouts
            .insert(layout, product.clone());
    }
    Ok(PreparedRegisteredCasters { products, stats })
}

fn far_slots(world: &NativeWorld, source: &Vfs) -> Result<BTreeSet<usize>, CompileError> {
    Ok(LodCategories::read(world, |key| source.read(key))?
        .as_ref()
        .map_or_else(BTreeSet::new, |categories| {
            far_vegetation_slots(world, categories)
        }))
}

fn caster_layouts(
    world: &NativeWorld,
    meshes: &BTreeMap<&str, usize>,
    includes: impl Fn(&str) -> bool,
) -> BTreeMap<String, BTreeSet<ShadowLayout>> {
    let mut layouts = BTreeMap::<String, BTreeSet<_>>::new();
    for (base_slot, base) in world.bases().iter().enumerate() {
        if !includes(&base.id) {
            continue;
        }
        for part in world.draw_parts(base_slot) {
            let BaseGeometry::Mesh { mesh } = &part.geometry else {
                continue;
            };
            let Some(&slot) = meshes.get(mesh.as_str()) else {
                continue;
            };
            let supported = (0..world.meshes()[slot].lods.len())
                .filter_map(|level| ShadowLayout::for_lod(part, level).ok())
                .map(|(_, layout)| layout);
            for layout in supported {
                layouts.entry(mesh.clone()).or_default().insert(layout);
            }
        }
    }
    layouts
}

fn prewarm_recipes<'a>(
    cache: &mut ShadowCache,
    prewarmed: &[ShadowCache],
    selections: impl IntoIterator<Item = (&'a Vfs, &'a MeshAsset, ShadowLayout, bool)>,
    host_grant: u64,
    current: impl Fn() -> bool,
    mut accepted: Option<&mut PendingCasters>,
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
        while let Some(&(source, mesh, layout, far_vegetation)) = selections.peek() {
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
            let key = recipe.key();
            if let Some(pending) = accepted.as_deref_mut() {
                pending
                    .addresses
                    .push((mesh.id.clone(), mesh.key.clone(), layout, key.clone()));
            }
            batch.entry(key).or_insert(recipe);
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
        let result = cache.reconcile_with_products(
            batch,
            prewarmed,
            work,
            &current,
            accepted.as_deref_mut().map(|pending| &mut pending.products),
        )?;
        total.reused += result.reused;
        total.built += result.built;
        total.staged_bytes += result.staged_bytes;
        total.source_bytes += result.source_bytes;
        total.product_header_bytes_read += result.product_header_bytes_read;
        total.budget_skipped += result.budget_skipped;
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
