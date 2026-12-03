//! A truncate this driver logs must be one the Linux kernel carries out.
//!
//! This is the first transaction that changes something other than an
//! inode, and the first with buffer items in it. Everything about it
//! that could be wrong is wrong quietly: a record whose dirty-chunk
//! bitmap does not match its data operations, whose block addresses are
//! in the wrong unit, or whose free-space tree is internally consistent
//! but disagrees with the group header, still checksums, is still found,
//! and is still replayed — onto a filesystem whose free space is then
//! wrong in a way nothing reports until two files are given the same
//! blocks.
//!
//! # The shape of the proof
//!
//! Nothing on disk is touched. Only the record is written, so:
//!
//! - the file becoming empty is something only the replay could have
//!   done;
//! - the blocks reappearing in the group's free space is what separates
//!   a truncate from an inode that merely says zero;
//! - the untouched neighbours still reading correctly is what catches
//!   free space handed out twice;
//! - and `xfs_repair` afterwards is what catches trees that are
//!   plausible on their own and inconsistent with each other.
//!
//! The last matters most here. A free-space tree can be well-formed,
//! ordered, and wrong — and the check that catches it is the one that
//! compares the two trees and the group header against each other.
//!
//! Fixtures are gitignored and the VM is not always up, so this skips
//! rather than fails when either is missing. Build them with
//! `chore fixtures -- truncate`.

use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

mod common;
use common::{kernel_run, repair, scratch, share};

/// Where this suite's scratch volumes live: under
/// `.vm-share/scratch/`, not beside the fixtures another suite is
/// reading while this one writes (#223).
const SUITE: &str = "truncate_replay_oracle";

/// The file the fixtures truncate.
const VICTIM: &str = "/victim";

/// A working image in the shared folder, removed when it goes out of
/// scope. Every other suite treats each `.img` there as a fixture, so
/// one left behind fails unrelated tests.
/// Log a truncate of the victim into a copy of `case`'s before-image,
/// then have the kernel replay it.
///
/// The case names which of the four merge outcomes the fixture was built
/// to produce, so a failure says which arrangement of free space broke
/// rather than only that something did.
fn replay_case(case: &str) -> Option<()> {
    let source = share().join(format!("xfstrunc-{case}-before.img"));
    if !source.exists() {
        return None;
    }
    let name = format!("xfs-trunc-{case}-scratch.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, &name);
    let image = scratch.guest();
    let img = scratch.path();

    let victim = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount");
        fs.lookup_path(VICTIM).expect("the victim is present").ino
    };

    {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let lsn = fs
            .truncate_to_zero(victim)
            .unwrap_or_else(|e| panic!("{case}: the truncate must be accepted: {e}"));
        assert_ne!(lsn, 0, "a record must be given a sequence number");
    }

    // NOTHING BUT THE LOG HAS CHANGED, and a read-only mount replays it
    // in memory (#90): the victim is already empty here, which is what
    // the kernel is asked to agree with below.
    {
        let dev = FileDevice::open(img).expect("open read-only");
        let fs = Filesystem::mount(Arc::new(dev))
            .expect("a volume whose log holds a record mounts, replaying it");
        let (inode, _) = fs.read_inode_raw(victim).expect("the victim inode");
        assert_eq!(
            inode.size, 0,
            "{case}: the victim still has a length after replaying the truncate"
        );
    }

    let script = format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            echo "SIZE $(stat -c %s "$m/victim")"
            echo "BLOCKS $(stat -c %b "$m/victim")"
            # The neighbours must still read back whole. Free space
            # handed out twice shows up here before it shows up
            # anywhere else.
            ok=yes
            for f in f1 f2 f4 f5; do
                [ -e "$m/$f" ] || continue
                cksum "$m/$f" >/dev/null 2>&1 || ok=no
                [ "$(stat -c %s "$m/$f")" = "1048576" ] || ok=no
            done
            echo "NEIGHBOURS $ok"
            echo "DF $(df --output=avail -k "$m" | tail -1)"
            # RETRIED ONCE. A busy unmount under a loaded runner is
            # ordinary and clears in a moment; one that does not is the
            # failure worth reporting, because the kernel writes the
            # summary counters at unmount and nothing else does.
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo "MOUNT_FAILED"
            dmesg | tail -12
        fi
        rmdir "$m" 2>/dev/null
        echo "REPAIR_BEGIN"
        xfs_repair -n "$img" 2>&1 && echo "REPAIR_RC=0" || echo "REPAIR_RC=$?"
        echo "REPAIR_END"
        rm -f "$img"
        echo "DONE"
        "#
    );

    // The replay always happens: the script runs in the harness guest,
    // and a guest that cannot be reached is a failure rather than a
    // fixture that went unjudged.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "{case}: the kernel refused the filesystem after the truncate was logged:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "{case}: the volume could not be unmounted, so the summary counters were \
         never written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` \
         for exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );

    let field = |key: &str| -> String {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{key} ")))
            .unwrap_or_else(|| panic!("{case}: the VM did not report {key}:\n{out}"))
            .trim()
            .to_string()
    };

    assert_eq!(
        field("SIZE"),
        "0",
        "{case}: the file should be empty after the replay\n{out}"
    );
    assert_eq!(
        field("BLOCKS"),
        "0",
        "{case}: the file should hold no blocks after the replay\n{out}"
    );
    assert_eq!(
        field("NEIGHBOURS"),
        "yes",
        "{case}: a neighbouring file no longer reads back correctly, which is what \
         free space handed out twice looks like\n{out}"
    );

    // A repair that finds nothing is what says the two trees and the
    // group header agree. Trees can be well-formed and still wrong.
    repair::assert_agreed(&out, &format!("{case}, after the replay"));

    Some(())
}

/// Every arrangement of neighbouring free space, replayed by the kernel.
#[test]
fn the_kernel_carries_out_a_truncate_this_driver_logged() {
    let mut ran = Vec::new();
    for case in ["lone", "after", "before", "between"] {
        match replay_case(case) {
            Some(()) => ran.push(case),
            None => eprintln!("{case}: no fixture for this case"),
        }
    }
    if ran.is_empty() {
        eprintln!(
            "no truncate fixtures; build them with \
             chore fixtures -- truncate"
        );
        return;
    }
    eprintln!("the kernel replayed the truncate for: {ran:?}");
}
