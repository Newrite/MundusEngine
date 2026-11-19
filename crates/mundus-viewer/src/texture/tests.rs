use super::*;

#[test]
fn admission_includes_old_allocations_integrity_reads_and_device_limit() {
    let layout = TextureLayout::new(256, 128).unwrap();
    let full = layout.byte_len();
    let coarse = layout.tail(1).unwrap();
    let coarse_bytes = coarse.range.end - coarse.range.start;
    let retained = coarse_bytes;
    let budget = full + retained - 1;
    let a = admit(layout, 0, budget - retained, u64::MAX, 8192).unwrap();
    assert_eq!(a.mip, 1);
    assert_eq!(a.payload, coarse_bytes);
    let smaller = admit(layout, 0, u64::MAX, u64::MAX, 32).unwrap();
    assert_eq!(smaller.mip, 3);
    let last = layout.tail(layout.mip_count() - 1).unwrap();
    let min_read = Vfs::range_read_bound(last.range, full).unwrap();
    assert!(min_read > 4);
    assert!(admit(layout, 0, u64::MAX, min_read - 1, 8192).is_none());
    assert!(admit(layout, 0, 3, u64::MAX, 8192).is_none());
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
