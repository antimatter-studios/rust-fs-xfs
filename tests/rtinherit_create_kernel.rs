//! A file is not made where the kernel would make it realtime (#777).
//!
//! On a volume with a realtime section, a file the kernel makes in a
//! directory marked RTINHERIT is realtime: its data goes to the realtime
//! device. This driver cannot allocate there, and it can neither fill nor
//! remove a realtime file, so it refuses the create and changes nothing.
//! Making the file on the data device instead would put its data where the
//! directory says it must not go, and tell nobody.
//!
//! The kernel shows which of its own inodes are realtime there, then reads
//! back everything the driver was still allowed to make. On a volume with
//! no realtime section the flag means nothing for a file, and the create
//! goes ahead: `create_inherits_project_kernel.rs` holds that case.

use crate::common;

use common::{image::Snapshot, kernel_run, repair, scratch};
use fs_core::FileDevice;
use fs_xfs::{Error, Filesystem};
use std::sync::Arc;

const SUITE: &str = "rtinherit_create_kernel";

/// Mount `data` with its realtime device at `$m`, and take both down.
fn mounted(data: &str, rt: &str, script: &str) -> String {
    format!(
        r#"
        loop=$(losetup -f --show {rt})
        m=$(mktemp -d)
        mount -o loop,nouuid,rtdev="$loop" {data} "$m"
        {script}
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        losetup -d "$loop"
        "#
    )
}

/// Print `XFLAGS <path> <flags>`, as the kernel reports an inode's flags,
/// for each path below the mount.
fn report(paths: &[&str]) -> String {
    paths
        .iter()
        .map(|p| {
            format!(
                "x=$(xfs_io -r -c 'stat' \"$m/{p}\" | sed -n 's/^fsxattr.xflags = //p')\n\
                 echo \"XFLAGS {p} $x\"\n"
            )
        })
        .collect()
}

/// Whether the kernel calls `path` realtime: bit 0 of its xflags.
fn is_realtime(out: &str, path: &str) -> bool {
    let line = out
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("XFLAGS {path} ")))
        .unwrap_or_else(|| panic!("the guest did not report {path}:\n{out}"));
    let word = line.split_whitespace().next().unwrap_or("");
    let flags = u32::from_str_radix(word.trim_start_matches("0x"), 16)
        .unwrap_or_else(|e| panic!("{path}: xflags {line:?}: {e}"));
    flags & 1 != 0
}

#[track_caller]
fn assert_refused(made: fs_xfs::Result<(u64, u64)>, what: &str) {
    match made {
        Err(Error::UnsupportedFeature(why)) => assert!(
            why.contains("realtime"),
            "{what}: the refusal does not say why: {why}"
        ),
        other => panic!(
            "{what}: the kernel makes this file realtime, which this driver cannot, so the \
             create has to be refused; it answered {other:?}"
        ),
    }
}

#[test]
fn a_file_the_kernel_would_make_realtime_is_refused() {
    let pid = std::process::id();
    let data = scratch::Volume::empty(SUITE, &format!("{pid}-data.img"), 400 * 1024 * 1024);
    let rt = scratch::Volume::empty(SUITE, &format!("{pid}-rt.img"), 64 * 1024 * 1024);
    let (data_name, rt_name) = (data.guest(), rt.guest());

    let built = kernel_run(&format!(
        "mkfs.xfs -q -f -r rtdev={rt_name} {data_name}\n{}\necho DONE",
        mounted(
            &data_name,
            &rt_name,
            &format!(
                r#"
                mkdir "$m/plain" "$m/inherit"
                xfs_io -c 'chattr +t' "$m/inherit"
                touch "$m/plain/kernel-file" "$m/inherit/kernel-file"
                mkdir "$m/inherit/kernel-dir"
                touch "$m/inherit/kernel-dir/kernel-file"
                {}
                "#,
                report(&[
                    "plain/kernel-file",
                    "inherit/kernel-file",
                    "inherit/kernel-dir",
                    "inherit/kernel-dir/kernel-file",
                ])
            )
        )
    ));
    // What the refusal rests on: the kernel's own files there are realtime,
    // its directories are not, and neither are files anywhere else.
    assert!(is_realtime(&built, "inherit/kernel-file"), "{built}");
    assert!(
        is_realtime(&built, "inherit/kernel-dir/kernel-file"),
        "{built}"
    );
    assert!(!is_realtime(&built, "inherit/kernel-dir"), "{built}");
    assert!(!is_realtime(&built, "plain/kernel-file"), "{built}");

    let content = b"on the data device\n";
    {
        let device = FileDevice::open_rw(data.path()).expect("open the data device");
        let fs = Filesystem::mount_rw(Arc::new(device)).expect("mount for writing");
        let ino = |path: &str| fs.lookup_path(path).expect(path).ino;
        let inherit = ino("/inherit");

        let before = Snapshot::of(data.path());
        assert_refused(
            fs.create_file(inherit, b"driver-file", 0o644),
            "a file under RTINHERIT",
        );
        assert_refused(
            fs.create_file(ino("/inherit/kernel-dir"), b"driver-file", 0o644),
            "a file in a subdirectory the kernel passed RTINHERIT on to",
        );
        // A name that is taken is still a name that is taken.
        let taken = fs.create_file(inherit, b"kernel-file", 0o644);
        assert!(matches!(taken, Err(Error::AlreadyExists)), "{taken:?}");
        before.assert_unchanged(data.path(), "a refused create changed the volume");

        // Everything else is still made: what is not a file has no data to
        // misplace, and a directory without the flag asks for nothing.
        let (sub, _) = fs
            .create_directory(inherit, b"driver-dir", 0o755)
            .expect("a directory under RTINHERIT");
        fs.create_symlink(inherit, b"driver-link", b"kernel-file")
            .expect("a symlink under RTINHERIT");
        assert_refused(
            fs.create_file(sub, b"driver-file", 0o644),
            "a file in a subdirectory this driver passed RTINHERIT on to",
        );
        let (file, _) = fs
            .create_file(ino("/plain"), b"driver-file", 0o644)
            .expect("a file outside RTINHERIT");
        fs.write_into_empty_file(file, content)
            .expect("write the file outside RTINHERIT");
    }

    let read = kernel_run(&format!(
        r#"
        {}
        repair_rc=0
        echo REPAIR_BEGIN
        xfs_repair -n -r {rt_name} {data_name} 2>&1 || repair_rc=$?
        echo "REPAIR_RC=$repair_rc"
        echo REPAIR_END
        echo DONE
        "#,
        mounted(
            &data_name,
            &rt_name,
            &format!(
                r#"
                find "$m" -name driver-file | sed "s|^$m|FOUND |"
                echo "CONTENT $(cat "$m/plain/driver-file")"
                echo "LINK $(readlink "$m/inherit/driver-link")"
                touch "$m/inherit/driver-dir/kernel-file"
                {}
                "#,
                report(&["plain/driver-file", "inherit/driver-dir/kernel-file"])
            )
        )
    ));
    let found: Vec<&str> = read
        .lines()
        .filter_map(|l| l.trim().strip_prefix("FOUND "))
        .collect();
    assert_eq!(found, ["/plain/driver-file"], "{read}");
    assert!(read.contains("CONTENT on the data device"), "{read}");
    assert!(read.contains("LINK kernel-file"), "{read}");
    assert!(!is_realtime(&read, "plain/driver-file"), "{read}");
    assert!(
        is_realtime(&read, "inherit/driver-dir/kernel-file"),
        "the driver's subdirectory does not pass RTINHERIT on:\n{read}"
    );
    repair::assert_agreed(&read, "the volume after the refused creates");
}
