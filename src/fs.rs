//! Mounted filesystem handle.
//!
//! Ties the parsers together into the operations a consumer actually
//! wants: open a device, resolve a path, list a directory, read a file.
//!
//! # A dirty log is replayed, in memory
//!
//! A volume that was not unmounted cleanly holds committed transactions
//! the metadata has never been given, and reading its structures without
//! replaying first presents a stale tree with nothing to show it is
//! stale. So a read-only mount replays: the records are applied over the
//! device into an overlay, the volume itself is untouched, and what the
//! mount reads is what the kernel would read after recovering it. See
//! [`crate::log_recover`].
//!
//! A read-write mount still refuses one. Replaying into memory and then
//! writing new records on top of it means taking the volume over, which
//! is a larger promise than this driver makes.
//!
//! Realtime files require an explicit second device, supplied through
//! [`Filesystem::mount_with_realtime`]. Their extent maps, including B+tree
//! blocks, remain on the data device; only file contents use the realtime
//! device's linear block addresses.
//!
//! # Holes and unwritten extents
//!
//! Both read back as zeros. A hole has no extent at all; an unwritten
//! extent has blocks allocated that were never written, and returning
//! their contents would leak whatever previously occupied them. Neither
//! is an edge case to be tidied up later — see [`Filesystem::read_at`].

use crate::ag::{Agf, Agi};
use crate::bmbt;
use crate::dir::{self, DirEntry};
use crate::endian::{be32, be64, le32, uuid_at};
use crate::error::{Error, Result};
use crate::extent::{self, Extent};
use crate::inode::{Format, Inode};
use crate::log;
use crate::superblock::{crc32c_with_zeroed_crc, Superblock};
use fs_core::{BlockDevice, BlockRead};
use std::sync::{Arc, Mutex};

#[cfg(test)]
#[path = "realtime_read_tests.rs"]
mod realtime_read_tests;

/// File byte offset at which a directory's leaf blocks begin.
///
/// XFS partitions a directory's file-offset space into three regions —
/// data, leaf, then free — each 32 GiB wide, so that the leaf index can
/// grow without colliding with the entry data below it. The regions are
/// address space, not allocated blocks: a small directory occupies a few
/// blocks at the bottom of the data region and nothing else.
///
/// Only the data region holds entries, so a directory scan stops here
/// rather than walking into the index.
const DIR_LEAF_FILE_OFFSET: u64 = 1 << 35;

/// A mounted XFS filesystem.
pub struct Filesystem {
    pub(crate) device: Arc<dyn BlockRead>,
    /// The same device again, present only when the volume was opened
    /// for writing. Held separately rather than as one `BlockDevice`
    /// handle so that "can this mount write" is a property of the type
    /// rather than a flag someone has to remember to check — the write
    /// path cannot compile without going through this field.
    pub(crate) writable: Option<Arc<dyn BlockDevice>>,
    pub(crate) sb: Superblock,
    /// Whether this mount is a **recovery**: the volume's log held records
    /// nothing had applied, and this mount replayed them into memory to
    /// read through (#90).
    ///
    /// Worth a caller knowing. What such a mount returns is not what the
    /// device holds — it is what the device would hold after the kernel
    /// recovered it — and somebody imaging a disk, or deciding whether to
    /// trust what they are seeing, is entitled to be told which of the two
    /// they have.
    pub(crate) replayed: bool,
    /// What this mount has logged and nothing has replayed, which is what
    /// the mount reads through so each operation is built on the last
    /// (#89). `None` on a read-only mount, which logs nothing.
    pub(crate) overlay: Option<Arc<crate::overlay::Overlay>>,
    /// The sequence number of this mount's first outstanding record, which
    /// is the tail every later record has to name. Cleared by a push, which
    /// puts everything those records describe on disk.
    pub(crate) oldest_record: Mutex<Option<u64>>,
    /// Where the next record goes, once this mount has written one.
    ///
    /// FINDING THE HEAD MEANS SCANNING THE RING. The scan is how a mount
    /// starts, because only the log itself says where the last writer got
    /// to — but a mount that wrote the last record knows where the next one
    /// goes, and scanning again for every operation made each one cost the
    /// size of the log: 52 ms an operation on a 320 MiB volume, which is
    /// most of what a long run spent (#89).
    pub(crate) next_head: Mutex<Option<crate::log::Head>>,
    /// How many times this mount has started the log ring again from its
    /// beginning. Exposed so a caller — a test, most of all — can tell that
    /// a run really did reuse the log rather than merely fit inside it.
    pub(crate) wraps: std::sync::atomic::AtomicUsize,
    /// Whether this mount has written any record at all.
    ///
    /// NOT the same question as whether the overlay holds anything. A push
    /// empties the overlay, but the records stay in the log until something
    /// replays them, and replay writes their images again — over anything
    /// an in-place write has since put there. So the in-place fence looks
    /// at this, and nothing clears it.
    pub(crate) logged_anything: std::sync::atomic::AtomicBool,
    /// A log write or a push of logged metadata failed (#400). The mount
    /// writes nothing after that, as the kernel shuts a filesystem down on
    /// a log I/O error: where the failed record ended, and so where the
    /// next one could safely start, is no longer known.
    pub(crate) write_failed: std::sync::atomic::AtomicBool,
    /// The realtime device, when the volume has a realtime section and the
    /// caller supplied it (#98). A realtime inode's extents are addressed
    /// there, in filesystem blocks from its start; everything else,
    /// including the B+tree blocks of a realtime inode's map, is on
    /// `device`.
    pub(crate) realtime: Option<Arc<dyn BlockRead>>,
}

/// How many filesystem blocks a mount caches by default.
///
/// 512 blocks is 2 MiB at the usual 4 KiB block size, and 512 KiB at the
/// 1 KiB one. Chosen to hold a group's trees and the directories being
/// walked rather than the file data passing through: the measurement in
/// `docs/read-path-cost.md` shows the expense is metadata, and data
/// blocks evicting metadata is the way a cache this size makes things
/// worse rather than better.
const DEFAULT_CACHE_BLOCKS: usize = 512;

/// How much logged metadata a mount holds in memory before it pushes.
///
/// Every buffer a record carried is kept until it has been written where it
/// belongs, so this is the memory a long-running mount can occupy. 16 MiB
/// is thousands of operations at any block size, so the push is rare, and
/// it is small enough that a mount cannot grow without bound (#89).
const MAX_DIRTY_BYTES: usize = 16 * 1024 * 1024;

/// The largest file [`Filesystem::read_file`] materialises: 1 GiB.
///
/// A fixed ceiling in addition to the device bound, because a fallible
/// reservation can succeed for a range no process could fill on an
/// overcommitting allocator, and zeroing it then commits every page.
/// Anything larger is read in pieces with [`Filesystem::read_at`].
pub const MAX_WHOLE_FILE_READ: u64 = 1 << 30;

impl Filesystem {
    /// Refuse an in-place write once this mount has written a checkpoint.
    ///
    /// An in-place write reads the disk and edits it. After a checkpoint
    /// the disk no longer shows everything that has happened: the change is
    /// in the record, and nothing has replayed it. A write built on that
    /// view is lost at replay, which frees the blocks it filled or puts back
    /// the inode core it edited. The in-place LSN is unchanged, so replay
    /// takes the record's copy. Unlike [`Self::begin_checkpoint`], this
    /// claims nothing: an in-place write before any checkpoint is exactly
    /// as safe as it was.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedFeature`] if a checkpoint has already been
    /// written by this mount.
    /// The device this mount writes to, unless it cannot write.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] on a read-only mount, and [`Error::Io`] once a
    /// log write or a push has failed on this one (#400): from then on the
    /// mount reads and does not write, and a fresh mount reads the log as
    /// a crash would have left it.
    pub(crate) fn writable_device(&self) -> Result<&Arc<dyn BlockDevice>> {
        if self.write_failed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Io(
                "this mount stopped writing after a log write failed; mount the volume \
                 again to read what the log holds"
                    .into(),
            ));
        }
        self.writable.as_ref().ok_or(Error::ReadOnly)
    }

    /// Run `write`, and stop this mount writing if it fails (#400).
    fn or_stop_writing<T>(&self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        let result = write();
        if result.is_err() {
            self.write_failed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        result
    }

    /// Refuse to change the contents of an inode the volume keeps for
    /// itself: the realtime bitmap and summary, and the quotas. They look
    /// like regular files, and only a damaged entry names one.
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] naming which it is.
    pub(crate) fn refuse_internal_inode(&self, ino: u64) -> Result<()> {
        let sb = &self.sb;
        let kept = [
            (sb.rbmino, "the realtime bitmap"),
            (sb.rsumino, "the realtime summary"),
            (sb.uquotino, "the user quota"),
            (sb.gquotino, "the group quota"),
            (sb.pquotino, "the project quota"),
        ];
        match kept.iter().find(|(n, _)| *n == ino && *n != 0) {
            Some((_, what)) => Err(Error::BadSuperblock(format!(
                "inode {ino} is {what}, which the volume keeps for itself"
            ))),
            None => Ok(()),
        }
    }

    /// The same for an inode whose name is about to be removed, replaced,
    /// moved or added to: the root has no name either.
    pub(crate) fn refuse_unnameable(&self, ino: u64) -> Result<()> {
        if ino == self.sb.rootino {
            return Err(Error::BadSuperblock(format!(
                "an entry names inode {ino}, the root directory"
            )));
        }
        self.refuse_internal_inode(ino)
    }

    pub(crate) fn refuse_after_checkpoint(&self) -> Result<()> {
        if self
            .logged_anything
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Error::UnsupportedFeature(
                "this mount has written a checkpoint that nothing has replayed, so the \
                 disk an in-place write would read is out of date; mount again after the \
                 log has been replayed"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Write one record, and make this mount read as though it had been
    /// replayed (#89).
    ///
    /// # Why a mount can write more than one
    ///
    /// A journalled operation writes a record and touches nothing on disk,
    /// so a second operation would read the disk the first one read: two
    /// creates would hand out one inode, and a truncate followed by an
    /// allocation would hand out blocks the record had only promised to
    /// free. A mount used to refuse the second outright for exactly that
    /// reason.
    ///
    /// What makes it safe is that the buffers a record carries are kept in
    /// [`crate::overlay::Overlay`], which every read on a writable mount
    /// goes through, so each operation is built on the state its
    /// predecessors logged rather than on the disk they left alone.
    ///
    /// # The tail
    ///
    /// `h_tail_lsn` names the oldest record recovery still needs. With one
    /// outstanding record that is the record itself, which is what
    /// [`crate::log_write::append_at`] assumed. With several it is the
    /// first of them, and naming anything later tells recovery it may skip
    /// records that have not been applied — which is how a filesystem
    /// loses a transaction it was told had committed. This mount's first
    /// record is remembered for that reason, and nothing here ever moves
    /// the tail past it: nothing has replayed, so nothing can be dropped.
    ///
    /// # Where to call this
    ///
    /// At the last point before the operation writes its first byte, as
    /// the only writer of records. `build` receives the transaction id,
    /// which is derived from where the record lands.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] on a mount that cannot write, and whatever
    /// finding the head and appending the record return.
    pub(crate) fn commit_record<F>(&self, build: F) -> Result<u64>
    where
        F: FnOnce(u32) -> Vec<crate::log_write::Op>,
    {
        self.commit_record_after(|| Ok(()), build)
    }

    /// [`Filesystem::commit_record`], with `data` written first: what an
    /// operation puts on the device ahead of its record, a file's bytes or
    /// an attribute's value. It runs once everything that can refuse the
    /// record has been asked, so a refused change writes none of it.
    pub(crate) fn commit_record_after<F>(
        &self,
        data: impl FnOnce() -> Result<()>,
        build: F,
    ) -> Result<u64>
    where
        F: FnOnce(u32) -> Vec<crate::log_write::Op>,
    {
        let device = self.writable_device()?.clone();
        let mut head = match *self.next_head.lock().expect("next head poisoned") {
            Some(known) => known,
            None => crate::log::head(device.as_ref(), &self.sb)?,
        };
        let tid = crate::log_write::transaction_id(&head);
        let ops = build(tid);

        // A CHECKPOINT IS A SEQUENCE OF RECORDS, NOT ONE (#216). A large
        // one — a truncate that gives three thousand separate runs back
        // to a group, which is what an ordinary fragmented file leaves —
        // does not fit an in-core buffer, and the kernel writes several
        // records rather than refusing.
        let groups = crate::log_write::split_into_records(&ops, head.iclog_size)?;
        let record_lengths: Vec<u32> = groups
            .iter()
            .map(|group| {
                crate::log_write::record_blocks_for_log(
                    tid,
                    group,
                    head.iclog_size,
                    self.sb.logsunit,
                )
            })
            .collect::<Result<_>>()?;
        let needed = record_lengths.iter().try_fold(0u32, |total, length| {
            total.checked_add(*length).ok_or_else(|| {
                Error::UnsupportedFeature("checkpoint log-space reservation overflows".into())
            })
        })?;

        // THE RING IS REUSED RATHER THAN EXHAUSTED. A record may not
        // straddle the wrap, so one that will not fit in what is left
        // starts again at the beginning — and may only do so once
        // everything the records it would overwrite describe is on disk.
        // That is the push, and it is what lets a mount keep going instead
        // of filling the log and stopping (#89).
        //
        // THE WHOLE CHECKPOINT IS PLACED AT ONCE, not record by record. A
        // wrap part-way through would push the buffers of everything
        // before it and move the tail past this checkpoint's own first
        // records — leaving recovery to find a transaction that starts
        // after its own beginning, which it discards. So the space for
        // every record is found before any of them is written.
        let wraps = crate::log_write::wraps_first(needed, head.free_blocks, tid);
        // What can refuse the record, before anything is written: the data,
        // or the pad a wrap leaves behind.
        let total = head.block + head.free_blocks;
        if wraps {
            if needed > total {
                return Err(Error::UnsupportedFeature(format!(
                    "this checkpoint needs {needed} basic blocks and the whole log holds \
                     {total}; a checkpoint larger than the log cannot be written"
                )));
            }
            if head.cycle == u32::MAX {
                return Err(Error::UnsupportedFeature(format!(
                    "the log is in cycle {}, and wrapping would need one this log cannot \
                     express",
                    head.cycle
                )));
            }
        }
        // Where the first record goes: the head, or the start of the ring
        // once the pad has filled the rest.
        crate::log_write::check_placement(
            &self.sb,
            if wraps { 0 } else { head.block },
            if wraps { head.free_blocks } else { 0 },
            tid,
        )?;
        data()?;
        if wraps {
            self.sync()?;
            // THE GAP AT THE END IS FILLED, NOT LEFT. A reader walks the
            // cycle number stamped in every block and expects one place
            // where it changes; blocks nothing ever wrote carry cycle zero,
            // and a reader that meets them gives up with "failed to locate
            // log tail". One empty record covers the remainder.
            let mut previous = head.prev_block;
            if head.free_blocks > 0 {
                let pad_lsn = crate::log_write::lsn_of(&head);
                let tail = self
                    .oldest_record
                    .lock()
                    .expect("oldest record poisoned")
                    .unwrap_or(pad_lsn);
                self.or_stop_writing(|| {
                    crate::log_write::append_pad(device.as_ref(), &self.sb, &head, tid, tail)
                })?;
                // The record after the wrap follows the pad, not whatever
                // came before it.
                previous = head.block;
            }
            head = crate::log::Head {
                block: 0,
                cycle: head.cycle + 1,
                prev_block: previous,
                free_blocks: total,
                iclog_size: head.iclog_size,
            };
            self.wraps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        let mut oldest = self.oldest_record.lock().expect("oldest record poisoned");
        let tail = oldest.unwrap_or_else(|| crate::log_write::lsn_of(&head));
        // THE TAIL NAMES THIS CHECKPOINT'S FIRST RECORD, whichever record
        // is being written: recovery starts there and reads forward to
        // the commit.
        let mut at = head;
        let mut first = None;
        let mut lsn = 0;
        for (group, used) in groups.iter().zip(record_lengths) {
            // A record that failed may be on the device whole, in part or
            // not at all, so nothing is written after it (#400).
            lsn = self.or_stop_writing(|| {
                crate::log_write::append_at_with_tail(
                    device.as_ref(),
                    &self.sb,
                    &at,
                    tid,
                    group,
                    tail,
                )
            })?;
            first.get_or_insert(lsn);
            at = crate::log::Head {
                block: at.block + used,
                cycle: at.cycle,
                prev_block: at.block,
                free_blocks: at.free_blocks - used,
                iclog_size: at.iclog_size,
            };
        }
        // The checkpoint's own beginning is what recovery may not pass.
        oldest.get_or_insert(first.expect("a checkpoint has at least one record"));
        self.logged_anything
            .store(true, std::sync::atomic::Ordering::SeqCst);
        drop(oldest);

        // Where the next record goes, so it does not have to be found again.
        *self.next_head.lock().expect("next head poisoned") = Some(at);

        // AND THE MEMORY IS BOUNDED. Every buffer a record carried is held
        // until something writes it where it belongs, so a mount that never
        // pushed would grow for as long as it ran.
        if self
            .overlay
            .as_ref()
            .is_some_and(|o| o.bytes() >= MAX_DIRTY_BYTES)
        {
            self.sync()?;
        }
        Ok(lsn)
    }

    /// How many times this mount has begun the log ring again. Zero until
    /// the first record that would not fit in what was left of it.
    pub fn log_wraps(&self) -> usize {
        self.wraps.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How much logged metadata this mount is holding in memory, waiting
    /// to be pushed. Zero right after a [`Filesystem::sync`], and never
    /// more than the bound a commit pushes at.
    pub fn dirty_bytes(&self) -> usize {
        self.overlay.as_ref().map_or(0, |o| o.bytes())
    }

    /// Write everything this mount has logged to where it belongs, and let
    /// the log be reused from here.
    ///
    /// This is the push an XFS mount makes through the AIL. Until it
    /// happens the records are the only copy of the change, the log cannot
    /// be reused, and the buffers cannot leave memory. Afterwards the disk
    /// holds what the records described, so the next record may name itself
    /// as the tail: recovery starts there and has nothing older to apply.
    ///
    /// The order matters and is the whole of the safety argument: the
    /// records were written first, the buffers go out second, and the tail
    /// moves last. A crash anywhere in that leaves recovery writing the
    /// same bytes again.
    ///
    /// In-place writes stay refused afterwards, because the records are
    /// still in the log and a replay would write their images over
    /// anything put in their place.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] on a mount that cannot write, and whatever the
    /// device returns. Nothing is dropped from memory unless its write
    /// succeeded.
    pub fn sync(&self) -> Result<()> {
        let device = self.writable_device()?.clone();
        if let Some(overlay) = &self.overlay {
            // A push that failed part way leaves metadata on disk that no
            // record describes, so nothing is written after it either.
            self.or_stop_writing(|| overlay.push(device.as_ref()).map_err(Error::from))?;
        }
        *self.oldest_record.lock().expect("oldest record poisoned") = None;
        Ok(())
    }

    /// Unmount cleanly: write everything home, put the superblock's
    /// summary counters right, and end the log with an unmount record
    /// (#439).
    ///
    /// Without it every volume this driver wrote has a dirty log: only a
    /// mount that replays it sees the writes, `xfs_repair` will not grade
    /// it, and a writable mount here refuses it. After it the log says
    /// nothing is outstanding, as the kernel's own unmount leaves it.
    ///
    /// # What it does, in order
    ///
    /// 1. **Pushes** every buffer and inode the mount logged to its home
    ///    block ([`Filesystem::sync`]).
    /// 2. **Counts** the inodes, free inodes and free blocks the groups'
    ///    headers hold, and writes them into the primary superblock with
    ///    its checksum. They are lazy on a v5 volume: kept in memory while
    ///    mounted and written at unmount, so a mount after a clean one
    ///    trusts them where a mount after a crash recounts them. Free
    ///    blocks are each group's free blocks, its free list and its
    ///    B+tree blocks, as the kernel sums them.
    /// 3. **Logs** one record holding one operation flagged
    ///    `XLOG_UNMOUNT_TRANS`, its tail the record itself, since nothing
    ///    before it is still needed.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] for a read-only mount, and whatever reading a
    /// group's headers or writing the device returns. A failure part way
    /// leaves a log that still needs replay, which is what it was.
    pub fn unmount(self) -> Result<()> {
        let device = self.writable_device()?.clone();
        self.sync()?;

        let (mut icount, mut ifree, mut fdblocks) = (0u64, 0u64, 0u64);
        for ag in 0..self.sb.agcount {
            let agi = self.read_agi(ag)?;
            let agf = self.read_agf(ag)?;
            icount += u64::from(agi.count);
            ifree += u64::from(agi.freecount);
            fdblocks += u64::from(agf.freeblks) + u64::from(agf.flcount) + u64::from(agf.btreeblks);
        }
        use crate::superblock::offsets as sbo;
        let mut sector = vec![0u8; usize::from(self.sb.sectsize)];
        self.device.read_at(0, &mut sector)?;
        sector[sbo::ICOUNT..sbo::ICOUNT + 8].copy_from_slice(&icount.to_be_bytes());
        sector[sbo::IFREE..sbo::IFREE + 8].copy_from_slice(&ifree.to_be_bytes());
        sector[sbo::FDBLOCKS..sbo::FDBLOCKS + 8].copy_from_slice(&fdblocks.to_be_bytes());
        crate::group_write::restamp_crc(&mut sector, sbo::CRC);
        self.or_stop_writing(|| device.write_at(0, &sector).map_err(Error::from))?;
        self.or_stop_writing(|| device.flush().map_err(Error::from))?;

        self.commit_record(|_| vec![crate::log_write::unmount_op()])?;
        self.or_stop_writing(|| device.flush().map_err(Error::from))?;
        Ok(())
    }

    /// Put every buffer a record carried into the overlay, so the next
    /// operation reads them rather than the disk (#89).
    ///
    /// A cancel among them lets go of its block instead, as
    /// [`Filesystem::cancelled_buffers`] does: it carries no image (#664).
    pub(crate) fn logged_buffers(&self, items: &[crate::buf_write::BufferItem]) {
        for item in items {
            if item.is_cancel() {
                self.cancelled_buffers(std::slice::from_ref(item));
            } else {
                self.logged_buffer(item.blkno() * 512, &item.image_as_written());
            }
        }
    }

    /// Let go of every block a record cancelled, as the kernel's
    /// `xfs_trans_binval` marks a freed buffer stale (#495). The block is
    /// free: an image an earlier record left in the overlay must neither be
    /// read in place of what is written there next nor pushed over it.
    pub(crate) fn cancelled_buffers(&self, cancels: &[crate::buf_write::BufferItem]) {
        if let Some(overlay) = &self.overlay {
            for item in cancels {
                overlay.forget(item.blkno() * 512, item.image().len());
            }
        }
    }

    /// Put a buffer this mount has just logged into the overlay, so the
    /// next operation reads it rather than the disk (#89).
    pub(crate) fn logged_buffer(&self, offset: u64, bytes: &[u8]) {
        if let Some(overlay) = &self.overlay {
            overlay.wrote(offset, bytes);
        }
    }

    /// The same for an inode a record has just rewritten: its core, and
    /// its data fork in the literal area behind it.
    pub(crate) fn logged_inode(&self, ino: u64, core: &[u8], fork: &[u8]) -> Result<()> {
        let Some(overlay) = &self.overlay else {
            return Ok(());
        };
        let mut image = core.to_vec();
        let at = if image.len() > crate::inode::offsets::VERSION
            && image[crate::inode::offsets::VERSION] == 3
        {
            crate::inode::XFS_DINODE_V3_SIZE
        } else {
            crate::inode::XFS_DINODE_V2_SIZE
        };
        if !fork.is_empty() {
            if image.len() < at + fork.len() {
                image.resize(at + fork.len(), 0);
            }
            image[at..at + fork.len()].copy_from_slice(fork);
        }
        // THE CHECKSUM IS RECOVERY'S, so the overlay has to stamp it too.
        // A logged inode carries no CRC — the kernel computes one when it
        // writes the inode out — and an image without it is refused by this
        // driver's own reader the moment the next operation looks at it.
        let size = usize::from(self.sb.inodesize);
        if image.len() < size {
            image.resize(size, 0);
        }
        if image.get(crate::inode::offsets::VERSION) == Some(&3) {
            let crc = crate::superblock::crc32c_with_zeroed_crc(
                &image[..size],
                crate::inode::offsets::CRC,
            );
            image[crate::inode::offsets::CRC..crate::inode::offsets::CRC + 4]
                .copy_from_slice(&crc.to_le_bytes());
        }
        overlay.wrote(self.inode_offset(ino)?, &image);
        Ok(())
    }

    /// Open `device` as an XFS filesystem.
    ///
    /// # Errors
    ///
    /// [`Error::NotXfs`] if the superblock magic does not match,
    /// [`Error::DirtyLog`] if the log needs replaying, and any parse
    /// failure from the superblock itself.
    pub fn mount(device: Arc<dyn BlockRead>) -> Result<Self> {
        Self::mount_with_cache(device, DEFAULT_CACHE_BLOCKS)
    }

    /// Open `device` for reading, caching `blocks` metadata blocks.
    ///
    /// # Why a cache belongs here rather than in the caller
    ///
    /// The block size is the filesystem's, not the caller's. A cache
    /// sized in blocks can only be built once the superblock has been
    /// read, and the superblock is read here — a caller wanting to wrap
    /// the device itself would have to parse one first to know what to
    /// wrap it with.
    ///
    /// # What it is for
    ///
    /// Reading a directory means the inode B+tree, then the inode, then
    /// its block map, then its blocks; the tree blocks near the root are
    /// shared by every inode in the group and were re-read for each one.
    /// Measured before this existed, resolving 64 paths on one fixture
    /// cost 360 calls to the device, because every path walked the root
    /// directory again — 64 reads of bytes that had not changed. See
    /// `docs/read-path-cost.md`.
    ///
    /// `blocks` of zero disables it, which is what the measurement uses
    /// to take a baseline.
    pub fn mount_with_cache(device: Arc<dyn BlockRead>, blocks: usize) -> Result<Self> {
        // The superblock lives in the first sector. Read a generous
        // fixed amount: the sector size is not known until it has been
        // parsed, and 4 KiB covers every sector size XFS supports.
        let mut buf = vec![0u8; 4096];
        device.read_at(0, &mut buf)?;
        let sb = Superblock::parse(&buf)?;

        // ONLY NOW is there a block size to cache by.
        let device: Arc<dyn BlockRead> = if blocks == 0 {
            device
        } else {
            fs_core::CachingDevice::read_only(device, u64::from(sb.blocksize), blocks)
        };

        // A DIRTY LOG IS REPLAYED RATHER THAN REFUSED (#90).
        //
        // What the log holds is what the filesystem *is*; the structures
        // on disk are a version it was about to replace. So the records
        // are applied — into memory, over the device, exactly as a mount
        // that has logged its own records reads through what it wrote.
        // The volume itself is not touched, which is what makes this
        // safe to do to a disk one is recovering data from.
        let replayed = matches!(
            log::inspect(device.as_ref(), &sb)?,
            log::LogState::NeedsReplay
        );
        // A log-incompatible bit says the log may hold items of a kind this
        // driver has no recovery for (#359). A clean log holds none, which
        // is why the kernel clears the bits at unmount; a log that needs
        // replay may, so it is refused before a record is read.
        if replayed && sb.features_log_incompat != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "the log needs replay and carries log-incompatible features {:#010x}, \
                 whose items are not implemented",
                sb.features_log_incompat
            )));
        }
        let device: Arc<dyn BlockRead> = if replayed {
            let into = crate::overlay::Overlay::new(device.clone());
            crate::log_recover::replay(device.as_ref(), &sb, &into)?;
            Arc::new(into)
        } else {
            device
        };

        let fs = Filesystem {
            device,
            replayed,
            writable: None,
            sb,
            overlay: None,
            oldest_record: Mutex::new(None),
            next_head: Mutex::new(None),
            wraps: std::sync::atomic::AtomicUsize::new(0),
            logged_anything: std::sync::atomic::AtomicBool::new(false),
            write_failed: std::sync::atomic::AtomicBool::new(false),
            realtime: None,
        };
        // THE UNLINKED LIST IS ONLY CHECKED ON A VOLUME NOTHING
        // REPLAYED. An inode left on it is one that was open when it was
        // deleted and open still when the machine stopped; the kernel
        // frees those as it mounts, and this driver cannot, because
        // freeing is a write. It changes nothing this mount reports —
        // such an inode is in no directory, so no walk reaches it —
        // beyond the space it holds still being counted.
        //
        // THE LOG IS NOT ASKED TWICE (#251). `inspect` above has already
        // said it is clean, and asking again through `check_log_is_clean`
        // read it a second time for the same answer.
        if !replayed {
            fs.refuse_unlinked_inodes()?;
        }
        Ok(fs)
    }

    /// Open a volume with a realtime section for reading, given both of
    /// its devices (#98).
    ///
    /// A realtime inode's file data is on `realtime`, addressed in
    /// filesystem blocks from its start. Everything else is on `device`,
    /// including the directories, the inodes, and the B+tree blocks of a
    /// realtime file's map. [`Filesystem::mount`] alone still mounts such a
    /// volume and reads everything but realtime file data, which it refuses
    /// with [`Error::RealtimeDeviceAbsent`].
    ///
    /// Read-only. Allocating on the realtime device needs the realtime
    /// bitmap and summary inodes, which nothing here maintains, and
    /// [`Filesystem::mount_rw`] does not take a realtime device.
    ///
    /// # Errors
    ///
    /// Everything [`Filesystem::mount`] can return, and
    /// [`Error::BadSuperblock`] when the volume has no realtime section or
    /// `realtime` is smaller than the section the superblock describes.
    pub fn mount_with_realtime(
        device: Arc<dyn BlockRead>,
        realtime: Arc<dyn BlockRead>,
    ) -> Result<Self> {
        let mut fs = Self::mount(device)?;
        fs.check_realtime_device(realtime.as_ref())?;
        fs.realtime = Some(realtime);
        Ok(fs)
    }

    /// Validate traditional realtime geometry without changing feature admission.
    /// Relations are checked against Linux's xfs_validate_sb_common and the
    /// xfsprogs/kernel fixture in tests/realtime_oracle.rs.
    fn check_realtime_device(&self, realtime: &dyn BlockRead) -> Result<()> {
        let sb = &self.sb;
        if sb.rblocks == 0 {
            return Err(Error::BadSuperblock(
                "a realtime device was supplied, and the superblock describes no realtime \
                 section (sb_rblocks is 0)"
                    .into(),
            ));
        }
        let needed = sb
            .rblocks
            .checked_mul(u64::from(sb.blocksize))
            .ok_or_else(|| {
                Error::BadSuperblock(format!(
                    "realtime section of {} blocks of {} bytes overflows the byte address space",
                    sb.rblocks, sb.blocksize
                ))
            })?;
        let extent_bytes = u64::from(sb.rextsize) * u64::from(sb.blocksize);
        if !(4096..=1 << 30).contains(&extent_bytes) {
            return Err(Error::BadSuperblock(format!(
                "realtime extent size {} blocks ({extent_bytes} bytes) is outside 4 KiB..1 GiB",
                sb.rextsize
            )));
        }
        let expected_extents = sb.rblocks / u64::from(sb.rextsize);
        if expected_extents == 0 || sb.rextents != expected_extents {
            return Err(Error::BadSuperblock(format!(
                "realtime rextents {} disagrees with rblocks {} / rextsize {} ({expected_extents})",
                sb.rextents, sb.rblocks, sb.rextsize
            )));
        }
        let expected_log = 63 - sb.rextents.leading_zeros();
        let expected_bitmap = sb.rextents.div_ceil(u64::from(sb.blocksize) * 8);
        if u32::from(sb.rextslog) != expected_log || u64::from(sb.rbmblocks) != expected_bitmap {
            return Err(Error::BadSuperblock(format!(
                "realtime geometry: rextslog {} (expected {expected_log}), rbmblocks {} (expected {expected_bitmap})",
                sb.rextslog, sb.rbmblocks
            )));
        }
        if sb.rbmino == 0 || sb.rsumino == 0 || sb.rbmino == sb.rsumino {
            return Err(Error::BadSuperblock(format!(
                "realtime bitmap inode {} and summary inode {} must be distinct nonzero data-device inodes",
                sb.rbmino, sb.rsumino
            )));
        }
        self.inode_offset(sb.rbmino)?;
        self.inode_offset(sb.rsumino)?;
        let have = realtime.size_bytes();
        if have < needed {
            return Err(Error::BadSuperblock(format!(
                "the superblock describes a realtime section of {} blocks ({needed} bytes), \
                 and the realtime device supplied holds {have}",
                sb.rblocks
            )));
        }
        Ok(())
    }

    /// Open `device` for reading **and writing**.
    ///
    /// Writing is opt-in rather than inferred from the device being
    /// writable: a driver that is able to write should not do so merely
    /// because nothing stopped it. A caller that wants a read-only view
    /// of a writable device keeps [`Filesystem::mount`].
    ///
    /// A DIRTY LOG IS STILL REFUSED HERE, where a read-only mount
    /// replays it (#90). A replay held in memory is a reading of the
    /// volume; writing new records on top of one means taking the volume
    /// over — the records would describe metadata no reader of the disk
    /// alone can see, and the first push would write a recovery this
    /// driver performed rather than one the kernel agreed to.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] if the device reports that it cannot be
    /// written, and everything [`Filesystem::mount`] can return.
    pub fn mount_rw(device: Arc<dyn BlockDevice>) -> Result<Self> {
        if !device.is_writable() {
            return Err(Error::ReadOnly);
        }
        let mut buf = vec![0u8; 4096];
        device.read_at(0, &mut buf)?;
        let sb = Superblock::parse(&buf)?;

        // EVERY READ GOES THROUGH WHAT THIS MOUNT HAS LOGGED (#89). A
        // record changes nothing on disk, so without this the second
        // operation would read the state the first one started from.
        let overlay = Arc::new(crate::overlay::Overlay::new(
            device.clone() as Arc<dyn BlockRead>
        ));
        let fs = Filesystem {
            device: overlay.clone(),
            // A read-write mount refuses a volume whose log holds
            // records, so one that gets this far never replayed.
            replayed: false,
            writable: Some(device),
            sb,
            overlay: Some(overlay),
            oldest_record: Mutex::new(None),
            next_head: Mutex::new(None),
            wraps: std::sync::atomic::AtomicUsize::new(0),
            logged_anything: std::sync::atomic::AtomicBool::new(false),
            write_failed: std::sync::atomic::AtomicBool::new(false),
            realtime: None,
        };
        fs.refuse_unmaintained_features()?;
        fs.check_log_is_clean()?;
        Ok(fs)
    }

    /// Refuse a read-write mount of a filesystem carrying a feature this
    /// driver reads but does not maintain.
    ///
    /// `sb_features_ro_compat` means exactly this: an implementation may
    /// READ a filesystem with a bit it does not know, and must not WRITE
    /// one. The bits are there because the structures they describe sit
    /// apart from the ones a write already touches, so a write that
    /// ignores them leaves the filesystem internally inconsistent
    /// without ever failing.
    ///
    /// # What is not here any more
    ///
    /// `rmapbt` was, and it is maintained now: every allocation adds a
    /// reverse-mapping record and every free removes one. Refusing it
    /// meant refusing any volume `mkfs.xfs` formatted with its defaults,
    /// which is most of them.
    ///
    /// `reflink` was never here, and is handled where it actually
    /// matters instead, per inode rather than for the whole filesystem
    /// (#127): `write_at` and the partial `truncate` refuse an inode that
    /// may share extents, and `truncate_to_zero` frees one while holding
    /// back every block the refcount tree says another file still
    /// references. Everything else on a reflink filesystem is sound,
    /// which the feature matrix shows rather than assumes.
    ///
    /// # What it refuses now
    ///
    /// Anything outside [`ro_compat::SUPPORTED`]. That set is the four
    /// bits this driver maintains, and every other bit — the metadata
    /// directory tree, realtime groups, whatever comes next — describes
    /// structures a write here would leave behind. And the incompat bits
    /// in [`incompat::READ_ONLY`](crate::superblock::incompat::READ_ONLY),
    /// which a read accepts and a write would not keep; none at present,
    /// since parent pointers are maintained (#373).
    ///
    /// This check used to be `Ok(())`, and was called from `mount` as
    /// well as `mount_rw`, so the rule its own comment stated was
    /// enforced in neither direction: an unknown bit permitted reading
    /// (correct) and writing (not). A create on such a volume updated
    /// what this driver knows about and silently left the rest, which is
    /// the failure the bit exists to prevent — and worse than a refusal,
    /// because nothing reports it and `xfs_repair` finds it weeks later.
    fn refuse_unmaintained_features(&self) -> Result<()> {
        // Known quota accounting is maintained by the quota module. Future
        // flags still require a refusal before journal inspection or writes.
        let unknown_quota = self.sb.qflags & !0x07ff;
        if unknown_quota != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "unknown quota flags {unknown_quota:#x} are not maintained by writes"
            )));
        }
        // A log-incompatible bit is a promise about the log's contents that
        // this driver's records do not keep (#359).
        if self.sb.features_log_incompat != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "log-incompatible features {:#010x} are not maintained by writes",
                self.sb.features_log_incompat
            )));
        }
        // Readable incompat bits whose structures no write here keeps
        // (#99). Exchange-range (#374) and parent pointers (#373) are
        // written: see `incompat::EXCHRANGE` and `incompat::PARENT`.
        use crate::superblock::incompat;
        let read_only = self.sb.features_incompat & incompat::READ_ONLY;
        if read_only != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "this volume uses incompat features {read_only:#x}, which this driver does \
                 not maintain, so it can be read but not written"
            )));
        }
        let unmaintained = self.sb.features_ro_compat & !crate::superblock::ro_compat::SUPPORTED;
        if unmaintained == 0 {
            return Ok(());
        }
        // No bit is named here: upstream defines `ro_compat` bits 0-3 and
        // `SUPPORTED` holds all four, so anything reaching this is a
        // feature newer than the format this driver was written against.
        // The metadata directory tree is incompat bit 8, refused at parse
        // (#126).
        Err(Error::UnsupportedFeature(format!(
            "this volume sets read-only-compatible feature bits {unmaintained:#x} \
             that this driver does not maintain, so it can be read but not written"
        )))
    }

    /// An allocation group's header.
    pub fn agf(&self, agno: u32) -> Result<crate::ag::Agf> {
        if agno >= self.sb.agcount {
            return Err(Error::BadSuperblock(format!(
                "allocation group {agno} does not exist; there are {}",
                self.sb.agcount
            )));
        }
        let block = u64::from(self.sb.blocksize);
        let sector = u64::from(self.sb.sectsize);
        let ag_start = u64::from(agno) * u64::from(self.sb.agblocks) * block;
        let mut raw = vec![0u8; self.sb.sectsize as usize];
        self.device.read_at(ag_start + sector, &mut raw)?;
        crate::ag::Agf::parse(&raw, &self.sb, agno)
    }

    /// Read one block of an allocation group, by its group-relative
    /// number.
    ///
    /// The closure the tree walkers want: they never assume a block is
    /// where a cache would put it.
    pub(crate) fn ag_block_reader(&self, agno: u32) -> impl FnMut(u32) -> Result<Vec<u8>> + '_ {
        let block = u64::from(self.sb.blocksize);
        let ag_start = u64::from(agno) * u64::from(self.sb.agblocks) * block;
        move |agblock: u32| {
            let mut raw = vec![0u8; self.sb.blocksize as usize];
            self.device
                .read_at(ag_start + u64::from(agblock) * block, &mut raw)?;
            Ok(raw)
        }
    }

    /// Every free extent in an allocation group, in block order.
    ///
    /// Walks the by-block tree however deep it is. A group with more
    /// free runs than a single block holds -- 505 at a 4 KiB block
    /// size, which any filesystem in use exceeds -- keeps them in a
    /// tree of nodes over leaves, and reading the root alone answered
    /// for none of it.
    pub fn free_extents(&self, agno: u32) -> Result<Vec<crate::alloc_btree::FreeExtent>> {
        let agf = self.agf(agno)?;
        crate::alloc_btree::walk_from_agf(
            &self.sb,
            &agf,
            crate::alloc_btree::Order::ByBlock,
            self.ag_block_reader(agno),
        )
    }

    /// Every reference-count record in an allocation group: the extents
    /// more than one file holds.
    ///
    /// Empty when the filesystem has no such tree, or when it has one
    /// and nothing is shared — an extent with a single owner carries no
    /// record, so absence means unshared rather than unknown.
    pub fn refcount_records(&self, agno: u32) -> Result<Vec<crate::refcount::Refcount>> {
        if !self.sb.has_reflink() {
            return Ok(Vec::new());
        }
        let agf = self.agf(agno)?;
        if agf.refcount_level == 0 {
            return Ok(Vec::new());
        }
        crate::refcount::walk(
            &self.sb,
            agno,
            agf.refcount_root,
            agf.refcount_level,
            self.ag_block_reader(agno),
        )
    }

    /// Every reverse-mapping record in an allocation group: which extent
    /// belongs to whom.
    ///
    /// Empty when the filesystem has no such tree, which is a filesystem
    /// where nothing owns anything in this sense rather than a failure.
    ///
    /// Walks the tree however deep it is.
    pub fn rmap_records(&self, agno: u32) -> Result<Vec<crate::rmap::Rmap>> {
        if !self.sb.has_rmapbt() {
            return Ok(Vec::new());
        }
        let agf = self.agf(agno)?;
        crate::rmap::walk(
            &self.sb,
            agno,
            agf.roots[crate::ag::agf_btree::RMAP],
            agf.levels[crate::ag::agf_btree::RMAP],
            self.ag_block_reader(agno),
        )
    }

    /// The parsed superblock.
    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    /// Refuse a volume whose log holds unapplied transactions.
    ///
    /// This asks the log itself. It used to infer the answer from the
    /// AGI unlinked lists instead — an inode unlinked but still open is
    /// recorded there, and a cleanly unmounted filesystem has none — and
    /// that inference was described as conservative. It is the opposite.
    /// Plenty of interrupted work leaves a dirty log and no unlinked
    /// inode: a rename, an attribute change, a block allocation. Such a
    /// volume passed the old check and mounted as though it were clean,
    /// which is the one failure that produces no symptom at all — every
    /// structure parses and verifies, and the contents are simply stale.
    ///
    /// The unlinked-list check is kept as well. A clean log with a
    /// non-empty unlinked list means inodes are pending destruction, and
    /// while that is not stale metadata, it is still a filesystem
    /// mid-operation; refusing costs nothing this driver can offer.
    ///
    /// A full implementation replays the log rather than refusing. That
    /// needs a write path this driver does not have, so refusing remains
    /// the honest behaviour — but it is now refusing for the right
    /// reason, and accepting for one too.
    fn check_log_is_clean(&self) -> Result<()> {
        match log::inspect(self.device.as_ref(), &self.sb)? {
            log::LogState::Empty | log::LogState::CleanlyUnmounted => {}
            log::LogState::NeedsReplay => return Err(Error::DirtyLog),
        }
        self.refuse_unlinked_inodes()
    }

    /// Refuse a volume with an inode on an AGI unlinked list: one deleted
    /// while still open, which the kernel frees as it mounts and this
    /// driver cannot, because freeing is a write.
    fn refuse_unlinked_inodes(&self) -> Result<()> {
        for ag in 0..self.sb.agcount {
            let agi = self.read_agi(ag)?;
            if agi.has_unlinked_inodes() {
                return Err(Error::DirtyLog);
            }
        }
        Ok(())
    }

    /// Set the volume label: `sb_fname` in the superblock of every
    /// allocation group, the secondaries first and the primary last
    /// (#341).
    ///
    /// The label is the superblock's and nothing else's, so nothing else
    /// in any copy changes. A secondary superblock carries the label too,
    /// and a repair that rebuilds the primary from one would bring the old
    /// name back if only the primary were rewritten.
    ///
    /// # In place, or logged
    ///
    /// Before this mount has logged anything, every copy is written in
    /// place, each with a fresh CRC on a v5 volume, as the reference tool
    /// writes it on an unmounted volume: no transaction, and the log stays
    /// clean.
    ///
    /// After, the primary is **logged** like any other buffer (#464): a
    /// replay of the earlier records would write their image of it over a
    /// label put there in place. The record carries the chunk of the
    /// sector that holds the name, and recovery stamps the checksum when
    /// it writes the sector out. The secondaries are still written in
    /// place, which is what the kernel does with them too: no record ever
    /// names one, so no replay can undo the write.
    ///
    /// This mount keeps the superblock it read: [`Filesystem::superblock`]
    /// reports the old label until the volume is mounted again.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] on a mount that cannot write.
    /// [`Error::UnsupportedFeature`] for a label longer than the field's
    /// 12 bytes or holding a NUL. Whatever reading the device, writing it
    /// or appending the record returns.
    pub fn set_label(&self, label: &str) -> Result<()> {
        use crate::format::log_items::buf_log_format::buf_type::BLFT_SB;
        use crate::log_write::{
            trans_header, Op, XFS_TRANS_CHECKPOINT, XLOG_COMMIT_TRANS, XLOG_START_TRANS,
        };
        use crate::superblock::offsets::{FNAME, FNAME_LEN};
        let device = self.writable_device()?.clone();
        if label.len() > FNAME_LEN || label.contains('\0') {
            return Err(Error::UnsupportedFeature(format!(
                "an XFS label is at most {FNAME_LEN} bytes, with no NUL; this one is {}",
                label.len()
            )));
        }
        let relabel = |buf: &mut [u8]| {
            buf[FNAME..FNAME + FNAME_LEN].fill(0);
            buf[FNAME..FNAME + label.len()].copy_from_slice(label.as_bytes());
        };
        let logged = self
            .logged_anything
            .load(std::sync::atomic::Ordering::SeqCst);
        let sector = usize::from(self.sb.sectsize);
        let in_place_from = if logged { 1 } else { 0 };
        for ag in (in_place_from..self.sb.agcount).rev() {
            let at = self.ag_offset(ag);
            let mut buf = vec![0u8; sector];
            device.read_at(at, &mut buf)?;
            relabel(&mut buf);
            if self.sb.is_v5() {
                crate::group_write::restamp_crc(&mut buf, crate::superblock::SB_CRC_OFFSET);
            }
            self.or_stop_writing(|| device.write_at(at, &buf).map_err(Error::from))?;
        }
        self.or_stop_writing(|| device.flush().map_err(Error::from))?;
        if !logged {
            return Ok(());
        }

        // The primary as this mount reads it, which is what the records
        // before this one left it: the overlay, not the disk.
        let mut before = vec![0u8; sector];
        self.device.read_at(0, &mut before)?;
        let mut after = before.clone();
        relabel(&mut after);
        if after == before {
            return Ok(());
        }
        let item = crate::group_write::changed_chunks(0, &before, after, BLFT_SB);
        let item_ops = item.op_count() as u32;
        self.commit_record(|tid| {
            let mut ops = vec![
                Op {
                    flags: XLOG_START_TRANS,
                    data: Vec::new(),
                },
                Op {
                    flags: 0,
                    data: trans_header(tid, XFS_TRANS_CHECKPOINT, item_ops),
                },
            ];
            ops.extend(item.ops());
            ops.push(Op {
                flags: XLOG_COMMIT_TRANS,
                data: Vec::new(),
            });
            ops
        })?;
        // What the record says is now what this mount reads (#89).
        self.logged_buffers(std::slice::from_ref(&item));
        Ok(())
    }

    /// Whether this mount can write.
    ///
    /// Asked by callers deciding what to offer, rather than discovered
    /// by attempting a write and being refused.
    pub fn is_writable(&self) -> bool {
        self.writable.is_some()
    }

    /// Whether this mount replayed the volume's log to read it (#90).
    ///
    /// `true` means the volume was not unmounted cleanly and what this
    /// mount reads is the recovered state, held in memory over an
    /// untouched device — not what the structures on disk say.
    pub fn was_replayed(&self) -> bool {
        self.replayed
    }

    /// Byte offset of a filesystem block.
    ///
    /// Delegates to the superblock because an XFS block number is packed
    /// as (allocation group, block within group) rather than being a
    /// linear device index.
    pub(crate) fn block_offset(&self, block: u64) -> u64 {
        self.sb.fsblock_offset(block)
    }

    /// Byte offset of the start of an allocation group.
    fn ag_offset(&self, ag: u32) -> u64 {
        u64::from(ag) * u64::from(self.sb.agblocks) * u64::from(self.sb.blocksize)
    }

    /// Read and validate an AGF.
    pub fn read_agf(&self, ag: u32) -> Result<Agf> {
        let mut buf = vec![0u8; usize::from(self.sb.sectsize)];
        // Sector 0 of an AG is its superblock copy, sector 1 the AGF.
        self.device
            .read_at(self.ag_offset(ag) + u64::from(self.sb.sectsize), &mut buf)?;
        Agf::parse(&buf, &self.sb, ag)
    }

    /// Read and validate an AGI.
    pub fn read_agi(&self, ag: u32) -> Result<Agi> {
        let mut buf = vec![0u8; usize::from(self.sb.sectsize)];
        // Sector 2 of an AG is its AGI.
        self.device.read_at(
            self.ag_offset(ag) + 2 * u64::from(self.sb.sectsize),
            &mut buf,
        )?;
        Agi::parse(&buf, &self.sb, ag)
    }

    /// The device this filesystem was mounted from.
    ///
    /// Exposed for the log functions, which take a device rather than a
    /// filesystem: reading the log has to work on a volume this driver
    /// has decided it will not mount, so it cannot be reached through
    /// one.
    pub fn device(&self) -> &dyn BlockRead {
        self.device.as_ref()
    }

    /// Byte offset of an inode on the device, derived from its number.
    ///
    /// Public because an inode's address is a fact about the volume,
    /// not an implementation detail, and reaching it any other way means
    /// re-deriving the allocation-group arithmetic — which is the part
    /// worth having in one place.
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] if the number names an allocation group
    /// the filesystem does not have.
    pub fn inode_offset(&self, ino: u64) -> Result<u64> {
        let (ag, ag_block, offset) = self.sb.split_ino(ino);
        if ag >= self.sb.agcount {
            return Err(Error::BadSuperblock(format!(
                "inode {ino} names allocation group {ag}, but there are only {}",
                self.sb.agcount
            )));
        }
        Ok(self.ag_offset(ag)
            + u64::from(ag_block) * u64::from(self.sb.blocksize)
            + u64::from(offset) * u64::from(self.sb.inodesize))
    }

    /// Read one inode by number, with its raw record.
    ///
    /// The record is returned alongside the parsed core because the
    /// forks live inside it and callers need both.
    pub fn read_inode_raw(&self, ino: u64) -> Result<(Inode, Vec<u8>)> {
        let mut buf = vec![0u8; usize::from(self.sb.inodesize)];
        self.device.read_at(self.inode_offset(ino)?, &mut buf)?;
        let inode = Inode::parse(&buf, &self.sb, ino)?;
        Ok((inode, buf))
    }

    /// Read one inode by number.
    pub fn read_inode(&self, ino: u64) -> Result<Inode> {
        Ok(self.read_inode_raw(ino)?.0)
    }

    /// The root directory inode.
    pub fn root_inode(&self) -> Result<Inode> {
        self.read_inode(self.sb.rootino)
    }

    /// The data fork's extent list.
    ///
    /// A fork holds its extents inline while they fit in the inode and
    /// moves them into a B+tree once they do not; both are read here, so
    /// callers never need to know which one a given file happens to use.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedFeature`] for a real-time inode, whose extents
    /// live on a device this driver does not have.
    pub fn data_extents(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<Extent>> {
        if inode.is_realtime() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} keeps its data on the real-time device",
                inode.ino
            )));
        }
        let extents = self.fork_extents(inode, raw)?;
        self.check_extents_in_bounds(inode.ino, &extents)?;
        Ok(extents)
    }

    /// Refuse a data-device extent that is not inside one allocation group,
    /// past its headers (#92).
    ///
    /// The kernel checks every extent as it reads a fork
    /// (`xfs_bmap_validate_extent`). Without this, an extent the kernel
    /// calls corrupt was used as it stood: a read returned another group's
    /// headers as file data, `write_at` wrote the file's bytes over them,
    /// and `truncate_to_zero` gave them to free space.
    pub(crate) fn check_extents_in_bounds(&self, ino: u64, extents: &[Extent]) -> Result<()> {
        for (i, e) in extents.iter().enumerate() {
            if !self.sb.extent_in_bounds(e.startblock, e.blockcount) {
                return Err(Error::BadSuperblock(format!(
                    "inode {ino}: extent {i} maps {} blocks at block {}, which is not inside \
                     one allocation group past its headers",
                    e.blockcount, e.startblock
                )));
            }
        }
        Ok(())
    }

    /// Check every allocated run, including unwritten runs and runs outside
    /// the requested byte range, before copying any file contents.
    fn check_realtime_extents(&self, ino: u64, extents: &[Extent]) -> Result<()> {
        for (i, e) in extents.iter().enumerate() {
            if e.blockcount == 0
                || e.startblock
                    .checked_add(e.blockcount)
                    .is_none_or(|end| end > self.sb.rblocks)
            {
                return Err(Error::BadSuperblock(format!(
                    "inode {ino}: realtime extent {i} maps {} blocks at block {}, outside the {}-block realtime section",
                    e.blockcount, e.startblock, self.sb.rblocks
                )));
            }
        }
        Ok(())
    }

    /// The data fork's extents whatever device they address: filesystem
    /// blocks on the data device, or on the realtime device for a realtime
    /// inode. Kept private so no caller can take a realtime inode's
    /// extents for data-device blocks, which is what the refusal in
    /// [`Filesystem::data_extents`] exists to prevent.
    fn fork_extents(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<Extent>> {
        let (start, end) = inode.data_fork_range(usize::from(self.sb.inodesize));
        match inode.format {
            Format::Extents => extent::parse_list(&raw[start..end], inode.nextents),
            Format::Btree => bmbt::walk(
                &raw[start..end],
                inode.nextents,
                &self.sb,
                inode.ino,
                |fsblock| self.read_fsblock(fsblock),
            ),
            other => Err(Error::UnsupportedFeature(format!(
                "inode {} has a {other:?}-format data fork, which holds no extents",
                inode.ino
            ))),
        }
    }

    /// Read one whole filesystem block by its packed (AG, block) number.
    pub(crate) fn read_fsblock(&self, fsblock: u64) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; self.sb.blocksize as usize];
        self.device.read_at(self.block_offset(fsblock), &mut buf)?;
        Ok(buf)
    }

    /// Read `buf.len()` bytes from `inode` starting at byte `offset`.
    ///
    /// Returns the number of bytes read, which is short only at end of
    /// file. Holes and unwritten extents produce zeros rather than stale
    /// disk contents.
    pub fn read_at(&self, inode: &Inode, raw: &[u8], offset: u64, buf: &mut [u8]) -> Result<usize> {
        if !inode.is_regular_file() && !inode.is_symlink() {
            return Err(Error::NotAFile);
        }
        if offset >= inode.size {
            return Ok(0);
        }

        // A short symlink and a small file can live inline in the inode
        // rather than in any extent.
        if inode.format == Format::Local {
            let (start, end) = inode.data_fork_range(usize::from(self.sb.inodesize));
            let inline = &raw[start..end];
            let len = (inode.size as usize).min(inline.len());
            let from = (offset as usize).min(len);
            let n = buf.len().min(len - from);
            buf[..n].copy_from_slice(&inline[from..from + n]);
            return Ok(n);
        }

        // A REALTIME INODE'S DATA IS ON THE REALTIME DEVICE (#98), in
        // filesystem blocks from its start. Its map is read like any other.
        let (extents, data_device): (Vec<Extent>, &dyn BlockRead) = if inode.is_realtime() {
            let Some(realtime) = self.realtime.as_deref() else {
                return Err(Error::RealtimeDeviceAbsent { ino: inode.ino });
            };
            let extents = self.fork_extents(inode, raw)?;
            self.check_realtime_extents(inode.ino, &extents)?;
            (extents, realtime)
        } else {
            (self.data_extents(inode, raw)?, self.device.as_ref())
        };
        let block_size = u64::from(self.sb.blocksize);
        let want = buf.len().min((inode.size - offset) as usize);

        // Start from zeros so holes and unwritten extents need no
        // special-casing on the copy path — they are simply left alone.
        buf[..want].fill(0);

        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let file_block = pos / block_size;
            let within = (pos % block_size) as usize;
            let chunk = (block_size as usize - within).min(want - done);

            if let Some(e) = extent::lookup(&extents, file_block) {
                if !e.is_unwritten() {
                    let phys = e
                        .map(file_block)
                        .expect("lookup returned a covering extent");
                    let at = if inode.is_realtime() {
                        // The whole run was checked before any copy. Realtime
                        // blocks are linear, not packed by allocation group.
                        phys * block_size + within as u64
                    } else {
                        self.block_offset(phys) + within as u64
                    };
                    data_device.read_at(at, &mut buf[done..done + chunk]).map_err(|error| {
                        if inode.is_realtime() {
                            Error::Io(format!(
                                "inode {}: realtime device read of {chunk} bytes at byte {at} failed: {error}",
                                inode.ino
                            ))
                        } else {
                            Error::from(error)
                        }
                    })?;
                }
                // An unwritten extent has blocks allocated but never
                // written. Returning what they hold would leak the
                // previous owner's data, so it stays zeroed.
            }
            // No extent at all is a hole, which also reads as zeros.
            done += chunk;
        }
        Ok(want)
    }

    /// Read a whole file into a new buffer.
    ///
    /// Materialises the file, so it is bounded both by the filesystem the
    /// superblock claims and by the bytes the backing device actually
    /// holds, and by a fixed whole-file-read ceiling. `di_size` is
    /// unconstrained for a `Format::Extents` regular file -- `Inode::validate`
    /// bounds it only for `Format::Local` -- so a tiny image with an
    /// untrusted superblock claiming a huge data section could otherwise
    /// choose an arbitrarily large allocation. Past the ceiling the read is
    /// refused cleanly; within it the reservation is fallible, so an
    /// overcommitted allocator returns an error rather than aborting.
    pub fn read_file(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<u8>> {
        // The data section, and the realtime section when there is a
        // realtime device to hold it: a realtime file can be as large as the
        // second. Without one, `sb_rblocks` is bounded by nothing (#444), and
        // no realtime file's data can be read anyway.
        let realtime_blocks = if self.realtime.is_some() {
            self.sb.rblocks
        } else {
            0
        };
        let declared_bytes = self
            .sb
            .dblocks
            .saturating_add(realtime_blocks)
            .saturating_mul(u64::from(self.sb.blocksize));
        let device_bytes = if inode.is_realtime() {
            self.realtime
                .as_deref()
                .ok_or(Error::RealtimeDeviceAbsent { ino: inode.ino })?
                .size_bytes()
        } else {
            self.device.size_bytes()
        };
        let filesystem_bytes = declared_bytes.min(device_bytes);
        if inode.size > filesystem_bytes {
            return Err(Error::BadSuperblock(format!(
                "inode {} says it is {} bytes, and reading it whole would need more \
                 memory than the {filesystem_bytes} the filesystem can hold on its device",
                inode.ino, inode.size
            )));
        }
        let too_large = || {
            Error::UnsupportedFeature(format!(
                "inode {} is {} bytes, more than a whole-file read will hold in memory; \
                 read it in pieces with read_at",
                inode.ino, inode.size
            ))
        };
        if inode.size > MAX_WHOLE_FILE_READ {
            return Err(too_large());
        }
        let len = usize::try_from(inode.size).map_err(|_| too_large())?;
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| too_large())?;
        out.resize(len, 0);
        let n = self.read_at(inode, raw, 0, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    /// Resolve a symbolic link's target.
    ///
    /// # Why this is not just reading the file
    ///
    /// A short target lives inline in the inode and is nothing but the
    /// bytes. A long one is stored in filesystem blocks, and on v5 each
    /// of those blocks begins with a 56-byte self-describing header. The
    /// target is the blocks' contents *with those headers removed*.
    ///
    /// Reading it as a file instead fails quietly. `di_size` is the
    /// target's length rather than the blocks' length, so taking
    /// `di_size` bytes from the start yields something of exactly the
    /// right length that begins `XSLM` and stops early — a plausible
    /// path, and the wrong one.
    ///
    /// # Errors
    ///
    /// [`Error::NotAFile`] if `inode` is not a symlink, and
    /// [`Error::ChecksumMismatch`] or [`Error::BlockIdentityMismatch`]
    /// for a v5 block that fails its own header — the same treatment
    /// every other self-describing structure gets.
    pub fn read_link(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<u8>> {
        use crate::format::symlink::{self as sym, offsets as at};

        if !inode.is_symlink() {
            return Err(Error::NotAFile);
        }
        let want = inode.size as usize;
        if want > sym::XFS_SYMLINK_MAXLEN {
            return Err(Error::BadSuperblock(format!(
                "inode {} is a symlink claiming a {want}-byte target, past the \
                 {}-byte maximum",
                inode.ino,
                sym::XFS_SYMLINK_MAXLEN
            )));
        }
        // Short targets are inline, with no header and no block to read.
        if inode.format == Format::Local {
            return self.read_file(inode, raw);
        }

        // The unit is the extent, not the block. Each contiguous run of
        // blocks is one buffer with one header at its front, and that
        // header describes the whole run — so walking block by block
        // finds a header where the target's own continuation is.
        let v5 = self.sb.is_v5();
        let blocksize = u64::from(self.sb.blocksize);
        let mut out = Vec::with_capacity(want);

        for e in self.data_extents(inode, raw)? {
            if out.len() >= want {
                break;
            }
            if e.is_unwritten() {
                return Err(Error::BadSuperblock(format!(
                    "inode {}: a symlink's target is in an unwritten extent, which holds \
                     no target to read",
                    inode.ino
                )));
            }
            // A SYMLINK'S EXTENT IS AS LONG AS A SYMLINK, no longer.
            //
            // `blockcount` is 21 bits off the disk, which at a 4 KiB
            // block is 8.6 GB and at 64 KiB is 137 GB -- and this
            // allocated it before reading anything. That size of
            // allocation does not fail politely: `handle_alloc_error`
            // aborts, which `capi::guard`'s `catch_unwind` cannot turn
            // into an error, so `fs_xfs_readlink` took the process with
            // it.
            //
            // The target is at most XFS_SYMLINK_MAXLEN bytes, so the
            // blocks that can hold one are countable.
            let per_block = sym::buf_space(self.sb.blocksize as usize, v5).max(1);
            let most_blocks = sym::XFS_SYMLINK_MAXLEN.div_ceil(per_block).max(1);
            if e.blockcount as usize > most_blocks {
                return Err(Error::BadSuperblock(format!(
                    "inode {}: a symlink's extent is {} blocks, where {most_blocks} hold \
                     the longest target there is",
                    inode.ino, e.blockcount
                )));
            }
            let bytes = (e.blockcount * blocksize) as usize;
            let disk = self.block_offset(e.startblock);
            let mut buf = vec![0u8; bytes];
            self.device.read_at(disk, &mut buf)?;

            let body = if v5 {
                self.verify_symlink_block(&buf, inode.ino, disk, out.len())?;
                let holds = be32(&buf, at::BYTES) as usize;
                let end = sym::XFS_SYMLINK_HDR_SIZE + holds.min(sym::buf_space(bytes, true));
                &buf[sym::XFS_SYMLINK_HDR_SIZE..end]
            } else {
                &buf[..]
            };
            let take = body.len().min(want - out.len());
            out.extend_from_slice(&body[..take]);
        }

        if out.len() != want {
            return Err(Error::BadSuperblock(format!(
                "inode {}: the symlink's extents hold {} bytes of a {want}-byte target",
                inode.ino,
                out.len()
            )));
        }
        Ok(out)
    }

    /// Check a v5 symlink block says it is what was asked for.
    ///
    /// The checksum catches corrupted bits; the owner, address and
    /// position catch an intact block that came from somewhere else —
    /// the same division of labour as every other v5 structure here.
    fn verify_symlink_block(
        &self,
        buf: &[u8],
        ino: u64,
        disk_offset: u64,
        so_far: usize,
    ) -> Result<()> {
        use crate::format::symlink::{offsets as at, XFS_SYMLINK_MAGIC};

        const WHAT: &str = "symlink block";
        let block = disk_offset / u64::from(self.sb.blocksize);

        if be32(buf, at::MAGIC) != XFS_SYMLINK_MAGIC {
            return Err(Error::BlockIdentityMismatch {
                what: WHAT,
                expected: u64::from(XFS_SYMLINK_MAGIC),
                found: u64::from(be32(buf, at::MAGIC)),
            });
        }
        // Over the whole buffer — every block of the extent, not just
        // the one the header sits in.
        if crc32c_with_zeroed_crc(buf, at::CRC) != le32(buf, at::CRC) {
            return Err(Error::ChecksumMismatch { what: WHAT, block });
        }
        if uuid_at(buf, at::UUID) != self.sb.uuid {
            return Err(Error::BlockIdentityMismatch {
                what: WHAT,
                expected: block,
                found: block,
            });
        }
        if be64(buf, at::OWNER) != ino {
            return Err(Error::BlockIdentityMismatch {
                what: WHAT,
                expected: ino,
                found: be64(buf, at::OWNER),
            });
        }
        // `sl_offset` is where this block's bytes belong in the target,
        // so it must be exactly what has been gathered already. A block
        // out of order would otherwise assemble a target that is the
        // right length and the wrong path.
        if be32(buf, at::OFFSET) as usize != so_far {
            return Err(Error::BlockIdentityMismatch {
                what: WHAT,
                expected: so_far as u64,
                found: u64::from(be32(buf, at::OFFSET)),
            });
        }
        Ok(())
    }

    /// List a directory's entries.
    ///
    /// Handles the short-form case inline and reads directory data
    /// blocks through the extent list for every other format.
    ///
    /// `.` and `..` are never returned, in any format. Short form does
    /// not store them at all — the parent lives in its header — while
    /// the block and leaf formats do, so returning whatever the format
    /// happened to hold would make a directory's listing change shape as
    /// it grew past short form. A caller should not have to know how a
    /// directory is stored.
    pub fn read_dir(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<DirEntry>> {
        if !inode.is_dir() {
            return Err(Error::NotADirectory);
        }

        if inode.format == Format::Local {
            let (start, end) = inode.data_fork_range(usize::from(self.sb.inodesize));
            let sf = dir::read_short_form(inode, &raw[start..end], &self.sb)?;
            return Ok(sf.entries);
        }

        let extents = self.data_extents(inode, raw)?;
        let block_size = u64::from(self.sb.blocksize);
        let dir_block_size = self.sb.dirblocksize() as usize;
        let blocks_per_dir_block = (dir_block_size as u64) / block_size;

        // Only the data region holds entries; the leaf index and free
        // space sit above it in the file's offset space.
        let data_block_limit = DIR_LEAF_FILE_OFFSET / block_size;

        // Walk the extents themselves rather than scanning the offset
        // space. The regions are 32 GiB apart, so scanning would step
        // through millions of empty block numbers to reach the leaf.
        let mut out = Vec::new();
        for e in &extents {
            if e.startoff >= data_block_limit {
                break; // into the leaf region; no entries above here
            }
            if e.is_unwritten() {
                continue;
            }
            let last = e.end_offset().min(data_block_limit);
            let mut file_block = e.startoff;
            while file_block < last {
                let phys = e.map(file_block).expect("block inside its own extent");
                let mut block = vec![0u8; dir_block_size];
                self.device.read_at(self.block_offset(phys), &mut block)?;

                // EVERY MAPPED BLOCK HERE HOLDS ENTRIES (#438). XFS leaves a
                // directory's free space unmapped: a data block that empties
                // is given back, and an empty one still parses, as a header
                // and one free record. So one that does not parse is
                // damage, and skipping it as free space dropped its names
                // from the listing without a word.
                //
                // IT IS VERIFIED FIRST (#287): its checksum, the address it
                // records, the UUID and the directory that owns it. Listing
                // it unchecked reported a directory the kernel refuses as
                // corrupt.
                {
                    let entries = dir::parse_data_block(&block, &self.sb).map_err(|why| {
                        Error::BadSuperblock(format!(
                            "directory inode {}: the data block at file block {file_block} \
                             does not parse: {why}",
                            inode.ino
                        ))
                    })?;
                    self.verify_dir_block(&block, phys, inode.ino)?;
                    // Block and leaf formats store `.` and `..` as real
                    // entries; short form keeps the parent in its header
                    // and never materialises either. Filtering here keeps
                    // the contract uniform, so a caller does not see a
                    // directory's listing change shape purely because it
                    // grew past short form.
                    out.extend(
                        entries
                            .into_iter()
                            .filter(|e| e.name != b"." && e.name != b".."),
                    );
                }
                file_block += blocks_per_dir_block;
            }
        }
        Ok(out)
    }

    /// Look up a single name within a directory.
    ///
    /// # Why this is not `read_dir().find(..)`
    ///
    /// Every directory past short form carries a hash index: at the tail of
    /// a block-form directory's one block, in the single leaf block of a
    /// leaf-form one, and as a B-tree of leaves under nodes in a node-form
    /// one. Each record gives a name hash and the address of the entry. So a
    /// lookup hashes the name, finds the records with that hash, and reads
    /// only the data blocks they point at. Listing the directory to find one
    /// name read every data block it has, for every path component (#95).
    ///
    /// A short-form directory lives inside its inode and is scanned.
    pub fn lookup(&self, dir_inode: &Inode, raw: &[u8], name: &[u8]) -> Result<Inode> {
        if !dir_inode.is_dir() {
            return Err(Error::NotADirectory);
        }
        // `read_dir` never lists them, in any format, so neither does this.
        if name == b"." || name == b".." {
            return Err(Error::NotFound);
        }
        if dir_inode.format == Format::Local {
            let hit = self
                .read_dir(dir_inode, raw)?
                .into_iter()
                .find(|e| e.name == name)
                .ok_or(Error::NotFound)?;
            return self.read_inode(hit.ino);
        }
        let ino = self
            .lookup_by_hash(dir_inode, raw, name)?
            .ok_or(Error::NotFound)?;
        self.read_inode(ino)
    }

    /// The inode number `name` names in `dir_inode`, or `None`: through
    /// the hash index past short form, as [`Filesystem::lookup`] finds it,
    /// without reading the inode it names.
    pub(crate) fn entry_ino(
        &self,
        dir_inode: &Inode,
        raw: &[u8],
        name: &[u8],
    ) -> Result<Option<u64>> {
        if !dir_inode.is_dir() {
            return Err(Error::NotADirectory);
        }
        if name == b"." || name == b".." {
            return Ok(None);
        }
        if dir_inode.format == Format::Local {
            return Ok(self
                .read_dir(dir_inode, raw)?
                .into_iter()
                .find(|e| e.name == name)
                .map(|e| e.ino));
        }
        self.lookup_by_hash(dir_inode, raw, name)
    }

    /// The inode number `name` resolves to in a block-, leaf- or node-form
    /// directory, found through its hash index, or `None`.
    fn lookup_by_hash(&self, dir_inode: &Inode, raw: &[u8], name: &[u8]) -> Result<Option<u64>> {
        use crate::format::dir::{
            XFS_DA3_NODE_MAGIC, XFS_DA_NODE_MAGIC, XFS_DIR2_LEAFN_MAGIC, XFS_DIR3_LEAFN_MAGIC,
        };
        let hash = crate::dir_block::hash_for(&self.sb, name);
        let extents = self.data_extents(dir_inode, raw)?;
        let dir_block_size = u64::from(self.sb.dirblocksize());
        let Some(first) = self.read_dir_block(&extents, 0, dir_inode.ino)? else {
            return Ok(None);
        };

        // A record's address is in 8-byte units from the start of the
        // directory's data space: its block, and its offset within it.
        let entry_at = |address: u32| {
            let byte = u64::from(address) * 8;
            (byte / dir_block_size, (byte % dir_block_size) as u32)
        };

        if dir::is_block_form(be32(&first, crate::format::dir::offsets::dir3_blk::MAGIC)) {
            let block = dir::parse_block_form(&first, &self.sb)?;
            let found = block
                .index
                .iter()
                .filter(|r| !r.is_stale() && r.hashval == hash)
                .find_map(|r| {
                    let (_, offset) = entry_at(r.address);
                    block
                        .entries
                        .iter()
                        .find(|e| e.offset == offset && e.name == name)
                        .map(|e| e.ino)
                });
            return Ok(found);
        }

        // Leaf or node form: the index starts at the leaf offset.
        let leaf_start = DIR_LEAF_FILE_OFFSET / dir_block_size;
        let mut at = leaf_start;
        let mut block = self
            .read_dir_block(&extents, at, dir_inode.ino)?
            .ok_or_else(|| {
                Error::BadSuperblock(format!(
                    "directory inode {} has data blocks and no hash index",
                    dir_inode.ino
                ))
            })?;
        // Down the node B-tree to the leaf covering the hash. EACH STEP
        // GOES ONE LEVEL DOWN (#443): a node more than
        // MAX_SUPPORTED_NODE_LEVEL above the leaves is refused by
        // parse_node, but that bounded nothing on its own, because nothing
        // made a child sit below its parent, and a node naming itself was
        // followed forever. Now a child must be a node exactly one level
        // down, or a leaf under level 1.
        let corrupt = |what: String| {
            Error::BadSuperblock(format!("directory inode {}: {what}", dir_inode.ino))
        };
        let mut below: Option<u16> = None;
        loop {
            let magic = crate::endian::be16(&block, crate::format::dir::offsets::da_blk::MAGIC);
            if magic != XFS_DA3_NODE_MAGIC && magic != XFS_DA_NODE_MAGIC {
                if below.is_some_and(|level| level != 0) {
                    return Err(corrupt(format!(
                        "a level-{} node names block {at}, which is a leaf",
                        below.unwrap_or(0) + 1
                    )));
                }
                break;
            }
            let node = dir::parse_node(&block, &self.sb)?;
            if node.level == 0 || below.is_some_and(|level| level != node.level) {
                return Err(corrupt(format!(
                    "the node at block {at} is level {}, where its parent needs {}",
                    node.level,
                    below.map_or_else(|| "a level of at least 1".to_string(), |l| l.to_string())
                )));
            }
            below = Some(node.level - 1);
            let Some(child) = node.child_for_hash(hash) else {
                return Ok(None);
            };
            at = self.dablk_to_dir_block(child, dir_inode.ino)?;
            block = self
                .read_dir_block(&extents, at, dir_inode.ino)?
                .ok_or_else(|| {
                    Error::BadSuperblock(format!(
                        "directory inode {}: node names block {at}, which is a hole",
                        dir_inode.ino
                    ))
                })?;
        }

        // Every record with the hash, following the leaf chain while the
        // run of equal hashes continues into the next leaf. A LEAF IS READ
        // ONCE (#443): a chain whose forward pointer comes back round was
        // followed forever, gathering the same records each time.
        let mut addresses = Vec::new();
        let mut visited = std::collections::HashSet::from([at]);
        loop {
            let leaf = dir::parse_leaf(&block, &self.sb)?;
            addresses.extend(
                leaf.entries
                    .iter()
                    .filter(|r| !r.is_stale() && r.hashval == hash)
                    .map(|r| r.address),
            );
            let continues = leaf.entries.last().is_some_and(|r| r.hashval == hash)
                && (leaf.magic == XFS_DIR3_LEAFN_MAGIC || leaf.magic == XFS_DIR2_LEAFN_MAGIC)
                && leaf.forw != 0;
            if !continues {
                break;
            }
            at = self.dablk_to_dir_block(leaf.forw, dir_inode.ino)?;
            if !visited.insert(at) {
                return Err(corrupt(format!(
                    "the leaf chain comes back to block {at}, which it has already read"
                )));
            }
            block = match self.read_dir_block(&extents, at, dir_inode.ino)? {
                Some(b) => b,
                None => break,
            };
        }

        for address in addresses {
            let (db, offset) = entry_at(address);
            let Some(data) = self.read_dir_block(&extents, db, dir_inode.ino)? else {
                continue;
            };
            if let Some(e) = dir::parse_data_block(&data, &self.sb)?
                .into_iter()
                .find(|e| e.offset == offset && e.name == name)
            {
                return Ok(Some(e.ino));
            }
        }
        Ok(None)
    }

    /// Directory block `dir_block` (in the directory's own block numbers),
    /// read whole through the extent list, or `None` where any of it is a
    /// hole or unwritten.
    /// The directory block a node entry or a sibling pointer names.
    ///
    /// Both hold an `xfs_dablk_t`, which counts FILESYSTEM blocks into the
    /// directory's file, not directory blocks: with 1 KiB blocks and the
    /// 4 KiB directory blocks `mkfs.xfs` gives them, the leaf after the
    /// root is 4 further on, not 1 (#367). One that does not start a
    /// directory block names none.
    fn dablk_to_dir_block(&self, dablk: u32, owner: u64) -> Result<u64> {
        let per = u64::from(self.sb.dirblocksize()) / u64::from(self.sb.blocksize);
        let dablk = u64::from(dablk);
        if dablk % per != 0 {
            return Err(Error::BadSuperblock(format!(
                "directory inode {owner}: an index pointer names file block {dablk}, inside \
                 a {per}-block directory block"
            )));
        }
        Ok(dablk / per)
    }

    fn read_dir_block(
        &self,
        extents: &[Extent],
        dir_block: u64,
        owner: u64,
    ) -> Result<Option<Vec<u8>>> {
        let block_size = u64::from(self.sb.blocksize);
        let dir_block_size = self.sb.dirblocksize() as usize;
        let per = dir_block_size as u64 / block_size;
        let mut out = vec![0u8; dir_block_size];
        let mut first = None;
        for i in 0..per {
            let file_block = dir_block * per + i;
            let Some(e) = extent::lookup(extents, file_block) else {
                return Ok(None);
            };
            if e.is_unwritten() {
                return Ok(None);
            }
            let phys = e.map(file_block).expect("block inside its own extent");
            first.get_or_insert(phys);
            let at = (i * block_size) as usize;
            self.device.read_at(
                self.block_offset(phys),
                &mut out[at..at + block_size as usize],
            )?;
        }
        // Verified before anything reads it (#287). A block that is not a
        // directory block at all is left to the parser, which refuses it
        // by its magic.
        if let Some(phys) = first {
            self.verify_dir_block(&out, phys, owner)?;
        }
        Ok(Some(out))
    }

    /// Check a v5 directory block's checksum, recorded address, UUID and
    /// owner, choosing the header layout by its magic (#287).
    ///
    /// Data, block-form and free-index blocks start with
    /// `xfs_dir3_blk_hdr`; leaf and node blocks with `xfs_da3_blkinfo`.
    /// A block whose magic is neither is not checked here: nothing will
    /// take it for a directory block, because every parser refuses it by
    /// that same magic. On v4 there is no header to check.
    ///
    /// # Errors
    ///
    /// [`Error::ChecksumMismatch`] and [`Error::BlockIdentityMismatch`],
    /// as [`dir::verify_data_block`] and [`dir::verify_da_block`].
    pub(crate) fn verify_dir_block(&self, block: &[u8], fsblock: u64, owner: u64) -> Result<()> {
        use crate::format::dir::offsets::{da_blk, dir3_blk};
        use crate::format::dir::{
            XFS_DA3_NODE_MAGIC, XFS_DIR3_BLOCK_MAGIC, XFS_DIR3_DATA_MAGIC, XFS_DIR3_FREE_MAGIC,
            XFS_DIR3_LEAF1_MAGIC, XFS_DIR3_LEAFN_MAGIC,
        };
        if !self.sb.is_v5() {
            return Ok(());
        }
        let daddr = crate::alloc_btree::blkno_of_fsbno(&self.sb, fsblock);
        let data_magic = be32(block, dir3_blk::MAGIC);
        if matches!(
            data_magic,
            XFS_DIR3_BLOCK_MAGIC | XFS_DIR3_DATA_MAGIC | XFS_DIR3_FREE_MAGIC
        ) {
            return dir::verify_data_block(block, &self.sb, daddr, owner);
        }
        let da_magic = crate::endian::be16(block, da_blk::MAGIC);
        if matches!(
            da_magic,
            XFS_DIR3_LEAF1_MAGIC | XFS_DIR3_LEAFN_MAGIC | XFS_DA3_NODE_MAGIC
        ) {
            return dir::verify_da_block(block, &self.sb, daddr, owner);
        }
        Ok(())
    }

    /// Resolve an absolute path to its inode.
    ///
    /// Symbolic links are **not** followed. A caller that wants them
    /// followed should do so explicitly, so that link loops are its
    /// policy rather than a surprise from this function.
    /// Resolve a path to a [`File`], keeping the raw inode fork.
    ///
    /// This is the entry point to prefer. XFS threads the raw inode
    /// bytes through every read — an inode keeps its extents and inline
    /// data in that fork — and this walk already reads them at each
    /// component. Returning them means a caller does not read the same
    /// bytes a second time, which is what [`Self::lookup_path`] forces
    /// by handing back only the parsed inode.
    pub fn open(&self, path: &str) -> Result<File<'_>> {
        self.open_bytes(path.as_bytes())
    }

    /// [`open`] with the path given as bytes.
    ///
    /// THIS IS THE REAL ONE, and the `&str` form above is the
    /// convenience. XFS directory entry names are raw bytes and the
    /// format has no field that could say what encoding they are in, so
    /// a name is not text until somebody decides what to read it as, and
    /// this crate never decides. Components are compared byte for byte
    /// against the on-disk entry, so a name handed out by a listing
    /// always resolves when handed back (#269).
    ///
    /// [`open`]: Self::open
    pub fn open_bytes(&self, path: &[u8]) -> Result<File<'_>> {
        let (mut inode, mut raw) = self.read_inode_raw(self.sb.rootino)?;
        for component in path
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty() && *c != b".")
        {
            if component == b".." {
                return Err(Error::UnsupportedFeature(
                    "`..` in a path is not resolved by open".into(),
                ));
            }
            if !inode.is_dir() {
                return Err(Error::NotADirectory);
            }
            let next = self.lookup(&inode, &raw, component)?;
            let (i, r) = self.read_inode_raw(next.ino)?;
            inode = i;
            raw = r;
        }
        Ok(File {
            fs: self,
            inode,
            raw,
        })
    }

    /// Open by inode number, for a caller that already has one — a
    /// directory entry, or a handle being re-resolved.
    pub fn open_ino(&self, ino: u64) -> Result<File<'_>> {
        let (inode, raw) = self.read_inode_raw(ino)?;
        Ok(File {
            fs: self,
            inode,
            raw,
        })
    }

    /// The root directory as a [`File`].
    pub fn root(&self) -> Result<File<'_>> {
        self.open_ino(self.sb.rootino)
    }

    /// Resolve a path to its inode, discarding the raw fork.
    ///
    /// Prefer [`Self::open`]: this walk reads the raw bytes at every
    /// component and then throws the last one away, so any caller that
    /// goes on to read the file pays for the same inode twice.
    /// Retained because it is public API and callers that only want to
    /// test existence or read metadata do not need the fork.
    pub fn lookup_path(&self, path: &str) -> Result<Inode> {
        self.open_bytes(path.as_bytes()).map(|f| f.inode)
    }

    /// [`lookup_path`] with the path given as bytes (#269).
    ///
    /// [`lookup_path`]: Self::lookup_path
    pub fn lookup_path_bytes(&self, path: &[u8]) -> Result<Inode> {
        self.open_bytes(path).map(|f| f.inode)
    }

    /// Read a whole file by path.
    ///
    /// Went through `lookup_path` and then re-read the same inode; it
    /// now goes through [`Self::open`], which already holds the fork.
    pub fn read_path(&self, path: &str) -> Result<Vec<u8>> {
        self.open_bytes(path.as_bytes())?.read_all()
    }

    /// [`read_path`] with the path given as bytes (#269).
    ///
    /// [`read_path`]: Self::read_path
    pub fn read_path_bytes(&self, path: &[u8]) -> Result<Vec<u8>> {
        self.open_bytes(path)?.read_all()
    }

    /// List a directory by path.
    pub fn list_path(&self, path: &str) -> Result<Vec<DirEntry>> {
        self.open_bytes(path.as_bytes())?.entries()
    }

    /// [`list_path`] with the path given as bytes (#269).
    ///
    /// [`list_path`]: Self::list_path
    pub fn list_path_bytes(&self, path: &[u8]) -> Result<Vec<DirEntry>> {
        self.open_bytes(path)?.entries()
    }
}

/// A resolved file or directory, holding the raw inode fork alongside
/// the parsed inode.
///
/// # Why this exists
///
/// Every XFS read needs both. An inode keeps its extents — or, when
/// small enough, its data or directory entries — inside the raw fork,
/// so the parsed [`Inode`] alone is not enough to read anything. The
/// low-level calls therefore take `(&Inode, &[u8])`, and a caller using
/// them has to carry both values around and remember they belong
/// together.
///
/// `File` carries them for you, and removes a read while doing it:
/// [`Filesystem::open`] already fetches the fork during its path walk,
/// where [`Filesystem::lookup_path`] discarded it and left the caller
/// to fetch it again.
///
/// # Validity
///
/// A `File` is a SNAPSHOT taken at open. Nothing invalidates it, so a
/// write to the same inode through another path leaves it stale. That
/// is safe for the pattern it is built for — open, read, drop, within
/// one operation — and wrong for a handle held across writes. Re-open
/// if in doubt; it is one inode read.
///
/// The low-level `(&Inode, &[u8])` calls remain public and unchanged
/// for callers that want to manage that themselves.
pub struct File<'a> {
    fs: &'a Filesystem,
    inode: Inode,
    raw: Vec<u8>,
}

impl File<'_> {
    /// The parsed inode.
    pub fn inode(&self) -> &Inode {
        &self.inode
    }

    /// The raw inode fork, for a caller dropping to the low-level API.
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// File size in bytes. Meaningful for regular files; a directory's
    /// value is the size of its own on-disk representation.
    pub fn len(&self) -> u64 {
        self.inode.size
    }

    /// Whether the file has no bytes. Present because clippy asks for
    /// it wherever `len` exists, and it is occasionally what a caller
    /// means.
    pub fn is_empty(&self) -> bool {
        self.inode.size == 0
    }

    pub fn is_dir(&self) -> bool {
        self.inode.is_dir()
    }

    pub fn is_regular_file(&self) -> bool {
        self.inode.is_regular_file()
    }

    pub fn is_symlink(&self) -> bool {
        self.inode.is_symlink()
    }

    /// Read `buf.len()` bytes from `offset`, returning how many were
    /// filled. Short only at end of file; holes and unwritten extents
    /// read as zeros rather than stale disk contents.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.fs.read_at(&self.inode, &self.raw, offset, buf)
    }

    /// Read the whole file.
    pub fn read_all(&self) -> Result<Vec<u8>> {
        self.fs.read_file(&self.inode, &self.raw)
    }

    /// List this directory.
    pub fn entries(&self) -> Result<Vec<DirEntry>> {
        self.fs.read_dir(&self.inode, &self.raw)
    }

    /// This symlink's target, as stored — which may be relative.
    pub fn link_target(&self) -> Result<Vec<u8>> {
        self.fs.read_link(&self.inode, &self.raw)
    }

    /// Open a named entry within this directory, without re-walking
    /// from the root.
    pub fn open_child(&self, name: &[u8]) -> Result<File<'_>> {
        if !self.is_dir() {
            return Err(Error::NotADirectory);
        }
        let entry = self.fs.lookup(&self.inode, &self.raw, name)?;
        self.fs.open_ino(entry.ino)
    }
}
