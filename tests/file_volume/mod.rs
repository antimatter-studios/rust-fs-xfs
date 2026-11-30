//! A volume on disk, for the suites that need no fixture: a sparse file in
//! the temporary directory, opened as rust-fs-core's `FileDevice`, and
//! removed when dropped.
//!
//! The suites used to hold their volumes in memory, a sector map per
//! volume and a whole copy of it for every before-and-after comparison:
//! 923 MB in one test process on Windows (`write_through_holes`,
//! 2026-11-30). On disk, the bytes are the operating system's page cache,
//! which it gives back under pressure; a snapshot is a sparse copy, and a
//! comparison reads both files a mebibyte at a time.

#![allow(dead_code)]

use fs_core::FileDevice;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const CHUNK: usize = 1 << 20;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A sparse image file of a fixed length, removed when dropped.
pub struct FileVolume {
    path: PathBuf,
    len: u64,
}

impl FileVolume {
    /// A new volume of `len` bytes that reads as zeros.
    pub fn new(tag: &str, len: u64) -> FileVolume {
        let dir = std::env::temp_dir().join(format!("xfs-volumes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        let path = dir.join(format!(
            "{tag}-{}.img",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = File::create(&path).unwrap_or_else(|e| panic!("create {}: {e}", path.display()));
        make_sparse(&file);
        file.set_len(len)
            .unwrap_or_else(|e| panic!("size {}: {e}", path.display()));
        FileVolume { path, len }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// The volume as a read-write block device.
    pub fn device(&self) -> Arc<FileDevice> {
        Arc::new(
            FileDevice::open_rw(&self.path)
                .unwrap_or_else(|e| panic!("open {}: {e:?}", self.path.display())),
        )
    }

    /// The `len` bytes at `offset`.
    pub fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        let mut file = File::open(&self.path).expect("open the volume");
        file.seek(SeekFrom::Start(offset)).expect("seek");
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).expect("read");
        buf
    }

    /// A copy of the volume as it is now, holding only what is not zero.
    pub fn snapshot(&self) -> FileVolume {
        let copy = FileVolume::new("snapshot", self.len);
        let mut from = File::open(&self.path).expect("open the volume");
        let mut to = OpenOptions::new()
            .write(true)
            .open(&copy.path)
            .expect("open the snapshot");
        let mut chunk = vec![0u8; CHUNK];
        let mut at = 0u64;
        while at < self.len {
            let want = CHUNK.min((self.len - at) as usize);
            from.read_exact(&mut chunk[..want])
                .expect("read the volume");
            if chunk[..want].iter().any(|&b| b != 0) {
                to.seek(SeekFrom::Start(at)).expect("seek the snapshot");
                to.write_all(&chunk[..want]).expect("write the snapshot");
            }
            at += want as u64;
        }
        copy
    }

    /// Every `unit`-sized piece, by index, where this volume and `other`
    /// differ, read a mebibyte at a time.
    pub fn differences(&self, other: &FileVolume, unit: usize) -> Vec<u64> {
        assert_eq!(self.len, other.len, "volumes of different lengths");
        assert_eq!(CHUNK % unit, 0, "a unit must divide a mebibyte");
        let mut left = File::open(&self.path).expect("open the volume");
        let mut right = File::open(&other.path).expect("open the other volume");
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
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Unix files are sparse wherever nothing was written. An NTFS file is
/// allocated and zero-filled up to every write unless it is marked sparse
/// first, which std cannot do.
#[cfg(windows)]
fn make_sparse(file: &File) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            input: *const c_void,
            input_len: u32,
            output: *mut c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut returned = 0u32;
    // SAFETY: a valid handle from a live File, no buffers, a synchronous call.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    assert!(
        ok != 0,
        "mark the volume sparse: {}",
        std::io::Error::last_os_error()
    );
}

#[cfg(not(windows))]
fn make_sparse(_file: &File) {}
