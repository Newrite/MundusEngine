use super::*;
use bevy::asset::RenderAssetUsages;

fn capacity(transient_free: u64, steady_free: u64, other_can_downgrade: bool) -> GpuCapacity {
    GpuCapacity {
        transient_free,
        steady_free,
        other_can_downgrade,
    }
}

fn limits(read_bytes: u64, device_dimension: u32) -> AdmissionLimits<'static> {
    AdmissionLimits {
        read_bytes,
        device_dimension,
        staging: None,
    }
}

#[test]
fn admission_includes_old_allocations_integrity_reads_and_device_limit() {
    let layout = TextureLayout::new(256, 128).unwrap();
    let full = layout.byte_len();
    let coarse = layout.tail(1).unwrap();
    let coarse_bytes = coarse.range.end - coarse.range.start;
    let retained = coarse_bytes;
    let budget = full + retained - 1;
    let a = admit(
        layout,
        0,
        capacity(budget - retained, budget, false),
        limits(u64::MAX, 8192),
    )
    .unwrap();
    assert_eq!(a.mip, 1);
    assert_eq!(a.payload, coarse_bytes);
    let smaller = admit(
        layout,
        0,
        capacity(u64::MAX, u64::MAX, false),
        limits(u64::MAX, 32),
    )
    .unwrap();
    assert_eq!(smaller.mip, 3);
    let last = layout.tail(layout.mip_count() - 1).unwrap();
    let min_read = Vfs::range_read_bound(last.range, full).unwrap();
    assert!(min_read > 4);
    assert!(
        admit(
            layout,
            0,
            capacity(u64::MAX, u64::MAX, false),
            limits(min_read - 1, 8192),
        )
        .is_none()
    );
    assert!(admit(layout, 0, capacity(3, 3, false), limits(u64::MAX, 8192)).is_none());
}

#[test]
fn a_saturated_budget_preserves_one_replacement_until_all_tiers_are_terminal() {
    let layout = TextureLayout::new(256, 256).unwrap();
    let full = layout.byte_len();
    let last = layout.mip_count() - 1;
    let select = |mip, gpu| admit(layout, mip, gpu, limits(u64::MAX, 8192)).map(|a| a.mip);

    // At exactly the full chain size, mip 0 would leave no room to replace it.
    assert_eq!(select(0, capacity(full, full, false)), Some(1));
    let budget = full + MAX_TERMINAL_BYTES;
    assert_eq!(select(0, capacity(budget, budget, false)), Some(0));
    // The old full chain stays bound. Only the 4-byte terminal tier can start.
    assert_eq!(
        select(1, capacity(MAX_TERMINAL_BYTES, budget, false)),
        Some(last)
    );
    // Another ID may not consume the only replacement space while mip 0 lives.
    assert_eq!(select(last, capacity(4, 4, true)), None);
    // All-terminal textures can fill the budget (including the last 4 bytes).
    assert_eq!(select(0, capacity(4, 4, false)), Some(last));
    assert_eq!(select(0, capacity(3, 3, false)), None);
}

#[test]
fn tail_image_owns_exact_non_square_mips_and_both_views_choose_finer_level() {
    let layout = TextureLayout::new(255, 127).unwrap();
    let tail = layout.tail(2).unwrap();
    let bytes = vec![42; (tail.range.end - tail.range.start) as usize];
    let image = super::tail::image_from_tail(&tail, bytes.clone());
    assert_eq!(image.data.as_deref(), Some(bytes.as_slice()));
    assert_eq!(
        (
            image.width(),
            image.height(),
            image.texture_descriptor.mip_level_count
        ),
        (63, 31, tail.mip_count)
    );
    assert_eq!(image.asset_usage, RenderAssetUsages::RENDER_WORLD);
    assert!(
        !image
            .texture_descriptor
            .usage
            .contains(bevy::render::render_resource::TextureUsages::COPY_DST)
    );
    let mut demand = Demand::default();
    demand.add(true, 30, 3);
    demand.add(false, 120, 1);
    demand.add(true, 15, 4);
    assert_eq!(
        (demand.main, demand.portal, demand.requested()),
        (Some(3), Some(1), Some(1))
    );
}

fn scheduler(
    read_ahead: bool,
    gpu_bytes: u64,
    required: &[u32],
) -> (tempfile::TempDir, TextureStream) {
    let requests: Vec<_> = required
        .iter()
        .map(|&mip| (TextureFormat::BaseColorSrgb, mip))
        .collect();
    scheduler_with_formats(read_ahead, gpu_bytes, &requests)
}

fn scheduler_with_formats(
    read_ahead: bool,
    gpu_bytes: u64,
    requests: &[(TextureFormat, u32)],
) -> (tempfile::TempDir, TextureStream) {
    scheduler_with_size(read_ahead, gpu_bytes, requests, 4)
}

fn scheduler_with_size(
    read_ahead: bool,
    gpu_bytes: u64,
    requests: &[(TextureFormat, u32)],
    size: u32,
) -> (tempfile::TempDir, TextureStream) {
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
    let dir = tempfile::tempdir().unwrap();
    let assets: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(slot, &(format, _))| {
            let key = format!("texture-{slot}");
            let asset = TextureAsset {
                id: key.clone(),
                format,
                key,
                width: size,
                height: size,
            };
            let bytes = asset.layout().unwrap().byte_len();
            fs::write(
                dir.path().join(&asset.key),
                vec![slot as u8; bytes as usize],
            )
            .unwrap();
            asset
        })
        .collect();
    let vfs = Vfs::new(vec![mundus_vfs::Mount::loose(dir.path()).unwrap()]);
    let mut stream = TextureStream::new(
        Arc::new(vfs),
        &assets,
        Budgets {
            gpu_bytes,
            read_bytes: TextureLayout::new(size, size).unwrap().byte_len(),
        },
        read_ahead,
        Duration::ZERO,
        None,
    )
    .unwrap();
    stream.device_dimension = 4096;
    for (slot, &(_, mip)) in requests.iter().enumerate() {
        stream.demands.entry(slot).or_default().add(true, 4, mip);
    }
    (dir, stream)
}

#[test]
fn typed_tails_bind_their_own_roles_and_revert_under_release() {
    use bevy::render::render_resource::TextureFormat as GpuFormat;

    let (_dir, mut textures) = scheduler_with_formats(
        false,
        512,
        &[
            (TextureFormat::BaseColorSrgb, 0),
            (TextureFormat::NormalXy, 1),
            (TextureFormat::MetallicRoughness, 1),
        ],
    );
    let mut images = Assets::<Image>::default();
    for (slot, bytes, format) in [
        (0, 84, GpuFormat::Rgba8UnormSrgb),
        (1, 10, GpuFormat::Rg8Unorm),
        (2, 20, GpuFormat::Rgba8Unorm),
    ] {
        textures.schedule();
        await_read(&textures);
        textures.poll_jobs(&mut images, None).unwrap();
        let upload = textures.uploads.values_mut().next().unwrap();
        assert_eq!((upload.tier.slot, upload.tier.bytes), (slot, bytes));
        let image = images.get(&upload.stage.image).unwrap();
        assert_eq!(image.texture_descriptor.format, format);
        assert_eq!(image.data, Some(vec![slot as u8; bytes as usize]));
        upload.stage.confirmed = Some(TextureId::new());
        textures.poll_jobs(&mut images, None).unwrap();
    }
    assert_eq!(textures.reserved(), 114);
    assert_eq!(textures.shadow_tails().count(), 1);
    let mut stream = Stream::new(textures.vfs.clone(), Duration::ZERO);
    let mut materials = Assets::<StandardMaterial>::default();
    let material = stream.forest_material(
        [1.0; 3],
        mundus_world::BaseAlpha::default(),
        MaterialTextures::new([Some(0), Some(1), Some(2)]),
        &textures,
        &mut materials,
    );
    let normal = textures.confirmed_tail(1).unwrap().0;
    let color = textures.confirmed_tail(0).unwrap().0;
    let metallic_roughness = textures.confirmed_tail(2).unwrap().0;
    let m = materials.get(&material).unwrap();
    assert_eq!(m.base_color_texture.as_ref().unwrap().id(), color);
    assert_eq!(m.normal_map_texture.as_ref().unwrap().id(), normal);
    assert_eq!(
        m.metallic_roughness_texture.as_ref().unwrap().id(),
        metallic_roughness
    );
    assert_eq!((m.metallic, m.perceptual_roughness), (1.0, 1.0));

    textures.demands.remove(&1);
    textures.demands.remove(&2);
    textures.evict_unrequested(None, None, None);
    textures.bind(&mut stream, "room", &mut materials);
    let m = materials.get(&material).unwrap();
    assert_eq!(m.base_color_texture.as_ref().unwrap().id(), color);
    assert!(m.normal_map_texture.is_none());
    assert!(m.metallic_roughness_texture.is_none());
    assert_eq!((m.metallic, m.perceptual_roughness), (0.0, 0.85));
}

#[test]
fn replaced_texture_key_rejects_resident_and_inflight_backing() {
    let (dir, mut textures) = scheduler(false, 512, &[1]);
    let mut images = Assets::<Image>::default();
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    textures.uploads.get_mut(&0).unwrap().stage.confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let old = textures.confirmed_tail(0).unwrap().0;

    textures.demands.insert(0, Demand::default());
    textures.demands.get_mut(&0).unwrap().add(true, 4, 0);
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let old_upload = textures.uploads.get_mut(&0).unwrap();
    let pending = old_upload.stage.image.id();
    old_upload.stage.confirmed = Some(TextureId::new());

    let len = textures.metadata[0].layout.byte_len() as usize;
    fs::write(dir.path().join("texture-0"), vec![113; len]).unwrap();
    textures.invalidate_source(0);
    assert!(textures.confirmed_tail(0).is_none());
    textures.poll_jobs(&mut images, None).unwrap();
    assert!(textures.confirmed_tail(0).is_none());
    assert!(textures.standby.first_mip(0).is_none());
    assert!(textures.retired.iter().any(|tail| tail.image == old));
    assert!(textures.retired.iter().any(|tail| tail.image == pending));

    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let upload = textures.uploads.get_mut(&0).unwrap();
    assert_eq!(
        images.get(&upload.stage.image).unwrap().data.as_deref(),
        Some(vec![113; len].as_slice())
    );
    upload.stage.confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let current = textures.confirmed_tail(0).unwrap().0;
    assert_ne!(current, old);
    assert_ne!(current, pending);
}

#[test]
fn authored_shadow_mask_recognizes_only_its_streamed_base_color_binding() {
    let (_dir, mut textures) = scheduler(false, 112, &[1]);
    let mut stream = Stream::new(textures.vfs.clone(), Duration::ZERO);
    let mut materials = Assets::default();
    let recipe = MaterialTextures::new([Some(0), None, None]);
    let material = stream.forest_material(
        [1.; 3],
        mundus_world::BaseAlpha::Mask { cutoff: 0.45 },
        recipe,
        &textures,
        &mut materials,
    );
    let fallback = materials
        .get(&material)
        .unwrap()
        .base_color_texture
        .as_ref()
        .unwrap()
        .id();
    assert_eq!(fallback, AssetId::default());
    let mut images = Assets::default();
    images.insert(fallback, Image::default()).unwrap();
    let white = textures.white_base_color_placeholder_current(&images);
    assert_eq!(
        textures.shadow_mask_binding(0, fallback, white),
        Ok(ForestCanopyMaskBinding::WhitePlaceholder)
    );
    assert_eq!(
        textures.shadow_mask_binding(1, fallback, white),
        Err(ShadowMaskBindingError::Foreign)
    );

    let foreign = images.add(Image::default()).id();
    assert_eq!(
        textures.shadow_mask_binding(0, foreign, white),
        Err(ShadowMaskBindingError::Foreign)
    );
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let staging = textures.uploads[&0].stage.image.id();
    assert_eq!(
        textures.shadow_mask_binding(0, staging, white),
        Ok(ForestCanopyMaskBinding::Pending)
    );
    assert_eq!(
        textures.shadow_mask_binding(0, fallback, white),
        Ok(ForestCanopyMaskBinding::WhitePlaceholder)
    );
    textures.uploads.get_mut(&0).unwrap().stage.confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let (image, texture, _) = textures.confirmed_tail(0).unwrap();
    textures.bind_forest_material(recipe, material.id(), &mut materials);
    assert_eq!(
        materials
            .get(&material)
            .unwrap()
            .base_color_texture
            .as_ref()
            .unwrap()
            .id(),
        image
    );
    assert_eq!(
        textures.shadow_mask_binding(0, image, white),
        Ok(ForestCanopyMaskBinding::Authored { image, texture })
    );
    assert_eq!(
        textures.shadow_mask_binding(0, fallback, white),
        Err(ShadowMaskBindingError::Foreign)
    );

    textures.taint_authored_image(image);
    assert_eq!(
        textures.shadow_mask_binding(0, image, white),
        Err(ShadowMaskBindingError::Tainted)
    );
    textures.demands.clear();
    textures.evict_unrequested(None, None, None);
    textures.bind_forest_material(recipe, material.id(), &mut materials);
    let rebound = materials
        .get(&material)
        .unwrap()
        .base_color_texture
        .as_ref()
        .unwrap()
        .id();
    assert_eq!(rebound, fallback);
    assert_eq!(
        textures.shadow_mask_binding(0, image, white),
        Err(ShadowMaskBindingError::Foreign)
    );
    assert_eq!(
        textures.shadow_mask_binding(0, rebound, white),
        Ok(ForestCanopyMaskBinding::WhitePlaceholder)
    );
}

#[test]
fn canopy_white_placeholder_proof_rejects_changed_and_replaced_default_images() {
    let (_dir, mut textures) = scheduler(false, 112, &[1]);
    let mut images = Assets::default();
    let fallback = AssetId::default();
    assert!(!textures.white_base_color_placeholder_current(&images));
    images.insert(fallback, Image::transparent()).unwrap();
    assert!(!textures.white_base_color_placeholder_current(&images));

    images.insert(fallback, Image::default()).unwrap();
    assert!(textures.white_base_color_placeholder_current(&images));
    textures.taint_authored_image(fallback);
    let white = textures.white_base_color_placeholder_current(&images);
    assert_eq!(
        textures.shadow_mask_binding(0, fallback, white),
        Err(ShadowMaskBindingError::UntrustedPlaceholder)
    );
}

fn await_read(stream: &TextureStream) {
    assert_eq!(stream.reads.len(), 1);
    await_read_slot(stream, *stream.reads.first_key_value().unwrap().0);
}

fn await_read_slot(stream: &TextureStream, slot: usize) {
    let task = &stream.reads[&slot].stage;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !task.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn late_staging_discards_reads_after_placement_demand_is_withdrawn() {
    let (_dir, mut textures) = scheduler(true, 192, &[0]);
    let mut projected = PlacementDemand::default();
    projected.textures.entry(0).or_default().main = Some(4);
    textures.apply_placement_demand(&projected, None);
    textures.schedule();
    await_read(&textures);

    // Forest fallback can change the projected demand after TextureStream::update.
    projected.textures.clear();
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    assert!(textures.demands.is_empty());

    let mut app = App::new();
    app.insert_resource(textures)
        .init_resource::<Assets<Image>>()
        .add_systems(PostUpdate, stage_completed_reads);
    app.update();

    let textures = app.world().resource::<TextureStream>();
    assert!(textures.reads.is_empty());
    assert!(textures.uploads.is_empty());
    assert!(app.world().resource::<Assets<Image>>().is_empty());
}

#[test]
fn forest_tail_demand_survives_stock_overlap_and_releases_on_handoff() {
    let (_dir, mut textures) = scheduler(false, 192, &[1]);
    let mut images = Assets::default();
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    textures
        .uploads
        .values_mut()
        .next()
        .unwrap()
        .stage
        .confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let current = textures.confirmed_tail(0);
    let floors = BTreeMap::from([(0, 2)]); // A 4-pixel-wide texture's current mip 1.
    let mut projected = PlacementDemand::default();
    let coarser = BTreeMap::from([(0, 1)]);
    for (source_pixels, preferred) in [
        (None, [Some(&floors), None]),
        (Some(1), [Some(&coarser), Some(&floors)]),
        (None, [None, Some(&floors)]),
        (Some(1), [Some(&floors), Some(&coarser)]),
    ] {
        projected.textures.clear();
        if let Some(pixels) = source_pixels {
            projected.textures.entry(0).or_default().main = Some(pixels);
        }
        textures.update_demand(&projected, preferred, None);
        textures.evict_unrequested(None, None, None);
        textures.schedule();
        assert_eq!(textures.demands[&0].requested(), Some(1));
        assert_eq!(textures.confirmed_tail(0), current);
        assert!(textures.settled());
    }
    projected.textures.entry(0).or_default().portal = Some(4);
    textures.update_demand(&projected, [None, Some(&floors)], None);
    assert_eq!(textures.demands[&0].requested(), Some(0));

    projected.textures.entry(0).or_default().portal = None;
    textures.update_demand(&projected, [None; 2], None);
    assert_eq!(textures.demands[&0].requested(), Some(2));
}

#[test]
fn texture_demand_deltas_preserve_mip_goals_across_source_handoffs() {
    let (_delta_dir, mut delta) = scheduler_with_size(
        false,
        2 * 1024 * 1024,
        &[(TextureFormat::BaseColorSrgb, 1); 7],
        256,
    );
    let (_full_dir, mut full) = scheduler_with_size(
        false,
        2 * 1024 * 1024,
        &[(TextureFormat::BaseColorSrgb, 1); 7],
        256,
    );
    let source_slots = BTreeMap::from([(7, BTreeSet::from([1])), (8, BTreeSet::from([1]))]);
    for stream in [&mut delta, &mut full] {
        stream.lod_texture_sources = index_lod_texture_sources(&source_slots);
        stream.lod_material_slots = Arc::new(source_slots.clone());
    }

    let pixels = crate::stream::ViewPixels::test_channels;
    let mut projected = PlacementDemand::default();
    projected.textures.insert(0, pixels(Some(256), None, None));
    projected
        .textures
        .insert(2, pixels(None, Some(64), Some(128)));
    projected.textures.insert(6, pixels(Some(16), None, None));
    projected.meshes.insert(7, pixels(Some(256), None, None));
    projected.meshes.insert(8, pixels(None, None, Some(64)));
    let first_floor = Arc::new(BTreeMap::from([(3, 256)]));
    let reflected_floor = Arc::new(BTreeMap::from([(4, 128)]));
    let first_refined = Arc::new(BTreeMap::from([(0, 256)]));
    let first_floors = [Some(first_floor), Some(reflected_floor.clone())];
    delta.update_demand(
        &projected,
        first_floors.each_ref().map(Option::as_deref),
        Some(&first_refined),
    );
    assert_eq!(delta.demands[&1].main, Some(1));
    assert_eq!(delta.demands[&2].portal, Some(2));
    assert_eq!(delta.demands[&0].main, Some(0));

    // The first mesh stops contributing. Keep the second mesh's reflected maximum.
    // Drop a direct slot and a forest floor, and add a replacement refinement/floor.
    projected.meshes.remove(&7);
    projected.textures.remove(&2);
    let main_floor = Arc::new(BTreeMap::from([(5, 128)]));
    let floors = [Some(&main_floor), Some(&reflected_floor)];
    let refined = Arc::new(BTreeMap::from([(5, 256)]));
    let old = AppliedPlacementDemand {
        revision: 1,
        floors: first_floors,
        refined_pixels: Some(first_refined),
    };
    let affected = old.changed_slots(&[2], &[7], &source_slots, floors, Some(&refined));
    assert_eq!(affected, BTreeSet::from([0, 1, 2, 3, 5]));
    delta.update_changed_demands(
        &projected,
        floors.map(|map| map.map(Arc::as_ref)),
        Some(&refined),
        affected,
    );
    full.update_demand(
        &projected,
        floors.map(|map| map.map(Arc::as_ref)),
        Some(&refined),
    );
    assert!(delta.demands == full.demands);
    assert_eq!(delta.demands[&0].main, Some(1));
    assert_eq!(delta.demands[&1].main, Some(2));
    assert_eq!(delta.demands[&4].main, Some(1));
    assert_eq!(delta.demands[&5].main, Some(1));
    assert!(!delta.demands.contains_key(&2));
    assert!(!delta.demands.contains_key(&3));
}

#[test]
fn directional_refinement_reuses_coverage_and_tracks_derived_textures() {
    let (_dir, mut textures) = scheduler_with_size(
        false,
        2 * 1024 * 1024,
        &[(TextureFormat::BaseColorSrgb, 1); 3],
        256,
    );
    assert_eq!(textures.metadata[0].coverage_mip(4), None);
    assert_eq!(textures.metadata[0].coverage_mip(1024), Some(1));
    Arc::make_mut(&mut textures.lod_material_slots).insert(7, BTreeSet::from([1]));
    textures.lod_texture_sources = index_lod_texture_sources(&textures.lod_material_slots);
    let sources = textures.refinement_sources();
    assert_eq!(sources.mesh_textures(7, 256).collect::<Vec<_>>(), [1]);
    assert_eq!(sources.mesh_textures(7, 4).next(), None);
    let forward = BTreeMap::from([(0, 256)]);
    let reverse = BTreeMap::from([(1, 256)]);
    let mut projected = PlacementDemand::default();
    projected.textures.entry(0).or_default().main = Some(1024);
    projected.textures.entry(2).or_default().main = Some(256);
    projected.meshes.entry(7).or_default().main = Some(256);
    let floors = BTreeMap::from([(2, 256)]);
    textures.update_demand(&projected, [Some(&floors), None], Some(&forward));
    assert_eq!(
        textures
            .demands
            .values()
            .map(|d| d.main)
            .collect::<Vec<_>>(),
        [Some(0), Some(1), Some(0)]
    );
    assert!(textures.demands[&1].surrounding_coverage);
    assert!(
        textures.work_priority(0, textures.demands[&0])
            < textures.work_priority(1, textures.demands[&1])
    );

    let mut images = Assets::default();
    confirm_next_texture(&mut textures, &mut images);
    let current = textures.confirmed_tail(0).unwrap();
    assert_eq!(current.2, 0);
    textures.update_demand(&projected, [Some(&floors), None], Some(&reverse));
    assert_eq!(
        textures
            .demands
            .values()
            .map(|d| d.main)
            .collect::<Vec<_>>(),
        [Some(1), Some(0), Some(0)]
    );
    assert!(textures.demands[&0].surrounding_coverage);
    assert!(!textures.demands[&1].surrounding_coverage);
    assert_eq!(textures.confirmed_tail(0), Some(current));
}

#[test]
fn dormant_alpha_edit_survives_confirmation_and_a_new_tail_restores_proof() {
    let (_dir, mut textures) = scheduler(false, 192, &[1]);
    let mut images = Assets::default();
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let old = textures.uploads.values().next().unwrap().stage.image.id();

    let mut app = App::new();
    app.insert_resource(textures)
        .add_message::<AssetEvent<Image>>()
        .add_systems(Update, track_authored_image_changes);
    app.world_mut()
        .write_message(AssetEvent::Modified { id: old });
    app.update();
    let mut textures = app.world_mut().resource_mut::<TextureStream>();
    textures
        .uploads
        .values_mut()
        .next()
        .unwrap()
        .stage
        .confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(textures.confirmed_tail(0).unwrap().0, old);
    assert!(textures.shadow_tail_bytes_tainted(0));

    textures.demands.get_mut(&0).unwrap().main = Some(0);
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert!(textures.shadow_tail_bytes_tainted(0));
    textures
        .uploads
        .values_mut()
        .next()
        .unwrap()
        .stage
        .confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let (current, _, mip) = textures.confirmed_tail(0).unwrap();
    assert_ne!(current, old);
    assert_eq!(mip, 0);
    assert!(!textures.shadow_tail_bytes_tainted(0));
}

#[test]
fn restored_mask_hold_preserves_only_a_granted_current_tail_and_yields_to_the_camera() {
    let (_dir, mut textures) = scheduler(false, 88, &[1, 0]);
    let mut images = Assets::default();
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    textures
        .uploads
        .values_mut()
        .next()
        .unwrap()
        .stage
        .confirmed = Some(TextureId::new());
    textures.poll_jobs(&mut images, None).unwrap();
    let current = textures.confirmed_tail(0).unwrap();
    let slots = BTreeSet::from([0]);
    let cap = |bytes| NonZeroU64::new(bytes).unwrap();

    textures.demands.clear();
    textures.evict_unrequested(Some((&slots, cap(20))), None, None);
    textures.schedule();
    assert_eq!(textures.confirmed_tail(0), Some(current));
    assert_eq!(textures.reserved(), 20);
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());

    textures.demands.entry(1).or_default().add(true, 4, 0);
    textures.schedule();
    assert!(textures.confirmed_tail(0).is_none());
    assert_eq!(textures.retired[0].image, current.0);
    assert_eq!(textures.reserved(), 20);
    assert!(textures.reads.is_empty());
    textures.retired.clear(); // GPU release acknowledgment.
    textures.schedule();
    assert_eq!(textures.reads.values().next().unwrap().tier.mip, 0);
    assert_eq!(textures.reserved(), 84);
}

#[test]
fn restored_mask_hold_rejects_a_missing_role_small_grant_revoked_source_or_taint() {
    for (roles, grant, taint) in [
        (Some(BTreeSet::from([1])), 20, false),
        (Some(BTreeSet::from([0])), 19, false),
        (None, 20, false),
        (Some(BTreeSet::from([0])), 20, true),
    ] {
        let (_dir, mut textures) = scheduler(false, 88, &[1]);
        let mut images = Assets::default();
        textures.schedule();
        await_read(&textures);
        textures.poll_jobs(&mut images, None).unwrap();
        textures
            .uploads
            .values_mut()
            .next()
            .unwrap()
            .stage
            .confirmed = Some(TextureId::new());
        textures.poll_jobs(&mut images, None).unwrap();
        let image = textures.confirmed_tail(0).unwrap().0;
        if taint {
            textures.taint_authored_image(image);
        }
        textures.demands.clear();
        textures.evict_unrequested(
            roles
                .as_ref()
                .map(|slots| (slots, NonZeroU64::new(grant).unwrap())),
            None,
            None,
        );
        assert!(textures.confirmed_tail(0).is_none());
        assert_eq!(textures.retired[0].image, image);
    }
}

fn confirm_next_texture(textures: &mut TextureStream, images: &mut Assets<Image>) {
    textures.schedule();
    await_read(textures);
    textures.poll_jobs(images, None).unwrap();
    observe_upload(textures);
    textures.poll_jobs(images, None).unwrap();
}

fn observe_upload(textures: &mut TextureStream) {
    let upload = textures.uploads.values_mut().next().unwrap();
    upload.stage.confirmed = Some(TextureId::new());
    if let Some(memory) = &mut upload.memory {
        drop(memory.confirm_upload(0, 0)); // Model submission completion.
    }
}

#[test]
fn managed_standby_rebinds_sufficient_typed_tails_without_new_io_or_memory() {
    let (_dir, textures) = scheduler_with_formats(
        false,
        512,
        &[
            (TextureFormat::BaseColorSrgb, 0),
            (TextureFormat::NormalXy, 1),
            (TextureFormat::MetallicRoughness, 1),
            (TextureFormat::BaseColorSrgb, 0),
        ],
    );
    let (account, _) = crate::memory::install(&mut App::new(), Default::default());
    let mut textures = textures.with_memory(account.clone());
    textures.demands.remove(&3);
    let mut images = Assets::default();
    for _ in 0..3 {
        confirm_next_texture(&mut textures, &mut images);
    }
    let color = textures.confirmed_tail(0).unwrap();
    let normal = textures.confirmed_tail(1).unwrap();
    let metallic_roughness = textures.confirmed_tail(2).unwrap();
    let mut stream = Stream::new(textures.vfs.clone(), Duration::ZERO);
    let mut materials = Assets::<StandardMaterial>::default();
    let material = stream.forest_material(
        [1.0; 3],
        mundus_world::BaseAlpha::default(),
        MaterialTextures::new([Some(0), Some(1), Some(2)]),
        &textures,
        &mut materials,
    );

    let mut projected = PlacementDemand::default();
    for (slot, pixels) in [(0, 4), (1, 4), (2, 2)] {
        projected.textures.entry(slot).or_default().main = Some(pixels);
    }
    textures.apply_placement_demand(&projected, None);
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(textures.confirmed_tail(1), Some(normal));
    observe_upload(&mut textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let fine = textures.confirmed_tail(1).unwrap();
    assert_eq!(fine.2, 0);
    assert_ne!(fine.0, normal.0);
    assert!(textures.standby.contains(1, 1));
    assert_eq!(textures.standby.bytes, 10);
    assert_eq!(textures.reserved(), 84 + 42 + 10 + 20);

    projected.textures.entry(3).or_default().main = Some(4);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.schedule();
    assert_eq!(textures.reads.values().next().unwrap().tier.slot, 3);
    let charge = (
        textures.reserved(),
        account.free(),
        account.host_headroom(0, false),
    );

    projected.textures.entry(1).or_default().main = Some(2);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    textures.bind(&mut stream, "room", &mut materials);
    assert_eq!(textures.confirmed_tail(1), Some(fine));
    assert!(textures.standby.contains(1, 1));
    assert_eq!(textures.reads.values().next().unwrap().tier.slot, 3);
    assert!(textures.uploads.is_empty());
    assert_eq!(
        charge,
        (
            textures.reserved(),
            account.free(),
            account.host_headroom(0, false)
        )
    );
    assert_eq!(
        materials
            .get(&material)
            .unwrap()
            .normal_map_texture
            .as_ref()
            .unwrap()
            .id(),
        fine.0
    );

    projected.textures.remove(&1);
    projected.textures.remove(&2);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.evict_unrequested(None, None, None);
    textures.bind(&mut stream, "room", &mut materials);
    assert_eq!(textures.active_images(1), [None, None]);
    assert_eq!(textures.confirmed_tail(2), None);
    assert!(!textures.released(1) && !textures.released(2));
    let m = materials.get(&material).unwrap();
    assert_eq!(m.base_color_texture.as_ref().unwrap().id(), color.0);
    assert!(m.normal_map_texture.is_none() && m.metallic_roughness_texture.is_none());
    assert_eq!((m.metallic, m.perceptual_roughness), (0.0, 0.85));

    // Both mips 0 and 1 satisfy a one-pixel request. Reuse the smaller tail.
    projected.textures.entry(1).or_default().main = Some(1);
    projected.textures.entry(2).or_default().main = Some(4); // Only mip 1 is cached.
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    assert_eq!(textures.confirmed_tail(1), Some(normal));
    assert_eq!(textures.confirmed_tail(2), None);
    projected.textures.entry(2).or_default().main = Some(2);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    textures.bind(&mut stream, "room", &mut materials);
    let m = materials.get(&material).unwrap();
    assert_eq!(m.base_color_texture.as_ref().unwrap().id(), color.0);
    assert_eq!(m.normal_map_texture.as_ref().unwrap().id(), normal.0);
    assert_eq!(
        m.metallic_roughness_texture.as_ref().unwrap().id(),
        metallic_roughness.0
    );
    assert_eq!((m.metallic, m.perceptual_roughness), (1.0, 1.0));
    assert_eq!(textures.shadow_tails().count(), 1);
    assert_eq!(
        charge,
        (
            textures.reserved(),
            account.free(),
            account.host_headroom(0, false)
        )
    );
    assert_eq!(textures.reads.values().next().unwrap().tier.slot, 3);
    assert!(textures.uploads.is_empty() && textures.retired.is_empty());
}

#[test]
fn withdrawing_denied_main_coverage_preserves_a_valid_texture_tail() {
    let (_dir, textures) = scheduler(false, 100, &[0, 0]);
    let (texture, mesh) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_streaming_bytes: NonZeroU64::new(100).unwrap(),
            ..Default::default()
        },
    );
    let mut textures = textures.with_memory(texture.clone());
    let mut images = Assets::default();
    let mut projected = PlacementDemand::default();
    projected.textures.entry(0).or_default().main = Some(4);
    textures.apply_placement_demand(&projected, None);
    confirm_next_texture(&mut textures, &mut images);
    let initial = textures.confirmed_tail(0).unwrap();
    assert_eq!(initial.2, 0);
    let _shared_use = mesh.reserve(16).unwrap();

    projected.textures.entry(1).or_default().main = Some(4);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.schedule();
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());
    assert!(texture.pressure() > 0, "the first main tail needs a broker claim");

    projected.textures.remove(&0);
    projected.textures.insert(
        1,
        crate::stream::ViewPixels::test_channels(None, Some(4), None),
    );
    projected.aggregate_revision += 1;
    // This is the normal texture update order, before schedule clears its old claim.
    textures.apply_placement_demand(&projected, None);
    assert!(textures.demands[&1].main.is_none());
    assert!(textures.demands[&1].portal.is_some());
    textures.evict_unrequested(None, None, None);
    textures.poll_jobs(&mut images, None).unwrap();
    textures.promote_reusable();
    textures.reclaim_memory();
    assert!(textures.retired.is_empty(), "the denied main tail no longer needs space");
    assert!(textures.standby.contains(0, 0));

    projected.textures.clear();
    projected.textures.entry(0).or_default().main = Some(4);
    projected.aggregate_revision += 1;
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    assert_eq!(textures.confirmed_tail(0), Some(initial));
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());
}

#[test]
fn standby_reclaim_preserves_the_lease_until_queue_completion() {
    let (_dir, textures) = scheduler(false, 300, &[0, 1]);
    let (texture, mesh) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_streaming_bytes: NonZeroU64::new(400).unwrap(),
            streaming_limit_bytes: NonZeroU64::new(300),
            ..Default::default()
        },
    );
    let mut textures = textures.with_memory(texture.clone());
    let mut images = Assets::default();
    for _ in 0..2 {
        confirm_next_texture(&mut textures, &mut images);
    }
    textures.demands.clear();
    textures.evict_unrequested(None, None, None);
    assert_eq!(textures.standby.bytes, 104);
    assert_eq!(textures.reserved(), 104);
    mesh.set_staged_coverage_need(Some((220, 0)));
    assert!(texture.pressure() > 0);
    textures.reclaim_memory();
    assert_eq!(textures.standby.bytes, 20);
    assert_eq!(textures.reserved(), 104);
    let retiring = textures.retired.pop().unwrap();
    assert_eq!((retiring.tier.slot, retiring.tier.bytes), (0, 84));

    let fence = Arc::new(AtomicBool::new(false));
    textures.release_fences.push(ReleaseFence {
        slots: vec![0],
        bytes: 84,
        done: fence.clone(),
    });
    assert_eq!(textures.reserved(), 104);
    assert!(!textures.released(0));
    assert!(mesh.reserve_coverage_staged(220, 0, 0).is_none());
    drop(retiring);
    fence.store(true, Ordering::Release);
    assert_eq!(textures.reserved(), 20);
    assert!(textures.released(0) && !textures.released(1));
    assert!(mesh.reserve_coverage_staged(220, 0, 0).is_some());

    textures.discard_unused(1);
    assert!(!textures.released(1));
    textures.retired.clear();
    assert!(textures.released(1));
}

#[test]
fn installed_materials_keep_offscreen_bindings_until_pressure_or_invalidation() {
    let (_dir, textures) = scheduler(false, 300, &[0, 1]);
    let (account, mesh) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_streaming_bytes: NonZeroU64::new(400).unwrap(),
            streaming_limit_bytes: NonZeroU64::new(300),
            ..Default::default()
        },
    );
    let mut textures = textures.with_memory(account);
    let mut images = Assets::default();
    for _ in 0..2 {
        confirm_next_texture(&mut textures, &mut images);
    }
    let first = textures.confirmed_tail(0).unwrap();
    let second = textures.confirmed_tail(1).unwrap();
    let mut stream = Stream::new(textures.vfs.clone(), Duration::ZERO);
    let mut materials = Assets::<StandardMaterial>::default();
    let recipe = MaterialTextures::new([Some(0), None, None]);
    let forest_material = stream.forest_material(
        [1.0; 3],
        mundus_world::BaseAlpha::default(),
        recipe,
        &textures,
        &mut materials,
    );
    let portal_material = materials.add(StandardMaterial::default());
    textures.bindings.by_slot.insert(
        1,
        vec![MaterialBinding {
            main: false,
            role: TextureFormat::BaseColorSrgb,
            material: portal_material.id(),
        }],
    );

    textures.demands.clear();
    textures.evict_unrequested(None, None, Some(&stream));
    assert_eq!(textures.held_textures.bytes, 104);
    assert_eq!(textures.standby.bytes, 0);
    assert_eq!(textures.confirmed_tail(0), Some(first));
    assert_eq!(textures.confirmed_tail(1), Some(second));
    assert_eq!(
        material_image(
            materials.get(&forest_material).unwrap(),
            TextureFormat::BaseColorSrgb
        )
        .unwrap()
        .id(),
        first.0
    );

    textures.demands.entry(1).or_default().add(true, 4, 1);
    textures.evict_unrequested(None, None, Some(&stream));
    textures.schedule();
    assert!(textures.settled());
    assert_eq!(textures.confirmed_tail(1), Some(second));

    mesh.set_staged_coverage_need(Some((220, 0)));
    textures.reclaim_memory();
    assert_eq!(textures.confirmed_tail(0), None);
    assert_eq!(textures.held_textures.bytes, 0);
    assert_eq!(textures.retired[0].image, first.0);
    assert!(textures.bindings.dirty.contains(&0));
    assert_eq!(textures.reserved(), 104);

    textures.taint_authored_image(second.0);
    textures.demands.clear();
    textures.evict_unrequested(None, None, Some(&stream));
    assert_eq!(textures.confirmed_tail(1), None);
    assert_eq!(textures.retired[1].image, second.0);
}

#[test]
fn an_admitted_fallback_reuses_only_its_exact_cached_mip() {
    let (_dir, textures) = scheduler(false, 192, &[1]);
    let (account, _) = crate::memory::install(&mut App::new(), Default::default());
    let mut textures = textures.with_memory(account);
    let mut images = Assets::default();
    confirm_next_texture(&mut textures, &mut images);
    let coarse = textures.confirmed_tail(0).unwrap();
    textures.demands.clear();
    textures.evict_unrequested(None, None, None);
    let mut projected = PlacementDemand::default();
    projected.textures.entry(0).or_default().main = Some(4);
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    assert!(textures.confirmed_tail(0).is_none());
    textures.device_dimension = 2;
    textures.schedule();
    assert_eq!(textures.confirmed_tail(0), Some(coarse));
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());
    assert_eq!(textures.reserved(), 20);
}

#[test]
fn modifying_an_unbound_image_revokes_exact_reuse() {
    let (_dir, textures) = scheduler(true, 192, &[1]);
    let (account, _) = crate::memory::install(&mut App::new(), Default::default());
    let mut textures = textures.with_memory(account);
    let mut images = Assets::default();
    confirm_next_texture(&mut textures, &mut images);
    let old = textures.confirmed_tail(0).unwrap().0;
    textures.demands.clear();
    textures.evict_unrequested(None, None, None);
    assert!(textures.standby.contains(0, 1));

    let mut app = App::new();
    app.insert_resource(textures)
        .add_message::<AssetEvent<Image>>()
        .add_systems(Update, track_authored_image_changes);
    app.world_mut()
        .write_message(AssetEvent::Modified { id: old });
    app.update();
    let mut textures = app.world_mut().resource_mut::<TextureStream>();
    assert!(!textures.standby.contains(0, 1));
    assert_eq!(textures.retired[0].image, old);
    let mut projected = PlacementDemand::default();
    projected.textures.entry(0).or_default().main = Some(2);
    textures.apply_placement_demand(&projected, None);
    textures.promote_reusable();
    assert_eq!(textures.confirmed_tail(0), None);
    confirm_next_texture(&mut textures, &mut images);
    assert_ne!(textures.confirmed_tail(0).unwrap().0, old);
}

#[test]
fn host_staging_limits_the_selected_tail_until_the_upload_fence() {
    let (_dir, textures) = scheduler(false, 300, &[0; 2]);
    let (account, _) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_host_bytes: NonZeroU64::new(1000).unwrap(),
            ..Default::default()
        },
    );
    let mut textures = textures.with_memory(account.clone());
    let mut images = Assets::default();
    textures.schedule();
    let read = textures.reads.values().next().unwrap();
    assert_eq!((read.tier.slot, read.tier.mip), (0, 1));
    // The 2x2 tail has 20 source bytes, 20 resident bytes, and three upload
    // rows of 256 bytes. Startup's combined fallback counts both domains.
    assert_eq!(account.host_headroom(0, false), 1000 - 788 - 20);
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(account.host_headroom(0, false), 1000 - 788 - 20);
    let upload = textures.uploads.values_mut().next().unwrap();
    upload.stage.confirmed = Some(TextureId::new());
    let upload_staging = upload
        .memory
        .as_mut()
        .unwrap()
        .confirm_upload(0, 0)
        .unwrap();
    assert_eq!(account.host_headroom(0, false), 1000 - 768 - 20);
    textures.poll_jobs(&mut images, None).unwrap();

    textures.schedule();
    assert!(textures.reads.is_empty()); // Even the terminal tail needs 260 bytes.
    drop(upload_staging);
    assert_eq!(account.host_headroom(0, false), 1000 - 20);
    textures.schedule();
    let read = textures.reads.values().next().unwrap();
    assert_eq!((read.tier.slot, read.tier.mip), (1, 1));
}

#[test]
fn active_pressure_replacement_preserves_the_incumbent_until_current_authored_upload() {
    let (_dir, textures) = scheduler(false, 300, &[0; 3]);
    let (texture, mesh) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_streaming_bytes: NonZeroU64::new(400).unwrap(),
            streaming_limit_bytes: NonZeroU64::new(300),
            ..Default::default()
        },
    );
    let mut textures = textures.with_memory(texture);
    let mut images = Assets::default();
    for _ in 0..3 {
        confirm_next_texture(&mut textures, &mut images);
    }
    textures.demands.insert(
        1,
        Demand {
            portal: Some(0),
            pixels: 4,
            ..default()
        },
    );
    textures.demands.insert(
        2,
        Demand {
            portal: Some(0),
            pixels: 2,
            ..default()
        },
    );
    let original = textures.confirmed_tail(2).unwrap();
    assert_eq!(textures.reserved(), 252);
    mesh.set_staged_coverage_need(Some((112, 0))); // 64 bytes of unmet reclaim.

    textures.schedule();
    let request = textures.reads.values().next().unwrap();
    assert_eq!((request.tier.slot, request.tier.mip), (2, 1));
    assert_eq!(textures.confirmed_tail(2), Some(original));
    assert_eq!(textures.reserved(), 272);
    textures.demand_room = Some((Entity::PLACEHOLDER, 1));
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert!(textures.uploads.is_empty());
    assert_eq!(textures.confirmed_tail(2), Some(original));
    assert_eq!(textures.reserved(), 252);

    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let modified = textures.uploads.values().next().unwrap().stage.image.id();
    textures.taint_authored_image(modified);
    observe_upload(&mut textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(textures.confirmed_tail(2), Some(original));
    assert_eq!(textures.retired[0].image, modified);
    assert_eq!(textures.reserved(), 272);
    textures.retired.clear(); // Model the image removal and queue completion.

    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(textures.confirmed_tail(2), Some(original));
    observe_upload(&mut textures);
    textures.poll_jobs(&mut images, None).unwrap();
    let current = textures.confirmed_tail(2).unwrap();
    assert_ne!(current.0, original.0);
    assert_eq!(current.2, 1);
    assert!(!textures.shadow_tail_bytes_tainted(2));
    assert_eq!(textures.retired[0].image, original.0);
    assert_eq!(textures.reserved(), 272);
    assert!(mesh.reserve_coverage_staged(112, 0, 0).is_none());
    textures.retired.clear(); // The incumbent's lease returns at this fence.
    textures.schedule();
    assert!(textures.reads.is_empty());
    let coverage = mesh.reserve_coverage_staged(112, 0, 0).unwrap();
    assert_eq!(textures.reserved(), 188);

    drop(coverage);
    textures.schedule();
    assert_eq!(textures.reads.values().next().unwrap().tier.mip, 0);
    assert_eq!(textures.confirmed_tail(2), Some(current));
}

fn select_texture_room(
    textures: &mut TextureStream,
    source: (Entity, u64, u64),
    bindings: impl IntoIterator<Item = (usize, AssetId<StandardMaterial>)>,
) {
    textures.room_textures.select(
        Some(source),
        bindings
            .into_iter()
            .map(|(slot, material)| (slot, true, material)),
        &mut textures.resident,
    );
}

fn retain_at<'a>(
    seconds: u64,
    materials: &'a Assets<StandardMaterial>,
    retained_bytes: u64,
) -> Option<RetentionFrame<'a>> {
    Some(RetentionFrame {
        settings: TextureRetention {
            recent_ms: 10_000,
            retained_bytes,
            color_baseline_max_edge: 2,
        },
        now: Duration::from_secs(seconds),
        materials,
    })
}

#[test]
fn ordinary_texture_cut_preserves_exact_ids_without_synthetic_demand_or_reads() {
    let (_dir, mut textures) = scheduler(true, 200, &[0]);
    let mut images = Assets::default();
    let mut materials = Assets::default();
    let material = materials.add(StandardMaterial::default());
    let room = World::new().spawn_empty().id();
    select_texture_room(&mut textures, (room, 0, 0), [(0, material.id())]);
    confirm_next_texture(&mut textures, &mut images);
    textures.mark_current_textures(Duration::ZERO);
    let original = textures.confirmed_tail(0).unwrap();
    textures.demands.clear();

    textures.evict_unrequested(None, retain_at(8, &materials, 84), None);
    textures.schedule();
    assert!(textures.demands.is_empty());
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());
    assert_eq!(textures.confirmed_tail(0), Some(original));
    assert_eq!(textures.reserved(), 84);

    textures.demands.entry(0).or_default().add(true, 4, 0);
    textures.evict_unrequested(None, retain_at(8, &materials, 84), None);
    textures.mark_current_textures(Duration::from_secs(8));
    textures.schedule();
    assert_eq!(textures.confirmed_tail(0), Some(original));
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());

    textures.demands.clear();
    textures.evict_unrequested(None, retain_at(17, &materials, 84), None);
    assert_eq!(textures.confirmed_tail(0), Some(original));
    textures.evict_unrequested(None, retain_at(18, &materials, 84), None);
    assert!(textures.confirmed_tail(0).is_none());
    assert_eq!(textures.retired[0].image, original.0);
    textures.schedule();
    assert!(textures.reads.is_empty());
}

#[test]
fn ordinary_texture_pressure_releases_coldest_and_waits_for_the_physical_grant() {
    let (_dir, mut textures) = scheduler(false, 112, &[1, 1, 0]);
    let mut images = Assets::default();
    let mut materials = Assets::default();
    let material = materials.add(StandardMaterial::default());
    let room = World::new().spawn_empty().id();
    select_texture_room(
        &mut textures,
        (room, 0, 0),
        [(0, material.id()), (1, material.id())],
    );
    confirm_next_texture(&mut textures, &mut images);
    textures.mark_current_textures(Duration::ZERO);
    confirm_next_texture(&mut textures, &mut images);
    textures.demands.remove(&0);
    textures.mark_current_textures(Duration::from_secs(9));
    let recent = textures.confirmed_tail(1).unwrap();
    textures.demands.remove(&1);
    textures.evict_unrequested(None, retain_at(10, &materials, 40), None);

    textures.schedule();
    assert!(textures.confirmed_tail(0).is_none());
    assert_eq!(textures.confirmed_tail(1), Some(recent));
    assert_eq!(textures.reserved(), 40);
    for _ in 0..ORDINARY_PRESSURE_ACK_FRAMES {
        textures.frame += 1;
        textures.schedule();
        assert!(textures.reads.is_empty());
    }
    textures.retired.clear(); // The renderer acknowledged the release.
    textures.frame += 1;
    textures.schedule();
    assert_eq!(textures.reads.values().next().unwrap().tier.mip, 0);
    assert_eq!(textures.reserved(), 104);
}

#[test]
fn ordinary_texture_pressure_advances_camera_reads_if_an_external_handle_keeps_the_image() {
    let (_dir, mut textures) = scheduler(false, 88, &[1, 0, 2]);
    let mut images = Assets::default();
    let mut materials = Assets::default();
    let material = materials.add(StandardMaterial::default());
    let room = World::new().spawn_empty().id();
    select_texture_room(&mut textures, (room, 0, 0), [(0, material.id())]);
    confirm_next_texture(&mut textures, &mut images);
    textures.mark_current_textures(Duration::ZERO);
    let external = textures.resident[&0].image.clone();
    textures.demands.remove(&0);
    textures.evict_unrequested(None, retain_at(1, &materials, 20), None);

    textures.schedule();
    assert!(textures.reads.is_empty());
    assert_eq!(textures.retired[0].image, external.id());
    assert_eq!(textures.reserved(), 20);
    textures.frame += ORDINARY_PRESSURE_ACK_FRAMES + 1;

    textures.schedule();
    let first = &textures.reads.values().next().unwrap().tier;
    assert_eq!((first.slot, first.mip), (1, 1));
    confirm_next_texture(&mut textures, &mut images);
    textures.schedule();
    let next = &textures.reads.values().next().unwrap().tier;
    assert_eq!((next.slot, next.mip), (2, 2));
    assert_eq!(textures.retired[0].image, external.id());
    assert_eq!(textures.reserved(), 44);
}

#[test]
fn ordinary_texture_baseline_requires_current_opaque_role_and_source_bytes() {
    for (changed_alpha, masked_alias, changed_room, changed_bytes) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        let (_dir, mut textures) = scheduler(false, 112, &[1]);
        let mut images = Assets::default();
        let mut materials = Assets::default();
        let material = materials.add(StandardMaterial::default());
        let room = World::new().spawn_empty().id();
        select_texture_room(&mut textures, (room, 0, 0), [(0, material.id())]);
        confirm_next_texture(&mut textures, &mut images);
        textures.mark_current_textures(Duration::ZERO);
        let original = textures.confirmed_tail(0).unwrap();
        textures.demands.clear();
        if changed_alpha {
            materials.get_mut(&material).unwrap().alpha_mode = AlphaMode::Mask(0.45);
        }
        if masked_alias {
            let mask = materials.add(StandardMaterial {
                alpha_mode: AlphaMode::Mask(0.45),
                ..default()
            });
            textures.room_textures.select(
                Some((room, 0, 1)),
                [(0, true, material.id()), (0, false, mask.id())],
                &mut textures.resident,
            );
        }
        if changed_room {
            select_texture_room(&mut textures, (room, 1, 1), [(0, material.id())]);
        }
        if changed_bytes {
            textures.taint_authored_image(original.0);
        }
        textures.evict_unrequested(None, retain_at(10, &materials, 20), None);
        textures.schedule();
        let expected = !(changed_alpha || masked_alias || changed_room || changed_bytes);
        assert_eq!(textures.confirmed_tail(0), expected.then_some(original));
        assert!(textures.reads.is_empty() && textures.uploads.is_empty());
    }
}

#[test]
fn independent_upload_transfers_its_reservation_before_older_acknowledgement() {
    let (_dir, mut stream) = scheduler(true, 192, &[1, 0, 0]);
    let deferred = stream.demands.split_off(&1);
    let mut images = Assets::default();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.uploads.values_mut().next().unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.reserved(), 20);
    let (_, resident) = stream.shadow_tails().next().unwrap();
    assert_eq!(resident.base_mip, 1);
    assert_eq!(resident.tail.range, 64..84);
    assert_eq!(resident.digest, blake3::hash(&[0; 20]));

    stream.demands.get_mut(&0).unwrap().main = Some(0);
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.demands.extend(deferred);
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.uploads.len(), 2);
    assert!(stream.reads.is_empty());
    let first = stream.uploads[&0].stage.image.id();
    let second = stream.uploads[&1].stage.image.id();
    assert_eq!(
        stream.active_images(0),
        [stream.confirmed_tail(0).map(|a| a.0), Some(first)]
    );
    assert_eq!(stream.active_images(1), [None, Some(second)]);
    assert_eq!(stream.reserved(), 20 + 84 + 84);
    assert_eq!(stream.resident[&0].tier.mip, 1);
    let second_gpu = TextureId::new();
    stream.uploads.get_mut(&1).unwrap().stage.confirmed = Some(second_gpu);
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.confirmed_tail(1), Some((second, second_gpu, 0)));
    assert_eq!(stream.resident[&0].tier.mip, 1);
    assert!(!stream.settled());
    let first_gpu = TextureId::new();
    stream.uploads.get_mut(&0).unwrap().stage.confirmed = Some(first_gpu);
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.confirmed_tail(0), Some((first, first_gpu, 0)));
    assert_eq!(stream.retired[0].tier.bytes, 20);
    assert_eq!(stream.reserved(), 188);
    assert!(!stream.settled());
    stream.retired.clear(); // Simulate the retired GPU image disappearing.
    assert!(stream.settled());
    assert_eq!(stream.reserved(), 168);
}

#[test]
fn bounded_reads_overlap_a_slow_peer_and_staging_keeps_typed_images_exact() {
    use TextureFormat::{BaseColorSrgb, MetallicRoughness, NormalXy};
    use bevy::render::render_resource::TextureFormat as GpuFormat;
    let (_dir, mut stream) = scheduler_with_formats(
        true,
        1024,
        &[(BaseColorSrgb, 0), (NormalXy, 0), (MetallicRoughness, 0)],
    );
    let deferred = stream.demands.split_off(&1);
    let mut images = Assets::default();
    stream.schedule();
    await_read_slot(&stream, 0);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.demands.insert(1, deferred[&1]);
    stream.schedule();
    stream.reads.get_mut(&1).unwrap().stage = IoTaskPool::get().spawn(std::future::pending());
    stream.demands.insert(2, deferred[&2]);
    stream.schedule();
    assert_eq!(stream.reads.keys().copied().collect::<Vec<_>>(), [1, 2]);
    await_read_slot(&stream, 2);
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.uploads.keys().copied().collect::<Vec<_>>(), [0, 2]);
    assert_eq!(stream.reserved(), 84 + 42 + 84);
    let mr = stream.uploads[&2].stage.image.id();
    assert_eq!(
        images.get(mr).unwrap().texture_descriptor.format,
        GpuFormat::Rgba8Unorm
    );
    assert_eq!(images.get(mr).unwrap().data, Some(vec![2; 84]));

    stream.reads.get_mut(&1).unwrap().stage = IoTaskPool::get().spawn(async {
        let read = RangeRead {
            bytes: vec![1; 42],
            payload_bytes_read: 42,
        };
        Ok(TailRead {
            completed_at: None,
            digest: blake3::hash(&read.bytes),
            read,
        })
    });
    await_read_slot(&stream, 1);
    stream.poll_jobs(&mut images, None).unwrap();
    let normal = stream.uploads[&1].stage.image.id();
    assert_eq!(
        images.get(normal).unwrap().texture_descriptor.format,
        GpuFormat::Rg8Unorm
    );
    assert_eq!(images.get(normal).unwrap().data, Some(vec![1; 42]));
    stream.uploads.get_mut(&2).unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.confirmed_tail(2).unwrap().0, mr);
    assert_eq!(stream.uploads.keys().copied().collect::<Vec<_>>(), [0, 1]);
}

#[test]
fn one_update_dispatches_and_stages_a_batch_of_missing_main_base_colors() {
    let (_dir, mut stream) = scheduler_with_formats(
        true,
        512,
        &[
            (TextureFormat::NormalXy, 0),
            (TextureFormat::BaseColorSrgb, 0),
            (TextureFormat::BaseColorSrgb, 0),
        ],
    );
    stream.budgets.read_bytes = 168;
    stream.demands.get_mut(&0).unwrap().pixels = 100;
    stream.schedule();
    assert_eq!(stream.reads.keys().copied().collect::<Vec<_>>(), [1, 2]);
    assert_eq!(stream.reserved(), 168);
    await_read_slot(&stream, 1);
    await_read_slot(&stream, 2);
    stream.poll_jobs(&mut Assets::default(), None).unwrap();
    assert!(stream.reads.is_empty());
    assert_eq!(stream.uploads.keys().copied().collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn minimum_main_coverage_progresses_while_a_portal_upload_waits() {
    let (_dir, mut stream) = scheduler(true, 300, &[0; 3]);
    let (account, mesh) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            fallback_streaming_bytes: NonZeroU64::new(300).unwrap(),
            ..Default::default()
        },
    );
    stream.memory = Some(account.clone());
    let main = stream.demands.remove(&1).unwrap();
    let portal = Demand {
        portal: Some(0),
        pixels: 4,
        ..default()
    };
    stream.demands.clear();
    stream.demands.insert(0, portal);
    let mut images = Assets::default();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();

    let _shared_use = mesh.reserve(210).unwrap();
    assert_eq!(account.coverage_free(), 6);
    stream.demands.insert(1, main);
    stream.demands.insert(2, portal);
    stream.schedule();
    assert_eq!(stream.reads[&1].tier.mip, 2);
    assert!(!stream.reads.contains_key(&2));
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.uploads.keys().copied().collect::<Vec<_>>(), [0, 1]);
    assert_eq!(stream.reserved(), 84 + 4);
    stream.uploads.get_mut(&1).unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    assert_eq!(stream.confirmed_tail(1).unwrap().2, 2);
    assert!(stream.confirmed_tail(0).is_none());
}

#[test]
fn speculation_never_skips_or_degrades_an_unfunded_first_candidate() {
    let (_dir, mut stream) = scheduler(true, 120, &[0, 0, 2]);
    let mut images = Assets::default();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.schedule();
    assert!(stream.reads.is_empty());
    assert!(stream.blocked.is_empty());
    stream.uploads.values_mut().next().unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    stream.schedule();
    let next = &stream.reads.values().next().unwrap().tier;
    assert_eq!((next.slot, next.mip), (1, 1)); // Normal saturated fallback.
}

#[test]
fn speculative_terminal_cannot_consume_a_pending_full_textures_only_spare() {
    let (_dir, mut stream) = scheduler(true, 88, &[0, 2]);
    let mut images = Assets::default();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.schedule();
    assert!(stream.reads.is_empty());
    assert!(stream.blocked.is_empty());
    assert_eq!(stream.reserved(), 84);
}

#[test]
fn sequential_control_waits_for_ack_with_enough_headroom() {
    let (_dir, mut stream) = scheduler(false, 512, &[0, 0]);
    let mut images = Assets::default();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.schedule();
    assert!(stream.reads.is_empty());
    assert_eq!(stream.reserved(), 84);
    stream.uploads.values_mut().next().unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    stream.schedule();
    assert_eq!(stream.reads.values().next().unwrap().tier.slot, 1);
}

#[test]
fn both_jobs_remain_stale_after_request_returns_until_real_release() {
    let (_dir, mut stream) = scheduler(true, 172, &[0, 0]);
    let mut images = Assets::default();
    let second = stream.demands.remove(&1).unwrap();
    stream.schedule();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    stream.demands.insert(1, second);
    stream.schedule();
    let (unblock, wait) = std::sync::mpsc::channel();
    stream.reads.values_mut().next().unwrap().stage = IoTaskPool::get().spawn(async move {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let read = RangeRead {
            bytes: vec![0; 84],
            payload_bytes_read: 84,
        };
        Ok(TailRead {
            completed_at: None,
            digest: blake3::hash(&read.bytes),
            read,
        })
    });
    let demands = std::mem::take(&mut stream.demands);
    stream.poll_jobs(&mut images, None).unwrap();
    for slot in 0..2 {
        assert!(!stream.released(slot));
    }
    stream.demands = demands;
    stream.poll_jobs(&mut images, None).unwrap();
    assert!(stream.uploads.values().next().unwrap().stale.is_some());
    assert!(stream.reads.values().next().unwrap().stale.is_some());
    assert_eq!(stream.reserved(), 168);
    unblock.send(()).unwrap();
    await_read(&stream);
    stream.poll_jobs(&mut images, None).unwrap();
    assert!(stream.reads.is_empty());
    assert_eq!(stream.reserved(), 84);
    stream.uploads.values_mut().next().unwrap().stage.confirmed = Some(TextureId::new());
    stream.poll_jobs(&mut images, None).unwrap();
    assert!(stream.resident.is_empty());
    assert!(stream.uploads.is_empty());
    assert_eq!(stream.reserved(), 84);
    stream.demands.clear();
    assert!(!stream.released(0));
    assert!(stream.released(1));
    assert!(!stream.settled());
    stream.retired.clear();
    assert!(stream.released(0));
    assert!(stream.settled());
    assert_eq!(stream.reserved(), 0);
}

fn packed_upload_fixture() -> (tempfile::TempDir, TextureStream, Assets<Image>) {
    let (_source, mut textures) = scheduler(false, 512, &[2]);
    let pack = tempfile::tempdir().unwrap();
    mundus_vfs::publish(&textures.vfs, pack.path()).unwrap();
    textures.vfs = Arc::new(Vfs::new(vec![
        mundus_vfs::Mount::packed(pack.path()).unwrap(),
    ]));
    let (account, _) = crate::memory::install(&mut App::new(), Default::default());
    let mut textures = textures.with_memory(account);
    let mut images = Assets::default();
    confirm_next_texture(&mut textures, &mut images);
    textures.demands.get_mut(&0).unwrap().main = Some(0);
    textures.schedule();
    await_read(&textures);
    textures.poll_jobs(&mut images, None).unwrap();
    (pack, textures, images)
}

#[test]
fn confirmed_refinement_reuses_its_lease_after_demand_returns_during_upload() {
    let (_pack, mut textures, mut images) = packed_upload_fixture();
    let incumbent = textures.confirmed_tail(0).unwrap();
    textures.demands.get_mut(&0).unwrap().main = Some(2);
    textures.poll_jobs(&mut images, None).unwrap();

    textures.demands.get_mut(&0).unwrap().main = Some(0);
    observe_upload(&mut textures);
    let upload = &textures.uploads[&0].stage;
    let expected = (upload.image.id(), upload.confirmed.unwrap(), 0);
    let reserved = textures.reserved();
    textures.poll_jobs(&mut images, None).unwrap();
    assert_eq!(textures.confirmed_tail(0), Some(incumbent));
    assert!(textures.retired.is_empty());

    textures.promote_reusable();
    textures.schedule();
    assert_eq!(textures.confirmed_tail(0), Some(expected));
    assert_eq!(textures.reserved(), reserved);
    assert!(textures.reads.is_empty() && textures.uploads.is_empty());
}

#[test]
fn a_modified_or_withdrawn_pending_tail_cannot_enter_standby() {
    for modified in [true, false] {
        let (_pack, mut textures, mut images) = packed_upload_fixture();
        let demand = textures.demands.remove(&0).unwrap();
        textures.poll_jobs(&mut images, None).unwrap();
        let image = textures.uploads[&0].stage.image.id();
        if modified {
            textures.taint_authored_image(image);
        } else {
            textures.discard_unused(0);
        }

        textures.demands.insert(0, demand);
        observe_upload(&mut textures);
        textures.poll_jobs(&mut images, None).unwrap();
        assert_eq!(textures.retired[0].image, image);
        assert!(!textures.standby.contains(0, 0));
    }
}

#[test]
fn active_refinement_completes_while_demand_still_needs_it() {
    for (relaxed, keeps_upgrade) in [(1, true), (2, false)] {
        let (_dir, mut stream) = scheduler(false, 512, &[2]);
        let mut images = Assets::default();
        confirm_next_texture(&mut stream, &mut images);
        let incumbent = stream.confirmed_tail(0).unwrap();

        stream.demands.get_mut(&0).unwrap().main = Some(0);
        stream.schedule();
        await_read(&stream);
        stream.poll_jobs(&mut images, None).unwrap();

        stream.demands.get_mut(&0).unwrap().main = Some(relaxed);
        observe_upload(&mut stream);
        stream.poll_jobs(&mut images, None).unwrap();
        let current = stream.confirmed_tail(0).unwrap();
        assert_eq!(current.2, if keeps_upgrade { 0 } else { 2 });
        assert_eq!(current == incumbent, !keeps_upgrade);

        stream.demands.get_mut(&0).unwrap().main = Some(2);
        stream.schedule();
        assert!(stream.reads.is_empty());
        assert_eq!(stream.confirmed_tail(0), Some(current));
    }
}

#[test]
fn portal_can_progress_while_a_sufficient_first_tail_awaits_confirmation() {
    for (device_limit, change_demand) in [(4096, true), (2, false)] {
        let (_dir, mut stream) = scheduler(true, 512, &[0, 2]);
        stream.demands.insert(
            1,
            Demand {
                portal: Some(2),
                pixels: 1,
                ..default()
            },
        );
        stream.device_dimension = device_limit;
        let mut images = Assets::default();
        stream.schedule();
        await_read(&stream);
        stream.poll_jobs(&mut images, None).unwrap();
        if change_demand {
            stream.demands.get_mut(&0).unwrap().main = Some(1);
            stream.poll_jobs(&mut images, None).unwrap();
            assert!(stream.uploads.values().next().unwrap().stale.is_none());
        } else {
            assert_eq!(stream.uploads.values().next().unwrap().tier.mip, 1);
        }
        stream.schedule();
        assert_eq!(stream.reads.contains_key(&1), change_demand);
        assert!(stream.blocked.is_empty());
        stream.uploads.values_mut().next().unwrap().stage.confirmed = Some(TextureId::new());
        stream.poll_jobs(&mut images, None).unwrap();
        assert_eq!(
            stream.confirmed_tail(0).unwrap().2,
            u32::from(!change_demand)
        );
    }
}
