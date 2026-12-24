//! The kernel reads a short-form directory whose entry offsets were given
//! out again (#763).
//!
//! On a `mkfs.xfs` volume the driver makes two directories, each holding
//! `keep`, one 250-byte name and `tail`. It renames the long name 20 times
//! in the first, which takes the offsets past what one directory block
//! holds, and 260 times in the second, which takes them past the two bytes
//! they are stored in and used to be refused. Then it creates `new` in
//! each.
//!
//! The kernel mounts the result, which replays the records, and must list
//! the names on the inodes the driver gave them; it then creates a name of
//! its own in each. `xfs_repair -n` must call the volume clean.

use crate::common;

use common::{kernel_run, repair, scratch, unsynced::UnsyncedFile};
use fs_core::BlockDevice;
use fs_xfs::{inode::Format, Filesystem};
use std::sync::Arc;

/// Each directory and how often its long name is renamed.
const DIRECTORIES: [(&str, usize); 2] = [("block", 20), ("field", 260)];

/// The 250-byte name the entry has after `n` renames.
fn long_name(n: usize) -> String {
    format!("{n:0>250}")
}

#[test]
fn the_kernel_reads_a_directory_whose_offsets_ran_out() {
    let volume = scratch::Volume::empty("short_form_offsets_oracle", "sf.img", 300 * 1024 * 1024);
    let image = volume.guest();
    let built = kernel_run(&format!(
        "mkfs.xfs -q -f {image} 2>&1 && echo MKFS_OK\necho DONE\n"
    ));
    assert!(built.contains("MKFS_OK"), "mkfs.xfs failed:\n{built}");

    let mut want = Vec::new();
    {
        let dev = Arc::new(UnsyncedFile::open(volume.path().to_str().expect("UTF-8")));
        let fs = Filesystem::mount_rw(dev.clone() as Arc<dyn BlockDevice>).expect("mount_rw");
        let root = fs.superblock().rootino;
        for (name, renames) in DIRECTORIES {
            let (dir, _) = fs
                .create_directory(root, name.as_bytes(), 0o040755)
                .expect("mkdir");
            let mut create = |entry: &str, finally: &str| {
                let (ino, _) = fs
                    .create_file(dir, entry.as_bytes(), 0o100644)
                    .unwrap_or_else(|e| panic!("create {finally} in {name}: {e}"));
                want.push(format!("{name} {ino} {finally}"));
            };
            create("keep", "keep");
            create(&long_name(0), &long_name(renames));
            create("tail", "tail");
            for n in 1..=renames {
                let (from, to) = (long_name(n - 1), long_name(n));
                fs.rename_in_directory(dir, from.as_bytes(), to.as_bytes())
                    .unwrap_or_else(|e| panic!("rename {n} in {name}: {e}"));
            }
            create("new", "new");
            assert_eq!(
                fs.read_inode(dir).expect("the directory").format,
                Format::Local,
                "{name} left short form, so its offsets were never judged"
            );
        }
        assert!(dev.requested() > 0, "the driver never asked for a flush");
        dev.flush_for_real();
    }

    let out = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            for d in block field; do
                ls -1i "$m/$d" 2>&1 | sed "s|^ *|ENTRY $d |"
                if : > "$m/$d/kernel"; then echo "KERNEL_CREATED $d"; fi
            done
            umount "$m" || echo UMOUNT_FAILED
        else
            echo MOUNT_FAILED
            dmesg | tail -12
        fi
        rmdir "$m" 2>/dev/null
        {repair}
        rm -f "$img"
        echo DONE
        "#,
        repair = repair::script("$img"),
    ));
    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the volume:\n{out}"
    );
    let mut listed: Vec<&str> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("ENTRY "))
        .collect();
    listed.sort_unstable();
    want.sort_unstable();
    assert_eq!(listed, want, "the replayed directories:\n{out}");
    for (name, _) in DIRECTORIES {
        assert!(
            out.lines()
                .any(|l| l.trim() == format!("KERNEL_CREATED {name}")),
            "the kernel could not add a name of its own to {name}:\n{out}"
        );
    }
    repair::assert_agreed(&out, "the volume after the offsets ran out");
}
