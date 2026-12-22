//! A change that is refused leaves the volume byte for byte as it was, and
//! no change harms another file.
//!
//! These cases need no tool and no fixture: the volume is made by this
//! crate's own `mkfs`, on a device that keeps only the sectors that hold
//! something. Two of its snapshots are equal exactly when the two whole
//! images are.

use fs_core::{BlockDevice, BlockRead};
use fs_xfs::mkfs::Options;
use fs_xfs::Filesystem;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const BYTES: u64 = 300 * 1024 * 1024;
const SECTOR: usize = 512;

type Image = BTreeMap<u64, Box<[u8; SECTOR]>>;

struct Disk(Mutex<Image>);

impl BlockRead for Disk {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let sectors = self.0.lock().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (sector, within) = (at / SECTOR as u64, (at % SECTOR as u64) as usize);
            let n = (SECTOR - within).min(buf.len() - done);
            match sectors.get(&sector) {
                Some(s) => buf[done..done + n].copy_from_slice(&s[within..within + n]),
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }
    fn size_bytes(&self) -> u64 {
        BYTES
    }
}

impl BlockDevice for Disk {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let mut sectors = self.0.lock().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (sector, within) = (at / SECTOR as u64, (at % SECTOR as u64) as usize);
            let n = (SECTOR - within).min(buf.len() - done);
            let mut s = sectors
                .remove(&sector)
                .unwrap_or_else(|| Box::new([0; SECTOR]));
            s[within..within + n].copy_from_slice(&buf[done..done + n]);
            if s.iter().any(|&b| b != 0) {
                sectors.insert(sector, s);
            }
            done += n;
        }
        Ok(())
    }
    fn is_writable(&self) -> bool {
        true
    }
}

impl Disk {
    fn image(&self) -> Image {
        self.0.lock().unwrap().clone()
    }
    fn get(&self, at: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        self.read_at(at, &mut buf).unwrap();
        buf
    }
    fn mount(self: &Arc<Self>) -> Filesystem {
        Filesystem::mount_rw(self.clone() as Arc<dyn BlockDevice>).expect("mount_rw")
    }
}

fn formatted(block_size: u32) -> Arc<Disk> {
    let disk = Arc::new(Disk(Mutex::new(BTreeMap::new())));
    let options = Options {
        block_size,
        ..Options::default()
    };
    fs_xfs::mkfs::format(disk.as_ref(), &options).expect("mkfs");
    disk
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7) | 1).collect()
}

/// The group's free blocks, run by run.
fn free(fs: &Filesystem, agno: u32) -> Vec<(u32, u32)> {
    fs.free_extents(agno)
        .expect("free space")
        .iter()
        .map(|e| (e.startblock, e.blockcount))
        .collect()
}

/// Rewrite group `agno`'s free space as `runs`, in both trees, with the
/// header's totals and every checksum put right: a volume whose only fault
/// is what its free space says.
fn set_free(disk: &Disk, fs: &Filesystem, agno: u32, runs: &[(u32, u32)]) {
    use fs_xfs::ag::offsets::agf;
    let sb = fs.superblock();
    let (bs, start) = (
        u64::from(sb.blocksize),
        u64::from(agno) * u64::from(sb.agblocks) * u64::from(sb.blocksize),
    );
    let head = fs.read_agf(agno).expect("agf");
    let mut by_length = runs.to_vec();
    by_length.sort_by_key(|r| (r.1, r.0));
    for (root, runs) in [(head.roots[0], runs.to_vec()), (head.roots[1], by_length)] {
        let at = start + u64::from(root) * bs;
        let mut block = disk.get(at, bs as usize);
        block[6..8].copy_from_slice(&(runs.len() as u16).to_be_bytes());
        for (i, (first, len)) in runs.iter().enumerate() {
            let rec = fs_xfs::ag_btree::V5_HEADER_LEN + 8 * i;
            block[rec..rec + 4].copy_from_slice(&first.to_be_bytes());
            block[rec + 4..rec + 8].copy_from_slice(&len.to_be_bytes());
        }
        fs_xfs::group_write::restamp_crc(&mut block, fs_xfs::ag_btree::offsets::CRC);
        disk.write_at(at, &block).unwrap();
    }
    let at = start + u64::from(sb.sectsize);
    let mut sector = disk.get(at, usize::from(sb.sectsize));
    let total: u32 = runs.iter().map(|r| r.1).sum();
    let longest = runs.iter().map(|r| r.1).max().unwrap();
    sector[agf::FREEBLKS..agf::FREEBLKS + 4].copy_from_slice(&total.to_be_bytes());
    sector[agf::LONGEST..agf::LONGEST + 4].copy_from_slice(&longest.to_be_bytes());
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::group_write::agf::CRC);
    disk.write_at(at, &sector).unwrap();
}

/// Give group 0 a reverse-mapping tree of one block holding `records`.
fn set_rmap(disk: &Disk, fs: &Filesystem, records: &[fs_xfs::rmap::Rmap]) {
    use fs_xfs::ag::offsets::agf;
    use fs_xfs::ag_btree::offsets as bt;
    let sb = fs.superblock();
    let bs = u64::from(sb.blocksize);
    // Its block is the group's last, out of free space.
    let mut runs = free(fs, 0);
    let last = runs.last_mut().expect("free space");
    last.1 -= 1;
    let root = last.0 + last.1;
    set_free(disk, fs, 0, &runs);
    let bno = fs.read_agf(0).unwrap().roots[0];
    let mut block = disk.get(u64::from(bno) * bs, bs as usize);
    block[bt::MAGIC..bt::MAGIC + 4].copy_from_slice(&fs_xfs::rmap::shape().magic_v5.to_be_bytes());
    block[bt::BLKNO..bt::BLKNO + 8].copy_from_slice(&(u64::from(root) * bs / 512).to_be_bytes());
    let mut block = fs_xfs::rmap::rebuild_leaf(&block, records);
    fs_xfs::group_write::restamp_crc(&mut block, bt::CRC);
    disk.write_at(u64::from(root) * bs, &block).unwrap();
    let sect = u64::from(sb.sectsize);
    let mut sector = disk.get(sect, sect as usize);
    for (at, value) in [
        (agf::ROOTS + 8, root),
        (agf::LEVELS + 8, 1),
        (agf::RMAP_BLOCKS, 1),
    ] {
        sector[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::group_write::agf::CRC);
    disk.write_at(sect, &sector).unwrap();
    let mut sb = disk.get(0, sect as usize);
    let at = fs_xfs::superblock::offsets::FEATURES_RO_COMPAT;
    let bits = u32::from_be_bytes(sb[at..at + 4].try_into().unwrap())
        | fs_xfs::superblock::ro_compat::RMAPBT;
    sb[at..at + 4].copy_from_slice(&bits.to_be_bytes());
    fs_xfs::group_write::restamp_crc(&mut sb, fs_xfs::superblock::offsets::CRC);
    disk.write_at(0, &sb).unwrap();
}

/// Set the superblock's big-endian field at `at` to `value`.
fn set_sb(disk: &Disk, at: usize, value: u32) {
    let mut sector = disk.get(0, SECTOR);
    sector[at..at + 4].copy_from_slice(&value.to_be_bytes());
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::superblock::offsets::CRC);
    disk.write_at(0, &sector).unwrap();
}

/// The superblock as it is on the disk.
fn superblock(disk: &Disk) -> fs_xfs::superblock::Superblock {
    fs_xfs::superblock::Superblock::parse(&disk.get(0, SECTOR)).unwrap()
}

/// Write an unmount record at `head`, which then holds the log's newest.
fn unmount_record_at(disk: &Disk, head: &fs_xfs::log::Head) -> u32 {
    use fs_xfs::log_write as lw;
    let sb = superblock(disk);
    let tid = lw::transaction_id(head);
    let ops = [lw::unmount_op()];
    lw::append_at_with_tail(disk, &sb, head, tid, &ops, lw::lsn_of(head)).unwrap();
    lw::record_blocks(tid, &ops, head.iclog_size).unwrap()
}

/// Create `name` in the root holding `blocks` blocks, and say where its
/// first one is.
fn file(fs: &Filesystem, name: &str, blocks: usize) -> (u64, u64) {
    let root = fs.superblock().rootino;
    let (ino, _) = fs.create_file(root, name.as_bytes(), 0o100644).unwrap();
    let bytes = blocks * fs.superblock().blocksize as usize;
    fs.write_into_empty_file(ino, &pattern(bytes)).unwrap();
    let (inode, raw) = fs.read_inode_raw(ino).unwrap();
    (ino, fs.data_extents(&inode, &raw).unwrap()[0].startblock)
}

/// Point file `ino`, which has one extent, at `blocks` blocks from `start`.
fn set_extent(disk: &Disk, fs: &Filesystem, ino: u64, start: u64, blocks: u64) {
    let (inode, mut raw) = fs.read_inode_raw(ino).unwrap();
    let (at, _) = inode.data_fork_range(raw.len());
    let extent = fs_xfs::extent::Extent {
        startoff: 0,
        startblock: start,
        blockcount: blocks,
        unwritten: false,
    };
    raw[at..at + 16].copy_from_slice(&extent.to_bytes().unwrap());
    set_inode(disk, fs, ino, raw);
}

/// Write inode `ino` as `raw`, its checksum put right.
fn set_inode(disk: &Disk, fs: &Filesystem, ino: u64, mut raw: Vec<u8>) {
    fs_xfs::group_write::restamp_crc(&mut raw, fs_xfs::inode::offsets::CRC);
    disk.write_at(fs.inode_offset(ino).unwrap(), &raw).unwrap();
}

/// Point the entry naming `from`, in the root's own inode, at `to`.
fn set_entry(disk: &Disk, fs: &Filesystem, from: u64, to: u64) {
    let root = fs.superblock().rootino;
    let (inode, mut raw) = fs.read_inode_raw(root).unwrap();
    let (start, end) = inode.data_fork_range(raw.len());
    let name = (from as u32).to_be_bytes();
    let at = (start + 6..end - 4).find(|&i| raw[i..i + 4] == name);
    let at = at.expect("the entry");
    raw[at..at + 4].copy_from_slice(&(to as u32).to_be_bytes());
    set_inode(disk, fs, root, raw);
}

/// Where each kind of structure this volume has is, as a block number.
fn structures(fs: &Filesystem) -> Vec<(&'static str, u64)> {
    let sb = fs.superblock();
    let (agf, agi) = (fs.read_agf(0).unwrap(), fs.read_agi(0).unwrap());
    vec![
        ("the root inode's chunk", sb.rootino >> sb.inopblog),
        ("the free-space tree", u64::from(agf.roots[0])),
        ("the inode tree", u64::from(agi.root)),
        ("the free list", u64::from(free(fs, 0)[0].0) - 2),
        ("the log", sb.logstart + 3),
    ]
}

/// `change` is refused, and the image is what it was.
fn refused<T: std::fmt::Debug>(
    disk: &Arc<Disk>,
    what: &str,
    change: impl FnOnce(&Filesystem) -> fs_xfs::Result<T>,
) {
    let before = disk.image();
    let fs = disk.mount();
    let result = change(&fs);
    drop(fs);
    let after = disk.image();
    let differ: Vec<u64> = before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(k) != after.get(k))
        .copied()
        .collect();
    assert!(
        result.is_err() && differ.is_empty(),
        "{what}: {result:?}, sectors changed: {differ:?}"
    );
}

/// Removing a file whose inode goes back to a full chunk can grow the
/// free-inode tree, which takes a block, in the record that gives the
/// file's blocks back. Both edits are the group's free space, and the
/// second used to be made from the group as it was before the first: the
/// tree's new block came out free, for the next file to overwrite.
#[test]
fn a_removal_that_grows_the_free_inode_tree_does_not_call_its_block_free() {
    for replace in [false, true] {
        let disk = formatted(1024);
        let fs = disk.mount();
        let root = fs.superblock().rootino;
        // 61 chunks, every inode of them in use.
        let mut dirs = Vec::new();
        let mut made = Vec::new();
        let free_inodes = |fs: &Filesystem| fs.read_agi(0).expect("agi").freecount;
        while fs.read_agi(0).expect("agi").count < 61 * 64 || free_inodes(&fs) > 0 {
            if made.len() % 100 == 0 {
                let name = format!("d{}", dirs.len());
                dirs.push(
                    fs.create_directory(root, name.as_bytes(), 0o040755)
                        .unwrap()
                        .0,
                );
                if free_inodes(&fs) == 0 && fs.read_agi(0).expect("agi").count >= 61 * 64 {
                    break;
                }
            }
            let dir = *dirs.last().unwrap();
            let name = format!("f{}", made.len()).into_bytes();
            let (ino, _) = fs.create_file(dir, &name, 0o100644).unwrap();
            made.push((dir, name, ino));
        }
        // One inode freed in each of 60 chunks: a full leaf.
        let chunk = |ino: u64| ino / 64;
        let (dir, name, ino) = made.last().unwrap().clone();
        fs.write_into_empty_file(ino, &pattern(8 * 1024)).unwrap();
        let mut seen = std::collections::BTreeSet::from([chunk(ino)]);
        let (mut other, mut freed) = (None, 0);
        for (d, n, i) in &made {
            if seen.insert(chunk(*i)) && freed < 60 {
                fs.unlink_file(*d, n).unwrap();
                freed += 1;
            } else if chunk(*i) == chunk(ino) && *i != ino {
                other = Some((*d, n.clone()));
            }
        }
        assert_eq!((freed, fs.read_agi(0).unwrap().free_level), (60, 1));
        if replace {
            let (d, n) = other.expect("another name in that chunk");
            fs.rename(d, &n, dir, &name).unwrap();
        } else {
            fs.unlink_file(dir, &name).unwrap();
        }
        let agi = fs.read_agi(0).unwrap();
        assert_eq!(agi.free_level, 2, "the free-inode tree grew");
        fs.unmount().unwrap();
        let fs = disk.mount();
        let report = fs_xfs::check::check(&fs);
        assert!(report.is_clean(), "replace {replace}: {report:?}");
        for (start, len) in free(&fs, 0) {
            assert!(
                !(start..start + len).contains(&agi.free_root),
                "the free-inode tree's new root, block {}, is listed free",
                agi.free_root
            );
        }
    }
}

/// The group's free list, refilled from free space before an allocation:
/// the block it takes is one the reverse map says a file holds.
#[test]
fn a_free_list_refill_does_not_take_a_block_the_reverse_map_says_a_file_holds() {
    use fs_xfs::ag::offsets::agf;
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    file(&fs, "pad", free(&fs, 0)[0].1 as usize);
    let (x_ino, x) = file(&fs, "x", 1);
    let (c, _) = fs.create_file(root, b"c", 0o100644).unwrap();
    fs.unmount().unwrap();

    // The file's block is the first free run, and the free list is empty.
    let fs = disk.mount();
    let mut runs = free(&fs, 0);
    assert!(u64::from(runs[0].0) > x, "{runs:?}");
    runs.insert(0, (x as u32, 1));
    set_free(&disk, &fs, 0, &runs);
    let sect = u64::from(fs.superblock().sectsize);
    let mut sector = disk.get(sect, sect as usize);
    for (at, value) in [(agf::FLFIRST, 0u32), (agf::FLLAST, 118), (agf::FLCOUNT, 0)] {
        sector[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::group_write::agf::CRC);
    disk.write_at(sect, &sector).unwrap();
    let fs = disk.mount();
    set_rmap(
        &disk,
        &fs,
        &[fs_xfs::rmap::Rmap {
            startblock: x as u32,
            blockcount: 1,
            owner: x_ino as i64,
            offset: 0,
        }],
    );
    drop(fs);
    let want = pattern(16 * 4096);
    refused(&disk, "a fill", |fs| {
        let result = fs.write_into_empty_file(c, &want);
        // Refused by the refill, not later by the reverse map's own insert.
        let said = format!("{result:?}");
        assert!(said.contains("free space lists"), "{said}");
        result
    });
}

/// The reverse map says who holds each block. A run free space calls free
/// was checked against the record before it and not the ones after, so a
/// file's blocks in the middle of it were handed out again.
#[test]
fn a_run_the_reverse_map_says_a_file_holds_is_not_handed_out() {
    let disk = formatted(4096);
    let fs = disk.mount();
    // The short run before the inode chunk, out of the way.
    file(&fs, "pad", free(&fs, 0)[0].1 as usize);
    let (_, a) = file(&fs, "a", 4);
    let (b_ino, b) = file(&fs, "b", 10);
    assert_eq!(b, a + 4);
    fs.unlink_file(fs.superblock().rootino, b"a").unwrap();
    fs.unmount().unwrap();

    let fs = disk.mount();
    let mut runs = free(&fs, 0);
    let i = runs.iter().position(|r| u64::from(r.0) == a).unwrap();
    runs[i].1 = runs[i + 1].0 + runs[i + 1].1 - runs[i].0;
    runs.remove(i + 1);
    set_free(&disk, &fs, 0, &runs);
    let fs = disk.mount();
    set_rmap(
        &disk,
        &fs,
        &[fs_xfs::rmap::Rmap {
            startblock: b as u32,
            blockcount: 10,
            owner: b_ino as i64,
            offset: 0,
        }],
    );
    let root = fs.superblock().rootino;
    drop(fs);
    let fs = disk.mount();
    let (c, _) = fs.create_file(root, b"c", 0o100644).unwrap();
    fs.unmount().unwrap();
    let want = pattern(16 * 4096);
    refused(&disk, "a fill", |fs| fs.write_into_empty_file(c, &want));
    refused(&disk, "a write", |fs| fs.write(c, 0, &want));
}

/// Free space that covers a structure of the volume's own hands that
/// structure out as file data. Without a reverse map nothing else says so.
#[test]
fn blocks_that_hold_the_volumes_own_structures_are_not_handed_out() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).unwrap();
    fs.unmount().unwrap();
    let clean = disk.image();
    let fs = disk.mount();
    let runs = free(&fs, 0);
    let chunk = (root >> fs.superblock().inopblog) as u32;
    assert_eq!(
        runs[0].0 + runs[0].1,
        chunk,
        "the short run ends at the inode chunk"
    );
    let want = pattern(16 * 4096);
    for (what, agno, bad) in [
        (
            "the root inode's chunk",
            0,
            (runs[0].0, runs[1].0 + runs[1].1 - runs[0].0),
        ),
        ("the group's trees", 0, (1, 40)),
        ("the group's free list", 0, (6, 40)),
        ("the log", 2, (8, 40)),
    ] {
        *disk.0.lock().unwrap() = clean.clone();
        if agno == 2 {
            // Nothing to be had before the log's group but a block each.
            set_free(&disk, &fs, 0, &[(runs[1].0, 1)]);
            set_free(&disk, &fs, 1, &[(40, 1)]);
        }
        set_free(&disk, &fs, agno, &[bad]);
        if agno == 0 {
            refused(&disk, what, |fs| fs.write_into_empty_file(f, &want));
        }
        refused(&disk, what, |fs| fs.write(f, 0, &want));
    }
}

/// Free space that covers the file's own blocks.
#[test]
fn a_write_is_not_given_blocks_the_file_already_has() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let (f, at) = file(&fs, "f", 3);
    fs.unmount().unwrap();
    let fs = disk.mount();
    let mut runs = free(&fs, 0);
    assert_eq!(u64::from(runs[0].0), at + 3);
    runs[0] = (at as u32, runs[0].1 + 3);
    set_free(&disk, &fs, 0, &runs);
    refused(&disk, "an append", |fs| {
        fs.write(f, 3 * 4096, &pattern(2 * 4096))
    });
}

/// A file whose map says it holds a structure of the volume's own gives
/// that structure back to free space, for the next file to overwrite.
#[test]
fn blocks_that_hold_the_volumes_own_structures_are_not_freed() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let free_at_first = structures(&fs);
    let (f, _) = file(&fs, "f", 2);
    fs.create_file(root, b"new", 0o100644).unwrap();
    fs.unmount().unwrap();
    let clean = disk.image();
    let fs = disk.mount();
    for (what, block) in free_at_first {
        *disk.0.lock().unwrap() = clean.clone();
        set_extent(&disk, &fs, f, block, 2);
        refused(&disk, what, |fs| fs.unlink_file(root, b"f"));
        refused(&disk, what, |fs| fs.rename(root, b"new", root, b"f"));
        refused(&disk, what, |fs| fs.truncate_to_zero(f));
        refused(&disk, what, |fs| fs.truncate_to(f, 0));
        refused(&disk, what, |fs| fs.truncate_to(f, 4096));
    }
}

/// The same damaged maps, written through in place: the file's new bytes
/// would go over the structure, or over another file.
#[test]
fn a_file_is_not_written_over_a_structure_or_over_another_file() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let mut targets = structures(&fs);
    let (f, f_at) = file(&fs, "f", 2);
    let (g, g_at) = file(&fs, "g", 2);
    fs.unmount().unwrap();
    let clean = disk.image();
    let fs = disk.mount();
    targets.push(("another file", g_at));
    for (what, block) in targets {
        *disk.0.lock().unwrap() = clean.clone();
        set_extent(&disk, &fs, f, block, 2);
        if what == "another file" {
            let record = |owner: u64, at: u64| fs_xfs::rmap::Rmap {
                startblock: at as u32,
                blockcount: 2,
                owner: owner as i64,
                offset: 0,
            };
            set_rmap(&disk, &fs, &[record(f, f_at), record(g, g_at)]);
        }
        refused(&disk, what, |fs| {
            let (inode, raw) = fs.read_inode_raw(f)?;
            fs.write_at(&inode, &raw, 5000, b"new")
        });
        refused(&disk, what, |fs| fs.write(f, 5000, b"new"));
        refused(&disk, what, |fs| fs.write(f, 5000, &pattern(9000)));
        refused(&disk, what, |fs| {
            let (inode, _) = fs.read_inode_raw(f)?;
            fs.truncate(&inode, 5000, None)
        });
        refused(&disk, what, |fs| fs.truncate_to(f, 5000));
    }
}

/// A file whose last block the old end cuts through: a write past the end
/// clears the rest of that block too.
#[test]
fn a_write_past_the_end_does_not_clear_a_structure() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let chunk = fs.superblock().rootino >> fs.superblock().inopblog;
    let (f, _) = file(&fs, "f", 1);
    fs.truncate_to(f, 100).unwrap();
    fs.unmount().unwrap();
    let fs = disk.mount();
    set_extent(&disk, &fs, f, chunk, 1);
    refused(&disk, "an append", |fs| fs.write(f, 9000, b"new"));
    refused(&disk, "a grow", |fs| fs.truncate_to(f, 9000));
}

/// A change whose record cannot be written: its data goes to the device
/// ahead of the record, and so must what can refuse the record be asked.
/// The log's stripe unit here is wider than its buffers, so no record fits.
#[test]
fn a_change_whose_record_cannot_be_written_writes_no_data() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (f, _) = file(&fs, "f", 2);
    let (empty, _) = fs.create_file(root, b"empty", 0o100644).unwrap();
    fs.unmount().unwrap();
    let at = fs_xfs::superblock::offsets::LOGSUNIT;
    let mut sector = disk.get(0, SECTOR);
    sector[at..at + 4].copy_from_slice(&(64u32 << 10).to_be_bytes());
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::superblock::offsets::CRC);
    disk.write_at(0, &sector).unwrap();
    let want = pattern(3 * 4096);
    refused(&disk, "a write", |fs| fs.write(f, 5, &want));
    refused(&disk, "a cut", |fs| fs.truncate_to(f, 5000));
    refused(&disk, "a fill", |fs| fs.write_into_empty_file(empty, &want));
    refused(&disk, "an attribute", |fs| {
        fs.set_xattr(f, b"user.a", &want, fs_xfs::attr_write::XattrMode::Set)
    });
    refused(&disk, "a create", |fs| fs.create_file(root, b"n", 0o100644));

    // The same changes, refused for where the record would go.
    let cases = |disk: &Arc<Disk>, how: &str, f: u64, empty: u64| {
        let want = pattern(3 * 4096);
        refused(disk, &format!("{how}: a write"), |fs| fs.write(f, 5, &want));
        refused(disk, &format!("{how}: a cut"), |fs| fs.truncate_to(f, 5000));
        refused(disk, &format!("{how}: a fill"), |fs| {
            fs.write_into_empty_file(empty, &want)
        });
        refused(disk, &format!("{how}: an attribute"), |fs| {
            fs.set_xattr(f, b"user.a", &want, fs_xfs::attr_write::XattrMode::Set)
        });
    };
    let prepared = || {
        let disk = formatted(4096);
        let fs = disk.mount();
        let (f, _) = file(&fs, "f", 2);
        let (empty, _) = fs.create_file(root, b"empty", 0o100644).unwrap();
        fs.unmount().unwrap();
        (disk, f, empty)
    };

    // A stripe unit the head is not on.
    let (disk, f, empty) = prepared();
    set_sb(&disk, fs_xfs::superblock::offsets::LOGSUNIT, 4096);
    let head = fs_xfs::log::head(&*disk, &superblock(&disk)).unwrap();
    if head.block.is_multiple_of(8) {
        unmount_record_at(&disk, &head);
    }
    let head = fs_xfs::log::head(&*disk, &superblock(&disk)).unwrap();
    assert!(!head.block.is_multiple_of(8), "{head:?}");
    cases(&disk, "a head off the stripe unit", f, empty);

    // One block left before the log wraps: too small for the pad.
    let (disk, f, empty) = prepared();
    let sb = superblock(&disk);
    let head = fs_xfs::log::head(&*disk, &sb).unwrap();
    let tid = fs_xfs::log_write::transaction_id(&head);
    let unmount =
        fs_xfs::log_write::record_blocks(tid, &[fs_xfs::log_write::unmount_op()], head.iclog_size)
            .unwrap();
    // Empty records up to the last blocks, each no longer than a buffer.
    let mut at = head;
    let longest = head.iclog_size / 512;
    while at.free_blocks > unmount + 1 {
        let rest = at.free_blocks - unmount - 1;
        let len = if rest > longest {
            longest.min(rest - 2)
        } else {
            rest
        };
        fs_xfs::log_write::append_pad(
            &*disk,
            &sb,
            &fs_xfs::log::Head {
                free_blocks: len,
                ..at
            },
            tid,
            fs_xfs::log_write::lsn_of(&at),
        )
        .unwrap();
        at = fs_xfs::log::Head {
            block: at.block + len,
            prev_block: at.block,
            free_blocks: at.free_blocks - len,
            ..at
        };
    }
    unmount_record_at(&disk, &at);
    let head = fs_xfs::log::head(&*disk, &sb).unwrap();
    assert_eq!(head.free_blocks, 1, "{head:?}");
    cases(&disk, "one block before the wrap", f, empty);

    // A log of 2 KiB, smaller than these changes' records together, on
    // 1 KiB blocks so that each of their items fits one record.
    let disk = formatted(1024);
    let fs = disk.mount();
    let (f, _) = file(&fs, "f", 2);
    let (empty, _) = fs
        .create_file(fs.superblock().rootino, b"empty", 0o100644)
        .unwrap();
    fs.unmount().unwrap();
    let sb = superblock(&disk);
    let log = sb.fsblock_offset(sb.logstart);
    disk.write_at(log, &[0; 2048]).unwrap();
    set_sb(&disk, fs_xfs::superblock::offsets::LOGBLOCKS, 2);
    unmount_record_at(
        &disk,
        &fs_xfs::log::Head {
            block: 0,
            cycle: 1,
            prev_block: u32::MAX,
            free_blocks: 4,
            iclog_size: 2048,
        },
    );
    let want = pattern(3 * 1024);
    let _ = empty;
    refused(&disk, "a small log: an attribute", |fs| {
        fs.set_xattr(f, b"user.a", &want, fs_xfs::attr_write::XattrMode::Set)
    });
}

/// A damaged entry that names an inode the volume keeps for itself.
#[test]
fn an_inode_the_volume_keeps_for_itself_is_not_changed_by_a_name() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).unwrap();
    let (g, _) = file(&fs, "g", 1);
    let (d, _) = fs.create_directory(root, b"d", 0o040755).unwrap();
    fs.unmount().unwrap();
    let clean = disk.image();
    let fs = disk.mount();
    let (bitmap, summary) = (fs.superblock().rbmino, fs.superblock().rsumino);
    for (what, ino) in [
        ("the realtime bitmap", bitmap),
        ("the realtime summary", summary),
        ("the user quota", g),
        ("the root", root),
    ] {
        *disk.0.lock().unwrap() = clean.clone();
        if ino == g {
            // Any file will do for the superblock to name.
            let at = fs_xfs::superblock::offsets::UQUOTINO;
            let mut sector = disk.get(0, SECTOR);
            sector[at..at + 8].copy_from_slice(&g.to_be_bytes());
            fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::superblock::offsets::CRC);
            disk.write_at(0, &sector).unwrap();
        }
        set_entry(&disk, &fs, f, ino);
        refused(&disk, what, |fs| fs.unlink_file(root, b"f"));
        refused(&disk, what, |fs| fs.remove_directory(root, b"f"));
        refused(&disk, what, |fs| fs.rename(root, b"f", d, b"f"));
        refused(&disk, what, |fs| fs.rename(root, b"g", root, b"f"));
        refused(&disk, what, |fs| fs.rename(root, b"d", root, b"f"));
        refused(&disk, what, |fs| fs.link(ino, root, b"l"));
        refused(&disk, what, |fs| fs.write(ino, 0, b"new"));
        refused(&disk, what, |fs| fs.write_into_empty_file(ino, b"new"));
        refused(&disk, what, |fs| {
            let (inode, raw) = fs.read_inode_raw(ino)?;
            fs.write_at(&inode, &raw, 0, b"new")
        });
        refused(&disk, what, |fs| fs.truncate_to(ino, 1));
        refused(&disk, what, |fs| fs.truncate_to_zero(ino));
        refused(&disk, what, |fs| fs.truncate(&fs.read_inode(ino)?, 1, None));
    }
}

/// A damaged entry that names a directory which lives somewhere else: its
/// `..` says so. Removing it through that entry frees the directory its
/// real parent still names.
#[test]
fn a_directory_is_not_removed_through_an_entry_that_is_not_its_own() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (a, _) = fs.create_directory(root, b"a", 0o040755).unwrap();
    let (x, _) = fs.create_directory(a, b"x", 0o040755).unwrap();
    let (f, _) = fs.create_directory(root, b"f", 0o040755).unwrap();
    let (d, _) = fs.create_directory(root, b"d", 0o040755).unwrap();
    fs.unmount().unwrap();
    let fs = disk.mount();
    set_entry(&disk, &fs, f, x);
    refused(&disk, "rmdir", |fs| fs.remove_directory(root, b"f"));
    refused(&disk, "a replacement", |fs| {
        fs.rename(root, b"d", root, b"f")
    });
    refused(&disk, "a move", |fs| fs.rename(root, b"f", d, b"f"));
}

/// Operations that are one logged record, refused at each point space can
/// run out: nothing but the record is written, and it is not.
#[test]
fn an_operation_of_one_record_that_finds_no_space_writes_nothing() {
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (f, _) = file(&fs, "f", 1);
    // A directory about to leave its inode, one about to leave its block,
    // and one about to outgrow its leaf.
    let dirs: Vec<u64> = [4usize, 60, 900]
        .into_iter()
        .enumerate()
        .map(|(d, names)| {
            let name = format!("dir{d}");
            let (dir, _) = fs
                .create_directory(root, name.as_bytes(), 0o040755)
                .unwrap();
            for n in 0..names {
                fs.link(f, dir, format!("{n:060}").as_bytes()).unwrap();
            }
            dir
        })
        .collect();
    let mut n = 0;
    while fs.read_agi(0).unwrap().freecount > 0 {
        fs.create_file(root, format!("fill{n}").as_bytes(), 0o100644)
            .unwrap();
        n += 1;
    }
    fs.unmount().unwrap();
    let fs = disk.mount();
    // Every group is left one block it cannot spare.
    for agno in 0..fs.superblock().agcount {
        let last = *free(&fs, agno).last().unwrap();
        set_free(&disk, &fs, agno, &[(last.0 + last.1 - 1, 1)]);
    }
    refused(&disk, "a file, with no inodes", |fs| {
        fs.create_file(root, b"n", 0o100644)
    });
    refused(&disk, "a directory, with no inodes", |fs| {
        fs.create_directory(root, b"n", 0o040755)
    });
    refused(&disk, "a symlink, with no inodes", |fs| {
        fs.create_symlink(root, b"n", &[b'x'; 1000])
    });
    refused(&disk, "a write", |fs| fs.write(f, 0, &pattern(40 * 4096)));
    refused(&disk, "an attribute", |fs| {
        fs.set_xattr(f, b"user.a", &[7; 9000], fs_xfs::attr_write::XattrMode::Set)
    });
    for (d, dir) in dirs.into_iter().enumerate() {
        // Names go in until one needs a block the group does not have.
        let fs = disk.mount();
        let mut n = 0;
        let name = |n: usize| format!("more{n:060}");
        while fs.link(f, dir, name(n).as_bytes()).is_ok() {
            n += 1;
            assert!(n < 2000, "directory {d} never ran out of space");
        }
        fs.unmount().unwrap();
        refused(&disk, "a link", |fs| fs.link(f, dir, name(n).as_bytes()));
        refused(&disk, "a move", |fs| {
            fs.rename(root, b"f", dir, name(n).as_bytes())
        });
    }
}

/// What `create.rs` says a create will not make is refused, and costs
/// nothing: a name no entry can hold, a name that is taken in a directory
/// still in its inode, a parent that is not a directory, and a symlink
/// target no symlink can hold.
#[test]
fn a_create_refuses_what_its_documentation_lists() {
    use fs_xfs::Error;
    let disk = formatted(4096);
    let fs = disk.mount();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).unwrap();
    fs.unmount().unwrap();

    for bad in [&b""[..], b".", b"..", b"a/b", b"a\0b", &[b'x'; 256]] {
        refused(&disk, "a name no entry can hold", |fs| {
            let made = fs.create_file(root, bad, 0o100644);
            assert!(matches!(made, Err(Error::UnsupportedFeature(_))));
            made
        });
    }
    refused(&disk, "a name that is taken", |fs| {
        let made = fs.create_directory(root, b"f", 0o040755);
        assert!(matches!(made, Err(Error::AlreadyExists)));
        made
    });
    refused(&disk, "a parent that is a file", |fs| {
        let made = fs.create_file(f, b"n", 0o100644);
        assert!(matches!(made, Err(Error::NotADirectory)));
        made
    });
    for target in [&b""[..], b"a\0b", &[b'x'; 1024]] {
        refused(&disk, "a target no symlink can hold", |fs| {
            let made = fs.create_symlink(root, b"l", target);
            assert!(matches!(made, Err(Error::UnsupportedFeature(_))));
            made
        });
    }
}
