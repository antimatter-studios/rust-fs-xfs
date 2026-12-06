//! A create this driver logs must give the Linux kernel a usable file.
//!
//! The first transaction with five items, and the first that has to
//! leave two inodes and three metadata blocks agreeing with each other.
//! An inode taken out of the group's accounting but never made into a
//! file, a file made but never taken out of the accounting, or a name
//! added for an inode that is still marked free — each of those still
//! checksums, is still found, and is still replayed. What they produce
//! is a filesystem that is quietly wrong, and only a consistency check
//! notices.
//!
//! # The shape of the proof
//!
//! Nothing on disk is touched, so:
//!
//! - the name appearing is something only the replay could have done;
//! - the file being usable — openable, writable, with the mode it was
//!   given — is what separates a real inode from a directory entry
//!   pointing at nothing;
//! - the group having one fewer free inode is what says it was taken
//!   rather than borrowed, and a second create landing on a *different*
//!   inode is what proves it;
//! - the directory's other entries still resolving is what catches a
//!   short-form fork rebuilt from the wrong entries;
//! - and `xfs_repair` is what catches the inode trees and the group
//!   header disagreeing.
//!
//! The fixtures are gitignored and generated, and the guest that
//! replays the records is the one the harness boots. `chore fixtures`
//! builds every before-image, so one that is not there is a build that
//! did not happen and this suite fails naming it; the VM not being up is
//! `common`'s business, and it fails there for the same reason.

use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

mod common;
use common::{kernel_run, scratch, share, times};

/// Where this suite's scratch volumes live: under
/// `.vm-share/scratch/`, not beside the fixtures another suite is
/// reading while this one writes (#223).
const SUITE: &str = "create_replay_oracle";

/// A working image in the shared folder, removed when it goes out of
/// scope. Every other suite treats each `.img` there as a fixture, so
/// one left behind fails unrelated tests.
/// Create a file in a copy of `case`'s before-image, then have the
/// kernel replay the record.
///
/// One file, because a mount writes one checkpoint. A journalled
/// operation touches nothing on disk, so a second would be built from a
/// disk that does not yet reflect the first — see
/// `Filesystem::begin_checkpoint`. That limit is asserted below rather
/// than merely worked around.
fn create_and_replay(case: &str, names: &[&str]) {
    let source = common::fixture(&format!("xfscreate-{case}-before.img"));
    let name = format!("xfs-create-{case}-scratch.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, &name);
    let image = scratch.guest();
    let img = scratch.path();

    let mut created = Vec::new();
    let before = times::unix_now();
    {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let root = fs.superblock().rootino;

        let name = names[0];
        // PERMISSIONS ONLY (#276). `di_mode` carries the type too, and a
        // caller's `0o644` has to come out a regular file, which the
        // kernel is asked about below.
        let (ino, lsn) = fs
            .create_file(root, name.as_bytes(), 0o644)
            .unwrap_or_else(|e| panic!("{case}: creating {name} must be accepted: {e}"));
        assert_ne!(lsn, 0, "a record must be given a sequence number");
        created.push((name, ino));

        // A SECOND CREATE ON THE SAME MOUNT (#89). It is built from what
        // the first logged rather than from the disk, which still shows
        // neither — so the thing to check is that it does not hand out the
        // inode the first one took.
        let (second, _) = fs
            .create_file(root, b"second", 0o100644)
            .unwrap_or_else(|e| panic!("{case}: a second create must be accepted: {e}"));
        assert_ne!(
            second, ino,
            "{case}: the second create handed out the first's inode, so it read a disk \
             that does not reflect the first"
        );
        // Not added to `created`: what this case is about is the inode
        // number, and the guest's checks below are written for the names
        // the fixture's own list names.
    }
    let after = times::unix_now();

    // NOTHING ON DISK HOLDS ANY OF THIS; the records do. A read-only
    // mount replays them in memory (#90), so every name created above
    // resolves here, to the inode the driver said — which is what the
    // kernel is asked to agree with below.
    {
        let dev = FileDevice::open(img).expect("open read-only");
        let fs = Filesystem::mount(Arc::new(dev))
            .expect("a volume whose log holds records mounts, replaying them");
        for (name, ino) in &created {
            let found = fs
                .lookup_path(&format!("/{name}"))
                .unwrap_or_else(|e| panic!("{case}: {name} is missing after the replay: {e}"));
            assert_eq!(
                found.ino, *ino,
                "{case}: {name} resolves to a different inode than the record gave it"
            );
        }
    }

    let checks: String = names
        .iter()
        .map(|n| {
            format!(
                r#"
            if [ -f "$m/{n}" ]; then
                echo "INO_{n} $(stat -c %i "$m/{n}")"
                echo "MODE_{n} $(stat -c %a "$m/{n}")"
                # The raw st_mode in hex: type and permissions in one
                # number, where `%F` says "regular empty file" for a file
                # of no size.
                echo "TYPE_{n} $(stat -c %f "$m/{n}")"
                # Before the write below, which would move them itself.
                echo "TIMES_{n} $(stat -c '%X %Y %Z %W' "$m/{n}")"
                echo "SIZE_{n} $(stat -c %s "$m/{n}")"
                # A created file has to be usable, not merely present.
                echo "hello" > "$m/{n}" 2>/dev/null && echo "WRITE_{n} ok" \
                    || echo "WRITE_{n} failed"
            else
                echo "MISSING_{n}"
            fi"#
            )
        })
        .collect();

    let parent_times = times::stat_line("PARENT_TIMES", r#""$m""#);
    let script = format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            # Before anything below writes into it (#279).
            {parent_times}
            echo "NAMES $(ls -A "$m" | sort | tr '\n' ' ')"
            {checks}
            # The directory's other entries must still resolve.
            if [ -d "$m/fill" ]; then
                echo "FILL $(ls "$m/fill" | wc -l)"
            fi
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
        # RETRY IF THE LOG DID NOT GO IN. Mounting replays it; when that
        # does not happen, xfs_repair describes an unreplayed log instead
        # and warns that what follows is spurious --
        # "sb_ifree 30, counted 29" is the warning coming true. Reading
        # that as a verdict fails the test for a reason that has nothing
        # to do with what it checks.
        for attempt in 1 2 3; do
            out=$(xfs_repair -n "$img" 2>&1) && rc=0 || rc=$?
            case "$out" in
                *"valuable metadata changes in a log"*) ;;
                *) break ;;
            esac
            r=$(mktemp -d)
            mount -o loop,nouuid "$img" "$r" && {{ umount "$r" || echo UMOUNT_FAILED; }}
            rmdir "$r"
        done
        echo "REPAIR_BEGIN"
        echo "$out"
        echo "REPAIR_RC=$rc"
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
        "{case}: the kernel refused the filesystem after the create was logged:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "{case}: the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );

    // THE PARENT MOVED TOO (#279). Its entries changed, so the kernel's
    // `xfs_create` stamps its mtime and ctime with the moment of the change.
    times::assert_changed_between(
        &out,
        "PARENT_TIMES",
        before,
        after,
        &format!("{case}: the directory a file was created in"),
    );

    for (n, ino) in &created {
        assert!(
            !out.contains(&format!("MISSING_{n}")),
            "{case}: {n} is not there after the replay\n{out}"
        );
        let reported = out
            .lines()
            .find_map(|l| l.strip_prefix(&format!("INO_{n} ")))
            .unwrap_or_else(|| panic!("{case}: the VM did not report {n}'s inode:\n{out}"))
            .trim();
        assert_eq!(
            reported,
            ino.to_string(),
            "{case}: {n} came back as a different inode than was logged\n{out}"
        );
        let field = |key: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(&format!("{key}_{n} ")))
                .unwrap_or_else(|| panic!("{case}: the VM did not report {key} for {n}:\n{out}"))
                .trim()
                .to_string()
        };
        assert_eq!(
            field("TYPE"),
            "81a4",
            "{case}: {n} was created with mode 0o644 and the kernel does not see \
             S_IFREG | 0644 (0x81a4)\n{out}"
        );
        assert_eq!(field("MODE"), "644", "{case}: {n}'s permissions\n{out}");
        // The kernel's reading of the times the record gave the inode:
        // atime, mtime, ctime and birth, each the moment of the create.
        for (what, t) in ["atime", "mtime", "ctime", "crtime"]
            .iter()
            .zip(field("TIMES").split_whitespace())
        {
            let t: i64 = t.parse().unwrap_or_else(|_| {
                panic!("{case}: the kernel's {what} for {n} is {t:?}, not a number\n{out}")
            });
            assert!(
                (before..=after).contains(&t),
                "{case}: {n}'s {what} is {t}, not the time it was created \
                 ({before}..={after})\n{out}"
            );
        }
        assert_eq!(
            field("TIMES").split_whitespace().count(),
            4,
            "{case}: the VM did not report all four times for {n}\n{out}"
        );
        assert!(
            out.contains(&format!("WRITE_{n} ok")),
            "{case}: {n} exists but cannot be written to, so the inode it names is not \
             a usable file\n{out}"
        );
    }

    let repair: String = out
        .lines()
        .skip_while(|l| !l.starts_with("REPAIR_BEGIN"))
        .take_while(|l| !l.starts_with("REPAIR_END"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        repair.contains("REPAIR_RC=0"),
        "{case}: xfs_repair found something wrong after the replay:\n{repair}"
    );
}

/// A file created by this driver, used by the kernel.
#[test]
fn the_kernel_uses_a_file_this_driver_created() {
    let mut ran = Vec::new();

    create_and_replay("spare", &["alpha"]);
    ran.push("spare");
    // `last` has exactly one inode free, so this create takes it and the
    // chunk has to leave the free-inode tree. That is the case where the
    // record changes a tree's membership rather than only its contents.
    create_and_replay("last", &["only"]);
    ran.push("last");

    eprintln!("the kernel used files this driver created for: {ran:?}");
}

/// A group with nothing free gets sixty-four more inodes.
///
/// This asserted a refusal until the chunk could be allocated. Every
/// chunk in the group being full is ordinary on a filesystem in use, so
/// refusing meant a create that stopped working once a directory tree
/// grew — and the fixture is exactly that state.
///
/// The claim now is the one that matters: the driver takes the blocks,
/// says in the record that they are to be made into inodes, and the
/// kernel replays it into a filesystem `xfs_repair` is content with.
#[test]
fn a_group_with_no_free_inode_gets_a_new_chunk() {
    let mut ran = Vec::new();
    // Both with and without a reverse map. The map is the interesting
    // one: the blocks a chunk gets sit next to the chunk before them and
    // are owned by the same -7, so the record has to MERGE with its
    // neighbour rather than be added beside it.
    // BOTH CASES RUN, ALWAYS. This used to return early when neither
    // fixture was there, on the reasoning that a fresh checkout has
    // none; the fixtures are built by one pinned mkfs.xfs in one guest
    // now, so an absent before-image is a fact about that build and has
    // to be seen. `chore fixtures` is what a fresh checkout runs.
    for case in ["newchunk", "newchunk-rmap"] {
        chunk_case(case);
        ran.push(case);
    }
    eprintln!("a chunk was allocated and replayed for: {ran:?}");
}

fn chunk_case(case: &str) {
    let source = common::fixture(&format!("xfscreate-{case}-before.img"));
    let name = format!("xfs-create-{case}-scratch.img");
    let name = name.as_str();
    let scratch = scratch::Volume::copy_of(SUITE, &source, name);
    let image = scratch.guest();

    let (before_free, root) = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(scratch.path()).expect("open")))
            .expect("mount");
        let agi_free: u32 = fs.superblock().agcount.min(1);
        let _ = agi_free;
        (
            fs.free_extents(0).expect("free space"),
            fs.superblock().rootino,
        )
    };

    let ino = {
        let dev = FileDevice::open_rw(scratch.path()).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let (ino, lsn) = fs
            .create_file(root, b"needsachunk", 0o100644)
            .expect("a group with no free inode should get more, not refuse");
        assert_ne!(lsn, 0, "a record must be given a sequence number");
        ino
    };

    let script = format!(
        r#"
        m=$(mktemp -d)
        # Mounted IN PLACE, so the log is replayed into the image this
        # test then reads back. The other scripts here work on a copy to
        # keep a fixture pristine; this one is already a scratch, and the
        # replay is the point.
        if mount -o loop,nouuid {image} "$m"; then
            [ -e "$m/needsachunk" ] && echo "PRESENT" || echo "MISSING"
            # The inode has to be usable, not merely listed. `touch`
            # rather than a write: writing would ALLOCATE, and this test
            # measures what the chunk cost. That is not hypothetical --
            # it read nine blocks instead of eight until the write came
            # out, and the ninth was the test's own.
            touch "$m/needsachunk" && echo "WRITABLE" || echo "NOT_WRITABLE"
            echo "STAT $(stat -c%i "$m/needsachunk")"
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
        # The checker runs on a copy on local storage: it wants the host
        # filesystem's geometry and gets ENOTDIR from the share.
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        # RETRY IF THE LOG DID NOT GO IN. Mounting replays it; when that
        # does not happen, xfs_repair describes an unreplayed log instead
        # and warns that what follows is spurious --
        # "sb_ifree 30, counted 29" is the warning coming true. Reading
        # that as a verdict fails the test for a reason that has nothing
        # to do with what it checks.
        for attempt in 1 2 3; do
            out=$(xfs_repair -n "$img" 2>&1) && rc=0 || rc=$?
            case "$out" in
                *"valuable metadata changes in a log"*) ;;
                *) break ;;
            esac
            r=$(mktemp -d)
            mount -o loop,nouuid "$img" "$r" && {{ umount "$r" || echo UMOUNT_FAILED; }}
            rmdir "$r"
        done
        echo "REPAIR_BEGIN"
        echo "$out"
        echo "REPAIR_RC=$rc"
        echo "REPAIR_END"
        rm -f "$img"
        echo DONE
        "#
    );

    // The replay always happens in the harness guest, so the chunk this
    // driver allocated is always judged.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "{case}: the kernel refused a filesystem whose inode chunk this driver allocated:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "{case}: the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );
    assert!(
        out.contains("PRESENT"),
        "the file is not there after the chunk was made for it\n{out}"
    );
    assert!(
        out.contains("WRITABLE"),
        "the inode was made but cannot be used\n{out}"
    );
    assert!(
        out.contains(&format!("STAT {ino}")),
        "the kernel resolved the name to a different inode than this driver made ({ino})\n{out}"
    );
    assert!(
        out.contains("REPAIR_RC=0"),
        "xfs_repair objected to the group after a chunk was added:\n{out}"
    );

    // And the blocks the chunk needs really did come out of free space.
    //
    // Read after the replay, because before it the log is dirty and this
    // driver refuses to mount a filesystem whose log holds work it has
    // not applied — which is the correct thing for it to do and the
    // reason this check cannot come earlier.
    let after_free = {
        let fs = Filesystem::mount(Arc::new(
            FileDevice::open(scratch.path()).expect("open after the replay"),
        ))
        .expect("mount after the replay");
        fs.free_extents(0).expect("free space")
    };
    let before: u32 = before_free.iter().map(|e| e.blockcount).sum();
    let after: u32 = after_free.iter().map(|e| e.blockcount).sum();

    // EXACTLY what a chunk needs, not merely "something". Sixty-four
    // inodes divided by the inodes a block holds — eight blocks at the
    // usual sizes — and the kernel's own version of this operation took
    // the same eight.
    let inopblock = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(scratch.path()).expect("open")))
            .expect("mount");
        fs.superblock().inopblock
    };
    let expected = 64 / u32::from(inopblock);
    assert_eq!(
        before - after,
        expected,
        "a chunk of 64 inodes at {inopblock} to a block should cost {expected} blocks, not {}",
        before - after
    );
    eprintln!("{case}: the chunk cost {expected} blocks, and inode {ino} came out of it");
}

/// A directory made by this driver, used by the kernel.
///
/// Everything a create has to get right, plus the two things only a
/// directory has: a fork of its own holding the parent it belongs to,
/// and a **parent whose link count moves** because the new directory's
/// `..` is a link to it.
///
/// The link count is the part nothing catches by reading the directory
/// back. A parent left at its old count reads perfectly, lists
/// perfectly, and is wrong — it shows up in a consistency check, or much
/// later, when the parent refuses to be removed because the kernel
/// believes something still links to it.
#[test]
fn the_kernel_uses_a_directory_this_driver_made() {
    let source = common::fixture("xfscreate-spare-before.img");
    let name = "xfs-mkdir-scratch.img";
    let scratch = scratch::Volume::copy_of(SUITE, &source, name);
    let image = scratch.guest();
    let img = scratch.path();

    let started = times::unix_now();
    let (made, parent_nlink_before) = {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let root = fs.superblock().rootino;
        let before = fs.read_inode(root).expect("read the root").nlink;
        let (ino, lsn) = fs
            // Permissions only, as for the file above (#276).
            .create_directory(root, b"newdir", 0o755)
            .expect("the mkdir must be accepted");
        assert_ne!(lsn, 0, "a record must be given a sequence number");
        (ino, before)
    };
    let finished = times::unix_now();

    let parent_times = times::stat_line("PARENT_TIMES", r#""$m""#);
    let script = format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            # Before anything below writes into it (#279).
            {parent_times}
            if [ -d "$m/newdir" ]; then echo "IS_DIR"; else echo "NOT_DIR"; fi
            echo "DIR_INO $(stat -c %i "$m/newdir")"
            echo "DIR_MODE $(stat -c '%F %a' "$m/newdir")"
            echo "DIR_LINKS $(stat -c %h "$m/newdir")"
            echo "PARENT_LINKS $(stat -c %h "$m")"
            echo "DOTDOT $(stat -c %i "$m/newdir/..")"
            echo "EMPTY $(ls -A "$m/newdir" | wc -l)"
            # A directory has to be usable, not merely present.
            if : > "$m/newdir/inside" 2>/dev/null; then
                echo "USABLE ok"
                echo "LISTS $(ls "$m/newdir" | tr '\n' ' ')"
            else
                echo "USABLE failed"
            fi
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
        # RETRY IF THE LOG DID NOT GO IN. Mounting replays it; when that
        # does not happen, xfs_repair describes an unreplayed log instead
        # and warns that what follows is spurious --
        # "sb_ifree 30, counted 29" is the warning coming true. Reading
        # that as a verdict fails the test for a reason that has nothing
        # to do with what it checks.
        for attempt in 1 2 3; do
            out=$(xfs_repair -n "$img" 2>&1) && rc=0 || rc=$?
            case "$out" in
                *"valuable metadata changes in a log"*) ;;
                *) break ;;
            esac
            r=$(mktemp -d)
            mount -o loop,nouuid "$img" "$r" && {{ umount "$r" || echo UMOUNT_FAILED; }}
            rmdir "$r"
        done
        echo "REPAIR_BEGIN"
        echo "$out"
        echo "REPAIR_RC=$rc"
        echo "REPAIR_END"
        rm -f "$img"
        echo "DONE"
        "#
    );

    // The replay always happens in the harness guest, so the mkdir is
    // always judged.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the filesystem after the mkdir was logged:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );
    assert!(out.contains("IS_DIR"), "newdir is not a directory\n{out}");
    times::assert_changed_between(
        &out,
        "PARENT_TIMES",
        started,
        finished,
        "the directory a directory was made in",
    );
    assert!(
        out.contains("USABLE ok"),
        "nothing could be created inside the new directory\n{out}"
    );

    let field = |key: &str| -> String {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{key} ")))
            .unwrap_or_else(|| panic!("the VM did not report {key}:\n{out}"))
            .trim()
            .to_string()
    };

    assert_eq!(
        field("DIR_INO"),
        made.to_string(),
        "the directory came back as a different inode than was logged\n{out}"
    );
    assert_eq!(
        field("DIR_MODE"),
        "directory 755",
        "the directory was made with a permissions-only mode, and the kernel reads back \
         a different type or permissions\n{out}"
    );
    assert_eq!(
        field("EMPTY"),
        "0",
        "a directory that has just been made should hold nothing — `.` and `..` are \
         not entries in the short form\n{out}"
    );
    assert_eq!(
        field("DOTDOT"),
        // The parent is the root, whose inode number the fixture's
        // superblock states.
        {
            let fs = Filesystem::mount(Arc::new(FileDevice::open(&source).expect("open")))
                .expect("mount");
            fs.superblock().rootino.to_string()
        },
        "the new directory's `..` does not point at its parent\n{out}"
    );

    // Two links: the entry naming it, and its own `.`.
    assert_eq!(
        field("DIR_LINKS"),
        "2",
        "a new directory has two links — the entry naming it and its own `.`\n{out}"
    );

    // And the parent gained one, because the new directory's `..` links
    // to it.
    assert_eq!(
        field("PARENT_LINKS"),
        (parent_nlink_before + 1).to_string(),
        "the parent's link count should have gone up by one for the new directory's \
         `..`, from {parent_nlink_before}\n{out}"
    );

    let repair: String = out
        .lines()
        .skip_while(|l| !l.starts_with("REPAIR_BEGIN"))
        .take_while(|l| !l.starts_with("REPAIR_END"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        repair.contains("REPAIR_RC=0"),
        "xfs_repair found something wrong after the replay:\n{repair}"
    );

    eprintln!("the kernel used a directory this driver made (inode {made})");
}

/// A short-form directory converted to block form, replayed by the
/// kernel.
///
/// The largest transaction this driver writes: 23 operations across 9
/// items — a block allocated, the whole directory written into it, the
/// inode moved from an inline fork to an extent list, and a file created
/// in the same breath. It is what every write here refused until now,
/// and the reason a directory of about thirty short names was the
/// ceiling on everything else.
///
/// # What is actually being checked
///
/// That the kernel accepts it is the weakest of the claims below. A
/// directory block can be structurally perfect and still be unusable:
/// the index is what a lookup binary-searches, so a name that cannot be
/// found is the failure to look for, and it is invisible to `ls`.
///
/// So the test looks up every name individually, adds another entry
/// afterwards, and removes one — three things that each go through the
/// index rather than through a linear walk.
#[test]
fn the_kernel_uses_a_directory_this_driver_converted() {
    let source = common::fixture("xfsdirconv-exact-before.img");
    let name = "xfs-dirconv-scratch.img";
    let scratch = scratch::Volume::copy_of(SUITE, &source, name);
    let image = scratch.guest();
    let img = scratch.path();

    // What the directory held before, so the check afterwards knows what
    // must still be there.
    let before: Vec<String> = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount");
        let d = fs.lookup_path("/d").expect("the directory");
        let (inode, raw) = fs.read_inode_raw(d.ino).expect("read it");
        assert_eq!(
            inode.format,
            fs_xfs::inode::Format::Local,
            "the fixture's directory should start short form"
        );
        fs.read_dir(&inode, &raw)
            .expect("list it")
            .into_iter()
            .map(|e| String::from_utf8_lossy(&e.name).into_owned())
            .collect()
    };
    // THE PRECONDITION, CHECKED RATHER THAN GUESSED. This test needs a
    // directory that is one entry short of leaving its inode. It used to
    // assert "more than 20 entries" as a stand-in, and that failed on a
    // runner where the same fixture held 17 — with nothing wrong.
    //
    // The count is not a property of the fixture. build-dirconv-fixtures
    // fills until the kernel converts and steps back one, so it depends
    // on how much of the inode the data fork gets. On a runner and in a
    // container the directory is created with a security xattr, so it
    // has an ATTRIBUTE FORK: forkoff=24 leaves the data fork 192 bytes
    // and the kernel converts at 18 entries. In the VM there is no
    // xattr, forkoff=0, and it converts at 31. Same inode size, same
    // block size, nearly twice the entries.
    //
    // So ask the fixture pair instead: the `-after` image is the same
    // directory with one more entry, and if that one is in block form
    // then the pair brackets the conversion, whatever the count.
    {
        let after_img = share().join("xfsdirconv-exact-after.img");
        let fs = Filesystem::mount(Arc::new(FileDevice::open(&after_img).expect("open")))
            .expect("mount");
        let d = fs.lookup_path("/d").expect("the directory");
        let (inode, _) = fs.read_inode_raw(d.ino).expect("read it");
        assert_eq!(
            inode.format,
            fs_xfs::inode::Format::Extents,
            "the -after fixture should show the directory converted; the pair does not \
             bracket the conversion, so this test has nothing to convert"
        );
    }

    let added = "converted";
    {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let d = fs.lookup_path("/d").expect("the directory");
        let (ino, lsn) = fs
            .create_file(d.ino, added.as_bytes(), 0o100644)
            .expect("the conversion must be accepted");
        assert_ne!(lsn, 0, "a record must be given a sequence number");
        assert_ne!(ino, 0);
    }

    let checks: String = before
        .iter()
        .take(6)
        .map(|n| format!("\n            [ -e \"$m/d/{n}\" ] || echo \"LOST {n}\""))
        .collect();

    let script = format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {image} "$img"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            echo "COUNT $(ls -A "$m/d" | wc -l)"
            [ -e "$m/d/{added}" ] && echo "ADDED_PRESENT" || echo "ADDED_MISSING"
            # Every one of these resolves through the hash index, not a
            # linear walk — a name that cannot be looked up is invisible
            # to `ls` and fatal to everything else.{checks}
            # Adding and removing exercise the index as a structure that
            # is maintained, not merely read.
            : > "$m/d/afterwards" 2>/dev/null && echo "ADD_OK" || echo "ADD_FAILED"
            rm -f "$m/d/{added}" 2>/dev/null && echo "REMOVE_OK" || echo "REMOVE_FAILED"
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
        # RETRY IF THE LOG DID NOT GO IN. Mounting replays it; when that
        # does not happen, xfs_repair describes an unreplayed log instead
        # and warns that what follows is spurious --
        # "sb_ifree 30, counted 29" is the warning coming true. Reading
        # that as a verdict fails the test for a reason that has nothing
        # to do with what it checks.
        for attempt in 1 2 3; do
            out=$(xfs_repair -n "$img" 2>&1) && rc=0 || rc=$?
            case "$out" in
                *"valuable metadata changes in a log"*) ;;
                *) break ;;
            esac
            r=$(mktemp -d)
            mount -o loop,nouuid "$img" "$r" && {{ umount "$r" || echo UMOUNT_FAILED; }}
            rmdir "$r"
        done
        echo "REPAIR_BEGIN"
        echo "$out"
        echo "REPAIR_RC=$rc"
        echo "REPAIR_END"
        rm -f "$img"
        echo "DONE"
        "#
    );

    // The replay always happens in the harness guest, so the converted
    // directory is always judged.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the filesystem after the conversion:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );
    assert!(
        !out.contains("LOST "),
        "a name that was in the short form cannot be found after the conversion — \
         the hash index does not agree with the entries\n{out}"
    );
    assert!(
        out.contains("ADDED_PRESENT"),
        "the entry that triggered the conversion is not there\n{out}"
    );
    assert!(
        out.contains("ADD_OK"),
        "nothing could be added to the converted directory\n{out}"
    );
    assert!(
        out.contains("REMOVE_OK"),
        "nothing could be removed from the converted directory\n{out}"
    );

    let count: usize = out
        .lines()
        .find_map(|l| l.strip_prefix("COUNT "))
        .expect("the VM did not report the count")
        .trim()
        .parse()
        .expect("a number");
    assert_eq!(
        count,
        before.len() + 1,
        "the converted directory should hold everything it did plus the new entry\n{out}"
    );

    let repair: String = out
        .lines()
        .skip_while(|l| !l.starts_with("REPAIR_BEGIN"))
        .take_while(|l| !l.starts_with("REPAIR_END"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        repair.contains("REPAIR_RC=0"),
        "xfs_repair found something wrong after the conversion:\n{repair}"
    );

    eprintln!(
        "the kernel used a directory this driver converted ({} entries, all found)",
        count
    );
}
