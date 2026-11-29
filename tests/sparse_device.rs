//! The block map the in-memory test devices share holds only the blocks that
//! differ from what an unwritten block reads as, so a device and a snapshot of
//! it cost what the volume's bytes cost (#606).

#[path = "common/sparse.rs"]
mod sparse;

use std::collections::BTreeMap;

type Sectors = BTreeMap<u64, Box<[u8; 8]>>;

#[test]
fn writing_what_an_unwritten_block_reads_as_stores_nothing() {
    let mut zeros = Sectors::new();
    sparse::write(&mut zeros, 8, 0, 3, &[0; 100]);
    assert!(zeros.is_empty());

    let mut stale: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    sparse::write(&mut stale, 8, 0xEE, 3, &[0xEE; 100]);
    assert!(stale.is_empty());
    sparse::write(&mut stale, 8, 0xEE, 8, &[0; 8]);
    assert_eq!(stale, BTreeMap::from([(1, vec![0; 8])]));
}

#[test]
fn a_write_across_blocks_lands_where_it_was_written() {
    let mut blocks = Sectors::new();
    sparse::write(&mut blocks, 8, 0, 6, &[1, 2, 3, 4]);
    assert_eq!(blocks.len(), 2);
    assert_eq!(*blocks[&0], [0, 0, 0, 0, 0, 0, 1, 2]);
    assert_eq!(*blocks[&1], [3, 4, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn a_block_written_back_to_blank_is_dropped_and_not_before() {
    let mut blocks = Sectors::new();
    sparse::write(&mut blocks, 8, 0, 0, &[7; 8]);
    sparse::write(&mut blocks, 8, 0, 0, &[0; 4]);
    assert_eq!(*blocks[&0], [0, 0, 0, 0, 7, 7, 7, 7]);
    sparse::write(&mut blocks, 8, 0, 4, &[0; 4]);
    assert!(blocks.is_empty());
}

/// Equal images give equal maps, however the bytes came to be there.
#[test]
fn two_maps_of_the_same_bytes_are_equal() {
    let mut once = Sectors::new();
    sparse::write(&mut once, 8, 0, 8, &[5; 8]);
    let mut again = Sectors::new();
    sparse::write(&mut again, 8, 0, 0, &[9; 24]);
    sparse::write(&mut again, 8, 0, 0, &[0; 8]);
    sparse::write(&mut again, 8, 0, 8, &[5; 8]);
    sparse::write(&mut again, 8, 0, 16, &[0; 8]);
    assert_eq!(once, again);
}
