//! A directory in a 2 KiB inode can hold more short names than one
//! directory block does, and leaves its inode for leaf form (#763).
//!
//! The driver makes 200 three-letter names in one directory. Past the
//! 165th, no offsets are left that a directory block could have. A create
//! used to go on past them, which the kernel refuses to read, and then be
//! refused itself, because it converted to one block and no further. The
//! kernel must list all 200 and `xfs_repair -n` must call the volume clean.

use crate::common;

use common::{kernel_run, repair, scratch, unsynced::UnsyncedFile};
use fs_core::BlockDevice;
use fs_xfs::{inode::Format, Filesystem};
use std::sync::Arc;

#[test]
fn the_kernel_reads_a_directory_that_outgrew_a_block_in_its_inode() {
    let volume = scratch::Volume::empty("short_form_to_leaf_oracle", "leaf.img", 300 * 1024 * 1024);
    let image = volume.guest();
    let built = kernel_run(&format!(
        "mkfs.xfs -q -f -i size=2048 {image} 2>&1 && echo MKFS_OK\necho DONE\n"
    ));
    assert!(built.contains("MKFS_OK"), "mkfs.xfs failed:\n{built}");
    {
        let dev = Arc::new(UnsyncedFile::open(volume.path().to_str().expect("UTF-8")));
        let fs = Filesystem::mount_rw(dev.clone() as Arc<dyn BlockDevice>).expect("mount_rw");
        let root = fs.superblock().rootino;
        let (dir, _) = fs.create_directory(root, b"d", 0o040755).expect("mkdir");
        let format = || fs.read_inode(dir).expect("the directory").format;
        for n in 100..300 {
            fs.create_file(dir, n.to_string().as_bytes(), 0o100644)
                .unwrap_or_else(|e| panic!("create {n}: {e}"));
            if n == 264 {
                assert_eq!(format(), Format::Local, "165 names are still short form");
            }
        }
        assert_eq!(format(), Format::Extents);
        assert!(dev.requested() > 0, "the driver never asked for a flush");
        dev.flush_for_real();
    }
    let out = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            if [ "$(ls -1 "$m/d")" = "$(seq 100 299)" ]; then echo ALL_LISTED; fi
            umount "$m" || echo UMOUNT_FAILED
        else
            echo MOUNT_FAILED
        fi
        rmdir "$m" 2>/dev/null
        {repair}
        rm -f "$img"
        echo DONE
        "#,
        repair = repair::script("$img"),
    ));
    assert!(
        out.contains("ALL_LISTED"),
        "the kernel does not list the 200 names:\n{out}"
    );
    repair::assert_agreed(&out, "the volume after the directory left its inode");
}
