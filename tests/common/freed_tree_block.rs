//! A tree block freed by a shrink and given to a file (#664), shared by
//! `tests/freed_tree_block_reuse.rs` and its kernel oracle.
//!
//! On 1 KiB blocks an inode-tree leaf holds 60 chunk records. The
//! free-inode tree is grown to two levels by giving one inode back to each
//! of 61 full chunks, and shrunk by taking them again, which gives its old
//! root back to free space. Files of one block are then written until one
//! is given that block. Nothing is unmounted: the caller crashes.

use fs_xfs::Filesystem;
use std::collections::BTreeMap;

/// The file that was given the old root.
pub struct Landed {
    /// The block the free-inode tree's root was, which the file now holds.
    pub block: u32,
    /// The file's inode.
    pub ino: u64,
    /// Its path from the root.
    pub path: String,
    /// What it was written with.
    pub body: Vec<u8>,
}

/// The bytes a file's one block is written with: nothing a tree block holds.
pub fn body(n: usize) -> Vec<u8> {
    (0..1024).map(|i| (i * 7 + n * 13 + 1) as u8).collect()
}

/// Grow group 0's free-inode tree to two levels, shrink it to one, and
/// write files until one is given the block that was its root.
///
/// # Panics
///
/// When the volume is not one group of 1 KiB blocks with a free-inode
/// tree, so a step does not do what it is for.
pub fn shrink_then_reuse(fs: &Filesystem) -> Landed {
    let root = fs.superblock().rootino;

    // 63 chunks' worth of files, in directories of a hundred.
    let mut files: Vec<(u64, u64, String)> = Vec::new();
    for d in 0..41 {
        let (dir, _) = fs
            .create_directory(root, format!("d{d}").as_bytes(), 0o040755)
            .expect("mkdir");
        for i in 0..100 {
            let name = format!("f{i}");
            let (ino, _) = fs
                .create_file(dir, name.as_bytes(), 0o100644)
                .unwrap_or_else(|e| panic!("dir {d} file {i}: {e:?}"));
            files.push((dir, ino, name));
        }
    }
    let agi = fs.read_agi(0).expect("agi");
    assert_eq!(agi.free_level, 1, "the free-inode tree starts at one level");

    // ONE INODE BACK TO EACH FULL CHUNK until the free-inode tree outgrows
    // its one block. Every chunk but the newest is full: directories take
    // inodes too.
    let mut by_chunk: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (at, (_, ino, _)) in files.iter().enumerate() {
        by_chunk.entry(ino >> 6).or_default().push(at);
    }
    let newest = *by_chunk.keys().last().expect("files were made");
    let mut grown = false;
    for (_, at) in by_chunk.iter().filter(|(chunk, _)| **chunk != newest) {
        let (dir, _, name) = &files[at[0]];
        fs.unlink_file(*dir, name.as_bytes()).expect("unlink");
        if fs.read_agi(0).expect("agi").free_level == 2 {
            grown = true;
            break;
        }
    }
    assert!(grown, "the free-inode tree never reached two levels");
    let grown_root = fs.read_agi(0).expect("agi").free_root;

    // TAKE THEM AGAIN until the tree is one block. Its old root goes back.
    let (refill_dir, _) = fs
        .create_directory(root, b"refill", 0o040755)
        .expect("mkdir");
    let mut shrunk = false;
    for i in 0..200 {
        fs.create_file(refill_dir, format!("r{i}").as_bytes(), 0o100644)
            .expect("create");
        if fs.read_agi(0).expect("agi").free_level == 1 {
            shrunk = true;
            break;
        }
    }
    assert!(shrunk, "the free-inode tree never shrank back to one level");
    assert_ne!(fs.read_agi(0).expect("agi").free_root, grown_root);

    // FILES OF ONE BLOCK until one is given the tree's old root.
    let (data_dir, _) = fs.create_directory(root, b"data", 0o040755).expect("mkdir");
    for n in 0..64 {
        let name = format!("w{n}");
        let (ino, _) = fs
            .create_file(data_dir, name.as_bytes(), 0o100644)
            .expect("create");
        fs.write_into_empty_file(ino, &body(n)).expect("write");
        let (inode, raw) = fs.read_inode_raw(ino).expect("inode");
        let extents = fs.data_extents(&inode, &raw).expect("extents");
        if extents
            .iter()
            .any(|e| (e.startblock..e.startblock + e.blockcount).contains(&u64::from(grown_root)))
        {
            return Landed {
                block: grown_root,
                ino,
                path: format!("data/{name}"),
                body: body(n),
            };
        }
    }
    panic!("no file was given block {grown_root}, the free-inode tree's old root")
}
