//! A create inside a directory with a default ACL inherits it as the
//! kernel's own create does, and a create anywhere else inherits nothing
//! (#390, which replaced the refusal of #284).
//!
//! When the kernel creates an inode in a directory carrying a default ACL
//! (`SGI_ACL_DEFAULT` on disk), `posix_acl_create` gives the new inode an
//! access ACL derived from it, its mode narrowed by it, and a new directory
//! a copy of it as its own default. This driver now does the same.
//!
//! The reference is the kernel itself, in the guest: it sets the ACLs,
//! shows that its own create in that directory inherits one (which is
//! why the driver must not pretend to), and afterwards replays what the
//! driver did log. `xfs_repair -n` grades the volume before and after.
//!
//! `xfs_repair` runs on a copy in the guest's own `/tmp`, as
//! `create_replay_oracle` does, not on the shared file itself.

use crate::common;

use common::{kernel_run, repair, scratch, share};
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

/// Where this suite's scratch volume lives, under `.vm-share/scratch/`
/// (#223).
const SUITE: &str = "create_default_acl_oracle";

/// Directories the kernel sets up, and whether a create in each must be
/// refused. `inherit` carries a default ACL. `access` carries only an
/// access ACL, which a create does not inherit. `lookalike` carries a
/// *user* attribute with the default ACL's stored name, which is not an
/// ACL. `plain` carries nothing.
/// Each directory, and whether it carries a default ACL to pass on.
const DIRS: [(&str, bool); 4] = [
    ("inherit", true),
    ("access", false),
    ("lookalike", false),
    ("plain", false),
];

fn inode_of(out: &str, what: &str) -> u64 {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("INO {what} ")))
        .unwrap_or_else(|| panic!("the guest did not report {what}'s inode:\n{out}"))
        .trim()
        .parse()
        .expect("an inode number")
}

#[test]
fn a_create_under_a_default_acl_inherits_it_as_the_kernels_own_create_does() {
    // THE SHARED DIRECTORY IS ALWAYS THERE: `chore fixtures` makes it,
    // and an absent one is that build not having happened.
    assert!(
        share().is_dir(),
        "{} is not there: `chore fixtures` makes the shared directory this suite \
         writes its scratch volume into. Tests never skip on a missing fixture.",
        share().display()
    );
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("v5-{}.img", std::process::id()),
        400 * 1024 * 1024,
    );
    let name = volume.guest();

    let built = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {name} 2>&1 && echo MKFS_OK
        m=$(mktemp -d)
        mount -o loop {name} "$m" && echo MOUNT_OK
        mkdir "$m/inherit" "$m/access" "$m/lookalike" "$m/plain"
        setfacl -d -m u:1003:rwx,g:1004:rx "$m/inherit" \
            && setfacl -m u:1005:rx "$m/access" \
            && setfattr -n user.SGI_ACL_DEFAULT -v x "$m/lookalike" \
            && echo SET_OK
        # What the kernel does with the same create: the new file inherits.
        : > "$m/inherit/by-kernel"
        mkdir "$m/inherit/by-kernel-dir"
        getfattr --absolute-names -n system.posix_acl_access "$m/inherit/by-kernel" \
            >/dev/null 2>&1 && echo KERNEL_INHERITED
        for d in inherit access lookalike plain; do echo "INO $d $(stat -c %i "$m/$d")"; done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {name} "$img"
        {repair}
        rm -f "$img"
        echo DONE
        "#,
        repair = repair::script("\"$img\""),
    ));
    for step in ["MKFS_OK", "MOUNT_OK", "SET_OK", "KERNEL_INHERITED", "DONE"] {
        assert!(
            built.contains(step),
            "building the volume failed before {step}:\n{built}"
        );
    }
    assert!(!built.contains("UMOUNT_FAILED"), "{built}");
    repair::assert_agreed(&built, "the volume the kernel set ACLs on");

    {
        let dev = FileDevice::open_rw(volume.path()).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        for (dir, refused) in DIRS {
            let parent = inode_of(&built, dir);
            // The modes the kernel's own creates ask for: a shell's `: >`
            // opens with 0666 and `mkdir` with 0777, and under a default
            // ACL no umask narrows them, so the ACL alone does.
            let file = fs.create_file(parent, b"new-file", 0o100666);
            let sub = fs.create_directory(parent, b"new-dir", 0o040777);
            for (what, got) in [("create_file", file), ("create_directory", sub)] {
                if let Err(e) = got {
                    panic!("{dir}: {what} must be accepted (inherits: {refused}): {e}");
                }
            }
        }
    }

    let checks: String = DIRS
        .iter()
        .map(|(d, _)| {
            format!(
                r#"
            echo "ENTRIES {d} $(ls -A "$m/{d}" | sort | tr '\n' ' ')"
            for n in new-file new-dir by-kernel by-kernel-dir; do
                [ -e "$m/{d}/$n" ] || continue
                getfattr --absolute-names -n system.posix_acl_access "$m/{d}/$n" \
                    >/dev/null 2>&1 && echo "ACL {d}/$n"
                echo "GETFACL {d}/$n $(getfacl -n -p "$m/{d}/$n" 2>/dev/null | grep -v '^#' | tr '\n' ' ')"
            done"#
            )
        })
        .collect();
    let replayed = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {name} "$img"
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            {checks}
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo MOUNT_FAILED
            dmesg | tail -12
        fi
        rmdir "$m"
        {repair}
        rm -f "$img"
        echo DONE
        "#,
        repair = repair::script("\"$img\""),
    ));
    assert!(
        !replayed.contains("MOUNT_FAILED") && !replayed.contains("UMOUNT_FAILED"),
        "the kernel could not replay what the driver logged:\n{replayed}"
    );
    for (dir, refused) in DIRS {
        let want = if refused {
            "by-kernel by-kernel-dir new-dir new-file"
        } else {
            "new-dir new-file"
        };
        let listed = replayed
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("ENTRIES {dir}")))
            .unwrap_or_else(|| panic!("{dir}: the guest did not list it:\n{replayed}"))
            .trim();
        assert_eq!(
            listed, want,
            "{dir}: after the replay the kernel lists the wrong entries:\n{replayed}"
        );
    }
    // What the driver made inherits exactly what the kernel's own create
    // in the same directory did, mode and ACL entry for entry; and nothing
    // is inherited from a directory without a default ACL.
    let facl = |path: &str| -> String {
        replayed
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("GETFACL {path} ")))
            .unwrap_or_else(|| panic!("no getfacl for {path}:\n{replayed}"))
            .trim()
            .to_string()
    };
    assert_eq!(
        facl("inherit/new-file"),
        facl("inherit/by-kernel"),
        "the driver's file does not inherit what the kernel's did"
    );
    assert_eq!(
        facl("inherit/new-dir"),
        facl("inherit/by-kernel-dir"),
        "the driver's directory does not inherit what the kernel's did"
    );
    for (dir, inherits) in DIRS {
        if !inherits {
            assert!(
                !replayed
                    .lines()
                    .any(|l| l.trim().starts_with(&format!("ACL {dir}/new"))),
                "{dir}: an inode the driver made there carries an ACL:\n{replayed}"
            );
        }
    }
    repair::assert_agreed(
        &replayed,
        "the volume after the kernel replayed the creates",
    );
}

/// A create whose inherited ACL needs a block on a full volume leaves the
/// volume as it was (#764): `xfs_db` reads the same free space, inode and
/// quota counts before and after, and `xfs_repair -n` finds nothing.
///
/// The driver fills the volume, since the kernel keeps a reserve back. The
/// guest does not mount it once full: the counts are read off the disk.
#[test]
fn a_create_refused_for_its_inherited_acl_changes_no_count() {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("full-{}.img", std::process::id()),
        320 * 1024 * 1024,
    );
    let name = volume.guest();
    let built = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {name} 2>&1 && echo MKFS_OK
        m=$(mktemp -d)
        mount -o loop,uquota,gquota {name} "$m" && echo MOUNT_OK
        mkdir "$m/d"
        : > "$m/big"
        acl=$(seq -f 'u:%.0f:r' -s , 2000 2039)
        setfacl -d -m "$acl" "$m/d" && echo SET_OK
        for n in d big; do echo "INO $n $(stat -c %i "$m/$n")"; done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        echo DONE
        "#
    ));
    for step in ["MKFS_OK", "MOUNT_OK", "SET_OK", "DONE"] {
        assert!(built.contains(step), "no {step}:\n{built}");
    }
    assert!(!built.contains("UMOUNT_FAILED"), "{built}");
    let (d, big) = (inode_of(&built, "d"), inode_of(&built, "big"));
    let mounted = || {
        let dev = FileDevice::open_rw(volume.path()).expect("open read-write");
        Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write")
    };
    let counts = |when: &str| -> Vec<String> {
        let out = kernel_run(&format!(
            r#"
            xfs_db -r -c 'sb 0' -c 'p icount ifree fdblocks' {name} | sed 's/^/COUNT /'
            for kind in u g; do
                xfs_db -r -c "dquot -$kind 0" -c 'p diskdq.bcount diskdq.icount' {name} \
                    | sed "s/^/COUNT $kind /"
            done
            img=$(mktemp -u /tmp/oracle-XXXXXX.img)
            cp --reflink=auto --sparse=always -- {name} "$img"
            {repair}
            rm -f "$img"
            echo DONE
            "#,
            repair = repair::script("\"$img\""),
        ));
        assert!(out.contains("DONE"), "{when}:\n{out}");
        repair::assert_agreed(&out, when);
        let found: Vec<String> = out
            .lines()
            .filter_map(|l| l.trim().strip_prefix("COUNT "))
            .map(str::to_string)
            .collect();
        assert_eq!(found.len(), 7, "{when}: the counts xfs_db read:\n{out}");
        found
    };

    let fs = mounted();
    let mut at = 0u64;
    loop {
        // In pieces large enough that the file's extents fit in its inode.
        let free: u64 = (0..fs.superblock().agcount)
            .map(|ag| u64::from(fs.agf(ag).expect("agf").freeblks))
            .sum();
        let piece = (free * u64::from(fs.superblock().blocksize)).min(64 << 20);
        if piece == 0 {
            break;
        }
        fs.write(big, at, &vec![0u8; piece as usize])
            .unwrap_or_else(|e| panic!("filling the volume at {at}: {e}"));
        at += piece;
    }
    fs.unmount().expect("unmount");
    let before = counts("the full volume");

    let fs = mounted();
    for (what, made) in [
        ("create_file", fs.create_file(d, b"f", 0o100644)),
        ("create_directory", fs.create_directory(d, b"s", 0o040755)),
    ] {
        assert!(
            matches!(made, Err(fs_xfs::Error::NoSpace(_))),
            "{what}: {made:?}"
        );
    }
    fs.unmount().expect("unmount");
    assert_eq!(
        counts("the volume after the refused creates"),
        before,
        "a refused create changed what xfs_db counts"
    );
}

/// An inherited ACL past the inode, in a leaf block and in remote value
/// blocks, reads back through the kernel's replay as the kernel's own
/// create under the same default has it (#764).
#[test]
fn a_long_inherited_acl_is_what_the_kernels_own_create_inherits() {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("long-{}.img", std::process::id()),
        400 * 1024 * 1024,
    );
    let name = volume.guest();
    let built = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {name} 2>&1 && echo MKFS_OK
        m=$(mktemp -d)
        mount -o loop {name} "$m" && echo MOUNT_OK
        mkdir "$m/leaf" "$m/remote"
        setfacl -d -m "$(seq -f 'u:%.0f:r' -s , 2000 2039)" "$m/leaf" \
            && setfacl -d -m "$(seq -f 'u:%.0f:r' -s , 2000 2399)" "$m/remote" \
            && echo SET_OK
        for d in leaf remote; do
            : > "$m/$d/by-kernel"
            mkdir "$m/$d/by-kernel-dir"
            echo "INO $d $(stat -c %i "$m/$d")"
        done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        echo DONE
        "#
    ));
    for step in ["MKFS_OK", "MOUNT_OK", "SET_OK", "DONE"] {
        assert!(built.contains(step), "no {step}:\n{built}");
    }
    assert!(!built.contains("UMOUNT_FAILED"), "{built}");
    {
        let dev = FileDevice::open_rw(volume.path()).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        for dir in ["leaf", "remote"] {
            let parent = inode_of(&built, dir);
            fs.create_file(parent, b"new-file", 0o100666)
                .unwrap_or_else(|e| panic!("{dir}: create_file: {e}"));
            fs.create_directory(parent, b"new-dir", 0o040777)
                .unwrap_or_else(|e| panic!("{dir}: create_directory: {e}"));
        }
    }
    let replayed = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {name} "$img"
        m=$(mktemp -d)
        mount -o loop,nouuid "$img" "$m" && echo MOUNT_OK
        for d in leaf remote; do
            for pair in 'new-file by-kernel' 'new-dir by-kernel-dir'; do
                set -- $pair
                a=$(getfacl -n -p "$m/$d/$1" | grep -v '^#')
                b=$(getfacl -n -p "$m/$d/$2" | grep -v '^#')
                echo "LINES $d $1 $(echo "$a" | grep -c '^user:2')"
                [ "$a" = "$b" ] && echo "SAME $d $1"
            done
        done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        {repair}
        rm -f "$img"
        echo DONE
        "#,
        repair = repair::script("\"$img\""),
    ));
    assert!(
        replayed.contains("MOUNT_OK") && !replayed.contains("UMOUNT_FAILED"),
        "the kernel could not replay the creates:\n{replayed}"
    );
    for (dir, users) in [("leaf", 40), ("remote", 400)] {
        for made in ["new-file", "new-dir"] {
            for want in [
                format!("LINES {dir} {made} {users}"),
                format!("SAME {dir} {made}"),
            ] {
                assert!(
                    replayed.lines().any(|l| l.trim() == want),
                    "no {want:?}:\n{replayed}"
                );
            }
        }
    }
    repair::assert_agreed(
        &replayed,
        "the volume after the kernel replayed the creates",
    );
}
