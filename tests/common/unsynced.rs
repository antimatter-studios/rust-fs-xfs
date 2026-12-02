//! A volume file whose flushes are counted and not performed. See [`UnsyncedFile`].

use fs_core::{BlockDevice, BlockRead, FileDevice};
use std::sync::atomic::{AtomicU64, Ordering};

/// A volume file that counts the driver's flush requests and answers them with nothing.
///
/// FOR LOOPS THAT ASK FOR A FLUSH AT EVERY COMMIT AND ARE NOT ABOUT DURABILITY.
/// The driver flushes its device after each log record, as it must, and a real
/// `fdatasync` per record is the whole cost of a test that makes thousands of
/// them: on a runner whose disk takes 118 ms to sync, `log_reuse` took 3,856
/// seconds (merge queue run 46781170361). A test that only needs the finished
/// volume, which the guest reads through the host's page cache, uses this, asserts
/// [`requested`](Self::requested) so the driver is still seen asking, and calls
/// [`flush_for_real`](Self::flush_for_real) once at the end. Tests about flush
/// counts, their order or a crash use devices of their own.
pub struct UnsyncedFile {
    file: FileDevice,
    requested: AtomicU64,
}

impl UnsyncedFile {
    pub fn open(path: &str) -> Self {
        Self {
            file: FileDevice::open_rw(path).unwrap(),
            requested: AtomicU64::new(0),
        }
    }

    /// The one real flush, for the end of the test.
    pub fn flush_for_real(&self) {
        self.file.flush().expect("the one real flush");
    }

    /// How many flushes the driver has asked for.
    pub fn requested(&self) -> u64 {
        self.requested.load(Ordering::Relaxed)
    }
}

impl BlockRead for UnsyncedFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.file.read_at(offset, buf)
    }

    fn size_bytes(&self) -> u64 {
        self.file.size_bytes()
    }
}

impl BlockDevice for UnsyncedFile {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        self.file.write_at(offset, buf)
    }

    fn flush(&self) -> fs_core::Result<()> {
        self.requested.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn is_writable(&self) -> bool {
        true
    }

    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        self.file.set_len(new_len)
    }

    fn can_grow(&self) -> bool {
        self.file.can_grow()
    }
}
