//! A new inode announces the encoding its volume uses, whatever slot it is
//! made in, and is written in that encoding (#773).
//!
//! `BIGTIME` and `NREXT64` in `di_flags2` say how the inode stores its times
//! and where it keeps its extent counts. A slot no file has used has both
//! clear, and the kernel's own create sets them there. The kernel makes a
//! file, a directory and a symlink, the driver makes the same three beside
//! them, the kernel replays the driver's log, and `xfs_db` prints both.
//!
//! The bits alone would be worse than nothing: the kernel would then read
//! the times and the counts where they are not. So the kernel's `stat` has
//! to give the time of the create, and `xfs_db` the counts of the kernel's
//! inodes, which own as many extents as the driver's.

use crate::common;

use common::{image::Image, kernel_run, repair, scratch};
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

const SUITE: &str = "create_encoding_flags_kernel";

const KINDS: [&str; 3] = ["file", "dir", "link"];

/// Longer than an inode holds, so the symlink owns an extent.
const TARGET_LEN: usize = 900;
/// What the regular files hold, so they own an extent too.
const DATA_LEN: usize = 5000;

const INODE_SIZE: u64 = 512;
const INODES_PER_CHUNK: u64 = 64;

/// Offsets in the v3 `xfs_dinode`.
mod dinode {
    pub const MODE: usize = 2;
    pub const CHANGECOUNT: usize = 104;
    pub const FLAGS2: usize = 120;
    pub const INO: usize = 152;
}

/// The rest of the line in `out` that starts with `key`.
fn line<'a>(out: &'a str, key: &str) -> &'a str {
    out.lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{key} ")))
        .unwrap_or_else(|| panic!("the guest did not report {key}:\n{out}"))
        .trim()
}

/// A file with data, a directory and a symlink in the root, named after
/// `who`; the three inode numbers.
fn driver_creates(fs: &Filesystem, root: u64, who: &str) -> [u64; 3] {
    let name = |kind: &str| format!("{who}-{kind}").into_bytes();
    let (file, _) = fs
        .create_file(root, &name("file"), 0o644)
        .unwrap_or_else(|e| panic!("{who}: create_file: {e}"));
    fs.write_into_empty_file(file, &vec![b'd'; DATA_LEN])
        .unwrap_or_else(|e| panic!("{who}: write: {e}"));
    let (dir, _) = fs
        .create_directory(root, &name("dir"), 0o755)
        .unwrap_or_else(|e| panic!("{who}: create_directory: {e}"));
    let (link, _) = fs
        .create_symlink(root, &name("link"), &[b't'; TARGET_LEN])
        .unwrap_or_else(|e| panic!("{who}: create_symlink: {e}"));
    [file, dir, link]
}

/// Hold the driver's creates against the kernel's on a volume made with
/// `bigtime` and `nrext64` as given, and return what differs.
fn differences(bigtime: bool, nrext64: bool) -> Vec<String> {
    let (b, n) = (u8::from(bigtime), u8::from(nrext64));
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("b{b}n{n}-{}.img", std::process::id()),
        400 * 1024 * 1024,
    );
    let image = volume.guest();
    let made = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f -m bigtime={b} -i size={INODE_SIZE},nrext64={n} {image}
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        head -c {DATA_LEN} /dev/zero > "$m/kernel-file"
        mkdir "$m/kernel-dir"
        ln -s {target} "$m/kernel-link"
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        echo "GROUP0" $(xfs_db -r -c 'agi 0' -c 'print count' {image})
        echo DONE
        "#,
        target = "t".repeat(TARGET_LEN),
    ));
    // One chunk in the root's group, so any other chunk there is one the
    // driver allocates.
    assert_eq!(line(&made, "GROUP0"), format!("count = {INODES_PER_CHUNK}"));

    let before = common::times::unix_now();
    let (root, unused, slots, allocating) = {
        let dev = FileDevice::open_rw(volume.path()).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let root = fs.lookup_path("/").expect("the root").ino;
        // The slots as they are before the driver's creates.
        let first = root / INODES_PER_CHUNK * INODES_PER_CHUNK;
        let slots = Image::open(volume.path())
            .at(first * INODE_SIZE, (INODES_PER_CHUNK * INODE_SIZE) as usize);
        let unused = driver_creates(&fs, root, "unused");
        // Fill the chunk, until a create has to allocate another.
        let allocating = (0..INODES_PER_CHUNK)
            .map(|i| format!("filler-{i}"))
            .find(|name| {
                let (ino, _) = fs
                    .create_file(root, name.as_bytes(), 0o644)
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                ino / INODES_PER_CHUNK != root / INODES_PER_CHUNK
            })
            .expect("a create that allocates a chunk");
        for ino in driver_creates(&fs, root, "chunk") {
            assert_ne!(
                ino / INODES_PER_CHUNK,
                root / INODES_PER_CHUNK,
                "inode {ino} is not in the chunk the driver allocated"
            );
        }
        (root, unused, slots, allocating)
    };
    let after = common::times::unix_now();

    // The first three really were made in slots nothing had used.
    for ino in unused {
        assert_eq!(
            ino / INODES_PER_CHUNK,
            root / INODES_PER_CHUNK,
            "inode {ino} is not in the chunk mkfs.xfs made"
        );
        let at = ((ino % INODES_PER_CHUNK) * INODE_SIZE) as usize;
        let slot = &slots[at..at + INODE_SIZE as usize];
        assert_eq!(
            slot[dinode::INO..dinode::INO + 8],
            ino.to_be_bytes(),
            "slot {ino} was not read where it is"
        );
        for (field, at, len) in [
            ("di_mode", dinode::MODE, 2),
            ("di_changecount", dinode::CHANGECOUNT, 8),
            ("di_flags2", dinode::FLAGS2, 8),
        ] {
            assert!(
                slot[at..at + len].iter().all(|&b| b == 0),
                "slot {ino} has been used: {field} is {:x?}",
                &slot[at..at + len]
            );
        }
    }

    let out = kernel_run(&format!(
        r#"
        m=$(mktemp -d)
        mount -o loop,nouuid {image} "$m"
        for f in {allocating} unused-file unused-dir unused-link chunk-file chunk-dir chunk-link; do
            echo "TIMES $f" $(stat -c '%X %Y %Z %W' "$m/$f")
        done
        if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        rmdir "$m"
        show() {{
            echo "INODE $1" $(xfs_db -r -c "path /$1" \
                -c 'print v3.flags2 core.nblocks core.nextents core.naextents' {image})
        }}
        show {allocating}
        for who in kernel unused chunk; do for k in {kinds}; do show "$who-$k"; done; done
        {repair}
        echo DONE
        "#,
        kinds = KINDS.join(" "),
        repair = repair::script(&image),
    ));

    let mut wrong = Vec::new();
    let volume = format!("bigtime={b} nrext64={n}");
    let flags2 = |inode: &str| {
        inode
            .strip_prefix("v3.flags2 = ")
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_else(|| panic!("xfs_db did not print v3.flags2: {inode}"))
            .to_string()
    };
    let mut kernels = Vec::new();
    for kind in KINDS {
        let kernel = line(&out, &format!("INODE kernel-{kind}"));
        // The comparison means something only if the kernel used the
        // features the volume was made with, and no others.
        let bits = u64::from(b) * 0x8 + u64::from(n) * 0x10;
        let printed = flags2(kernel);
        assert_eq!(
            u64::from_str_radix(printed.trim_start_matches("0x"), 16).expect("hexadecimal"),
            bits,
            "{volume}: the kernel's own {kind}"
        );
        for who in ["unused", "chunk"] {
            let driver = line(&out, &format!("INODE {who}-{kind}"));
            if driver != kernel {
                wrong.push(format!(
                    "{volume} {who}-{kind}:\n  kernel: {kernel}\n  driver: {driver}"
                ));
            }
        }
        kernels.push(printed);
    }
    // The create that allocated the chunk, an empty file.
    let first = flags2(line(&out, &format!("INODE {allocating}")));
    if first != kernels[0] {
        wrong.push(format!(
            "{volume} {allocating}:\n  kernel: v3.flags2 = {}\n  driver: v3.flags2 = {first}",
            kernels[0]
        ));
    }

    // atime, mtime, ctime and birth, as the kernel decodes them.
    for times in out.lines().filter_map(|l| l.trim().strip_prefix("TIMES ")) {
        let mut fields = times.split(' ');
        let name = fields.next().expect("a name");
        let seconds: Vec<i64> = fields.map(|t| t.parse().expect("seconds")).collect();
        assert_eq!(seconds.len(), 4, "four times: {times}");
        if seconds.iter().any(|t| !(before..=after).contains(t)) {
            wrong.push(format!(
                "{volume} {name}: made between {before} and {after}, and the kernel reads \
                 atime, mtime, ctime and birth as {seconds:?}"
            ));
        }
    }
    repair::assert_agreed(&out, &format!("the {volume} volume after the creates"));
    wrong
}

/// One volume to a test, so that the harness can run them side by side.
#[track_caller]
fn assert_encoded_as_the_kernels(bigtime: bool, nrext64: bool) {
    let wrong = differences(bigtime, nrext64);
    assert!(
        wrong.is_empty(),
        "the driver's inodes are not encoded as the kernel's are on the same volume:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn a_new_inode_has_both_encoding_flags_where_the_volume_has_both() {
    assert_encoded_as_the_kernels(true, true);
}

#[test]
fn a_new_inode_has_bigtime_alone_where_the_volume_has_it_alone() {
    assert_encoded_as_the_kernels(true, false);
}

#[test]
fn a_new_inode_has_nrext64_alone_where_the_volume_has_it_alone() {
    assert_encoded_as_the_kernels(false, true);
}

#[test]
fn a_new_inode_has_no_encoding_flag_its_volume_does_not() {
    assert_encoded_as_the_kernels(false, false);
}
