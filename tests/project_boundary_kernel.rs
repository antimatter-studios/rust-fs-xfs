//! `link` and `rename` into a directory that passes on a project are
//! refused with `EXDEV` exactly where the kernel refuses them (#775).
//!
//! No expected value is written here. The kernel makes one volume, and a
//! copy of it is put aside. The driver tries every operation on the volume
//! and the kernel the same ones on the copy, each reporting an errno, and
//! the two lists must be the same. The errnos are the C ABI's, which is
//! where a caller meets them.
//!
//! The kernel then mounts the driver's volume, and it must hold the tree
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

const SUITE: &str = "project_boundary_kernel";

/// `EXDEV`, 18 on Linux and Darwin.
const EXDEV: i32 = 18;

/// The directories things move into: name, project, and whether it is
/// marked PROJINHERIT. 65553 is 0x10011, so 17 differs from it in the high
/// half of the id alone and 65554 in the low half alone.
const INTO: [(&str, u32, bool); 6] = [
    ("marked-65553", 65553, true),
    ("marked-65554", 65554, true),
    ("marked-17", 17, true),
    ("marked-0", 0, true),
    ("unmarked-65554", 65554, false),
    ("plain", 0, false),
];

/// The directories things come from, one in project 0 and one in 65553.
const FROM: [&str; 2] = ["from-0", "from-65553"];

const KINDS: [&str; 3] = ["file", "dir", "symlink"];

/// One operation: `link` or `rename`, and its two paths.
struct Op {
    call: &'static str,
    from: String,
    to: String,
}

/// Every operation, and the shell that makes what each one needs.
fn operations() -> (Vec<Op>, String) {
    let mut ops = Vec::new();
    let mut setup = String::new();
    let mut op = |call, from: &str, to: &str| {
        ops.push(Op {
            call,
            from: from.to_string(),
            to: to.to_string(),
        });
    };
    let make = |kind: &str, path: &str| match kind {
        "file" => format!("echo {path} > {path}\n"),
        "dir" => format!("mkdir {path}\n"),
        _ => format!("ln -s target {path}\n"),
    };
    for from in FROM {
        for (into, _, _) in INTO {
            for kind in KINDS {
                let name = format!("{into}-{kind}");
                // To a new name, and over one that is there.
                for case in ["moved", "over"] {
                    let source = format!("{from}/{name}-{case}");
                    let target = format!("{into}/{from}-{kind}-{case}");
                    setup.push_str(&make(kind, &source));
                    if case == "over" {
                        setup.push_str(&make(kind, &target));
                    }
                    op("rename", &source, &target);
                }
                if kind != "dir" {
                    let source = format!("{from}/{name}-linked");
                    setup.push_str(&make(kind, &source));
                    op("link", &source, &format!("{into}/{from}-{kind}-linked"));
                }
            }
        }
    }
    // Within one marked directory: things of its own project, and things
    // of project 0 that were there before it was marked.
    for owner in ["own", "stray"] {
        for kind in KINDS {
            let at = |case: &str| format!("within/{owner}-{kind}-{case}");
            op("rename", &at("a"), &at("moved"));
            op("rename", &at("b"), &at("over"));
            if kind != "dir" {
                op("link", &at("c"), &at("linked"));
            }
        }
    }
    let within = |owner: &str| -> String {
        KINDS
            .iter()
            .flat_map(|kind| {
                ["a", "b", "c", "over"]
                    .map(|case| make(kind, &format!("within/{owner}-{kind}-{case}")))
            })
            .collect()
    };
    // Which refusal wins when an operation earns two.
    setup.push_str(
        "mkdir from-0/d marked-17/full marked-17/full/x\n\
         echo f > from-0/f; echo t > marked-17/taken\n",
    );
    op("rename", "from-0/d", "marked-17/full");
    op("rename", "from-0/f", "marked-17/full");
    op("rename", "from-0/d", "marked-17/taken");
    op("link", "from-0/f", "marked-17/taken");
    // Two names of one inode, the second there before the marking.
    op("rename", "from-0/twin", "twins/twin");

    let marks: String = INTO
        .iter()
        .map(|(name, project, marked)| {
            let mark = if *marked { "-c 'chattr +P'" } else { "" };
            format!("mkdir {name}\nxfs_io -c 'chproj {project}' {mark} {name}\n")
        })
        .collect();
    let setup = format!(
        "mkdir from-0 from-65553 within twins\n\
         {strays}\
         echo twin > from-0/twin; ln from-0/twin twins/twin\n\
         xfs_io -c 'chproj 65553' -c 'chattr +P' from-65553\n\
         xfs_io -c 'chproj 65553' -c 'chattr +P' within\n\
         xfs_io -c 'chproj 65553' -c 'chattr +P' twins\n\
         {own}{marks}{setup}",
        strays = within("stray"),
        own = within("own"),
    );
    (ops, setup)
}

/// The errno each operation leaves through the C ABI, 0 for success.
fn driver_answers(image: &Path, ops: &[Op]) -> Vec<i32> {
    let c = |path: &str| CString::new(format!("/{path}")).unwrap();
    let dev = FileDevice::open_rw(image).expect("open read-write");
    let handle = FsCoreDevice::into_handle(Arc::new(dev) as Arc<dyn BlockDevice>);
    let fs = unsafe { fs_xfs_mount_rw_with_fs_core_device(handle) };
    unsafe { fs_core::ffi::fs_core_device_close(handle) };
    assert!(!fs.is_null(), "mount: errno {}", fs_xfs_last_errno());
    let answers = ops
        .iter()
        .map(|op| {
            let (from, to) = (c(&op.from), c(&op.to));
            let result = unsafe {
                match op.call {
                    "link" => fs_xfs_link(fs, from.as_ptr(), to.as_ptr()),
                    _ => fs_xfs_rename2(fs, from.as_ptr(), to.as_ptr(), FS_XFS_RENAME_REPLACE),
                }
            };
            if result == 0 {
                0
            } else {
                fs_xfs_last_errno()
            }
        })
        .collect();
    unsafe { fs_xfs_umount(fs) };
    assert_eq!(fs_xfs_last_errno(), 0, "a clean unmount");
    answers
}

/// `rename(2)` and `link(2)` themselves, reading `CALL FROM TO` lines and
/// printing `ERRNO n` for each: `mv` would copy what the kernel refuses.
const CALLS: &str = r#"
import os, sys
for line in sys.stdin:
    call, source, target = line.split()
    try:
        if call == "link":
            os.link(source, target, follow_symlinks=False)
        else:
            os.rename(source, target)
        print("ERRNO 0")
    except OSError as e:
        print("ERRNO", e.errno)
"#;

/// Every path under the volume, with its mode, links, inode number and content.
const LIST: &str = r#"
list() {
    ( cd "$1" && find . | LC_ALL=C sort | while read -r p; do
        case "$(stat -c %F -- "$p")" in
            regular*) content="$(cat -- "$p")" ;;
            symbolic*) content="$(readlink -- "$p")" ;;
            *) content=- ;;
        esac
        printf '%s %s %s %s\n' "$2" "$p" "$(stat -c '%f %h %i' -- "$p")" "$content"
    done )
}
"#;

/// The lines of `out` that start with `tag`, without it.
fn tagged<'a>(out: &'a str, tag: &str) -> Vec<&'a str> {
    let prefix = format!("{tag} ");
    out.lines()
        .filter_map(|l| l.strip_prefix(&prefix))
        .collect()
}

/// The driver's answers against the kernel's, on a volume mounted with
/// `options` when the kernel makes it and answers.
fn compare(tag: &str, options: &str) {
    let named = |who: &str| {
        scratch::Volume::empty(
            SUITE,
            &format!("{tag}-{who}-{}.img", std::process::id()),
            400 * 1024 * 1024,
        )
    };
    let (ours, theirs) = (named("driver"), named("kernel"));
    let (image, twin) = (ours.guest(), theirs.guest());
    let (ops, setup) = operations();
    let calls: String = ops
        .iter()
        .map(|op| format!("{} {} {}\n", op.call, op.from, op.to))
        .collect();
    let out = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {image}
        m=$(mktemp -d)
        mount -o loop,{options} {image} "$m"
        ( cd "$m"
        {setup} )
        umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        cp --sparse=always {image} {twin}
        mount -o loop,{options} {twin} "$m"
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
    // The comparison means something only if the kernel drew the line, for
    // both calls, and let both through elsewhere.
    for call in ["link", "rename"] {
        for want in [0, EXDEV] {
            assert!(
                ops.iter()
                    .zip(&kernel)
                    .any(|(o, k)| o.call == call && *k == want),
                "the kernel answered no {call} with errno {want}"
            );
        }
    }

    let driver = driver_answers(ours.path(), &ops);

    let wrong: Vec<String> = ops
        .iter()
        .zip(kernel.iter().zip(&driver))
        .filter(|(_, (k, d))| k != d)
        .map(|(o, (k, d))| format!("{} {} {}: kernel {k}, driver {d}", o.call, o.from, o.to))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} operations have another errno than the kernel's:\n{}",
        wrong.len(),
        ops.len(),
        wrong.join("\n")
    );

    let out = kernel_run(&format!(
        r#"
        {LIST}
        m=$(mktemp -d)
        for who in OURS THEIRS; do
            if [ $who = OURS ]; then img={image}; else img={twin}; fi
            mount -o loop,{options} "$img" "$m"
            list "$m" $who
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
    repair::assert_agreed(&out, "the volume after the driver's operations");
}

#[test]
fn a_project_boundary_is_refused_where_the_kernel_refuses_it() {
    compare("plain", "nouuid");
}

#[test]
fn a_project_boundary_is_refused_alike_under_project_quotas() {
    compare("quota", "nouuid,pquota");
}

/// A refusal logs nothing: the image holds the bytes it held.
#[test]
fn a_refused_boundary_leaves_the_volume_as_it_was() {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("untouched-{}.img", std::process::id()),
        400 * 1024 * 1024,
    );
    let image = volume.guest();
    kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {image}
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        ( cd "$m"; mkdir marked dir; echo f > file; echo t > marked/taken
          xfs_io -c 'chproj 65553' -c 'chattr +P' marked )
        umount "$m" || {{ sleep 2; umount "$m" || echo UMOUNT_FAILED; }}
        rmdir "$m"
        echo DONE
        "#
    ));
    let dev = Arc::new(FileDevice::open_rw(volume.path()).expect("open read-write"));
    let fs = Filesystem::mount_rw(dev).expect("mount read-write");
    let root = fs.superblock().rootino;
    let ino = |path: &str| fs.lookup_path(path).expect(path).ino;
    let (marked, file) = (ino("/marked"), ino("/file"));
    let before = common::image::Snapshot::of(volume.path());
    let answers = [
        ("link", fs.link(file, marked, b"linked")),
        ("rename a file", fs.rename(root, b"file", marked, b"moved")),
        ("rename over", fs.rename(root, b"file", marked, b"taken")),
        (
            "rename a directory",
            fs.rename(root, b"dir", marked, b"moved"),
        ),
    ];
    for (what, answer) in &answers {
        assert!(answer.is_err(), "{what} was let through: {answer:?}");
    }
    before.assert_unchanged(volume.path(), "the refused operations");
}
