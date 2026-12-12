//! A volume an older release damaged: no file is put where Linux cannot read it.
//!
//! Older releases wrote a new chunk's inodes with a zero
//! `di_next_unlinked`, and the kernel refuses every inode of such a chunk. A new
//! file there would be lost to Linux as well, so the create is refused. Everything
//! already on the volume stays readable here, which is how it is saved.

use crate::common;

use common::{kernel_run, scratch};
use fs_core::{BlockDevice, FileDevice};
use fs_xfs::Filesystem;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const FILES: usize = 100;

fn content(i: usize) -> Vec<u8> {
    format!("content of {i}\n").repeat(300).into_bytes()[..3000].to_vec()
}

/// Zero the field in every inode past the chunk `mkfs.xfs` made, as the older
/// releases left it, with a checksum that matches. Returns how many.
fn damage(path: &std::path::Path) -> usize {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut inodes = Vec::new();
    let mut chunk = vec![0u8; 1 << 20];
    for mib in 0..file.metadata().unwrap().len() >> 20 {
        file.read_exact_at(&mut chunk, mib << 20).unwrap();
        for (i, slot) in chunk.chunks(512).enumerate() {
            if slot[..2] == *b"IN" && slot[4] == 3 {
                let ino = u64::from_be_bytes(slot[152..160].try_into().unwrap());
                inodes.push((ino, (mib << 20) + i as u64 * 512));
            }
        }
    }
    inodes.sort_unstable();
    let damaged = &inodes[64..];
    for &(_, at) in damaged {
        let mut slot = [0u8; 512];
        file.read_exact_at(&mut slot, at).unwrap();
        slot[96..104].fill(0);
        let crc = crc32c::crc32c(&slot);
        slot[100..104].copy_from_slice(&crc.to_le_bytes());
        file.write_all_at(&slot, at).unwrap();
    }
    damaged.len()
}

#[test]
fn a_file_is_not_created_where_linux_cannot_read_it() {
    let volume = scratch::Volume::empty("damaged_chunk_oracle", "damaged.img", 300 * 1024 * 1024);
    let image = volume.guest();
    let built = kernel_run(&format!(
        "mkfs.xfs -q -f {image} 2>&1 && echo MKFS_OK\necho DONE\n"
    ));
    assert!(built.contains("MKFS_OK"), "mkfs.xfs failed:\n{built}");
    let open = || {
        let dev = FileDevice::open_rw(volume.path().to_str().unwrap()).expect("open");
        Filesystem::mount_rw(Arc::new(dev) as Arc<dyn BlockDevice>).expect("mount_rw")
    };
    {
        let fs = open();
        let root = fs.superblock().rootino;
        for i in 0..FILES {
            let (ino, _) = fs
                .create_file(root, format!("f{i}").as_bytes(), 0o100644)
                .expect("create");
            fs.write_into_empty_file(ino, &content(i)).expect("write");
        }
        fs.unmount().expect("unmount");
    }
    assert_eq!(damage(volume.path()), 64, "one chunk past mkfs.xfs's own");

    let fs = open();
    for i in 0..FILES {
        assert_eq!(
            fs.read_path(&format!("/f{i}")).expect("read"),
            content(i),
            "f{i}"
        );
    }
    let root = fs.superblock().rootino;
    match fs.create_file(root, b"new", 0o100644) {
        Err(why) => {
            let why = why.to_string();
            assert!(why.contains("xfs_repair"), "no advice in: {why}");
            assert!(
                fs.lookup_path("/new").is_err(),
                "a refused create left a name"
            );
        }
        Ok((ino, _)) => {
            fs.write_into_empty_file(ino, b"new\n").expect("write");
            fs.unmount().expect("unmount");
            let out = kernel_run(&format!(
                r#"
                img=$(mktemp -u /tmp/oracle-XXXXXX.img)
                cp {image} "$img"
                m=$(mktemp -d)
                mount -o loop,nouuid "$img" "$m" && echo MOUNT_OK
                if [ "$(cat "$m/new" 2>/dev/null)" = new ]; then echo NEW_READ; fi
                umount "$m" || echo UMOUNT_FAILED
                rmdir "$m" || true
                rm -f "$img"
                echo DONE
                "#
            ));
            assert!(
                !out.contains("UMOUNT_FAILED"),
                "the kernel never finished with a volume it read, so its summary \
                 counters are not its own:\n{out}"
            );
            assert!(
                out.contains("NEW_READ"),
                "a file was created where the kernel cannot read it:\n{out}"
            );
        }
    }
}
