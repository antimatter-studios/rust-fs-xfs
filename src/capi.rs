//! C ABI (`fs_xfs_*`), matching `include/fs_xfs.h`.
//!
//! # Boundary rules
//!
//! Three things must never cross back into C, and each is handled here
//! rather than hoped for:
//!
//! 1. **A panic.** Unwinding into C is undefined behaviour, so every
//!    entry point runs inside [`catch_unwind`] and converts a panic into
//!    the same failure signal any other error produces.
//! 2. **A Rust error type.** Failures become a `-1`/NULL return plus a
//!    thread-local message and errno, which is what a C caller can
//!    actually act on.
//! 3. **A borrowed pointer.** Handles are boxed and leaked deliberately;
//!    the caller owns them until it calls the matching release function.
//!
//! The error state is thread-local, so two threads failing at once do
//! not overwrite each other's message.
//!
//! # Safety contract for callers
//!
//! Pointers must be either NULL or valid for the type named. A handle
//! must not be used after its release function, and must not be used
//! concurrently from two threads. Every function tolerates NULL by
//! failing rather than dereferencing it.

#![allow(non_camel_case_types)]

use crate::acl::{AclEntry, AclKind};
use crate::dir::DirEntry;
use crate::error::Error;
use crate::fs::Filesystem;
use crate::inode::{FileType, Inode, Timestamp};
use crate::write::AttrChange;
use fs_core::{BlockRead, FileDevice};
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

thread_local! {
    /// Message and errno describing this thread's most recent failure.
    static LAST_ERROR: RefCell<(CString, c_int)> =
        RefCell::new((CString::new("no error").unwrap(), 0));
}

/// Map a driver error onto the errno a filesystem client expects.
///
/// The mapping matters: a client distinguishes "this file is not here"
/// from "this volume is damaged" only by the errno, and reporting EIO
/// for a missing file would send a user looking for hardware faults.
fn errno_for(e: &Error) -> c_int {
    match e {
        Error::NotFound => libc_enoent(),
        Error::AlreadyExists => libc_eexist(),
        Error::NotADirectory => libc_enotdir(),
        Error::DirectoryNotEmpty => libc_enotempty(),
        Error::NotAFile => libc_eisdir(),
        Error::SymlinksNotAllowed => libc_eperm(),
        Error::CrossesProjects => libc_exdev(),
        Error::ReadOnly => libc_erofs(),
        Error::UnsupportedFeature(_) => libc_enotsup(),
        // A full volume, which a caller tells from an unsupported shape
        // only by this (#463).
        Error::NoSpace(_) => libc_enospc(),
        // A format the caller asked for that cannot be made.
        Error::InvalidGeometry(_) => libc_einval(),
        // The data is on a device this mount was not given: "no such
        // device", which a client can tell apart from a feature it lacks.
        Error::RealtimeDeviceAbsent { .. } => libc_enxio(),
        // A volume that is not XFS, is malformed, fails a checksum, or
        // holds an unreplayed log is not something the caller can work
        // around; EIO is the honest answer.
        Error::NotXfs { .. }
        | Error::BadSuperblock(_)
        | Error::ChecksumMismatch { .. }
        | Error::BlockIdentityMismatch { .. }
        | Error::CorruptLog(_)
        | Error::DirtyLog
        // A failed internal invariant is not the caller's doing, but it
        // is not something they can work around either, and the write
        // did not happen. EIO is the honest answer.
        | Error::Internal(_)
        | Error::Io(_) => libc_eio(),
    }
}

// The errno values are spelled out rather than pulled from a crate, to
// avoid a dependency that exists only for five constants. They are
// identical across Linux and Darwin except where noted.
/// `EPERM` — 1 on both Darwin and Linux.
const fn libc_eperm() -> c_int {
    1
}
const fn libc_enoent() -> c_int {
    2
}
const fn libc_eio() -> c_int {
    5
}
/// `ENOSPC` — 28 on both Darwin and Linux.
const fn libc_enospc() -> c_int {
    28
}
/// `ENXIO` — 6 on both Darwin and Linux.
const fn libc_enxio() -> c_int {
    6
}
/// `EEXIST` — 17 on both Darwin and Linux.
const fn libc_eexist() -> c_int {
    17
}
/// `EXDEV` — 18 on both Darwin and Linux.
const fn libc_exdev() -> c_int {
    18
}
const fn libc_eisdir() -> c_int {
    21
}
const fn libc_enotdir() -> c_int {
    20
}
const fn libc_erofs() -> c_int {
    30
}
/// `EINVAL` — 22 on both Darwin and Linux.
const fn libc_einval() -> c_int {
    22
}
/// `ERANGE` — a result did not fit the caller's buffer.
const ERANGE: c_int = 34;
/// `ENAMETOOLONG` is 63 on Darwin and 36 on Linux.
const fn libc_enametoolong() -> c_int {
    if cfg!(target_os = "macos") {
        63
    } else {
        36
    }
}
/// `ENOTEMPTY` is 66 on Darwin and 39 on Linux.
const fn libc_enotempty() -> c_int {
    if cfg!(target_os = "macos") {
        66
    } else {
        39
    }
}
/// `ENOTSUP` is 45 on Darwin and 95 on Linux.
const fn libc_enotsup() -> c_int {
    if cfg!(target_os = "macos") {
        45
    } else {
        95
    }
}

fn set_error(message: String, errno: c_int) {
    let c = CString::new(message).unwrap_or_else(|_| CString::new("error").unwrap());
    LAST_ERROR.with(|e| *e.borrow_mut() = (c, errno));
}

fn record(e: &Error) {
    set_error(e.to_string(), errno_for(e));
}

/// Reset this thread's errno to 0, keeping the message.
///
/// Every entry point does this on entry, through [`guard`], so the errno
/// describes the most recent call rather than the most recent failure:
/// a clean end of directory is a NULL `fs_xfs_dir_next` with errno 0,
/// and that cannot hold if a lookup that failed earlier on the thread
/// is still what the errno says (#281).
///
/// The message is left alone because the header promises the pointer
/// `fs_xfs_last_error` returned stays valid until the next *failing*
/// call; replacing it here would free it under a caller still reading it.
fn reset_errno() {
    LAST_ERROR.with(|e| e.borrow_mut().1 = 0);
}

/// Run `f`, converting a panic into a recorded error and `fallback`.
///
/// A panic here means a bug in this crate, not a malformed filesystem —
/// parsers return errors for that. It is still caught, because unwinding
/// into C is undefined behaviour and taking the process down is a worse
/// outcome than an EIO the caller can report.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    reset_errno();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            set_error("internal error: the driver panicked".into(), libc_eio());
            fallback
        }
    }
}

/// One finding of [`fs_xfs_check`]. The strings are NUL-terminated, owned by
/// the library and valid only for the call that receives them.
#[repr(C)]
pub struct fs_xfs_check_finding_t {
    /// What kind of thing is wrong, as `fsck.xfs` names it (`checksum`,
    /// `counter_agf_freeblks`, ...).
    pub code: *const c_char,
    /// `error` (the volume is damaged) or `warning` (worth knowing, and
    /// not damage).
    pub severity: *const c_char,
    /// The allocation group, or -1 when it belongs to none.
    pub ag: i64,
    /// The block within that group, or -1.
    pub agbno: i64,
    /// The inode, or -1.
    pub ino: i64,
    /// The on-disk field or structure it names, or NULL.
    pub field: *const c_char,
    /// What is wrong, in words.
    pub what: *const c_char,
}

/// What [`fs_xfs_check`] found, in sum.
#[repr(C)]
pub struct fs_xfs_check_report_t {
    /// Findings listed, each passed to the callback.
    pub findings: u64,
    /// How many of them are errors rather than warnings.
    pub errors: u64,
    /// Findings found and not listed, past the checker's limit of one kind
    /// in one group.
    pub suppressed: u64,
    /// Allocated inodes walked.
    pub inodes: u64,
    /// Directories walked.
    pub directories: u64,
    /// Free blocks counted across every group.
    pub free_blocks: u64,
    /// 1 when every structure the walk reached was read; 0 when a finding
    /// stopped it, so the volume was not checked in full.
    pub complete: u8,
    /// 1 when the log held records not yet applied; the volume was checked
    /// as replaying them leaves it.
    pub dirty: u8,
    /// 1 when the check was complete and found no error.
    pub clean: u8,
}

/// Called once for each finding of [`fs_xfs_check`], with the context the
/// caller passed. Return 0 to go on; anything else stops the listing
/// (the report is still filled in).
pub type fs_xfs_check_finding_fn =
    Option<unsafe extern "C" fn(*mut c_void, *const fs_xfs_check_finding_t) -> c_int>;

/// One item of [`fs_xfs_repair_with_fs_core_device`]: a change the repair
/// proposes, a reason it refuses, or an error finding it leaves. The strings
/// are NUL-terminated, owned by the library and valid only for the call
/// that receives them.
#[repr(C)]
pub struct fs_xfs_repair_item_t {
    /// `change`, `refusal` or `unplanned`.
    pub kind: *const c_char,
    /// The finding code it concerns, as `fsck.xfs` names it.
    pub code: *const c_char,
    /// For a change, the rule that proposed it; NULL otherwise.
    pub rule: *const c_char,
    /// For a change, the byte offset on the device it writes; -1 otherwise.
    pub offset: i64,
    /// For a change, how many bytes it writes; 0 otherwise.
    pub length: u64,
    /// Why, in words.
    pub what: *const c_char,
}

/// What [`fs_xfs_repair_with_fs_core_device`] planned and did.
#[repr(C)]
pub struct fs_xfs_repair_report_t {
    /// 1 when a plan was made; 0 when the repair refused, and `refusals`
    /// says how many reasons it gave.
    pub ready: u8,
    /// Changes the plan proposes.
    pub changes: u64,
    /// Reasons it refused.
    pub refusals: u64,
    /// Error findings the plan leaves, which no rule repairs.
    pub unplanned: u64,
    /// Changes written: 0 for a dry run, a refused plan, or a listing the
    /// caller stopped.
    pub written: u64,
    /// 1 when the volume, checked after the repair (or as it is, for a
    /// dry run), was checked in full and found clean.
    pub clean: u8,
}

/// Called once for each item of [`fs_xfs_repair_with_fs_core_device`], with
/// the context the caller passed. Return 0 to go on; anything else stops
/// the listing and, when the repair was to be applied, cancels it before
/// anything is written (the report is still filled in).
pub type fs_xfs_repair_item_fn =
    Option<unsafe extern "C" fn(*mut c_void, *const fs_xfs_repair_item_t) -> c_int>;

/// Opaque mounted-filesystem handle.
pub struct fs_xfs_fs {
    fs: Filesystem,
}

/// Opaque directory iterator.
pub struct fs_xfs_dir_iter {
    entries: Vec<DirEntry>,
    next: usize,
    /// Storage for the entry most recently returned.
    ///
    /// `dir_next` hands back a borrowed pointer rather than filling a
    /// caller-supplied struct, matching the sibling drivers. The pointer
    /// stays valid until the next call on the same iterator, which is
    /// what the header promises.
    current: fs_xfs_dirent_t,
}

/// Free blocks, allocated inodes and free inodes, summed from every
/// group's headers as they are now; `None` if one cannot be read.
fn live_counts(fs: &Filesystem) -> Option<(u64, u64, u64)> {
    let (mut free_blocks, mut inodes, mut free_inodes) = (0u64, 0u64, 0u64);
    for ag in 0..fs.superblock().agcount {
        let agf = fs.read_agf(ag).ok()?;
        let agi = fs.read_agi(ag).ok()?;
        free_blocks += u64::from(agf.freeblks) + u64::from(agf.flcount) + u64::from(agf.btreeblks);
        inodes += u64::from(agi.count);
        free_inodes += u64::from(agi.freecount);
    }
    Some((free_blocks, inodes, free_inodes))
}

/// Attributes of one filesystem object.
#[repr(C)]
pub struct fs_xfs_attr_t {
    pub inode: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub crtime: i64,
    pub link_count: u32,
    pub file_type: u32,
    /// The nanoseconds of each time above, which the inode stores and a
    /// caller can set through [`fs_xfs_set_attributes`] (#465).
    pub atime_nsec: u32,
    pub mtime_nsec: u32,
    pub ctime_nsec: u32,
    pub crtime_nsec: u32,
}

/// One directory entry.
#[repr(C)]
pub struct fs_xfs_dirent_t {
    pub inode: u64,
    pub file_type: u8,
    pub name_len: u8,
    pub name: [c_char; 256],
}

/// Volume-wide information.
#[repr(C)]
pub struct fs_xfs_volume_info_t {
    pub block_size: u32,
    pub sector_size: u32,
    pub inode_size: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub inode_count: u64,
    pub free_inodes: u64,
    pub ag_count: u32,
    pub version: u16,
    pub volume_name: [c_char; 13],
    pub uuid: [u8; 16],
    pub feature_compat: u32,
    pub feature_ro_compat: u32,
    pub feature_incompat: u32,
}

/// Read callback for mounting over a caller-supplied device.
pub type fs_xfs_read_fn = Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64) -> c_int>;

/// Caller-supplied block device description.
#[repr(C)]
pub struct fs_xfs_blockdev_cfg_t {
    pub read: fs_xfs_read_fn,
    pub context: *mut c_void,
    pub size_bytes: u64,
    pub block_size: u32,
}

/// Numeric file type shared with the header.
fn file_type_code(t: Option<FileType>) -> u32 {
    match t {
        Some(FileType::Regular) => 1,
        Some(FileType::Directory) => 2,
        Some(FileType::CharDevice) => 3,
        Some(FileType::BlockDevice) => 4,
        Some(FileType::Fifo) => 5,
        Some(FileType::Socket) => 6,
        Some(FileType::Symlink) => 7,
        None => 0,
    }
}

/// Message describing the most recent failure on this thread.
///
/// # Safety
///
/// The returned pointer is valid until the next failing call on this
/// thread. It is never NULL.
#[no_mangle]
pub extern "C" fn fs_xfs_last_error() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().0.as_ptr())
}

/// POSIX errno for the most recent call on this thread: 0 when it
/// succeeded, what went wrong when it failed.
#[no_mangle]
pub extern "C" fn fs_xfs_last_errno() -> c_int {
    LAST_ERROR.with(|e| e.borrow().1)
}

/// Borrow a C string, recording an error and returning `None` if it is
/// NULL or not valid UTF-8.
///
/// # Safety
///
/// `p` must be NULL or point to a NUL-terminated string.
/// The bytes of a NUL-terminated in-image path, not decoded.
///
/// EVERY IN-IMAGE NAME COMES THROUGH HERE. XFS directory entry names are
/// raw bytes and the format has no field that could say what encoding
/// they are in, so this ABI does not decide: it compares what the caller
/// passed against what the image holds, byte for byte.
///
/// This is what `fs_xfs_dir_next` already did in the other direction —
/// it fills the entry name from the raw bytes — and the asymmetry was
/// the defect. The ABI reported a name it then refused to accept, so a
/// caller that walked a directory and stat'd each entry failed on
/// exactly the entries this same library had just handed it, with no
/// byte-oriented entry point to work around it (#269).
///
/// Source-compatible for every caller passing UTF-8, because UTF-8 is a
/// byte string too. NULL is still refused, because the argument is the
/// problem.
///
/// # Safety
///
/// `p` must be NULL or point to a NUL-terminated string.
unsafe fn borrow_bytes<'a>(p: *const c_char, what: &str) -> Option<&'a [u8]> {
    if p.is_null() {
        set_error(format!("{what} is NULL"), libc_enoent());
        return None;
    }
    Some(unsafe { CStr::from_ptr(p) }.to_bytes())
}

/// A byte path as text, FOR A MESSAGE ONLY.
///
/// `from_utf8_lossy` is exactly wrong for a lookup — it maps distinct
/// names onto one, so two files become indistinguishable — and exactly
/// right for an error string, which a person reads and nothing compares.
/// Never feed the result back into a lookup.
fn shown(path: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(path)
}

unsafe fn borrow_str<'a>(p: *const c_char, what: &str) -> Option<&'a str> {
    if p.is_null() {
        set_error(format!("{what} is NULL"), libc_enoent());
        return None;
    }
    match unsafe { CStr::from_ptr(p) }.to_str() {
        Ok(s) => Some(s),
        Err(_) => {
            set_error(format!("{what} is not valid UTF-8"), libc_enoent());
            None
        }
    }
}

fn mount_device(device: Arc<dyn BlockRead>) -> *mut fs_xfs_fs {
    match Filesystem::mount(device) {
        Ok(fs) => Box::into_raw(Box::new(fs_xfs_fs { fs })),
        Err(e) => {
            record(&e);
            std::ptr::null_mut()
        }
    }
}

/// Mount the image or device at `device_path`.
///
/// # Safety
///
/// `device_path` must be NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount(device_path: *const c_char) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        let Some(path) = (unsafe { borrow_str(device_path, "device_path") }) else {
            return std::ptr::null_mut();
        };
        match open_path(path) {
            Some(dev) => mount_device(dev),
            None => std::ptr::null_mut(),
        }
    })
}

/// A block device backed by a C read callback.
struct CallbackDevice {
    read: unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64) -> c_int,
    context: *mut c_void,
    size: u64,
}

// The caller promises the callback and its context are usable from the
// thread that owns the handle. The handle itself is documented as
// single-threaded, so this is the same contract the C header states.
unsafe impl Send for CallbackDevice {}
unsafe impl Sync for CallbackDevice {}

impl BlockRead for CallbackDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let rc = unsafe {
            (self.read)(
                self.context,
                buf.as_mut_ptr().cast::<c_void>(),
                offset,
                buf.len() as u64,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            // fs_core::Error::Io wraps a std::io::Error, so the callback's
            // return code is reported through one rather than as a bare
            // string. The caller sees its own rc in the message.
            Err(fs_core::Error::Io(std::io::Error::other(format!(
                "the caller's read callback returned {rc} for {} bytes at offset {offset}",
                buf.len()
            ))))
        }
    }

    fn size_bytes(&self) -> u64 {
        self.size
    }
}

/// Mount over a caller-supplied reader.
///
/// # Safety
///
/// `cfg` must be NULL or point to a valid configuration whose `read`
/// callback is safe to call with the given context.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_with_callbacks(
    cfg: *const fs_xfs_blockdev_cfg_t,
) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        match unsafe { callback_device(cfg, "cfg") } {
            Some(dev) => mount_device(dev),
            None => std::ptr::null_mut(),
        }
    })
}

/// Mount over an existing `fs_core` device handle.
///
/// This is how the FSKit extension mounts a *partition* rather than a
/// whole disk: the host wraps the block-device resource as an
/// `FsCoreDevice`, slices the partition out of it, and hands the slice
/// here. Without it a caller could only ever mount from offset zero.
///
/// # Safety
///
/// `handle` must be NULL or a live `FsCoreDevice` from `fs_core`.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_with_fs_core_device(
    handle: *mut fs_core::ffi::FsCoreDevice,
) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        if handle.is_null() {
            set_error("fs_core handle is NULL".into(), libc_eio());
            return std::ptr::null_mut();
        }
        // This driver is read-only, so only the read half of the device
        // trait is needed.
        let dev: std::sync::Arc<dyn fs_core::BlockDevice> = unsafe { (*handle).inner().clone() };
        let read: std::sync::Arc<dyn BlockRead> = dev;
        mount_device(read)
    })
}

fn mount_devices(device: Arc<dyn BlockRead>, realtime: Arc<dyn BlockRead>) -> *mut fs_xfs_fs {
    match Filesystem::mount_with_realtime(device, realtime) {
        Ok(fs) => Box::into_raw(Box::new(fs_xfs_fs { fs })),
        Err(e) => {
            record(&e);
            std::ptr::null_mut()
        }
    }
}

/// Open the file at `path` as a device, or record why not.
fn open_path(path: &str) -> Option<Arc<dyn BlockRead>> {
    match FileDevice::open(path) {
        Ok(dev) => Some(Arc::new(dev)),
        Err(e) => {
            set_error(format!("opening {path} failed: {e}"), libc_eio());
            None
        }
    }
}

/// A callback device from `cfg`, or NULL with the reason recorded.
///
/// # Safety
///
/// `cfg` must be NULL or point to a valid configuration.
unsafe fn callback_device(
    cfg: *const fs_xfs_blockdev_cfg_t,
    what: &str,
) -> Option<Arc<dyn BlockRead>> {
    if cfg.is_null() {
        set_error(format!("{what} is NULL"), libc_eio());
        return None;
    }
    let cfg = unsafe { &*cfg };
    let Some(read) = cfg.read else {
        set_error(format!("{what}.read is NULL"), libc_eio());
        return None;
    };
    Some(Arc::new(CallbackDevice {
        read,
        context: cfg.context,
        size: cfg.size_bytes,
    }))
}

/// Mount a volume with a realtime section, given the image or device at
/// `device_path` and its realtime device at `realtime_path` (#291).
///
/// Read-only, like every mount but `fs_xfs_mount_rw`. A realtime file's
/// data is read from the realtime device; through `fs_xfs_mount` it is
/// refused with ENXIO.
///
/// # Safety
///
/// Each path must be NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_with_realtime(
    device_path: *const c_char,
    realtime_path: *const c_char,
) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        let Some(path) = (unsafe { borrow_str(device_path, "device_path") }) else {
            return std::ptr::null_mut();
        };
        let Some(rt_path) = (unsafe { borrow_str(realtime_path, "realtime_path") }) else {
            return std::ptr::null_mut();
        };
        let (Some(device), Some(realtime)) = (open_path(path), open_path(rt_path)) else {
            return std::ptr::null_mut();
        };
        mount_devices(device, realtime)
    })
}

/// [`fs_xfs_mount_with_realtime`] over two caller-supplied readers.
///
/// # Safety
///
/// Each configuration must be NULL or valid, as for
/// [`fs_xfs_mount_with_callbacks`].
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_with_realtime_callbacks(
    cfg: *const fs_xfs_blockdev_cfg_t,
    realtime: *const fs_xfs_blockdev_cfg_t,
) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        let Some(device) = (unsafe { callback_device(cfg, "cfg") }) else {
            return std::ptr::null_mut();
        };
        let Some(realtime) = (unsafe { callback_device(realtime, "realtime") }) else {
            return std::ptr::null_mut();
        };
        mount_devices(device, realtime)
    })
}

/// Release a mounted-filesystem handle.
///
/// A handle from a writable mount is unmounted cleanly first
/// ([`Filesystem::unmount`]): everything it logged is written home, the
/// superblock's summary counters are put right, and the log ends with an
/// unmount record, so the next mount, ours or the kernel's, needs no
/// replay. If that fails the handle is released all the same and
/// [`fs_xfs_last_errno`] says why; it is 0 after a clean release.
///
/// # Safety
///
/// `fs` must be NULL or a handle from a successful mount that has not
/// already been released.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_umount(fs: *mut fs_xfs_fs) {
    if fs.is_null() {
        return;
    }
    guard((), || {
        let fs_xfs_fs { fs } = *unsafe { Box::from_raw(fs) };
        // A writable handle unmounts cleanly: what it logged is pushed
        // home and the log ends with an unmount record (#460). Dropped
        // instead, it leaves a log that needs replay, and a writable
        // mount refuses the volume until something replays it. The
        // handle is released either way; a failure is the errno.
        if fs.is_writable() {
            if let Err(e) = fs.unmount() {
                record(&e);
            }
        }
    });
}

/// Check the volume the handle mounts, as `fsck.xfs` does: every finding
/// is passed to `on_finding` (which may be NULL), and `out` is filled in
/// with the totals. A read-only check: nothing is written. Returns 0 when
/// the check ran, whatever it found; −1 with the error recorded when it
/// could not run.
///
/// `clean` in the report is 1 only when the scan was complete and found
/// no error: a check stopped by what it found is not a clean one.
///
/// # Safety
///
/// `fs` must be a live handle; `out` must be writable; `on_finding`, when
/// not NULL, must be callable with `context`.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_check(
    fs: *mut fs_xfs_fs,
    on_finding: fs_xfs_check_finding_fn,
    context: *mut c_void,
    out: *mut fs_xfs_check_report_t,
) -> c_int {
    guard(-1, || {
        if fs.is_null() || out.is_null() {
            set_error("fs or out is NULL".into(), libc_eio());
            return -1;
        }
        let fs = &unsafe { &*fs }.fs;
        let report = crate::check::check(fs);
        let mut errors = 0u64;
        for finding in &report.findings {
            if finding.severity() == crate::check::Severity::Error {
                errors += 1;
            }
        }
        if let Some(callback) = on_finding {
            let text = |s: &str| CString::new(s.replace('\0', " ")).unwrap_or_default();
            for finding in &report.findings {
                let code = text(finding.code.as_str());
                let severity = text(finding.severity().as_str());
                let field = finding.location.field.map(text);
                let what = text(&finding.what);
                let c_finding = fs_xfs_check_finding_t {
                    code: code.as_ptr(),
                    severity: severity.as_ptr(),
                    ag: finding.location.ag.map_or(-1, i64::from),
                    agbno: finding.location.agbno.map_or(-1, i64::from),
                    ino: finding.location.ino.map_or(-1, |i| i as i64),
                    field: field.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
                    what: what.as_ptr(),
                };
                if unsafe { callback(context, &c_finding) } != 0 {
                    break;
                }
            }
        }
        unsafe {
            *out = fs_xfs_check_report_t {
                findings: report.findings.len() as u64,
                errors,
                suppressed: report.suppressed,
                inodes: report.inodes,
                directories: report.directories,
                free_blocks: report.free_blocks,
                complete: u8::from(report.scan == crate::check::Scan::Complete),
                dirty: u8::from(report.dirty),
                clean: u8::from(report.is_clean()),
            };
        }
        0
    })
}

/// Repair the volume on an `fs_core` device as `fsck.xfs -y` does, or, with
/// `apply` 0, plan the repair and write nothing (#477).
///
/// The volume is mounted read-only to plan from, with every rule this crate
/// has ([`crate::repair::plan`]). Each change the plan proposes, each reason
/// it refuses and each error finding it leaves is passed to `on_item`
/// (which may be NULL). With `apply` set, a ready plan is written: every
/// range is read first and must still hold the bytes the plan saw, or
/// nothing is written. The volume is then checked again, and `out` says
/// whether it is clean.
///
/// THE CALLER ASSERTS THAT NOTHING ELSE USES THE DEVICE while this runs
/// ([`crate::repair::Exclusive::asserted_by_caller`]): no mount of it, ours
/// or anyone's, may read or write it, and one that was open must be opened
/// again afterwards, since what it holds in memory describes the volume as
/// it was.
///
/// Returns 0 when the repair ran to its end, whether it planned, refused or
/// was cancelled by `on_item`; -1 with the error recorded when it could not
/// run: EROFS for `apply` on a device that cannot be written, and the
/// mount's, the device's and a stale plan's errors otherwise.
///
/// # Safety
///
/// `handle` must be NULL or a live `FsCoreDevice` from `fs_core`; `out`
/// must be writable; `on_item`, when not NULL, must be callable with
/// `context`.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_repair_with_fs_core_device(
    handle: *mut fs_core::ffi::FsCoreDevice,
    apply: c_int,
    on_item: fs_xfs_repair_item_fn,
    context: *mut c_void,
    out: *mut fs_xfs_repair_report_t,
) -> c_int {
    guard(-1, || {
        if handle.is_null() || out.is_null() {
            set_error("handle or out is NULL".into(), libc_eio());
            return -1;
        }
        let dev: Arc<dyn fs_core::BlockDevice> = unsafe { (*handle).inner().clone() };
        if apply != 0 && !dev.is_writable() {
            set_error(
                "the device cannot be written, so a repair cannot be applied to it".into(),
                libc_erofs(),
            );
            return -1;
        }
        let access = crate::repair::Exclusive::asserted_by_caller();
        let plan = match Filesystem::mount(dev.clone() as Arc<dyn BlockRead>) {
            Ok(fs) => crate::repair::plan(&fs, &access),
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        let ready = plan.status == crate::repair::Status::Ready;

        // The items, in the plan's order; a callback that says stop cancels.
        let mut cancelled = false;
        if let Some(callback) = on_item {
            let text = |s: &str| CString::new(s.replace('\0', " ")).unwrap_or_default();
            let mut items: Vec<(&str, &crate::check::Finding)> = Vec::new();
            for f in &plan.refusals {
                items.push(("refusal", f));
            }
            for f in &plan.unplanned {
                items.push(("unplanned", f));
            }
            'list: {
                for change in &plan.changes {
                    let (kind, code, rule, what) = (
                        text("change"),
                        text(change.code.as_str()),
                        text(change.rule),
                        text(&change.what),
                    );
                    let item = fs_xfs_repair_item_t {
                        kind: kind.as_ptr(),
                        code: code.as_ptr(),
                        rule: rule.as_ptr(),
                        offset: i64::try_from(change.offset).unwrap_or(i64::MAX),
                        length: change.after.len() as u64,
                        what: what.as_ptr(),
                    };
                    if unsafe { callback(context, &item) } != 0 {
                        cancelled = true;
                        break 'list;
                    }
                }
                for (kind, finding) in items {
                    let (kind, code, what) =
                        (text(kind), text(finding.code.as_str()), text(&finding.what));
                    let item = fs_xfs_repair_item_t {
                        kind: kind.as_ptr(),
                        code: code.as_ptr(),
                        rule: std::ptr::null(),
                        offset: -1,
                        length: 0,
                        what: what.as_ptr(),
                    };
                    if unsafe { callback(context, &item) } != 0 {
                        cancelled = true;
                        break 'list;
                    }
                }
            }
        }

        let mut written = 0u64;
        if apply != 0 && ready && !cancelled && !plan.changes.is_empty() {
            match crate::repair::apply(&plan, dev.as_ref(), 0, &access) {
                Ok(n) => written = n as u64,
                Err(e) => {
                    record(&e);
                    return -1;
                }
            }
        }
        // What the volume checks as now: after the repair, or as it was.
        let clean = if written > 0 {
            match Filesystem::mount(dev as Arc<dyn BlockRead>) {
                Ok(fs) => crate::check::check(&fs).is_clean(),
                Err(_) => false,
            }
        } else {
            plan.check.is_clean()
        };
        unsafe {
            *out = fs_xfs_repair_report_t {
                ready: u8::from(ready),
                changes: plan.changes.len() as u64,
                refusals: plan.refusals.len() as u64,
                unplanned: plan.unplanned.len() as u64,
                written,
                clean: u8::from(clean),
            };
        }
        0
    })
}

/// # Safety
///
/// `fs` must be a live handle; `out` must be writable.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_get_volume_info(
    fs: *mut fs_xfs_fs,
    out: *mut fs_xfs_volume_info_t,
) -> c_int {
    guard(-1, || {
        if fs.is_null() || out.is_null() {
            set_error("fs or out is NULL".into(), libc_eio());
            return -1;
        }
        let fs = &unsafe { &*fs }.fs;
        let sb = fs.superblock();
        // THE SUPERBLOCK'S COUNTERS ARE LAZY on v5: written at unmount, not
        // as a mount allocates, so on a writable handle they describe the
        // volume as it was mounted. The group headers are what is free now
        // (#460). Free blocks are each group's free blocks, free list and
        // B+tree blocks, the sum an unmount writes into `sb_fdblocks`.
        let (free_blocks, inode_count, free_inodes) =
            live_counts(fs).unwrap_or((sb.fdblocks, sb.icount, sb.ifree));

        let mut name = [0 as c_char; 13];
        for (slot, b) in name.iter_mut().zip(sb.fname.as_bytes()) {
            *slot = *b as c_char;
        }

        unsafe {
            *out = fs_xfs_volume_info_t {
                block_size: sb.blocksize,
                sector_size: u32::from(sb.sectsize),
                inode_size: u32::from(sb.inodesize),
                total_blocks: sb.dblocks,
                free_blocks,
                inode_count,
                free_inodes,
                ag_count: sb.agcount,
                version: sb.version(),
                volume_name: name,
                uuid: sb.uuid,
                feature_compat: sb.features_compat,
                feature_ro_compat: sb.features_ro_compat,
                feature_incompat: sb.features_incompat,
            };
        }
        0
    })
}

fn fill_attr(inode: &Inode, out: *mut fs_xfs_attr_t) {
    unsafe {
        *out = fs_xfs_attr_t {
            inode: inode.ino,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            atime: inode.atime.sec,
            mtime: inode.mtime.sec,
            ctime: inode.ctime.sec,
            crtime: inode.crtime.sec,
            link_count: inode.nlink,
            file_type: file_type_code(inode.file_type()),
            atime_nsec: inode.atime.nsec,
            mtime_nsec: inode.mtime.nsec,
            ctime_nsec: inode.ctime.nsec,
            crtime_nsec: inode.crtime.nsec,
        };
    }
}

/// # Safety
///
/// `fs` must be a live handle; `path` a NUL-terminated string; `out`
/// writable.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_stat(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    out: *mut fs_xfs_attr_t,
) -> c_int {
    guard(-1, || {
        if fs.is_null() || out.is_null() {
            set_error("fs or out is NULL".into(), libc_eio());
            return -1;
        }
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        match unsafe { &*fs }.fs.lookup_path_bytes(path) {
            Ok(inode) => {
                fill_attr(&inode, out);
                0
            }
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// # Safety
///
/// `fs` must be a live handle; `out` writable.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_stat_ino(
    fs: *mut fs_xfs_fs,
    inode: u64,
    out: *mut fs_xfs_attr_t,
) -> c_int {
    guard(-1, || {
        if fs.is_null() || out.is_null() {
            set_error("fs or out is NULL".into(), libc_eio());
            return -1;
        }
        match unsafe { &*fs }.fs.read_inode(inode) {
            Ok(i) => {
                fill_attr(&i, out);
                0
            }
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Open a directory for iteration.
///
/// The whole listing is materialised up front. A directory large enough
/// for that to matter would need a streaming iterator holding a borrow
/// of the filesystem across the C boundary, which is a lifetime this ABI
/// cannot express safely.
///
/// # Safety
///
/// `fs` must be a live handle; `path` a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_dir_open(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
) -> *mut fs_xfs_dir_iter {
    guard(std::ptr::null_mut(), || {
        if fs.is_null() {
            set_error("fs is NULL".into(), libc_eio());
            return std::ptr::null_mut();
        }
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return std::ptr::null_mut();
        };
        match unsafe { &*fs }.fs.list_path_bytes(path) {
            Ok(entries) => Box::into_raw(Box::new(fs_xfs_dir_iter {
                entries,
                next: 0,
                current: unsafe { std::mem::zeroed() },
            })),
            Err(e) => {
                record(&e);
                std::ptr::null_mut()
            }
        }
    })
}

/// # Safety
///
/// `iter` must be a live iterator; `out` writable.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_dir_next(iter: *mut fs_xfs_dir_iter) -> *const fs_xfs_dirent_t {
    guard(std::ptr::null(), || {
        if iter.is_null() {
            set_error("iter is NULL".into(), libc_eio());
            return std::ptr::null();
        }
        let it = unsafe { &mut *iter };
        let Some(e) = it.entries.get(it.next) else {
            return std::ptr::null();
        };
        it.next += 1;

        // The name field is fixed at 256 bytes and must stay
        // NUL-terminated, so a longer name is truncated rather than
        // overrunning. XFS caps names at 255 bytes, so this only trims
        // the terminator's worth in the pathological case.
        let mut name = [0 as c_char; 256];
        let n = e.name.len().min(255);
        for (slot, b) in name.iter_mut().zip(&e.name[..n]) {
            *slot = *b as c_char;
        }
        it.current = fs_xfs_dirent_t {
            inode: e.ino,
            file_type: file_type_code(e.ftype) as u8,
            name_len: n as u8,
            name,
        };
        &it.current
    })
}

/// # Safety
///
/// `iter` must be NULL or a live iterator not already released.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_dir_close(iter: *mut fs_xfs_dir_iter) {
    if iter.is_null() {
        return;
    }
    guard((), || drop(unsafe { Box::from_raw(iter) }));
}

/// # Safety
///
/// `fs` must be a live handle; `path` NUL-terminated; `buf` writable for
/// `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_read_file(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    buf: *mut c_void,
    offset: u64,
    length: u64,
) -> i64 {
    guard(-1, || {
        if fs.is_null() || buf.is_null() {
            set_error("fs or buf is NULL".into(), libc_eio());
            return -1;
        }
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let fs = &unsafe { &*fs }.fs;

        let found = match fs.lookup_path_bytes(path) {
            Ok(i) => i,
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        let (inode, raw) = match fs.read_inode_raw(found.ino) {
            Ok(v) => v,
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        let out = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), length as usize) };
        match fs.read_at(&inode, &raw, offset, out) {
            Ok(n) => n as i64,
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Target of the symlink at `path`, written NUL-terminated into `buf`.
///
/// Returns the target's length in bytes, excluding the NUL, as
/// `readlink(2)` does. `bufsize < length + 1` is -1 with ERANGE and
/// nothing written; NULL `fs`, `path` or `buf` is -1 with EINVAL; every
/// other failure is -1 with errno set. The contract is the driver
/// family's and `include/fs_xfs.h` states it in full.
///
/// # Safety
///
/// `fs` must be a live handle; `path` NUL-terminated; `buf` writable for
/// `bufsize` bytes.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_readlink(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    buf: *mut c_char,
    bufsize: usize,
) -> c_int {
    guard(-1, || {
        // NULL is a caller's mistake, not a missing file: EINVAL, for
        // every pointer. A zero `bufsize` is not in this list — it is
        // the smallest buffer too small for the target, and is refused
        // below with ERANGE like every other.
        if fs.is_null() || path.is_null() || buf.is_null() {
            set_error("fs, path or buf is NULL".into(), libc_einval());
            return -1;
        }
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let fs = &unsafe { &*fs }.fs;

        let found = match fs.lookup_path_bytes(path) {
            Ok(i) => i,
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        let (inode, raw) = match fs.read_inode_raw(found.ino) {
            Ok(v) => v,
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        // Not a symlink is EINVAL, as readlink(2) has it. The library's
        // NotAFile maps to EISDIR, which is right for reading a directory
        // as a file and wrong here: a caller told "is a directory" about
        // a regular file goes looking for the wrong problem.
        if !inode.is_symlink() {
            set_error(
                format!("{} is not a symbolic link", shown(path)),
                libc_einval(),
            );
            return -1;
        }
        match fs.read_link(&inode, &raw) {
            Ok(target) => {
                // Refuse rather than truncate. A truncated symlink target
                // is a path to somewhere else, and a caller following it
                // has no way to tell — so a buffer that cannot hold the
                // whole target plus its terminator is an error, not a
                // partial success. ERANGE tells the caller to retry with
                // a larger buffer, which is the standard idiom.
                //
                // The sibling EROFS driver already behaved this way; the
                // family now agrees.
                if target.len() + 1 > bufsize {
                    set_error(
                        format!(
                            "readlink buffer holds {bufsize} bytes, need {} for the target \
                             and its terminator",
                            target.len() + 1
                        ),
                        ERANGE,
                    );
                    return -1;
                }
                let out = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), bufsize) };
                out[..target.len()].copy_from_slice(&target);
                out[target.len()] = 0;
                target.len() as c_int
            }
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

// ---------------------------------------------------------------------
// Writing
//
// Every entry point here needs a handle opened by `fs_xfs_mount_rw` or
// `fs_xfs_mount_rw_with_fs_core_device`. One opened by a read-only mount
// refuses with EROFS, so a caller cannot write to a volume by accident —
// the decision is made once, when the filesystem is opened, rather than
// at each call.
// ---------------------------------------------------------------------

/// Mount the image or device at `device_path` for reading **and
/// writing**.
///
/// Returns NULL if the device cannot be written, if the volume's log
/// holds unapplied records, or for any reason [`fs_xfs_mount`] would.
///
/// # Safety
///
/// `device_path` must be NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_rw(device_path: *const c_char) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        let Some(path) = (unsafe { borrow_str(device_path, "device_path") }) else {
            return std::ptr::null_mut();
        };
        match FileDevice::open_rw(path) {
            Ok(dev) => match Filesystem::mount_rw(Arc::new(dev)) {
                Ok(fs) => Box::into_raw(Box::new(fs_xfs_fs { fs })),
                Err(e) => {
                    record(&e);
                    std::ptr::null_mut()
                }
            },
            Err(e) => {
                set_error(
                    format!("opening {path} for writing failed: {e}"),
                    libc_eio(),
                );
                std::ptr::null_mut()
            }
        }
    })
}

/// Whether this handle can write.
///
/// Lets a caller ask rather than discover: presenting a volume as
/// writable and then failing every write is worse than knowing up front.
///
/// # Safety
///
/// `fs` must be a live handle or NULL.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_is_writable(fs: *mut fs_xfs_fs) -> c_int {
    guard(0, || {
        if fs.is_null() {
            return 0;
        }
        c_int::from(unsafe { &*fs }.fs.is_writable())
    })
}

/// Mount an existing `fs_core` device for reading **and writing**.
///
/// The writable counterpart of [`fs_xfs_mount_with_fs_core_device`], for
/// a caller that reaches its device through callbacks or a partition
/// slice rather than a path (#460). The handle holds its own reference to
/// the device, so the caller may close `handle` once this returns.
///
/// Returns NULL with EROFS if the device reports that it cannot be
/// written, and for every reason [`fs_xfs_mount_rw`] would: a log that
/// needs replay, a feature this driver reads but does not maintain, or a
/// volume that is not XFS.
///
/// # Safety
///
/// `handle` must be NULL or a live `FsCoreDevice` from `fs_core`.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mount_rw_with_fs_core_device(
    handle: *mut fs_core::ffi::FsCoreDevice,
) -> *mut fs_xfs_fs {
    guard(std::ptr::null_mut(), || {
        if handle.is_null() {
            set_error("fs_core handle is NULL".into(), libc_eio());
            return std::ptr::null_mut();
        }
        let dev: Arc<dyn fs_core::BlockDevice> = unsafe { (*handle).inner().clone() };
        match Filesystem::mount_rw(dev) {
            Ok(fs) => Box::into_raw(Box::new(fs_xfs_fs { fs })),
            Err(e) => {
                record(&e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Write everything this handle has logged to its home on the device
/// ([`Filesystem::sync`]), so the log holds nothing the disk does not.
///
/// Returns 0, or −1 with the error recorded: EROFS for a read-only
/// handle, and the device's own error otherwise. The handle stays
/// mounted and writable. [`fs_xfs_umount`] does this and more.
///
/// # Safety
///
/// `fs` must be NULL or a live handle.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_flush(fs: *mut fs_xfs_fs) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        match fs.sync() {
            Ok(()) => 0,
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Create an empty regular file at `path` with permission bits `mode`.
///
/// Returns the new file's inode number, or 0 with the error recorded — 0
/// is never an XFS inode. `mode` is the permission bits (`0644`); a mode
/// that already carries the regular-file type bits is accepted, and one
/// carrying another type's is refused with ENOTSUP. The new inode is
/// owned by uid 0, gid 0; [`fs_xfs_set_attributes`] changes that. A
/// directory with a default ACL passes it on, narrowed by `mode`.
///
/// EEXIST when the name is taken (or `path` is the root), ENOENT when the
/// parent is not there, ENOTDIR when it is not a directory, ENAMETOOLONG
/// for a name over 255 bytes, EROFS for a read-only handle.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `path` NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_create(fs: *mut fs_xfs_fs, path: *const c_char, mode: u16) -> u64 {
    guard(0, || unsafe { make(fs, path, mode, false) })
}

/// Create an empty directory at `path` with permission bits `mode`.
///
/// As [`fs_xfs_create`], for a directory: its link count is 2 and its
/// parent's goes up by one.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `path` NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_mkdir(fs: *mut fs_xfs_fs, path: *const c_char, mode: u16) -> u64 {
    guard(0, || unsafe { make(fs, path, mode, true) })
}

/// Create a symbolic link at `linkpath` whose target is `target`: POSIX
/// `symlink(target, linkpath)` ([`Filesystem::create_symlink`], #462).
///
/// Returns the new link's inode number, or 0 with the errno set: ENOENT
/// for an empty target, as `symlink(2)` gives, ENAMETOOLONG for one over
/// the 1023 bytes XFS stores, EPERM in a directory marked NOSYMLINKS, and
/// otherwise as [`fs_xfs_create`].
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `target` and `linkpath` NULL or
/// NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_symlink(
    fs: *mut fs_xfs_fs,
    target: *const c_char,
    linkpath: *const c_char,
) -> u64 {
    guard(0, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return 0;
        };
        let Some(target) = (unsafe { borrow_bytes(target, "target") }) else {
            return 0;
        };
        let Some(path) = (unsafe { borrow_bytes(linkpath, "linkpath") }) else {
            return 0;
        };
        if target.is_empty() {
            set_error("a symlink's target is empty".into(), libc_enoent());
            return 0;
        }
        let most = crate::format::symlink::XFS_SYMLINK_MAX_TARGET;
        if target.len() > most {
            set_error(
                format!(
                    "a symlink's target of {} bytes; the longest is {most}",
                    target.len()
                ),
                libc_enametoolong(),
            );
            return 0;
        }
        let Some((parent, name)) = parent_of(fs, path, Last::New) else {
            return 0;
        };
        match fs.create_symlink(parent, name, target) {
            Ok((ino, _)) => ino,
            Err(e) => {
                record(&e);
                0
            }
        }
    })
}

/// The body of [`fs_xfs_create`] and [`fs_xfs_mkdir`].
unsafe fn make(fs: *mut fs_xfs_fs, path: *const c_char, mode: u16, directory: bool) -> u64 {
    let Some(fs) = (unsafe { writable(fs) }) else {
        return 0;
    };
    let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
        return 0;
    };
    let Some((parent, name)) = parent_of(fs, path, Last::New) else {
        return 0;
    };
    let made = if directory {
        fs.create_directory(parent, name, mode)
    } else {
        fs.create_file(parent, name, mode)
    };
    match made {
        Ok((ino, _)) => ino,
        Err(e) => {
            record(&e);
            0
        }
    }
}

/// Remove the name `path` of a file or symlink. The inode is freed with
/// its blocks when this was its last name.
///
/// Returns 0, or −1 with the error recorded: EISDIR for a directory,
/// which is [`fs_xfs_rmdir`]'s; ENOENT when nothing is there; EINVAL for
/// the root, `.` or `..`; EROFS for a read-only handle.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `path` NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_unlink(fs: *mut fs_xfs_fs, path: *const c_char) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let Some((parent, name)) = parent_of(fs, path, Last::Existing) else {
            return -1;
        };
        // Judged here so the errno is the one unlink(2) gives: the library
        // refuses a directory as a shape it does not remove.
        match fs.lookup_path_bytes(path) {
            Ok(target) if target.is_dir() => {
                set_error(
                    format!("{} is a directory; fs_xfs_rmdir removes one", shown(path)),
                    libc_eisdir(),
                );
                return -1;
            }
            Ok(_) => {}
            Err(e) => {
                record(&e);
                return -1;
            }
        }
        done(fs.unlink_file(parent, name).map(|_| ()))
    })
}

/// Remove the empty directory `path`. Its parent's link count goes down
/// by one.
///
/// Returns 0, or −1 with the error recorded: ENOTEMPTY when it still
/// holds a name, ENOTDIR when it is not a directory, ENOENT when nothing
/// is there, EINVAL for the root, `.` or `..`, EROFS for a read-only
/// handle.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `path` NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_rmdir(fs: *mut fs_xfs_fs, path: *const c_char) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let Some((parent, name)) = parent_of(fs, path, Last::Existing) else {
            return -1;
        };
        done(fs.remove_directory(parent, name).map(|_| ()))
    })
}

/// Give the file or symlink at `src` a second name, `dst`. Its link count
/// goes up by one.
///
/// Returns 0, or −1 with the error recorded: EPERM when `src` is a
/// directory, which cannot have a second name; EEXIST when `dst` is
/// taken; ENOENT when `src` or `dst`'s parent is not there; EROFS for a
/// read-only handle.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `src` and `dst` NULL or
/// NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_link(
    fs: *mut fs_xfs_fs,
    src: *const c_char,
    dst: *const c_char,
) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let (Some(src), Some(dst)) = (unsafe { borrow_bytes(src, "src") }, unsafe {
            borrow_bytes(dst, "dst")
        }) else {
            return -1;
        };
        let source = match fs.lookup_path_bytes(src) {
            Ok(i) => i,
            Err(e) => {
                record(&e);
                return -1;
            }
        };
        if source.is_dir() {
            set_error(
                format!("{} is a directory, which has one name", shown(src)),
                libc_eperm(),
            );
            return -1;
        }
        let Some((dir, name)) = parent_of(fs, dst, Last::New) else {
            return -1;
        };
        done(fs.link(source.ino, dir, name).map(|_| ()))
    })
}

/// [`fs_xfs_rename2`]'s flag: replace `dst` if it is there, as
/// `rename(2)` does. Without it a taken `dst` is EEXIST.
pub const FS_XFS_RENAME_REPLACE: c_int = 0x01;

/// Move `src` to `dst`, refusing a `dst` that is taken (EEXIST).
///
/// [`fs_xfs_rename2`] with no flags.
///
/// # Safety
///
/// As [`fs_xfs_rename2`].
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_rename(
    fs: *mut fs_xfs_fs,
    src: *const c_char,
    dst: *const c_char,
) -> c_int {
    unsafe { fs_xfs_rename2(fs, src, dst, 0) }
}

/// Move `src` to `dst`, within a directory or across directories, in one
/// record. A directory takes its `..` with it, and both parents' link
/// counts follow.
///
/// `flags` is 0 or [`FS_XFS_RENAME_REPLACE`]. With it, a `dst` that is
/// there is replaced as `rename(2)` replaces it: a file by a file, a
/// directory by an empty directory, and the replaced inode freed when it
/// has no other name. Two names for one inode is success with nothing
/// changed.
///
/// Returns 0, or −1 with the error recorded: EEXIST for a taken `dst`
/// without the flag; EINVAL for an unknown flag, for a directory moved
/// beneath itself, and for the root, `.` or `..`; EISDIR for a file over
/// a directory; ENOTDIR for a directory over a file; ENOTEMPTY for a
/// directory over one that is not empty; ENOENT when `src` is not there;
/// EROFS for a read-only handle.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `src` and `dst` NULL or
/// NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_rename2(
    fs: *mut fs_xfs_fs,
    src: *const c_char,
    dst: *const c_char,
    flags: c_int,
) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        if flags & !FS_XFS_RENAME_REPLACE != 0 {
            set_error(format!("unknown rename flags {flags:#x}"), libc_einval());
            return -1;
        }
        let (Some(src), Some(dst)) = (unsafe { borrow_bytes(src, "src") }, unsafe {
            borrow_bytes(dst, "dst")
        }) else {
            return -1;
        };
        let Some((from_dir, from)) = parent_of(fs, src, Last::Existing) else {
            return -1;
        };
        let Some((to_dir, to)) = parent_of(fs, dst, Last::New) else {
            return -1;
        };
        if let Err(e) = fs.lookup_path_bytes(src) {
            record(&e);
            return -1;
        }
        if beneath(src, dst) {
            set_error(
                format!("{} cannot be moved beneath itself", shown(src)),
                libc_einval(),
            );
            return -1;
        }
        if flags & FS_XFS_RENAME_REPLACE == 0 && fs.lookup_path_bytes(dst).is_ok() {
            set_error(format!("{} is taken", shown(dst)), libc_eexist());
            return -1;
        }
        done(fs.rename(from_dir, from, to_dir, to).map(|_| ()))
    })
}

/// Set the volume label: `sb_fname` in every group's superblock
/// ([`Filesystem::set_label`]).
///
/// Before the handle logs any change the label is written in place, as
/// the reference tool writes it; after, the primary superblock is logged
/// with it, since a replay of the earlier records would write over a
/// label put there in place (#464). ENAMETOOLONG for a label over 12
/// bytes, EINVAL for one that is not UTF-8, EROFS for a read-only
/// handle. [`fs_xfs_get_volume_info`] reports the old label until the
/// volume is mounted again.
///
/// # Safety
///
/// `fs` must be NULL or a live handle; `label` NULL or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_set_label(fs: *mut fs_xfs_fs, label: *const c_char) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let Some(bytes) = (unsafe { borrow_bytes(label, "label") }) else {
            return -1;
        };
        let Ok(label) = std::str::from_utf8(bytes) else {
            set_error("the label is not UTF-8".into(), libc_einval());
            return -1;
        };
        if label.len() > crate::superblock::offsets::FNAME_LEN {
            set_error(
                format!("a label of {} bytes; the longest is 12", label.len()),
                libc_enametoolong(),
            );
            return -1;
        }
        done(fs.set_label(label))
    })
}

/// A writable handle's filesystem, or NULL and EROFS / EINVAL recorded.
///
/// Every mutating entry point asks this first, so a read-only handle
/// refuses with EROFS before anything else is judged.
///
/// # Safety
///
/// `fs` must be NULL or a live handle.
unsafe fn writable<'a>(fs: *mut fs_xfs_fs) -> Option<&'a Filesystem> {
    if fs.is_null() {
        set_error("fs is NULL".into(), libc_einval());
        return None;
    }
    let fs = &unsafe { &*fs }.fs;
    if !fs.is_writable() {
        set_error(
            "this handle was mounted read-only; fs_xfs_mount_rw makes a writable one".into(),
            libc_erofs(),
        );
        return None;
    }
    Some(fs)
}

/// 0 for success, or −1 with the error recorded.
fn done(result: crate::Result<()>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(e) => {
            record(&e);
            -1
        }
    }
}

/// Whether a path's last name is to be made or is already there: the root,
/// `.` and `..` are taken names to the first (EEXIST) and invalid ones to
/// the second (EINVAL), as `mkdir(2)` and `rmdir(2)` answer.
#[derive(Clone, Copy)]
enum Last {
    New,
    Existing,
}

/// A path's parent directory, resolved, and its last name, checked; or
/// `None` with the errno recorded.
fn parent_of<'a>(fs: &Filesystem, path: &'a [u8], last: Last) -> Option<(u64, &'a [u8])> {
    let unusable = || match last {
        Last::New => libc_eexist(),
        Last::Existing => libc_einval(),
    };
    let Some((parent, name)) = split_last(path) else {
        set_error(format!("{} names the root", shown(path)), unusable());
        return None;
    };
    if name == b"." || name == b".." {
        set_error(
            format!("{} ends in {}", shown(path), shown(name)),
            unusable(),
        );
        return None;
    }
    if name.len() > usize::from(u8::MAX) {
        set_error(
            format!("a name of {} bytes; the longest is 255", name.len()),
            libc_enametoolong(),
        );
        return None;
    }
    let dir = match fs.lookup_path_bytes(parent) {
        Ok(i) => i,
        Err(e) => {
            record(&e);
            return None;
        }
    };
    if !dir.is_dir() {
        set_error(
            format!("{} is not a directory", shown(parent)),
            libc_enotdir(),
        );
        return None;
    }
    Some((dir.ino, name))
}

/// A path split at its last name, trailing slashes dropped: the parent's
/// path and the name, or `None` for the root. A path with no slash is a
/// name in the root.
fn split_last(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    let trimmed = &path[..end];
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.iter().rposition(|&b| b == b'/') {
        None => Some((b"/", trimmed)),
        Some(cut) => {
            let parent = &trimmed[..cut];
            let parent = if parent.iter().all(|&b| b == b'/') {
                &b"/"[..]
            } else {
                parent
            };
            Some((parent, &trimmed[cut + 1..]))
        }
    }
}

/// Whether `dst` is strictly beneath `src`, name by name.
fn beneath(src: &[u8], dst: &[u8]) -> bool {
    let names = |p: &[u8]| -> Vec<Vec<u8>> {
        p.split(|&b| b == b'/')
            .filter(|n| !n.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let (a, b) = (names(src), names(dst));
    b.len() > a.len() && b.starts_with(&a)
}

/// Write `length` bytes into a file at `offset`, allocating as needed.
///
/// Returns the number of bytes written, or −1 with the error recorded.
/// The whole range is written or none of it is; a short write is not
/// possible.
///
/// The write goes through the log ([`Filesystem::write`], #460): a hole
/// is given blocks, an unwritten extent becomes written where the range
/// covers it, and a range that ends past the end of the file grows it,
/// with zeros wherever the range does not reach. The modification and
/// inode-change times become the time now.
///
/// A file the logged write does not edit — one whose extents are in a
/// B+tree, or any file on a v4 filesystem — can still have bytes it
/// already holds rewritten in place, before the mount has logged
/// anything; anything else is refused with ENOTSUP. A directory is
/// EISDIR.
///
/// # Safety
///
/// `fs` must be a live handle; `path` NUL-terminated; `buf` readable for
/// `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_write_file(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    buf: *const c_void,
    offset: u64,
    length: u64,
) -> i64 {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let Some((inode, raw)) = resolve_for_write(fs, path) else {
            return -1;
        };
        if length == 0 {
            return 0;
        }
        if buf.is_null() {
            set_error("buf is NULL".into(), libc_einval());
            return -1;
        }
        let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), length as usize) };
        match fs.write(inode.ino, offset, data) {
            Ok(_) => length as i64,
            // The in-place overwrite reaches what the logged write does
            // not edit. Both refuse before writing anything, so trying it
            // second changes nothing when it refuses too, and the error
            // reported is the logged write's.
            Err(Error::UnsupportedFeature(why)) => match fs.write_at(&inode, &raw, offset, data) {
                Ok(n) => n as i64,
                Err(_) => {
                    record(&Error::UnsupportedFeature(why));
                    -1
                }
            },
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Set a file's size to `new_size`, shorter or longer.
///
/// Returns 0, or −1 with the error recorded.
///
/// Through the log ([`Filesystem::truncate_to`], #460): blocks wholly past
/// the new end go back to free space, the last block's bytes past it are
/// zeroed, and a longer size reads as zeros up to it. A file the logged
/// truncate does not edit — an extent B+tree that would still need a
/// tree, or any file on a v4 filesystem — can still be shortened in place
/// before the mount has logged anything, keeping its blocks; anything
/// else is refused with ENOTSUP. A directory is EISDIR.
///
/// `mtime_sec` and `mtime_nsec` set the modification and inode-change
/// times; pass [`FS_XFS_LEAVE_TIME`] for the time now when the size
/// changes, and no change when it does not. A NEGATIVE `mtime_sec` is a
/// date before 1970 and is applied -- it used to mean "leave alone",
/// which made those dates unreachable.
///
/// # Safety
///
/// `fs` must be a live handle and `path` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_truncate(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    new_size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
) -> c_int {
    guard(-1, || {
        let Some(fs) = (unsafe { writable(fs) }) else {
            return -1;
        };
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let Some((inode, _)) = resolve_for_write(fs, path) else {
            return -1;
        };
        let when = timestamp_arg(mtime_sec, mtime_nsec);
        let done = match fs.truncate_to(inode.ino, new_size) {
            Ok(_) => match when {
                // The record stamped the time now; the caller asked for
                // another, which a second record sets.
                Some(t) => fs
                    .change_attributes(
                        inode.ino,
                        &AttrChange {
                            mtime: Some(t),
                            ctime: Some(t),
                            ..AttrChange::default()
                        },
                    )
                    .map(|_| ()),
                None => Ok(()),
            },
            Err(Error::UnsupportedFeature(why)) if new_size <= inode.size => fs
                .truncate(&inode, new_size, when)
                .map_err(|_| Error::UnsupportedFeature(why)),
            Err(e) => Err(e),
        };
        match done {
            Ok(()) => 0,
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Sentinel meaning "leave this field alone" for `mode`, `uid` and
/// `gid`.
///
/// None of the three is ever legitimately negative -- `chown(2)` uses
/// exactly this convention for uid and gid -- so one signed parameter
/// carries both "set it to this" and "do not touch it" without a second
/// flags argument for the caller to get wrong.
///
/// NOT FOR TIMESTAMPS. See [`FS_XFS_LEAVE_TIME`].
pub const FS_XFS_LEAVE: i64 = -1;

/// Sentinel meaning "leave this timestamp alone".
///
/// TIMESTAMPS NEEDED THEIR OWN, because the argument for [`FS_XFS_LEAVE`]
/// does not hold for them: a negative second count is a real time. This
/// crate's own [`Timestamp`] says so -- "Seconds since the Unix epoch.
/// Negative values predate 1970" -- and the on-disk format reaches
/// further back than that, since the legacy 32-bit signed seconds span
/// 1901 to 2038 and `bigtime` widens it again.
///
/// So `-1` meaning "leave alone" made every date before 1970
/// unreachable through this ABI: the call returned 0 and the timestamp
/// did not move. Measured before the fix, requesting `mtime_sec = -100`
/// (1969-12-31T23:58:20Z) left the inode's mtime at its original value
/// and reported success.
///
/// `i64::MIN` is outside the domain instead of inside it. It is one
/// second before the earliest representable time and not a date anybody
/// means, whereas `-1` is a date somebody might.
///
/// # This is an ABI change, not an addition
///
/// A caller that passed `-1` to leave a timestamp alone will now SET it
/// to one second before the epoch. There is no way to fix this defect
/// without that, because making `-1` reachable is the fix.
pub const FS_XFS_LEAVE_TIME: i64 = i64::MIN;

/// A timestamp argument pair as either a value or "leave it alone".
///
/// The comparison lives here, in one place both entry points call,
/// because it was written twice -- `fs_xfs_set_attributes` and
/// `fs_xfs_truncate` -- and both copies said `>= 0`.
fn timestamp_arg(sec: i64, nsec: u32) -> Option<Timestamp> {
    (sec != FS_XFS_LEAVE_TIME).then_some(Timestamp { sec, nsec })
}

/// Change a file's timestamps, permissions or ownership.
///
/// `mode`, `uid` and `gid` are either a value to set or
/// [`FS_XFS_LEAVE`]; `atime_sec` and `mtime_sec` are either a value or
/// [`FS_XFS_LEAVE_TIME`]. The two sentinels differ because a negative
/// second count is a real date and a negative mode is not. Fields left
/// alone keep whatever they hold, including anything changed by
/// something else since the caller last looked.
///
/// `mode` takes permission bits only. A value with file-type bits set is
/// refused with ENOTSUP rather than silently masked: changing a file
/// into a directory is not an attribute change.
///
/// On a v5 filesystem the change is logged ([`Filesystem::change_attributes`],
/// #460), so it works after the mount has logged anything, a mode change
/// keeps an access ACL in step with it, and the inode-change time becomes
/// the time now. On v4 it is written in place, as before.
///
/// Returns 0, or −1 with the error recorded.
///
/// # Safety
///
/// `fs` must be a live handle and `path` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_set_attributes(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    mode: i64,
    uid: i64,
    gid: i64,
    atime_sec: i64,
    atime_nsec: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
) -> c_int {
    guard(-1, || {
        if fs.is_null() {
            set_error("fs is NULL".into(), libc_eio());
            return -1;
        }
        let Some(path) = (unsafe { borrow_bytes(path, "path") }) else {
            return -1;
        };
        let fs = &unsafe { &*fs }.fs;
        let Some((inode, _)) = resolve_for_write(fs, path) else {
            return -1;
        };
        let change = AttrChange {
            permissions: (mode >= 0).then_some(mode as u16),
            uid: (uid >= 0).then_some(uid as u32),
            gid: (gid >= 0).then_some(gid as u32),
            atime: timestamp_arg(atime_sec, atime_nsec),
            mtime: timestamp_arg(mtime_sec, mtime_nsec),
            ctime: None,
        };
        // Through the log on v5 (#460), which works however much this
        // mount has logged before; in place on v4, which has no log
        // writer.
        let changed = if fs.superblock().is_v5() {
            fs.change_attributes(inode.ino, &change).map(|_| ())
        } else {
            fs.set_attributes(&inode, &change)
        };
        match changed {
            Ok(()) => 0,
            Err(e) => {
                record(&e);
                -1
            }
        }
    })
}

/// Insert or replace an extended attribute. Flags are 0 (upsert), 1
/// (create only), or 2 (replace only), independent of host OS constants.
/// Returns 0 or -1; NULL value is allowed only for an empty value.
///
/// # Safety
/// The handle must be live, path/name NUL-terminated, and a nonempty
/// value must point to `size` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_setxattr(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    name: *const c_char,
    value: *const c_void,
    size: usize,
    flags: c_int,
) -> c_int {
    guard(-1, || {
        let mode = match flags {
            0 => crate::attr_write::XattrMode::Set,
            1 => crate::attr_write::XattrMode::Create,
            2 => crate::attr_write::XattrMode::Replace,
            _ => {
                set_error("invalid xattr flags".into(), libc_einval());
                return -1;
            }
        };
        if size > crate::format::attr::XFS_ATTR_VALUE_MAX as usize {
            set_error("attribute value exceeds 65536 bytes".into(), 7); // E2BIG
            return -1;
        }
        if size != 0 && value.is_null() {
            set_error("attribute value is NULL".into(), libc_einval());
            return -1;
        }
        let Some((fs, inode, _)) = (unsafe { xattr_target(fs, path) }) else {
            return -1;
        };
        let Some(name) = (unsafe { xattr_name(name) }) else {
            return -1;
        };
        let value = if size == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(value.cast::<u8>(), size) }
        };
        if let Some(kind) = acl_kind(name) {
            return set_acl_xattr(fs, inode.ino, kind, value, mode);
        }
        match fs.set_xattr(inode.ino, name, value, mode) {
            Ok(_) => 0,
            Err(error) => {
                record_xattr(&error);
                -1
            }
        }
    })
}

/// Read an extended attribute; size 0 queries the required byte count.
/// A small buffer fails with ERANGE without changing it.
///
/// # Safety
/// The handle must be live, path/name NUL-terminated, and the buffer
/// must hold `size` writable bytes unless size is zero.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_getxattr(
    fs: *const fs_xfs_fs,
    path: *const c_char,
    name: *const c_char,
    value: *mut c_void,
    size: usize,
) -> i64 {
    guard(-1, || {
        let Some((fs, inode, raw)) = (unsafe { xattr_target(fs, path) }) else {
            return -1;
        };
        let Some(name) = (unsafe { xattr_name(name) }) else {
            return -1;
        };
        match fs.get_xattr(&inode, &raw, name) {
            Ok(Some(bytes)) => unsafe { xattr_copy(&bytes, value, size) },
            Ok(None) => {
                record_xattr(&Error::NotFound);
                -1
            }
            Err(error) => {
                record(&error);
                -1
            }
        }
    })
}

/// List NUL-separated extended attribute names, including namespace.
/// Size 0 queries the byte count; a small buffer fails with ERANGE.
///
/// # Safety
/// The handle must be live, path NUL-terminated, and the buffer must
/// hold `size` writable bytes unless size is zero.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_listxattr(
    fs: *const fs_xfs_fs,
    path: *const c_char,
    names: *mut c_void,
    size: usize,
) -> i64 {
    guard(-1, || {
        let Some((fs, inode, raw)) = (unsafe { xattr_target(fs, path) }) else {
            return -1;
        };
        match fs.list_xattrs(&inode, &raw) {
            Ok(attrs) => {
                let mut bytes = Vec::new();
                for attr in attrs {
                    bytes.extend(attr.name);
                    bytes.push(0);
                }
                unsafe { xattr_copy(&bytes, names, size) }
            }
            Err(error) => {
                record(&error);
                -1
            }
        }
    })
}

/// Remove a stored extended attribute. Returns 0 or -1.
///
/// # Safety
/// The handle must be live and path/name NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn fs_xfs_removexattr(
    fs: *mut fs_xfs_fs,
    path: *const c_char,
    name: *const c_char,
) -> c_int {
    guard(-1, || {
        let Some((fs, inode, _)) = (unsafe { xattr_target(fs, path) }) else {
            return -1;
        };
        let Some(name) = (unsafe { xattr_name(name) }) else {
            return -1;
        };
        let removed = match acl_kind(name) {
            Some(kind) => fs.remove_acl(inode.ino, kind),
            None => fs.remove_xattr(inode.ino, name),
        };
        match removed {
            Ok(_) => 0,
            Err(error) => {
                record_xattr(&error);
                -1
            }
        }
    })
}

/// Which ACL a `system.posix_acl_*` name is, or `None` for any other
/// name (#460).
///
/// The kernel shows an ACL under these names, in the VFS's format, and
/// `fs_xfs_getxattr` reads them the same way (#285). Setting or removing
/// one is an ACL operation rather than an attribute write, because the
/// access ACL and the mode it implies change together.
fn acl_kind(name: &[u8]) -> Option<AclKind> {
    match name {
        crate::format::acl::POSIX_ACL_ACCESS => Some(AclKind::Access),
        crate::format::acl::POSIX_ACL_DEFAULT => Some(AclKind::Default),
        _ => None,
    }
}

/// The entries of an ACL in the VFS's format, `posix_acl_xattr_header`: a
/// little-endian version word, then eight-byte entries of tag and
/// permissions (16 bits each) and id (32 bits), all little-endian — the
/// format `fs_xfs_getxattr` hands out. `None` when it is not that format.
fn vfs_acl_entries(value: &[u8]) -> Option<Vec<AclEntry>> {
    use crate::format::acl::{POSIX_ACL_XATTR_ENTRY_SIZE, POSIX_ACL_XATTR_VERSION};
    if value.len() < 4 || !(value.len() - 4).is_multiple_of(POSIX_ACL_XATTR_ENTRY_SIZE) {
        return None;
    }
    if u32::from_le_bytes([value[0], value[1], value[2], value[3]]) != POSIX_ACL_XATTR_VERSION {
        return None;
    }
    Some(
        value[4..]
            .chunks_exact(POSIX_ACL_XATTR_ENTRY_SIZE)
            .map(|e| AclEntry {
                tag: u32::from(u16::from_le_bytes([e[0], e[1]])),
                perm: u16::from_le_bytes([e[2], e[3]]),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
            .collect(),
    )
}

/// `fs_xfs_setxattr` of a `system.posix_acl_*` name: the value decoded and
/// set with [`Filesystem::set_acl`], the create-only and replace-only
/// flags honoured as for any attribute.
fn set_acl_xattr(
    fs: &Filesystem,
    ino: u64,
    kind: AclKind,
    value: &[u8],
    mode: crate::attr_write::XattrMode,
) -> c_int {
    use crate::attr_write::XattrMode;
    let Some(entries) = vfs_acl_entries(value) else {
        set_error(
            "the value is not a POSIX ACL in the VFS format".into(),
            libc_einval(),
        );
        return -1;
    };
    let present = match fs.acl(ino, kind) {
        Ok(found) => found.is_some(),
        Err(e) => {
            record(&e);
            return -1;
        }
    };
    match mode {
        XattrMode::Create if present => {
            set_error("the ACL is already set".into(), libc_eexist());
            return -1;
        }
        XattrMode::Replace if !present => {
            record_xattr(&Error::NotFound);
            return -1;
        }
        _ => {}
    }
    match fs.set_acl(ino, kind, &entries) {
        Ok(_) => 0,
        Err(e) => {
            record_xattr(&e);
            -1
        }
    }
}

unsafe fn xattr_target<'a>(
    fs: *const fs_xfs_fs,
    path: *const c_char,
) -> Option<(&'a Filesystem, Inode, Vec<u8>)> {
    if fs.is_null() || path.is_null() {
        set_error("xattr handle or path is NULL".into(), libc_einval());
        return None;
    }
    let fs = &unsafe { &*fs }.fs;
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    resolve_for_write(fs, path).map(|(inode, raw)| (fs, inode, raw))
}

unsafe fn xattr_name<'a>(name: *const c_char) -> Option<&'a [u8]> {
    if name.is_null() {
        set_error("attribute name is NULL".into(), libc_einval());
        return None;
    }
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    if name.is_empty() || name.len() > 255 || matches!(name, b"user." | b"trusted." | b"security.")
    {
        set_error("invalid attribute name".into(), libc_einval());
        return None;
    }
    Some(name)
}

fn record_xattr(error: &Error) {
    if *error == Error::NotFound {
        // ENOATTR on Darwin, ENODATA on Linux. Path lookup already
        // recorded ENOENT, so only a missing attribute reaches here.
        set_error(
            "attribute not found".into(),
            if cfg!(target_os = "macos") { 93 } else { 61 },
        );
    } else {
        record(error);
    }
}

unsafe fn xattr_copy(bytes: &[u8], buffer: *mut c_void, size: usize) -> i64 {
    if size == 0 {
        return bytes.len() as i64;
    }
    if buffer.is_null() {
        set_error("attribute output buffer is NULL".into(), libc_einval());
        return -1;
    }
    if size < bytes.len() {
        set_error("attribute output buffer is too small".into(), ERANGE);
        return -1;
    }
    if !bytes.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast::<u8>(), bytes.len());
        }
    }
    bytes.len() as i64
}

/// Resolve a path to the inode and its bytes, recording any error.
///
/// Shared by the write entry points so a failure to find the file is
/// reported the same way whichever one a caller reached for.
fn resolve_for_write(fs: &Filesystem, path: &[u8]) -> Option<(Inode, Vec<u8>)> {
    let found = match fs.lookup_path_bytes(path) {
        Ok(i) => i,
        Err(e) => {
            record(&e);
            return None;
        }
    };
    match fs.read_inode_raw(found.ino) {
        Ok(v) => Some(v),
        Err(e) => {
            record(&e);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NEGATIVE SECOND COUNT IS A DATE, NOT A SENTINEL. This is the
    /// filed defect: `-100` is 1969-12-31T23:58:20Z, and under `>= 0`
    /// it was read as "leave the field alone", so the call reported
    /// success and the timestamp did not move.
    #[test]
    fn a_time_before_1970_is_a_value_and_not_a_sentinel() {
        // -2_147_483_648 is the floor both representations reach: it is
        // exactly `i32::MIN` for the legacy encoding and exactly the
        // bigtime epoch, 1901-12-13. Nothing earlier is claimed here --
        // see `a_time_below_the_floor_is_a_value_here_and_clamped_later`.
        for sec in [-1, -100, -2_147_483_648] {
            assert_eq!(
                timestamp_arg(sec, 7),
                Some(Timestamp { sec, nsec: 7 }),
                "{sec} is a representable date and must be applied"
            );
        }
    }

    /// A DATE EARLIER THAN THE FORMAT CAN HOLD IS STILL NOT THE
    /// SENTINEL, and it is still not stored.
    ///
    /// Those are two different questions and the first version of this
    /// file blurred them: it listed `i64::MIN + 1` among "representable"
    /// dates on the strength of `timestamp_arg` accepting it. It does
    /// accept it -- that function decides sentinel-versus-value and
    /// nothing else -- but `Timestamp::encode` CLAMPS anything below the
    /// floor rather than wrapping it, so a caller passing this through
    /// the ABI gets 1901-12-13 stored, not the date asked for.
    ///
    /// Clamping is the right behaviour and is documented where it
    /// happens: a wrapped date looks plausible on the way back out,
    /// where a clamped one is wrong by a knowable amount and shows up as
    /// an extreme value. It is pinned here so the boundary is a measured
    /// fact rather than something the sentinel test appears to bless.
    #[test]
    fn a_time_below_the_floor_is_a_value_here_and_clamped_later() {
        let sec = i64::MIN + 1;
        assert_eq!(
            timestamp_arg(sec, 0),
            Some(Timestamp { sec, nsec: 0 }),
            "it is not the sentinel, which is all this function decides"
        );

        let mut legacy = [0u8; 8];
        Timestamp { sec, nsec: 0 }.encode(&mut legacy, 0, false);
        assert_eq!(
            i32::from_be_bytes(legacy[..4].try_into().expect("four bytes")),
            i32::MIN,
            "the legacy encoding clamps to its own floor"
        );

        let mut bigtime = [0u8; 8];
        Timestamp { sec, nsec: 0 }.encode(&mut bigtime, 0, true);
        assert_eq!(
            u64::from_be_bytes(bigtime),
            0,
            "bigtime counts from 1901-12-13 and saturates at that epoch"
        );
    }

    /// `-1` in particular, because it is the value the old sentinel
    /// used and therefore the one date that was unreachable by
    /// construction rather than by accident.
    #[test]
    fn minus_one_is_one_second_before_the_epoch() {
        assert_eq!(
            timestamp_arg(-1, 0),
            Some(Timestamp { sec: -1, nsec: 0 }),
            "1969-12-31T23:59:59Z is a date, and it was the sentinel"
        );
    }

    /// And the sentinel still leaves the field alone, or every setter
    /// would overwrite a timestamp its caller never asked to change.
    #[test]
    fn the_sentinel_leaves_the_field_alone() {
        assert_eq!(timestamp_arg(FS_XFS_LEAVE_TIME, 0), None);
        assert_eq!(timestamp_arg(FS_XFS_LEAVE_TIME, 999), None);
    }

    /// The two sentinels are not interchangeable, which is the whole
    /// point of there being two.
    #[test]
    fn the_mode_sentinel_is_not_the_time_sentinel() {
        assert_ne!(FS_XFS_LEAVE, FS_XFS_LEAVE_TIME);
        assert_eq!(
            timestamp_arg(FS_XFS_LEAVE, 0),
            Some(Timestamp {
                sec: FS_XFS_LEAVE,
                nsec: 0
            }),
            "FS_XFS_LEAVE is -1, which for a timestamp is a date"
        );
    }
}
