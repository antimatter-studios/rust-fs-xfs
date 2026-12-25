//! A symlink is refused with `EPERM` in a directory marked NOSYMLINKS
//! (`xfs_io -c 'chattr +n'`), as the kernel refuses it (#776).
//!
//! No expected value is written here. The kernel makes one volume, and a
//! copy of it is put aside. The driver tries every creation on the volume
//! and the kernel the same ones on the copy, each reporting an errno, and
//! the two lists must be the same. The errnos are the C ABI's, which is
//! where a caller meets them.
//!
//! The kernel then mounts the driver's volume, and it must hold the names
//! the kernel's own holds.

use crate::common;

use common::{kernel_run, repair, scratch};
use fs_core::ffi::FsCoreDevice;
use fs_core::{BlockDevice, FileDevice};
use fs_xfs::capi::*;
use fs_xfs::Filesystem;
use std::ffi::CString;
use std::path::Path;
use std::sync::Arc;

const SUITE: &str = "nosymlinks_kernel";

/// `EPERM`, 1 on Linux and Darwin.
const EPERM: i32 = 1;

/// Makes the directories. `short` keeps its entries in its inode and
/// `block` does not; `short/inside` is made after the marking, and whether
/// it is marked too is the kernel's choice (`fs.xfs.inherit_nosymlinks`).
const SETUP: &str = r#"
    mkdir plain short block
    for i in $(seq 1 40); do : > block/a-name-long-enough-to-leave-the-inode-$i; done
    for d in plain short block; do echo taken > $d/taken; done
    xfs_io -c 'chattr +n' short
    xfs_io -c 'chattr +n' block
    mkdir short/inside
"#;

const DIRECTORIES: [&str; 4] = ["plain", "short", "block", "short/inside"];

/// One creation: `file`, `dir` or `symlink`, its path, and the length of a
/// symlink's target.
struct Op {
    call: &'static str,
    path: String,
    target: usize,
}

fn operations() -> Vec<Op> {
    let mut ops = Vec::new();
    for dir in DIRECTORIES {
        let mut op = |call, name: &str, target| {
            ops.push(Op {
                call,
                path: format!("{dir}/{name}"),
                target,
            });
        };
        // A target kept in the inode, and one in a block of its own.
        op("symlink", "inline", 6);
        op("symlink", "remote", 1000);
        op("file", "file", 0);
        op("dir", "dir", 0);
        // Which refusal wins when a symlink earns two: over a name that is
        // there, and with a target longer than XFS stores.
        op("symlink", "file", 6);
        op("symlink", "taken", 6);
        op("symlink", "too-long", 1024);
    }
    ops
}

/// The errno each creation leaves through the C ABI, 0 for success.
fn driver_answers(image: &Path, ops: &[Op]) -> Vec<i32> {
    let dev = FileDevice::open_rw(image).expect("open read-write");
    let handle = FsCoreDevice::into_handle(Arc::new(dev) as Arc<dyn BlockDevice>);
    let fs = unsafe { fs_xfs_mount_rw_with_fs_core_device(handle) };
    unsafe { fs_core::ffi::fs_core_device_close(handle) };
    assert!(!fs.is_null(), "mount: errno {}", fs_xfs_last_errno());
    let answers = ops
        .iter()
        .map(|op| {
            let path = CString::new(format!("/{}", op.path)).unwrap();
            let target = CString::new("t".repeat(op.target)).unwrap();
            let ino = unsafe {
                match op.call {
                    "file" => fs_xfs_create(fs, path.as_ptr(), 0o644),
                    "dir" => fs_xfs_mkdir(fs, path.as_ptr(), 0o755),
                    _ => fs_xfs_symlink(fs, target.as_ptr(), path.as_ptr()),
                }
            };
            if ino == 0 {
                fs_xfs_last_errno()
            } else {
                0
            }
        })
        .collect();
    unsafe { fs_xfs_umount(fs) };
    assert_eq!(fs_xfs_last_errno(), 0, "a clean unmount");
    answers
}

/// The system calls themselves, reading `CALL PATH LENGTH` lines and
/// printing `ERRNO n` for each.
const CALLS: &str = r#"
import os, sys
for line in sys.stdin:
    call, path, length = line.split()
    try:
        if call == "file":
            os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644))
        elif call == "dir":
            os.mkdir(path, 0o755)
        else:
            os.symlink("t" * int(length), path)
        print("ERRNO 0")
    except OSError as e:
        print("ERRNO", e.errno)
"#;

/// The lines of `out` that start with `tag`, without it.
fn tagged<'a>(out: &'a str, tag: &str) -> Vec<&'a str> {
    let prefix = format!("{tag} ");
    out.lines()
        .filter_map(|l| l.strip_prefix(&prefix))
        .collect()
}

fn volume(tag: &str) -> scratch::Volume {
    scratch::Volume::empty(
        SUITE,
        &format!("{tag}-{}.img", std::process::id()),
        400 * 1024 * 1024,
    )
}

#[test]
fn a_symlink_is_refused_where_the_kernel_refuses_it() {
    let (ours, theirs) = (volume("driver"), volume("kernel"));
    let (image, twin) = (ours.guest(), theirs.guest());
    let ops = operations();
    let calls: String = ops
        .iter()
        .map(|op| format!("{} {} {}\n", op.call, op.path, op.target))
        .collect();
    let out = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {image}
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        ( cd "$m"
        {SETUP} )
        umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        cp --sparse=always {image} {twin}
        mount -o loop,nouuid {twin} "$m"
        ( cd "$m"; python3 -c '{CALLS}' <<'OPERATIONS'
{calls}OPERATIONS
        )
        umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        rmdir "$m"
        echo DONE
        "#
    ));
    let kernel: Vec<i32> = tagged(&out, "ERRNO")
        .iter()
        .map(|n| n.parse().expect("an errno"))
        .collect();
    assert_eq!(kernel.len(), ops.len(), "one answer an operation:\n{out}");
    // The comparison means something only if the kernel refused symlinks
    // for the mark and let everything else through.
    let answered = |call: &str, errno: i32| {
        ops.iter()
            .zip(&kernel)
            .filter(|(o, k)| o.call == call && **k == errno)
            .count()
    };
    assert!(answered("symlink", EPERM) > 0, "no EPERM:\n{out}");
    assert!(answered("symlink", 0) > 0, "no symlink was made:\n{out}");
    for call in ["file", "dir"] {
        assert_eq!(answered(call, 0), DIRECTORIES.len(), "{call}:\n{out}");
    }

    let driver = driver_answers(ours.path(), &ops);

    let wrong: Vec<String> = ops
        .iter()
        .zip(kernel.iter().zip(&driver))
        .filter(|(_, (k, d))| k != d)
        .map(|(o, (k, d))| {
            format!(
                "{} {} ({}): kernel {k}, driver {d}",
                o.call, o.path, o.target
            )
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} creations have another errno than the kernel's:\n{}",
        wrong.len(),
        ops.len(),
        wrong.join("\n")
    );

    let out = kernel_run(&format!(
        r#"
        m=$(mktemp -d)
        for who in OURS THEIRS; do
            if [ $who = OURS ]; then img={image}; else img={twin}; fi
            mount -o loop,nouuid "$img" "$m"
            ( cd "$m"; find . -printf "$who %p %y %n %l\n" | LC_ALL=C sort )
            umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        done
        rmdir "$m"
        {repair}
        echo DONE
        "#,
        repair = repair::script(&image),
    ));
    let theirs = tagged(&out, "THEIRS");
    assert!(
        theirs.len() > ops.len(),
        "the kernel listed its tree:\n{out}"
    );
    assert_eq!(tagged(&out, "OURS"), theirs, "the two trees");
    repair::assert_agreed(&out, "the volume after the driver's creations");
}

/// A refusal logs nothing: the image holds the bytes it held.
#[test]
fn a_refused_symlink_leaves_the_volume_as_it_was() {
    let volume = volume("untouched");
    let image = volume.guest();
    kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {image}
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        ( cd "$m"
        {SETUP} )
        umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        rmdir "$m"
        echo DONE
        "#
    ));
    let dev = Arc::new(FileDevice::open_rw(volume.path()).expect("open read-write"));
    let fs = Filesystem::mount_rw(dev).expect("mount read-write");
    let before = common::image::Snapshot::of(volume.path());
    for dir in ["/short", "/block"] {
        let parent = fs.lookup_path(dir).expect(dir).ino;
        for target in [6, 1000] {
            let answer = fs.create_symlink(parent, b"link", &vec![b't'; target]);
            assert!(
                answer.is_err(),
                "a symlink in {dir} was let through: {answer:?}"
            );
        }
    }
    before.assert_unchanged(volume.path(), "the refused symlinks");
}
