//! The block map behind an in-memory test device (#606).
//!
//! A device holds a block only while it differs from what an unwritten block
//! reads as. `mkfs` zeroes the whole log, so a map that keeps every block it is
//! given holds tens of mebibytes of zeros, and every snapshot a test clones from
//! it holds them again. Held this way a snapshot costs what the volume's own
//! bytes cost, and two maps are equal exactly when the two images are.

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

/// One block as a device stores it.
pub trait Block {
    /// A block of `size` bytes, every one of them `byte`.
    fn filled(byte: u8, size: usize) -> Self;

    fn bytes(&mut self) -> &mut [u8];
}

impl<const N: usize> Block for Box<[u8; N]> {
    fn filled(byte: u8, size: usize) -> Self {
        assert_eq!(size, N, "the block size is the array's length");
        Box::new([byte; N])
    }

    fn bytes(&mut self) -> &mut [u8] {
        &mut self[..]
    }
}

impl Block for Vec<u8> {
    fn filled(byte: u8, size: usize) -> Self {
        vec![byte; size]
    }

    fn bytes(&mut self) -> &mut [u8] {
        self
    }
}

/// Write `buf` at byte `offset` into `blocks` of `size` bytes each, where a
/// block that is not in the map reads as `unwritten` in every byte.
pub fn write<B: Block>(
    blocks: &mut BTreeMap<u64, B>,
    size: usize,
    unwritten: u8,
    offset: u64,
    buf: &[u8],
) {
    let mut done = 0;
    while done < buf.len() {
        let at = offset + done as u64;
        let (index, within) = (at / size as u64, (at % size as u64) as usize);
        let n = (size - within).min(buf.len() - done);
        let part = &buf[done..done + n];
        done += n;
        let blank = part.iter().all(|&byte| byte == unwritten);
        match blocks.entry(index) {
            Entry::Vacant(_) if blank => {}
            Entry::Vacant(slot) => {
                let block = slot.insert(B::filled(unwritten, size));
                block.bytes()[within..within + n].copy_from_slice(part);
            }
            Entry::Occupied(mut slot) => {
                let block = slot.get_mut().bytes();
                block[within..within + n].copy_from_slice(part);
                if blank && block.iter().all(|&byte| byte == unwritten) {
                    slot.remove();
                }
            }
        }
    }
}
