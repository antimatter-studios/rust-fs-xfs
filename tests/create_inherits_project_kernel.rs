//! What a new inode takes from its parent directory is what the kernel's
//! own create gives one there: the project id, the inode flags and the
//! extent-size hints, and the project quota charge that follows (#767).
//!
//! No expected value is written here. The kernel makes a file, a directory
//! and a symlink in each parent, the driver makes the same three beside
//! them, the kernel replays the driver's log, and `xfs_db` and `xfs_quota`
//! report both.

use crate::common;

use common::{kernel_run, repair, scratch};
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

const SUITE: &str = "create_inherits_project_kernel";

/// Each parent directory and the `xfs_io` commands that set it up. 65553
/// is 0x10011, so both halves of the project id are non-zero.
const PARENTS: [(&str, &[&str]); 9] = [
    ("plain", &[]),
    // In a project, but not passing it on.
    ("member", &["chproj 65553"]),
    ("project", &["chproj 65553", "chattr +P"]),
    ("extsize", &["chproj 65553", "chattr +P", "extsize 65536"]),
    (
        "cowextsize",
        &["chproj 65553", "chattr +P", "cowextsize 131072"],
    ),
    // sync, noatime, nodump, nodefrag, filestream.
    ("flags", &["chproj 65553", "chattr +P", "chattr +sAdfS"]),
    // Append-only, which is not passed on, and dax, in the other flag word.
    ("append", &["chproj 65553", "chattr +P", "chattr +ax"]),
    // Realtime-inherit, on a volume with no realtime section.
    ("realtime", &["chproj 65553", "chattr +P", "chattr +t"]),
    // The other flags do not wait for the project one.
    ("no-project", &["extsize 65536", "chattr +sAdfSx"]),
];

const KINDS: [&str; 3] = ["file", "dir", "link"];

/// Longer than an inode holds, so the symlink is charged a block.
fn long_target() -> String {
    "t".repeat(900)
}

fn volume(tag: &str) -> scratch::Volume {
    scratch::Volume::empty(
        SUITE,
        &format!("{tag}-{}.img", std::process::id()),
        400 * 1024 * 1024,
    )
}

/// The driver's file, directory and symlink in each of `parents`.
fn driver_creates(volume: &scratch::Volume, parents: &[&str]) {
    let dev = FileDevice::open_rw(volume.path()).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    for parent in parents {
        let dir = fs
            .lookup_path(&format!("/{parent}"))
            .expect("the kernel's directory")
            .ino;
        fs.create_file(dir, b"driver-file", 0o644)
            .unwrap_or_else(|e| panic!("{parent}: create_file: {e}"));
        fs.create_directory(dir, b"driver-dir", 0o755)
            .unwrap_or_else(|e| panic!("{parent}: create_directory: {e}"));
        fs.create_symlink(dir, b"driver-link", long_target().as_bytes())
            .unwrap_or_else(|e| panic!("{parent}: create_symlink: {e}"));
    }
}

/// An `INODE` line without the BIGTIME (0x8) and NREXT64 (0x10) bits of
/// `v3.flags2`. They say how the inode is encoded, not what its parent
/// passed on, and a create in a never-used slot leaves them clear (#773).
fn without_encoding_bits(inode: &str) -> String {
    let key = "v3.flags2 = ";
    let at = inode.find(key).expect("v3.flags2") + key.len();
    let end = at + inode[at..].find(' ').expect("a field after v3.flags2");
    let text = &inode[at..end];
    let flags2 = u64::from_str_radix(text.trim_start_matches("0x"), 16)
        .unwrap_or_else(|e| panic!("v3.flags2 {text}: {e}"));
    format!("{}{:#x}{}", &inode[..at], flags2 & !0x18, &inode[end..])
}

/// The rest of the line in `out` that starts with `key`.
fn line<'a>(out: &'a str, key: &str) -> &'a str {
    out.lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{key} ")))
        .unwrap_or_else(|| panic!("the guest did not report {key}:\n{out}"))
        .trim()
}

#[test]
fn a_new_inode_takes_from_its_parent_what_the_kernels_does() {
    let volume = volume("fields");
    let image = volume.guest();
    let setup: String = PARENTS
        .iter()
        .map(|(name, commands)| {
            let commands: String = commands
                .iter()
                .map(|c| format!("xfs_io -c '{c}' \"$m/{name}\"\n"))
                .collect();
            format!("mkdir \"$m/{name}\"\n{commands}")
        })
        .collect();
    let names = PARENTS.map(|(name, _)| name);
    kernel_run(&format!(
        r#"
        mkfs.xfs -q -f -m reflink=1 {image}
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        {setup}
        for d in {dirs}; do
            touch "$m/$d/kernel-file"
            mkdir "$m/$d/kernel-dir"
            ln -s {target} "$m/$d/kernel-link"
        done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        echo DONE
        "#,
        dirs = names.join(" "),
        target = long_target(),
    ));

    driver_creates(&volume, &names);

    let out = kernel_run(&format!(
        r#"
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        for d in {dirs}; do for k in {kinds}; do for who in kernel driver; do
            echo "INODE $d/$who-$k" $(xfs_db -r -c "path /$d/$who-$k" \
                -c 'print core.projid_lo core.projid_hi core.flags v3.flags2 core.extsize v3.cowextsize' \
                {image})
        done; done; done
        {repair}
        echo DONE
        "#,
        dirs = names.join(" "),
        kinds = KINDS.join(" "),
        repair = repair::script(&image),
    ));

    let mut wrong = Vec::new();
    for parent in names {
        for kind in KINDS {
            let kernel = line(&out, &format!("INODE {parent}/kernel-{kind}"));
            let driver = line(&out, &format!("INODE {parent}/driver-{kind}"));
            assert!(
                kernel.contains("core.projid_lo = ") && kernel.contains("v3.cowextsize = "),
                "xfs_db did not print the kernel's {parent}/{kind}: {kernel}"
            );
            let (kernel, driver) = (without_encoding_bits(kernel), without_encoding_bits(driver));
            if kernel != driver {
                wrong.push(format!(
                    "{parent}/{kind}:\n  kernel: {kernel}\n  driver: {driver}"
                ));
            }
        }
    }
    // The comparison means something only if the kernel passed the project on.
    for kind in KINDS {
        let kernel = line(&out, &format!("INODE project/kernel-{kind}"));
        assert!(
            kernel.contains("core.projid_lo = 17 core.projid_hi = 1"),
            "the kernel's own {kind} is not in project 65553: {kernel}"
        );
    }
    assert!(
        wrong.is_empty(),
        "the driver's inodes differ from the kernel's in the same directory:\n{}",
        wrong.join("\n")
    );
    repair::assert_agreed(&out, "the volume after the creates");
}

/// Two directories, each passing on a project of its own. The kernel fills
/// one and the driver the other, so the two projects must come out charged
/// the same, and project 0 with nothing more than it had.
#[test]
fn a_new_inode_is_charged_to_the_project_its_parent_passes_on() {
    let volume = volume("quota");
    let image = volume.guest();
    // Blocks and inodes used by the projects 0, 65553 and 65554.
    let report = r##"
        for id in 0 65553 65554; do
            b=$(xfs_quota -x -c 'report -p -b -n' "$m" | awk -v id="$id" '$1 == "#" id {print $2; exit}')
            i=$(xfs_quota -x -c 'report -p -i -n' "$m" | awk -v id="$id" '$1 == "#" id {print $2; exit}')
            echo "USAGE $id ${b:-0} ${i:-0}"
        done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
    "##;
    let before = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {image}
        m=$(mktemp -d)
        mount -o loop,nouuid,pquota {image} "$m"
        mkdir "$m/kernel" "$m/driver"
        xfs_io -c 'chproj 65553' -c 'chattr +P' "$m/kernel"
        xfs_io -c 'chproj 65554' -c 'chattr +P' "$m/driver"
        touch "$m/kernel/kernel-file"
        mkdir "$m/kernel/kernel-dir"
        ln -s {target} "$m/kernel/kernel-link"
        sync -f "$m"
        {report}
        echo DONE
        "#,
        target = long_target(),
    ));
    let kernel = line(&before, "USAGE 65553");
    assert!(
        kernel.ends_with(" 4"),
        "the kernel charges the directory and the three it made: {before}"
    );

    driver_creates(&volume, &["driver"]);

    let after = kernel_run(&format!(
        r#"
        m=$(mktemp -d)
        mount -o loop,nouuid,pquota {image} "$m"
        {report}
        {repair}
        echo DONE
        "#,
        repair = repair::script(&image),
    ));
    let usage =
        |out: &str| ["0", "65553", "65554"].map(|id| line(out, &format!("USAGE {id}")).to_string());
    let zero = line(&before, "USAGE 0");
    assert_eq!(
        usage(&after),
        [zero, kernel, kernel].map(str::to_string),
        "KiB and inodes charged to projects 0, 65553 (filled by the kernel) and 65554 (by \
         the driver); before the driver's creates: {:?}",
        usage(&before)
    );
    repair::assert_agreed(&after, "the volume after the charged creates");
}
