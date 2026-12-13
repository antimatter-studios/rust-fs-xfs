//! A volume with one inode damaged as older releases left it, for `damaged_chunk` and
//! `cli_damaged_chunk`.

#![allow(dead_code)]

use fs_core::{BlockDevice, BlockRead, FileDevice};
use fs_xfs::mkfs::{format, Options};
use fs_xfs::Filesystem;
use std::sync::Arc;

/// The volume, mounted for writing.
pub fn mount(device: FileDevice) -> Filesystem {
    Filesystem::mount_rw(Arc::new(device) as Arc<dyn BlockDevice>).expect("mount")
}

/// Inodes in a cluster here: 16 KiB of 512 bytes each.
pub const CLUSTER: u64 = 32;

pub struct Image(pub std::path::PathBuf);

impl Image {
    /// A volume with 100 files in its root: the root's chunk and one more.
    pub fn new(name: &str) -> Image {
        let path = std::env::temp_dir().join(format!("chunk-{name}-{}.img", std::process::id()));
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(512 << 20).expect("size");
        let image = Image(path);
        let opts = Options {
            block_size: 1024,
            agcount: Some(1),
            ..Options::default()
        };
        format(&image.device(), &opts).expect("format");
        let fs = mount(image.device());
        let root = fs.superblock().rootino;
        for i in 0..100 {
            fs.create_file(root, format!("f{i}").as_bytes(), 0o100644)
                .expect("create");
        }
        fs.unmount().expect("unmount");
        image
    }

    pub fn device(&self) -> FileDevice {
        FileDevice::open_rw(self.0.to_str().unwrap()).expect("open")
    }

    /// The inode a create gives next, asked of a copy.
    pub fn next(&self) -> u64 {
        let copy = Image(self.0.with_extension("copy"));
        std::fs::copy(&self.0, &copy.0).expect("copy");
        let fs = mount(copy.device());
        fs.create_file(fs.superblock().rootino, b"asked", 0o100644)
            .expect("create")
            .0
    }

    /// Zero one inode's `di_next_unlinked`, with a checksum that matches.
    pub fn damage(&self, ino: u64) {
        let at = mount(self.device()).inode_offset(ino).expect("offset");
        let device = self.device();
        let mut slot = [0u8; 512];
        device.read_at(at, &mut slot).expect("read");
        assert_eq!(slot[..2], *b"IN");
        assert_eq!(slot[96..100], [0xff; 4], "inode {ino} is sound so far");
        slot[96..100].fill(0);
        fs_xfs::group_write::restamp_crc(&mut slot, 100);
        device.write_at(at, &slot).expect("write");
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
