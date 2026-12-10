//! A volume on disk, for the suites that need no fixture: rust-fs-core's
//! `FileVolume` owns the sparse image, and this adds the two views the
//! suites ask of it that core does not ship.
//!
//! The storage, the devices and the snapshot are core's: `new_sparse`,
//! `open_device`, `open_read` and `snapshot_from`. Two things are here
//! because no released core has them: `differences`, which compares two
//! volumes a unit at a time, and `device`, which opens the image as the
//! plain `FileDevice` a test formats and mounts. Both are test-side only,
//! and the comparison reads a mebibyte at a time rather than holding a
//! whole image in memory.
//!
//! The images live under the repository's `tmp/volumes/`, which the guest
//! sees at the path the host knows it by, so a test can hand one to an
//! oracle.

#![allow(dead_code)]

use fs_core::test_support::FileVolume as CoreVolume;
use fs_core::FileDevice;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const CHUNK: usize = 1 << 20;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A directory of this suite's volumes, under the repository's `tmp/`.
fn root(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tmp")
        .join("volumes")
        .join(format!("{tag}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

/// A sparse image file of a fixed length, removed when dropped.
pub struct FileVolume {
    inner: CoreVolume,
    len: u64,
}

impl FileVolume {
    /// A new volume of `len` bytes that reads as zeros.
    pub fn new(tag: &str, len: u64) -> FileVolume {
        let inner = CoreVolume::new_sparse(&root(tag), len)
            .unwrap_or_else(|e| panic!("make a {tag} volume of {len} bytes: {e}"));
        FileVolume { inner, len }
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// The volume as a read-write block device.
    pub fn device(&self) -> Arc<FileDevice> {
        Arc::new(
            FileDevice::open_rw(self.path())
                .unwrap_or_else(|e| panic!("open {}: {e:?}", self.path().display())),
        )
    }

    /// A read-only device over the volume, as another mount reads it.
    pub fn read_only(&self) -> Arc<FileDevice> {
        Arc::new(
            FileDevice::open(self.path())
                .unwrap_or_else(|e| panic!("open {} read-only: {e:?}", self.path().display())),
        )
    }

    /// The `len` bytes at `offset`.
    pub fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        let mut file = File::open(self.path()).expect("open the volume");
        file.seek(SeekFrom::Start(offset)).expect("seek");
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).expect("read");
        buf
    }

    /// Write `bytes` at `offset`, leaving the rest of the volume as it is.
    pub fn write(&self, offset: u64, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .write(true)
            .open(self.path())
            .expect("open the volume");
        file.seek(SeekFrom::Start(offset)).expect("seek");
        file.write_all(bytes).expect("write");
    }

    /// Whether this volume holds exactly what `other` does: the comparison
    /// reads both a mebibyte at a time, so no image is held in memory.
    pub fn same_as(&self, other: &FileVolume) -> bool {
        self.differences(other, CHUNK).is_empty()
    }

    /// A copy of the volume as it is now, holding only what is not zero.
    pub fn snapshot(&self) -> FileVolume {
        let inner = CoreVolume::snapshot_from(&root("snapshot"), self.path())
            .unwrap_or_else(|e| panic!("snapshot {}: {e}", self.path().display()));
        FileVolume {
            inner,
            len: self.len,
        }
    }

    /// Every `unit`-sized piece, by index, where this volume and `other`
    /// differ, read a mebibyte at a time.
    pub fn differences(&self, other: &FileVolume, unit: usize) -> Vec<u64> {
        assert_eq!(self.len, other.len, "volumes of different lengths");
        assert_eq!(CHUNK % unit, 0, "a unit must divide a mebibyte");
        let mut left = File::open(self.path()).expect("open the volume");
        let mut right = File::open(other.path()).expect("open the other volume");
        let (mut a, mut b) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
        let mut found = Vec::new();
        let mut at = 0u64;
        while at < self.len {
            let want = CHUNK.min((self.len - at) as usize);
            left.read_exact(&mut a[..want]).expect("read the volume");
            right
                .read_exact(&mut b[..want])
                .expect("read the other volume");
            if a[..want] != b[..want] {
                for (i, (x, y)) in a[..want]
                    .chunks(unit)
                    .zip(b[..want].chunks(unit))
                    .enumerate()
                {
                    if x != y {
                        found.push(at / unit as u64 + i as u64);
                    }
                }
            }
            at += want as u64;
        }
        found
    }
}

impl Drop for FileVolume {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(self.path()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("remove {}: {e}", self.path().display());
            }
        }
    }
}
