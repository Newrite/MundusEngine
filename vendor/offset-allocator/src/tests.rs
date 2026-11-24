// offset-allocator/src/tests.rs

use std::array;

use crate::{ext, small_float, Allocator};

#[test]
fn small_float_uint_to_float() {
    // Denorms, exp=1 and exp=2 + mantissa = 0 are all precise.
    // NOTE: Assuming 8 value (3 bit) mantissa.
    // If this test fails, please change this assumption!
    let precise_number_count = 17;
    for i in 0..precise_number_count {
        let round_up = small_float::uint_to_float_round_up(i);
        let round_down = small_float::uint_to_float_round_down(i);
        assert_eq!(i, round_up);
        assert_eq!(i, round_down);
    }

    // Test some random picked numbers
    struct NumberFloatUpDown {
        number: u32,
        up: u32,
        down: u32,
    }

    let test_data = [
        NumberFloatUpDown {
            number: 17,
            up: 17,
            down: 16,
        },
        NumberFloatUpDown {
            number: 118,
            up: 39,
            down: 38,
        },
        NumberFloatUpDown {
            number: 1024,
            up: 64,
            down: 64,
        },
        NumberFloatUpDown {
            number: 65536,
            up: 112,
            down: 112,
        },
        NumberFloatUpDown {
            number: 529445,
            up: 137,
            down: 136,
        },
        NumberFloatUpDown {
            number: 1048575,
            up: 144,
            down: 143,
        },
    ];

    for v in test_data {
        let round_up = small_float::uint_to_float_round_up(v.number);
        let round_down = small_float::uint_to_float_round_down(v.number);
        assert_eq!(round_up, v.up);
        assert_eq!(round_down, v.down);
    }
}

#[test]
fn small_float_float_to_uint() {
    // Denorms, exp=1 and exp=2 + mantissa = 0 are all precise.
    // NOTE: Assuming 8 value (3 bit) mantissa.
    // If this test fails, please change this assumption!
    let precise_number_count = 17;
    for i in 0..precise_number_count {
        let v = small_float::float_to_uint(i);
        assert_eq!(i, v);
    }

    // Test that float->uint->float conversion is precise for all numbers
    // NOTE: Test values < 240. 240->4G = overflows 32 bit integer
    for i in 0..240 {
        let v = small_float::float_to_uint(i);
        let round_up = small_float::uint_to_float_round_up(v);
        let round_down = small_float::uint_to_float_round_down(v);
        assert_eq!(i, round_up);
        assert_eq!(i, round_down);
    }
}

#[test]
fn basic_offset_allocator() {
    let mut allocator = Allocator::new(1024 * 1024 * 256);
    let a = allocator.allocate(1337).unwrap();
    let offset: u32 = a.offset;
    assert_eq!(offset, 0);
    allocator.free(a);
}

#[test]
fn bounded_allocation_can_use_a_tail_crossing_an_unaligned_bound() {
    let mut allocator = Allocator::<u32>::with_max_allocs(256, 16);
    let prefix = allocator.allocate(13).unwrap();
    let within = allocator.allocate_within(24, 37).unwrap();
    assert_eq!(within.offset, 13);
    assert_eq!(allocator.allocation_size(within), 24);
    assert!(allocator.allocate_within(1, 37).is_none());
    let next = allocator.allocate(1).unwrap();
    assert_eq!(next.offset, 37);
    allocator.free(prefix);
    allocator.free(within);
    allocator.free(next);
    assert_eq!(allocator.allocate(256).unwrap().offset, 0);
}

#[test]
fn bounded_allocation_finds_a_committed_hole_behind_the_tail_in_its_bin() {
    let mut allocator = Allocator::<u32>::with_max_allocs(128, 16);
    let low = allocator.allocate(32).unwrap();
    let separator = allocator.allocate(64).unwrap();
    let high = allocator.allocate(32).unwrap();
    allocator.free(low);
    allocator.free(high);

    let within = allocator.allocate_within(16, 32).unwrap();
    assert_eq!(within.offset, 0);
    let next = allocator.allocate(32).unwrap();
    assert_eq!(next.offset, 96);
    let remainder = allocator.allocate_within(16, 32).unwrap();
    assert_eq!(remainder.offset, 16);
    assert!(allocator.allocate_within(1, 32).is_none());

    for allocation in [within, next, separator, remainder] {
        allocator.free(allocation);
    }
    assert_eq!(allocator.allocate(128).unwrap().offset, 0);
}

#[test]
fn bounded_allocation_checks_real_sizes_in_the_rounded_bin_and_rejects_atomically() {
    let mut allocator = Allocator::<u32>::with_max_allocs(84, 16);
    let short = allocator.allocate(32).unwrap();
    let separator = allocator.allocate(16).unwrap();
    let exact = allocator.allocate(35).unwrap();
    let guard = allocator.allocate(1).unwrap();
    allocator.free(exact);
    allocator.free(short);
    assert!(allocator.allocate(35).is_none());

    let before = allocator.storage_report();
    assert!(allocator.allocate_within(35, 34).is_none());
    assert!(allocator.allocate_within(u32::MAX, u32::MAX).is_none());
    assert!(allocator.allocate_within(35, 82).is_none());
    let after = allocator.storage_report();
    assert_eq!(after.total_free_space, before.total_free_space);
    assert_eq!(after.largest_free_region, before.largest_free_region);

    let fit = allocator.allocate_within(35, 83).unwrap();
    assert_eq!(fit.offset, 48);
    assert_eq!(allocator.allocation_size(fit), 35);
    let short = allocator.allocate(32).unwrap();
    assert_eq!(short.offset, 0);
    for allocation in [fit, separator, guard, short] {
        allocator.free(allocation);
    }
    assert_eq!(allocator.allocate_within(84, 100).unwrap().offset, 0);
}

#[test]
fn bounded_allocation_returns_only_representable_offsets() {
    let mut allocator = Allocator::<u16>::with_max_allocs(70_000, 16);
    let prefix = allocator.allocate(65_536).unwrap();
    assert!(allocator.allocate_within(1, 70_000).is_none());
    allocator.free(prefix);
    assert_eq!(allocator.allocate_within(70_000, 70_000).unwrap().offset, 0);
}

#[test]
fn bounded_allocations_match_contiguous_free_ranges_under_churn() {
    const CAPACITY: usize = 257;
    let mut allocator = Allocator::<u32>::with_max_allocs(CAPACITY as u32 + 2, CAPACITY as u32 + 4);
    let mut used = [false; CAPACITY + 2];
    let mut live = Vec::new();
    let mut random = 661_059_861u32;
    let mut next = || {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (random >> 16) as usize
    };

    for _ in 0..5_000 {
        if !live.is_empty() && next() % 3 == 0 {
            let index = next() % live.len();
            let (allocation, start, size) = live.swap_remove(index);
            allocator.free(allocation);
            used[start..start + size].fill(false);
            continue;
        }
        let size = next() % 37 + 1;
        let end = next() % (used.len() + 1);
        let fits = used[..end]
            .windows(size)
            .any(|slots| !slots.contains(&true));
        let allocation = allocator.allocate_within(size as u32, end as u32);
        assert_eq!(allocation.is_some(), fits);
        if let Some(allocation) = allocation {
            let start = allocation.offset as usize;
            assert!(start + size <= end);
            assert!(!used[start..start + size].contains(&true));
            used[start..start + size].fill(true);
            live.push((allocation, start, size));
        }
    }
}

#[test]
fn allocate_offset_allocator_simple() {
    let mut allocator: Allocator<u32> = Allocator::new(1024 * 1024 * 256);

    // Free merges neighbor empty nodes. Next allocation should also have offset = 0
    let a = allocator.allocate(0).unwrap();
    assert_eq!(a.offset, 0);

    let b = allocator.allocate(1).unwrap();
    assert_eq!(b.offset, 0);

    let c = allocator.allocate(123).unwrap();
    assert_eq!(c.offset, 1);

    let d = allocator.allocate(1234).unwrap();
    assert_eq!(d.offset, 124);

    allocator.free(a);
    allocator.free(b);
    allocator.free(c);
    allocator.free(d);

    // End: Validate that allocator has no fragmentation left. Should be 100% clean.
    let validate_all = allocator.allocate(1024 * 1024 * 256).unwrap();
    assert_eq!(validate_all.offset, 0);
    allocator.free(validate_all);
}

#[test]
fn allocate_offset_allocator_merge_trivial() {
    let mut allocator: Allocator<u32> = Allocator::new(1024 * 1024 * 256);

    // Free merges neighbor empty nodes. Next allocation should also have offset = 0
    let a = allocator.allocate(1337).unwrap();
    assert_eq!(a.offset, 0);
    allocator.free(a);

    let b = allocator.allocate(1337).unwrap();
    assert_eq!(b.offset, 0);
    allocator.free(b);

    // End: Validate that allocator has no fragmentation left. Should be 100% clean.
    let validate_all = allocator.allocate(1024 * 1024 * 256).unwrap();
    assert_eq!(validate_all.offset, 0);
    allocator.free(validate_all);
}

#[test]
fn allocate_offset_allocator_reuse_trivial() {
    let mut allocator: Allocator<u32> = Allocator::new(1024 * 1024 * 256);

    // Allocator should reuse node freed by A since the allocation C fits in the same bin (using pow2 size to be sure)
    let a = allocator.allocate(1024).unwrap();
    assert_eq!(a.offset, 0);

    let b = allocator.allocate(3456).unwrap();
    assert_eq!(b.offset, 1024);

    allocator.free(a);

    let c = allocator.allocate(1024).unwrap();
    assert_eq!(c.offset, 0);

    allocator.free(c);
    allocator.free(b);

    // End: Validate that allocator has no fragmentation left. Should be 100% clean.
    let validate_all = allocator.allocate(1024 * 1024 * 256).unwrap();
    assert_eq!(validate_all.offset, 0);
    allocator.free(validate_all);
}

#[test]
fn allocate_offset_allocator_reuse_complex() {
    let mut allocator: Allocator<u32> = Allocator::new(1024 * 1024 * 256);

    // Allocator should not reuse node freed by A since the allocation C doesn't fits in the same bin
    // However node D and E fit there and should reuse node from A
    let a = allocator.allocate(1024).unwrap();
    assert_eq!(a.offset, 0);

    let b = allocator.allocate(3456).unwrap();
    assert_eq!(b.offset, 1024);

    allocator.free(a);

    let c = allocator.allocate(2345).unwrap();
    assert_eq!(c.offset, 1024 + 3456);

    let d = allocator.allocate(456).unwrap();
    assert_eq!(d.offset, 0);

    let e = allocator.allocate(512).unwrap();
    assert_eq!(e.offset, 456);

    let report = allocator.storage_report();
    assert_eq!(
        report.total_free_space,
        1024 * 1024 * 256 - 3456 - 2345 - 456 - 512
    );
    assert_ne!(report.largest_free_region, report.total_free_space);

    allocator.free(c);
    allocator.free(d);
    allocator.free(b);
    allocator.free(e);

    // End: Validate that allocator has no fragmentation left. Should be 100% clean.
    let validate_all = allocator.allocate(1024 * 1024 * 256).unwrap();
    assert_eq!(validate_all.offset, 0);
    allocator.free(validate_all);
}

#[test]
fn allocate_offset_allocator_zero_fragmentation() {
    let mut allocator: Allocator<u32> = Allocator::new(1024 * 1024 * 256);

    // Allocate 256x 1MB. Should fit. Then free four random slots and reallocate four slots.
    // Plus free four contiguous slots an allocate 4x larger slot. All must be zero fragmentation!
    let mut allocations: [_; 256] = array::from_fn(|i| {
        let allocation = allocator.allocate(1024 * 1024).unwrap();
        assert_eq!(allocation.offset, i as u32 * 1024 * 1024);
        allocation
    });

    let report = allocator.storage_report();
    assert_eq!(report.total_free_space, 0);
    assert_eq!(report.largest_free_region, 0);

    // Free four random slots
    allocator.free(allocations[243]);
    allocator.free(allocations[5]);
    allocator.free(allocations[123]);
    allocator.free(allocations[95]);

    // Free four contiguous slots (allocator must merge)
    allocator.free(allocations[151]);
    allocator.free(allocations[152]);
    allocator.free(allocations[153]);
    allocator.free(allocations[154]);

    allocations[243] = allocator.allocate(1024 * 1024).unwrap();
    allocations[5] = allocator.allocate(1024 * 1024).unwrap();
    allocations[123] = allocator.allocate(1024 * 1024).unwrap();
    allocations[95] = allocator.allocate(1024 * 1024).unwrap();
    allocations[151] = allocator.allocate(1024 * 1024 * 4).unwrap(); // 4x larger

    for (i, allocation) in allocations.iter().enumerate() {
        if !(152..155).contains(&i) {
            allocator.free(*allocation);
        }
    }

    let report2 = allocator.storage_report();
    assert_eq!(report2.total_free_space, 1024 * 1024 * 256);
    assert_eq!(report2.largest_free_region, 1024 * 1024 * 256);

    // End: Validate that allocator has no fragmentation left. Should be 100% clean.
    let validate_all = allocator.allocate(1024 * 1024 * 256).unwrap();
    assert_eq!(validate_all.offset, 0);
    allocator.free(validate_all);
}

#[test]
fn ext_min_allocator_size() {
    // Randomly generated integers on a log distribution, σ = 10.
    static TEST_OBJECT_SIZES: [u32; 42] = [
        0, 1, 2, 3, 4, 5, 8, 17, 23, 36, 51, 68, 87, 151, 165, 167, 201, 223, 306, 346, 394, 411,
        806, 969, 1404, 1798, 2236, 4281, 4745, 13989, 21095, 26594, 27146, 29679, 144685, 153878,
        495127, 727999, 1377073, 9440387, 41994490, 68520116,
    ];

    for needed_object_size in TEST_OBJECT_SIZES {
        let allocator_size = ext::min_allocator_size(needed_object_size);
        let mut allocator: Allocator<u32> = Allocator::new(allocator_size);
        assert!(allocator.allocate(needed_object_size).is_some());
    }
}
