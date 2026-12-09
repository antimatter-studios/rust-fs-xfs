//! A command that is refused leaves the image byte for byte as it was, also
//! when its first steps alone would have succeeded.

use crate::cli_support;
#[allow(dead_code)]
#[path = "common/image.rs"]
mod image;

use cli_support::{fs_write, ok, pattern, scratch_dir, stderr, tool};
use fs_core::{BlockDevice, BlockRead, FileDevice};
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

/// Leave group 0 with `len` free blocks, at the end of its free space.
/// The rest are lost, which nothing here asks about.
fn leave_free(path: &Path, len: u32) {
    use fs_xfs::ag::offsets::agf;
    let dev = FileDevice::open_rw(path).unwrap();
    let (agf_at, head, bs, end) = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(path).unwrap())).unwrap();
        let end = fs.free_extents(0).unwrap().last().unwrap().end() as u32;
        let sb = fs.superblock();
        (
            u64::from(sb.sectsize),
            fs.read_agf(0).unwrap(),
            u64::from(sb.blocksize),
            end,
        )
    };
    for root in &head.roots[..2] {
        let at = u64::from(*root) * bs;
        let mut block = vec![0; bs as usize];
        dev.read_at(at, &mut block).unwrap();
        block[6..8].copy_from_slice(&1u16.to_be_bytes());
        let rec = fs_xfs::ag_btree::V5_HEADER_LEN;
        block[rec..rec + 4].copy_from_slice(&(end - len).to_be_bytes());
        block[rec + 4..rec + 8].copy_from_slice(&len.to_be_bytes());
        fs_xfs::group_write::restamp_crc(&mut block, fs_xfs::ag_btree::offsets::CRC);
        dev.write_at(at, &block).unwrap();
    }
    let mut sector = vec![0; agf_at as usize];
    dev.read_at(agf_at, &mut sector).unwrap();
    for at in [agf::FREEBLKS, agf::LONGEST] {
        sector[at..at + 4].copy_from_slice(&len.to_be_bytes());
    }
    fs_xfs::group_write::restamp_crc(&mut sector, fs_xfs::group_write::agf::CRC);
    dev.write_at(agf_at, &sector).unwrap();
}

#[test]
fn a_new_file_that_does_not_fit_leaves_the_image_as_it_was() {
    let scratch = scratch_dir("refused-write");
    let img = scratch.path().join("v.img");
    ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(&img));
    leave_free(&img, 3);
    let before = image::Snapshot::of(&img);
    let result = fs_write(img.to_str().unwrap(), "/x", &pattern(5 * 4096, 1));
    assert!(!result.status.success(), "{}", stderr(&result));
    before.assert_unchanged(&img, "a file that does not fit");
    // Two blocks do fit.
    let result = fs_write(img.to_str().unwrap(), "/x", &pattern(2 * 4096, 1));
    assert!(result.status.success(), "{}", stderr(&result));
}

#[test]
fn a_chain_of_directories_that_does_not_fit_leaves_the_image_as_it_was() {
    let scratch = scratch_dir("refused-mkdir");
    let img = scratch.path().join("v.img");
    ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(&img));
    // Inodes for 61 directories, and no room for another chunk of them.
    leave_free(&img, 3);
    let before = image::Snapshot::of(&img);
    let path = "/d".repeat(70);
    let mkdir = |path: &str| {
        tool("fs.xfs")
            .arg(&img)
            .args(["mkdir", "--parents", path])
            .output()
            .unwrap()
    };
    let result = mkdir(&path);
    assert!(!result.status.success(), "{}", stderr(&result));
    before.assert_unchanged(&img, "a chain that does not fit");
    let result = mkdir(&"/d".repeat(60));
    assert!(result.status.success(), "{}", stderr(&result));
}
