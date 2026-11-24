use super::*;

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
    let mut total = ShadowBuild::default();
    let mut selections = compiler.selections().into_iter().peekable();
    while selections.peek().is_some() {
        let mut batch = Vec::new();
        let mut work = ShadowWork {
            source_bytes: 0,
            product_header_bytes: 0,
            staged_bytes: STORE_BYTES.len() as u64,
            publish_bytes: 0,
        };
        while let Some(&(id, layout)) = selections.peek() {
            let mesh = &compiler.world.meshes[compiler.meshes[id]];
            let source_len = mesh.byte_len().unwrap();
            // Limit transaction granularity while allowing an individually large asset.
            if !batch.is_empty()
                && (batch.len() >= 256 || work.source_bytes.saturating_add(source_len) > 64 << 20)
            {
                break;
            }
            let Ok(recipe) = compiler.recipe(id, layout)? else {
                unreachable!()
            };
            let header = recipe.header_len() as u64;
            let mut staged = header;
            for (level, tier) in mesh.lods.iter().enumerate() {
                let read = Vfs::range_read_bound(mesh.range(level).unwrap(), source_len).unwrap();
                work.source_bytes = work
                    .source_bytes
                    .checked_add(read)
                    .ok_or("shadow source grant overflow")?;
                staged = staged
                    .checked_add(
                        u64::from(tier.vertices.min(tier.indices)) * layout.stride() as u64
                            + u64::from(tier.indices) * 4,
                    )
                    .ok_or("shadow size overflow")?;
            }
            work.staged_bytes = work
                .staged_bytes
                .checked_add(staged)
                .ok_or("shadow staging grant overflow")?;
            work.product_header_bytes = work
                .product_header_bytes
                .checked_add(Vfs::range_read_bound(0..header, staged).unwrap())
                .ok_or("shadow header grant overflow")?;
            batch.push(selections.next().unwrap());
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
        let result = compiler.reconcile(&mut cache, batch, work, &current)?;
        total.reused += result.reused;
        total.built += result.built;
        total.staged_bytes += result.staged_bytes;
        total.source_bytes += result.source_bytes;
    }
    Ok(total)
}
