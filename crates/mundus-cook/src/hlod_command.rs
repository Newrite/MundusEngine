use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mundus_cook::hlod::{self, HlodCookRecipe};
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::HlodRequest;

const USAGE: &str = "usage: mundus-cook hlod [--recipe-root LOOSE_DIR] DERIVED_PACK RECIPE_KEY SOURCE_PACK [OVERLAY_PACK ...]";

pub(super) fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    let (recipe_root, positional) = match args {
        [flag, path, rest @ ..] if flag == Path::new("--recipe-root") => (Some(path), rest),
        _ => (None, args),
    };
    let [output, key, source, overlays @ ..] = positional else {
        return Err(USAGE.into());
    };
    let key = key.to_str().ok_or("HLOD recipe key must be Unicode")?;
    let output = canonical_destination(output)?;

    let mounts = std::iter::once(source)
        .chain(overlays)
        .map(|input| {
            let input = input.canonicalize()?;
            require_distinct(&input, &output)?;
            Mount::packed(&input)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let recipe_vfs = if let Some(root) = recipe_root {
        let root = root.canonicalize()?;
        require_distinct(&root, &output)?;
        Some(Vfs::new(
            mounts
                .iter()
                .cloned()
                .chain([Mount::loose(&root)?])
                .collect(),
        ))
    } else {
        None
    };
    let source = Vfs::new(mounts);
    let recipe = HlodCookRecipe::read(recipe_vfs.as_ref().unwrap_or(&source), key)?;
    let store = recipe.open_store(&output)?;
    let open = start.elapsed();
    // One immutable packed snapshot and one request belong to this invocation.
    // A different process is fenced by the store's manifest compare-and-swap.
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let stage = hlod::prepare(&source, &recipe, &store, request, None)?;
    let prepared = start.elapsed() - open;
    let commit = Instant::now();
    let receipt = stage.publish(request, None)?;
    let published = receipt.publication;
    let reads = receipt.build_reads;
    println!(
        "HLOD world={} space={} profile={} products={} built={} reused={} removed={} \
         decoded_pages={} source_metadata_bytes={} placement_input_bytes={} \
         build_placement_bytes={} build_mesh_bytes={} build_texture_bytes={} build_terrain_bytes={} \
         build_environment_bytes={} build_buffer_bound_peak={} written_bytes={} catalog_bytes={} \
         open_ms={:.3} prepare_ms={:.3} publish_ms={:.3}",
        store.target().world,
        store.target().space,
        store.target().profile,
        published.products.len(),
        published.built,
        published.reused,
        published.stats.removed_entries,
        receipt.decoded_pages,
        receipt.source_metadata_bytes,
        receipt.placement_payload_bytes,
        reads.placement_bytes,
        reads.mesh_bytes,
        reads.texture_bytes,
        reads.terrain_bytes,
        reads.environment_bytes,
        reads.buffer_bound_bytes,
        published.stats.entries.written_bytes,
        published.stats.catalog_bytes,
        open.as_secs_f64() * 1000.0,
        prepared.as_secs_f64() * 1000.0,
        commit.elapsed().as_secs_f64() * 1000.0,
    );
    Ok(())
}

fn canonical_destination(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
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

fn require_distinct(input: &Path, output: &Path) -> io::Result<()> {
    if input.starts_with(output) || output.starts_with(input) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "HLOD derived pack {} overlaps authored input {}",
                output.display(),
                input.display()
            ),
        ));
    }
    Ok(())
}
