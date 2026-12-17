use super::*;

#[test]
fn a_mapping_with_canonical_endpoints_that_crosses_the_hole_is_refused() {
    assert_eq!(
        MappingRange::new(0, 0, 0xffff_8000_0000_1000),
        Err(MappingRangeError::CrossesCanonicalHole)
    );
}

#[test]
fn a_narrower_parent_beats_a_wider_leaf() {
    let supervisor = Flags::PRESENT.union(Flags::WRITABLE);
    let read_only = Flags::PRESENT.union(Flags::USER);
    let leaf = Flags::PRESENT.union(Flags::WRITABLE).union(Flags::USER);

    let under_supervisor = Flags::EVERYTHING_ALLOWED.through(supervisor).through(leaf);
    assert!(!under_supervisor.effective_for(leaf).contains(Flags::USER));
    assert!(
        under_supervisor
            .effective_for(leaf)
            .contains(Flags::WRITABLE)
    );

    let under_read_only = Flags::EVERYTHING_ALLOWED.through(read_only).through(leaf);
    assert!(
        !under_read_only
            .effective_for(leaf)
            .contains(Flags::WRITABLE)
    );
    assert!(under_read_only.effective_for(leaf).contains(Flags::USER));
}

#[test]
fn sparse_user_extents_reserve_only_distinct_table_frames() {
    let mut tables = UserTableFootprint::default();
    let entries = ENTRIES as u64;
    assert_eq!(tables.extend(1, 1), Some(3));
    assert_eq!(tables.extend(9, 1), Some(0));
    assert_eq!(tables.extend(entries - 1, 2), Some(1));
    assert_eq!(tables.extend(entries.pow(2) - 1, 2), Some(3));
    assert_eq!(tables.extend(entries.pow(3) - 1, 2), Some(5));
}

#[test]
fn invalid_extents_leave_the_table_footprint_unchanged() {
    let mut tables = UserTableFootprint::default();
    let limit = USER_MAPPING_END / PAGE_SIZE;
    assert_eq!(tables.extend(8, 2), Some(3));
    assert_eq!(tables.extend(9, 2), None);
    assert_eq!(tables.extend(12, 0), None);
    assert_eq!(tables.extend(u64::MAX, 1), None);
    assert_eq!(tables.extend(limit, 1), None);
    assert_eq!(tables.extend(10, 1), Some(0));
    assert_eq!(tables.extend(limit - 1, 1), Some(3));
}

#[test]
fn shared_page_addresses_count_distinct_tables_regardless_of_order() {
    let addresses = [3 * PAGE_SIZE, PAGE_SIZE, 2 * PAGE_SIZE];
    assert_eq!(UserTableFootprint::for_page_addresses(addresses), Some(3));
    let split = [1 << 30, PAGE_SIZE, LARGE_PAGE_SIZE];
    assert_eq!(UserTableFootprint::for_page_addresses(split), Some(6));

    let pages = [1 << 40, PAGE_SIZE, 1 << 39];
    assert_eq!(UserTableFootprint::for_page_addresses(pages), Some(9));
}

#[test]
fn single_page_addresses_must_be_distinct_aligned_user_pages() {
    for addresses in [
        [PAGE_SIZE, PAGE_SIZE, 2 * PAGE_SIZE],
        [PAGE_SIZE, 1, 2 * PAGE_SIZE],
        [PAGE_SIZE, USER_MAPPING_END, 2 * PAGE_SIZE],
    ] {
        assert_eq!(UserTableFootprint::for_page_addresses(addresses), None);
    }
}
