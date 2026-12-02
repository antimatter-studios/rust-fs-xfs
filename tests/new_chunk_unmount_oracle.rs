//! Files in a new inode chunk are readable after a clean unmount.
//!
//! A create that needs a new chunk has recovery initialise its 64 inodes. A clean
//! unmount leaves nothing to recover, so the driver writes all 64 itself. The
//! kernel refuses a cluster in which one of them does not end its unlinked list
//! (`di_next_unlinked`, all ones). mkfs.xfs makes one chunk, so 200 files need more.

mod common;

use common::{kernel_run, scratch};
use fs_core::{BlockDevice, FileDevice};
use fs_xfs::Filesystem;
use std::sync::Arc;

/// What file `i` of directory `d` holds: 3000 bytes only it has.
fn content(d: usize, i: usize) -> Vec<u8> {
    format!("content of {d}/{i}\n").repeat(300).into_bytes()[..3000].to_vec()
}

#[test]
fn files_in_a_new_inode_chunk_survive_a_clean_unmount() {
    let volume = scratch::Volume::empty("new_chunk_unmount_oracle", "chunk.img", 300 * 1024 * 1024);
    let image = volume.guest();
    let built = kernel_run(&format!(
        "mkfs.xfs -q -f {image} 2>&1 && echo MKFS_OK\necho DONE\n"
    ));
    assert!(built.contains("MKFS_OK"), "mkfs.xfs failed:\n{built}");
    {
        let dev = FileDevice::open_rw(volume.path().to_str().unwrap()).expect("open");
        let fs = Filesystem::mount_rw(Arc::new(dev) as Arc<dyn BlockDevice>).expect("mount_rw");
        let root = fs.superblock().rootino;
        for d in 0..2 {
            let (dir, _) = fs
                .create_directory(root, format!("d{d}").as_bytes(), 0o040755)
                .expect("mkdir");
            for i in 0..100 {
                let (ino, _) = fs
                    .create_file(dir, format!("f{i}").as_bytes(), 0o100644)
                    .expect("create");
                fs.write_into_empty_file(ino, &content(d, i))
                    .expect("write");
            }
        }
        fs.unmount().expect("unmount");
    }
    let out = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp {image} "$img"
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            whole=0
            for d in 0 1; do
                for i in $(seq 0 99); do
                    for n in $(seq 300); do echo "content of $d/$i"; done > /tmp/long
                    head -c 3000 /tmp/long > /tmp/want
                    cat "$m/d$d/f$i" > /tmp/got 2>/dev/null || continue
                    if [ "$(sha256sum < /tmp/got)" = "$(sha256sum < /tmp/want)" ]; then
                        whole=$((whole + 1))
                    fi
                done
            done
            echo "WHOLE $whole"
            umount "$m" || echo UMOUNT_FAILED
        else
            echo MOUNT_FAILED
        fi
        dmesg | grep -E 'XFS.*(orrupt|error)' | tail -3 || true
        rmdir "$m" 2>/dev/null || true
        echo "REPAIR_BEGIN"
        xfs_repair -n "$img" >/tmp/repair.out 2>&1 && echo "REPAIR_RC=0" || echo "REPAIR_RC=$?"
        head -c 4000 /tmp/repair.out
        echo "REPAIR_END"
        rm -f "$img"
        echo DONE
        "#
    ));
    assert!(
        out.contains("WHOLE 200\n"),
        "the kernel does not read all 200 files whole:\n{out}"
    );
    assert!(
        out.contains("REPAIR_RC=0"),
        "xfs_repair found damage:\n{out}"
    );
}
