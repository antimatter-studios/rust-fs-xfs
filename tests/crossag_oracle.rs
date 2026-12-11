//! Freeing a file whose blocks are in more than one allocation group.
//!
//! Every other write fixture keeps its files inside one group, because
//! that is what an allocator does when there is room. A file bigger than
//! a group has no choice, and then nothing about "the group" is singular
//! any more: the free space goes back to two different headers, two sets
//! of free-space trees and two reverse maps.
//!
//! `truncate_to_zero` refused it:
//!
//! ```text
//! inode N has extents in allocation groups 1 and 3; freeing across
//! groups is not implemented
//! ```
//!
//! Safe, and a file larger than a group is ordinary rather than exotic —
//! 75 MB groups and a 100 MB file is all it takes.

use crate::common;
use common::{kernel_run, scratch};

/// Where this suite's scratch volumes live: under
/// `.vm-share/scratch/`, not beside the fixtures another suite is
/// reading while this one writes (#223).
const SUITE: &str = "crossag_oracle";

use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

/// Which groups a file's extents are in.
fn groups_of(fs: &Filesystem, path: &str) -> Vec<u32> {
    let inode = fs.lookup_path(path).expect("the file");
    let (inode, raw) = fs.read_inode_raw(inode.ino).expect("read it");
    let mut groups: Vec<u32> = fs
        .data_extents(&inode, &raw)
        .expect("its extents")
        .iter()
        .map(|e| fs.superblock().split_fsblock(e.startblock).0)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// Free the spanning file and let the kernel and the checker judge.
fn case(name: &str) {
    let source = common::fixture(&format!("xfscrossag-{name}.img"));
    let scratch_name = format!("xfs-crossag-{name}-scratch.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, &scratch_name);
    let image = scratch.guest();

    let (ino, groups, free_before) = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(scratch.path()).expect("open")))
            .expect("mount");
        let groups = groups_of(&fs, "/spanning");
        assert!(
            groups.len() > 1,
            "{name}: the fixture's file must span groups, or this proves nothing; it is in {groups:?}"
        );
        let free: Vec<u32> = (0..fs.superblock().agcount)
            .map(|ag| {
                fs.free_extents(ag)
                    .map(|e| e.iter().map(|x| x.blockcount).sum())
                    .unwrap_or(0)
            })
            .collect();
        (
            fs.lookup_path("/spanning").expect("the file").ino,
            groups,
            free,
        )
    };

    {
        let dev = FileDevice::open_rw(scratch.path()).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        fs.truncate_to_zero(ino)
            .unwrap_or_else(|e| panic!("{name}: freeing across groups should work: {e}"));
    }

    let script = format!(
        r#"
        m=$(mktemp -d)
        mounted=0
        for attempt in 1 2 3; do
            if mount -o loop,nouuid {image} "$m"; then
                [ "$(stat -c%s "$m/spanning")" = 0 ] && echo "EMPTIED" || echo "NOT_EMPTIED"
                # The file that was inside one group has to be untouched.
                [ "$(stat -c%s "$m/withingroup")" = 262144 ] && echo "NEIGHBOUR_OK" || echo "NEIGHBOUR_CHANGED"
                # RETRIED ONCE. A busy unmount under a loaded runner is
                # ordinary and clears in a moment; one that does not is the
                # failure worth reporting, because the kernel writes the
                # summary counters at unmount and nothing else does.
                if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
                mounted=$((mounted + 1))
            fi
            check=$(mktemp -u /tmp/repair-XXXXXX.img)
            cp --reflink=auto --sparse=always -- {image} "$check"
            out=$(xfs_repair -n "$check" 2>&1) && rc=0 || rc=$?
            rm -f "$check"
            case "$out" in
                *"valuable metadata changes in a log"*) continue ;;
                *) break ;;
            esac
        done
        rmdir "$m" 2>/dev/null
        [ "$mounted" -gt 0 ] || echo "MOUNT_FAILED"
        echo "REPAIR_BEGIN"
        echo "$out"
        echo "REPAIR_RC=$rc"
        echo "REPAIR_END"
        echo DONE
        "#
    );

    // The replay always happens: the script runs in the harness guest,
    // and a guest that cannot be reached is a failure rather than a
    // reason to judge nothing.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "{name}: the kernel refused the filesystem after a cross-group free:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "{name}: the volume could not be unmounted, so the summary counters were \
         never written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` \
         for exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );
    assert!(
        out.contains("EMPTIED"),
        "{name}: the file still holds bytes after being truncated\n{out}"
    );
    assert!(
        out.contains("NEIGHBOUR_OK"),
        "{name}: freeing one file changed another\n{out}"
    );
    assert!(
        out.contains("REPAIR_RC=0"),
        "{name}: xfs_repair objected after a cross-group free:\n{out}"
    );

    // EVERY GROUP THE FILE WAS IN GOT ITS BLOCKS BACK. Checking the
    // total alone would pass if one group received all of them, which is
    // the mistake this operation is most likely to make.
    let fs = Filesystem::mount(Arc::new(
        FileDevice::open(scratch.path()).expect("open after the replay"),
    ))
    .expect("mount after the replay");
    for ag in &groups {
        let after: u32 = fs
            .free_extents(*ag)
            .expect("free space")
            .iter()
            .map(|e| e.blockcount)
            .sum();
        let before = free_before[*ag as usize];
        assert!(
            after > before,
            "{name}: group {ag} held part of the file and got nothing back \
             ({before} blocks free before, {after} after)"
        );
    }
    eprintln!("{name}: freed inode {ino} across groups {groups:?}");
}

/// A file across several groups is freed, and every group involved gets
/// its blocks back.
#[test]
fn a_file_across_groups_is_freed_into_all_of_them() {
    let mut ran = Vec::new();
    // With and without a reverse map: the map is the harder one, because
    // each group keeps its own and a record has to come out of each.
    // BOTH CASES RUN. `chore fixtures` builds the crossag set in the
    // harness guest, so a before-image that is not there is that build
    // having failed rather than a geometry this machine cannot make.
    for name in ["plain", "rmap"] {
        case(name);
        ran.push(name);
    }
    eprintln!("freed across groups for: {ran:?}");
}
