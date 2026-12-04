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
