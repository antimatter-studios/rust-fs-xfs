//! Opening a target: an image file or a device, read-only or writable,
//! optionally `--offset` bytes in (a partition inside a whole-disk image).

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::sync::Arc;

use fs_core::cli::CliError;
use fs_core::{BlockDevice, BlockRead, FileDevice, OwnedRwSlice, OwnedSlice};
use fs_xfs::Filesystem;

/// The window `offset` bytes into a device of `size` bytes, or the reason
/// there is none.
fn window(name: &str, offset: u64, size: u64) -> Result<u64, CliError> {
    if offset >= size {
        return Err(CliError::failed(format!(
            "--offset {offset} is past the end of {name} ({size} bytes)"
        )));
    }
    Ok(size - offset)
}

fn open_file(name: &str, writable: bool) -> Result<FileDevice, CliError> {
    if writable {
        FileDevice::open_rw(name)
    } else {
        FileDevice::open(name)
    }
    .map_err(|e| {
        CliError::failed(format!(
            "open {name}{}: {e}",
            if writable { " read-write" } else { "" }
        ))
    })
}

/// Mount `target` read-only, `offset` bytes in.
///
/// A volume whose log holds records nothing has applied is replayed into
/// memory, as the library's read-only mount always does: what is reported
/// is the filesystem the kernel would recover, and the image is not
/// touched. `get dirty` says when that happened.
pub fn mount(target: &OsString, offset: u64) -> Result<Filesystem, CliError> {
    let name = target.to_string_lossy();
    let dev: Arc<dyn BlockRead> = Arc::new(open_file(&name, false)?);
    let dev: Arc<dyn BlockRead> = if offset == 0 {
        dev
    } else {
        let length = window(&name, offset, dev.size_bytes())?;
        Arc::new(OwnedSlice::new(dev, offset, length))
    };
    Filesystem::mount(dev).map_err(|e| not_readable(&name, e))
}

/// Mount `target` read-write, `offset` bytes in.
pub fn mount_rw(target: &OsString, offset: u64) -> Result<Filesystem, CliError> {
    let name = target.to_string_lossy();
    let dev: Arc<dyn BlockDevice> = Arc::new(open_file(&name, true)?);
    let dev: Arc<dyn BlockDevice> = if offset == 0 {
        dev
    } else {
        let length = window(&name, offset, dev.size_bytes())?;
        Arc::new(OwnedRwSlice::new(dev, offset, length))
    };
    Filesystem::mount_rw(dev).map_err(|e| match e {
        fs_xfs::Error::DirtyLog => dirty_log(&name),
        fs_xfs::Error::UnsupportedFeature(_) | fs_xfs::Error::ReadOnly => {
            CliError::refused(format!("{name}: {e}"))
        }
        other => not_readable(&name, other),
    })
}

/// Space available to the caller when a regular image and its spool share
/// a host filesystem. Raw devices and images on a different volume need no
/// allowance for the spool's allocation.
#[cfg(unix)]
pub(super) fn available_shared_host_space(
    target: &OsString,
    spool: &File,
) -> io::Result<Option<u64>> {
    use std::os::unix::fs::MetadataExt;

    let image = File::open(target.to_string_lossy().as_ref())?;
    let metadata = image.metadata()?;
    if !metadata.is_file() || metadata.dev() != spool.metadata()?.dev() {
        return Ok(None);
    }
    let space = rustix::fs::fstatvfs(&image)?;
    Ok(Some(space.f_bavail.saturating_mul(space.f_frsize)))
}

#[cfg(windows)]
pub(super) fn available_shared_host_space(
    target: &OsString,
    spool: &File,
) -> io::Result<Option<u64>> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetVolumeInformationByHandleW,
    };

    fn volume_serial(file: &File) -> io::Result<u32> {
        let mut serial = 0;
        // SAFETY: the handle is live and serial is the only requested output.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                &mut serial,
                null_mut(),
                null_mut(),
                null_mut(),
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(serial)
    }

    let target = target.to_string_lossy();
    let image = File::open(target.as_ref())?;
    if !image.metadata()?.is_file() || volume_serial(&image)? != volume_serial(spool)? {
        return Ok(None);
    }
    let resolved = std::fs::canonicalize(target.as_ref())?;
    let directory = resolved.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "image path has no parent directory",
        )
    })?;
    let directory: Vec<u16> = directory.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    // SAFETY: directory is NUL-terminated and available points to a u64.
    let ok =
        unsafe { GetDiskFreeSpaceExW(directory.as_ptr(), &mut available, null_mut(), null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(available))
}

/// Why a volume whose log holds records is not written to, for a verb
/// that finds it so on a read-only mount as well as for `mount_rw`.
pub fn dirty_log(name: &str) -> CliError {
    CliError::failed(format!(
        "{name}: the log holds records nothing has applied, and this driver writes \
         only to a volume whose log is clean. Mount it with Linux once (which replays \
         the log) and try again; reading it works as it is"
    ))
}

fn not_readable(name: &str, e: fs_xfs::Error) -> CliError {
    CliError::failed(format!("{name} is not a readable XFS filesystem: {e}"))
}
