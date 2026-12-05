//! Publish a cooked world and its authored forest geometry in one pack.

use std::cell::RefCell;
use std::error::Error;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::canopy::ForestCanopyRecipe;
use mundus_cook::hlod::forest_tiers::{self, ForestTierPolicy, ForestTierWork};
use mundus_cook::hlod::forest_visual;
use mundus_cook::source_provenance::AuthoringProvenance;
use mundus_vfs::{Mount, PublishStats, Vfs, publish};
use mundus_world::hlod::HlodRequest;
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_canopy::{FOREST_CANOPY_RECIPE_BYTES, FOREST_CANOPY_RECIPE_KEY};
use mundus_world::hlod::forest_geometry::FOREST_RECIPE_BYTES;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::{NativeWorld, PackedPlacementStartup, PlacementPages};

pub(super) const RECIPE_KEY: &str = "settings/forest-far-lods.json";
const BANDS_KEY: &str = "settings/forest-spatial-bands.json";
const POLICY_BYTES: u64 = 1 << 20;
const BANDS_BYTES: u64 = 64 << 10;

pub(super) fn stage_settings(
    source: &Vfs,
    stage: &Path,
    provenance: Option<&RefCell<AuthoringProvenance>>,
) -> Result<bool, Box<dyn Error>> {
    let tiers = match read_settings(source, forest_tiers::POLICY_KEY, POLICY_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    ForestTierPolicy::from_bytes(&tiers)?;
    let packets = read_settings(source, forest_packets::POLICY_KEY, POLICY_BYTES)?;
    let bands = read_settings(source, BANDS_KEY, BANDS_BYTES)?;
    HlodDistanceBands::from_bytes(&bands)?;
    let recipe = read_settings(source, RECIPE_KEY, FOREST_RECIPE_BYTES)?;
    let mut settings = vec![
        (forest_tiers::POLICY_KEY, tiers),
        (forest_packets::POLICY_KEY, packets),
        (BANDS_KEY, bands),
        (RECIPE_KEY, recipe),
    ];
    match read_settings(source, FOREST_CANOPY_RECIPE_KEY, FOREST_CANOPY_RECIPE_BYTES) {
        Ok(bytes) => {
            ForestCanopyRecipe::from_bytes(&bytes)?;
            settings.push((FOREST_CANOPY_RECIPE_KEY, bytes));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for (key, bytes) in settings {
        crate::staged_file(stage, key)?.write_all(&bytes)?;
        if let Some(provenance) = provenance {
            provenance.borrow_mut().observe_record(key, &bytes);
        }
    }
    Ok(true)
}

pub(super) fn publish_world(
    staged: Vfs,
    effective: Arc<NativeWorld>,
    destination: &Path,
    resources: Option<&mundus_cook::resources::PreparedResources>,
) -> Result<PublishStats, Box<dyn Error>> {
    let work = tempfile::Builder::new()
        .prefix(".forest-world-")
        .tempdir_in(destination)?;
    let baseline = work.path().join("baseline");
    publish(&staged, &baseline)?;
    let baseline = Mount::packed(&baseline)?;
    let source = Vfs::new(vec![baseline.clone()]);
    let source = match resources {
        Some(resources) => resources.mount(&source)?,
        None => source,
    };
    let forest = work.path().join("forest");
    mundus_cook::mesh::forest_lods::cook_with_world(
        &source,
        RECIPE_KEY,
        &forest,
        Some(&effective),
    )?;

    let forest = Mount::packed(&forest)?;
    for key in Vfs::new(vec![forest.clone()]).keys()? {
        if source.first_packed_file_mount(&key)?.is_some() {
            return Err(
                format!("forest geometry key already exists in the cooked world: {key}").into(),
            );
        }
    }
    let combined = source.with_authored_mount(forest.clone());
    verify(&combined, effective.clone())?;
    let visual = work.path().join("visual");
    std::fs::create_dir(&visual)?;
    let cache = destination.join(".cook-cache").join("forest-visual");
    let stats = forest_visual::cook_packed_with_world(&combined, &visual, &cache, None, effective)?;
    println!("Visual forest cook {stats:?}");
    let combined = Vfs::new(vec![baseline, forest, Mount::loose(&visual)?]);
    Ok(publish(&combined, destination)?)
}

fn verify(vfs: &Vfs, effective: Arc<NativeWorld>) -> Result<(), Box<dyn Error>> {
    let tiers = ForestTierPolicy::read(vfs, forest_tiers::POLICY_KEY)?;
    let packets = ForestPacketPolicy::read_optional(vfs)?.ok_or("missing forest packet policy")?;
    let (world, space) = tiers.scope();
    let target = packets.target();
    if (world, space) != (target.world.as_str(), target.space.as_str()) {
        return Err("forest tier and canonical packet policies must select the same room".into());
    }
    packets.read_main_view(vfs)?;
    let grants = PackedPlacementStartup::from_bytes(&PackedPlacementStartup::read_bytes(vfs)?)?;
    let source = mundus_world::PackedPlacementSource::load_prepared(
        vfs,
        grants.budget.world_bytes.get(),
        effective,
    )?;
    let pages = PlacementPages::read(vfs, source.world().clone(), space)?;
    let (assets, index) = pages.derived_source();
    let resolver = DonorResolver::new(assets, index);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: packets.node_packet_recipe(),
    };
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    ForestTierWork::start(
        &tiers,
        source,
        tiers.startup_nodes().iter().copied(),
        request,
    )?
    .ok_or("missing cooked forest geometry for the authored tier policy")?;
    Ok(())
}

fn read_settings(source: &Vfs, key: &str, max: u64) -> io::Result<Vec<u8>> {
    let len = source.resource_len(key)?;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{key} exceeds its {max} byte forest settings grant"),
        ));
    }
    Ok(source.read_range_exact_measured(key, 0..len, len)?.bytes)
}
