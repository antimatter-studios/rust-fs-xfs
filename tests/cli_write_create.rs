use crate::cli_support;

use cli_support::{fs_write, ok, pattern, scratch_dir, stderr, tool};
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

fn mount_rw(path: &Path) -> Filesystem {
    Filesystem::mount_rw(Arc::new(FileDevice::open_rw(path).unwrap())).unwrap()
}

#[test]
fn cli_write_creates_the_same_metadata_as_create_then_fill() {
    let scratch = scratch_dir("write-create");
    let reference = scratch.path().join("reference.img");
    let actual = scratch.path().join("actual.img");
    for path in [&reference, &actual] {
        ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(path));
        let fs = mount_rw(path);
        for n in 1..=8 {
            let name = format!("{n:031}");
            fs.create_file(fs.superblock().rootino, name.as_bytes(), 0o100644)
                .unwrap();
        }
        fs.unmount().unwrap();
    }

    let payload = pattern(256 * 1024 + 3, 651);
    // This is the sequence the CLI used before spooling stdin.
    let fs = mount_rw(&reference);
    let (ino, _) = fs
        .create_file(fs.superblock().rootino, b"x", 0o100644)
        .unwrap();
    fs.write_into_empty_file(ino, &payload).unwrap();
    fs.unmount().unwrap();

    let result = fs_write(actual.to_str().unwrap(), "/x", &payload);
    assert!(result.status.success(), "{}", stderr(&result));

    let expected_fs = Filesystem::mount(Arc::new(FileDevice::open(reference).unwrap())).unwrap();
    let actual_fs = Filesystem::mount(Arc::new(FileDevice::open(actual).unwrap())).unwrap();
    let expected_root = expected_fs.root().unwrap();
    let actual_root = actual_fs.root().unwrap();
    assert_eq!(
        actual_root.entries().unwrap(),
        expected_root.entries().unwrap()
    );
    assert_eq!(actual_root.inode().format, expected_root.inode().format);
    assert_eq!(actual_root.inode().nblocks, expected_root.inode().nblocks);

    let expected_file = expected_root.open_child(b"x").unwrap();
    let actual_file = actual_root.open_child(b"x").unwrap();
    assert_eq!(actual_file.inode().ino, expected_file.inode().ino);
    assert_eq!(actual_file.inode().nblocks, expected_file.inode().nblocks);
    assert_eq!(
        actual_fs
            .data_extents(actual_file.inode(), actual_file.raw())
            .unwrap(),
        expected_fs
            .data_extents(expected_file.inode(), expected_file.raw())
            .unwrap()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cli_write_does_not_sync_stdin_before_opening_the_image() {
    use std::{fs, io, os::unix::process::CommandExt};

    let scratch = scratch_dir("write-spool-sync");
    let input = scratch.path().join("payload");
    fs::write(&input, b"spooled input").unwrap();
    let mut command = tool("fs.xfs");
    command
        .arg(scratch.path().join("absent.img"))
        .args(["write", "/file"])
        .env("TMPDIR", scratch.path())
        .stdin(fs::File::open(&input).unwrap());

    // Reject sync syscalls in this child. The image is absent, so the spool
    // is the only file the CLI could try to sync.
    unsafe {
        command.pre_exec(|| {
            const LOAD_SYSCALL_NUMBER: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
            const JUMP_IF_EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
            const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
            let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
            let mut filters = [
                instruction(LOAD_SYSCALL_NUMBER, 0, 0, 0),
                instruction(JUMP_IF_EQUAL, 1, 0, libc::SYS_fsync as u32),
                instruction(JUMP_IF_EQUAL, 0, 1, libc::SYS_fdatasync as u32),
                instruction(RETURN, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
                instruction(RETURN, 0, 0, libc::SECCOMP_RET_ALLOW),
            ];
            let program = libc::sock_fprog {
                len: filters.len() as u16,
                filter: filters.as_mut_ptr(),
            };
            // Only async-signal-safe syscalls run between fork and exec.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let result = command
        .output()
        .expect("run fs.xfs with sync syscalls blocked");
    assert_eq!(result.status.code(), Some(1), "{}", stderr(&result));
    assert!(
        stderr(&result).contains("No such file or directory"),
        "{}",
        stderr(&result)
    );
}
