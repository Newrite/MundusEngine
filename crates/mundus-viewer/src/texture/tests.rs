use super::*;

fn capacity(transient_free: u64, steady_free: u64, other_can_downgrade: bool) -> GpuCapacity {
    GpuCapacity {
        transient_free,
        steady_free,
        other_can_downgrade,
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
        u64::MAX,
        8192,
    )
    .unwrap();
    assert_eq!(a.mip, 1);
    assert_eq!(a.payload, coarse_bytes);
    let smaller = admit(layout, 0, capacity(u64::MAX, u64::MAX, false), u64::MAX, 32).unwrap();
    assert_eq!(smaller.mip, 3);
    let last = layout.tail(layout.mip_count() - 1).unwrap();
    let min_read = Vfs::range_read_bound(last.range, full).unwrap();
    assert!(min_read > 4);
    assert!(
        admit(
            layout,
            0,
            capacity(u64::MAX, u64::MAX, false),
            min_read - 1,
            8192
        )
        .is_none()
    );
    assert!(admit(layout, 0, capacity(3, 3, false), u64::MAX, 8192).is_none());
}

#[test]
fn a_saturated_budget_preserves_one_replacement_until_all_tiers_are_terminal() {
    let layout = TextureLayout::new(256, 256).unwrap();
    let full = layout.byte_len();
    let last = layout.mip_count() - 1;
    let select = |mip, gpu| admit(layout, mip, gpu, u64::MAX, 8192).map(|a| a.mip);

    // At exactly the full chain size, mip 0 would leave no room to replace it.
    assert_eq!(select(0, capacity(full, full, false)), Some(1));
    let budget = full + TERMINAL_BYTES;
    assert_eq!(select(0, capacity(budget, budget, false)), Some(0));
    // The old full chain stays bound. Only the 4-byte terminal tier can start.
    assert_eq!(
        select(1, capacity(TERMINAL_BYTES, budget, false)),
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
    let image = image_from_tail(tail.clone(), bytes.clone());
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
    let mut demand = Demand::default();
    demand.add(true, 30, 3);
    demand.add(false, 120, 1);
    demand.add(true, 15, 4);
    assert_eq!(
        (demand.main, demand.portal, demand.requested()),
        (Some(3), Some(1), Some(1))
    );
}
