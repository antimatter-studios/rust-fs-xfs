//! Deciding whether the log has anything left to replay.
//!
//! XFS records metadata changes in a circular log before applying them
//! to the structures themselves. A filesystem that was unmounted cleanly
//! has nothing outstanding there; one that was not is holding metadata
//! the log still owns, and every structure this driver reads may be a
//! version the log was about to replace.
//!
//! Presenting that as though it were current is the worst thing a
//! read-only driver can do, because there is no symptom: directories
//! parse, checksums verify, files read. The data is simply old, and the
//! caller has no way to tell. So the question this module answers is "is
//! there anything to replay", which decides what a mount does next:
//! nothing, or the replay in [`crate::log_recover`], which applies the
//! records into memory rather than to the volume.
//!
//! # How a clean log is recognised
//!
//! The log is a ring of 512-byte basic blocks. Records are written into
//! it in order, each beginning with a header carrying a magic number,
//! the filesystem's UUID, and a log sequence number: a (cycle, block)
//! pair that only ever increases, with the cycle bumped each time the
//! ring wraps.
//!
//! Unmounting cleanly writes one last record whose single operation is
//! flagged as an unmount. So the newest record in the ring says how the
//! filesystem was left: an unmount record means everything before it was
//! applied, and anything else means it was not.
//!
//! # Finding the newest record
//!
//! Every basic block in the ring begins with the cycle it was written in:
//! a record header carries it in `h_cycle`, and every other block has its
//! first word replaced by it (the displaced word is kept in the header).
//! Blocks never written carry cycle zero. So the ring reads as one run of
//! the current cycle followed by one run of the cycle before it (or of
//! zeros), and the head of the log is the one place the cycle changes.
//!
//! This finds that place the way the kernel's `xlog_find_head` does: the
//! cycles of the first and last blocks say which case the ring is in, a
//! binary search finds the change, and the window of
//! [`HEAD_WINDOW_BLOCKS`] before it is read to confirm that it holds only
//! the cycle it should. The newest record is then the last header in that
//! window, and it has to end exactly at the head.
//!
//! It used to scan the whole ring for record headers and take the greatest
//! sequence number, on the reasoning that this needs only to know which
//! record is last. Every mount paid for that. It was 179 MiB on the volume
//! #251 measured, read twice by a read-only mount. The scan is still here,
//! and it is still the answer whenever the search cannot establish one:
//! a log whose first block was never written, cycles that are not the
//! shape described above, a window holding a block of the wrong cycle, or
//! a last record that does not end at the head. Each of those falls back
//! to the scan rather than trusting a guess, so a log that is not what the
//! kernel writes costs what it always did and answers as it always did.

use crate::endian::{be32, be64, uuid_at};
use crate::error::{Error, Result};
use crate::superblock::Superblock;
use fs_core::BlockRead;

/// A log basic block. Defined once in [`crate::format::log_items`],
/// with the rest of the log's layout.
pub use crate::format::log_items::BBSIZE;

/// `XLOG_HEADER_MAGIC_NUM`, at the start of every log record header.
pub const XLOG_HEADER_MAGIC: u32 = 0xFEED_BABE;

/// `h_fmt` values — the byte order the record's **item payloads** are in.
///
/// The record header itself is big-endian like the rest of the
/// filesystem, so anyone can find the log head. The items inside it are
/// memory images written in the byte order of whichever machine wrote
/// them, and this field is how a reader finds out which.
///
/// It matters when a disk moves between architectures. A cleanly
/// unmounted filesystem carries nothing to replay, so it travels
/// freely; a dirty one holds items that only a machine of matching
/// endianness can interpret. Replaying them byte-reversed would write
/// plausible nonsense into metadata, so the correct response to a
/// mismatch is to refuse.
pub mod format {
    /// Not recorded — written by something that did not set the field.
    pub const UNKNOWN: u32 = 0;
    /// Little-endian Linux, which is x86-64 and every ARM this driver
    /// is likely to meet.
    pub const LINUX_LE: u32 = 1;
    /// Big-endian Linux, such as s390x.
    pub const LINUX_BE: u32 = 2;
    /// Big-endian IRIX, where XFS started.
    pub const IRIX_BE: u32 = 3;

    /// The value a record written on this machine would carry.
    pub const fn native() -> u32 {
        if cfg!(target_endian = "little") {
            LINUX_LE
        } else {
            LINUX_BE
        }
    }
}

/// `XLOG_UNMOUNT_TRANS` — the operation flag that marks the record a
/// clean unmount writes as its last act.
const XLOG_UNMOUNT_TRANS: u8 = 0x20;

/// `XLOG_VERSION_2`, in `h_version`. Version 2 records may have headers
/// spanning more than one basic block.
const XLOG_VERSION_2: u32 = 2;

/// `XLOG_HEADER_CYCLE_SIZE` — how much log a single header block
/// describes, and so the divisor for a multi-block header.
pub(crate) const XLOG_HEADER_CYCLE_SIZE: u32 = 32 * 1024;

/// Byte offsets within `xlog_rec_header_t`.
///
/// The fields between the ones this module reads are named too, even
/// where nothing consults them: an offset can only be checked against
/// the format documentation when its neighbours are there to be counted
/// off against, and `h_lsn` at 16 is only obviously right if `h_cycle`,
/// `h_version` and `h_len` are visible above it.
#[allow(dead_code)]
mod offsets {
    pub const MAGICNO: usize = 0;
    pub const CYCLE: usize = 4;
    pub const VERSION: usize = 8;
    pub const LEN: usize = 12;
    pub const LSN: usize = 16;
    pub const NUM_LOGOPS: usize = 40;
    /// `h_fmt` — the byte order this record's item payloads are in.
    pub const FMT: usize = 300;
    /// `h_crc` — CRC32C over the header struct and the record's data,
    /// stored little-endian like every other XFS checksum.
    pub const CRC: usize = 32;
    pub const FS_UUID: usize = 304;
    pub const SIZE: usize = 320;
}

/// Byte offsets within `xlog_op_header_t`, which follows the record's
/// header blocks.
mod op_offsets {
    pub const FLAGS: usize = 9;
}

/// `sizeof(xlog_rec_header)` — the header's fields, padded to the 8-byte
/// alignment its `u64` members impose.
///
/// This is **not** the 512 bytes the header occupies on disk. The header
/// sits alone in a basic block and the remaining 184 bytes are padding;
/// the checksum covers only the struct. Getting this wrong is invisible
/// in every other use of the header and fatal to the checksum, which is
/// why it is named here rather than written as a literal at its one use.
pub const XLOG_REC_HEADER_SIZE: usize = 328;

/// How much of the log to read at a time while scanning.
const SCAN_CHUNK: usize = 1 << 20;

/// The checksum a log record should carry.
///
/// `header` is the record's basic block and `data` the `h_len` bytes
/// that follow it, **as they are written** — with the cycle stamp
/// applied, since the checksum is taken after packing rather than
/// before. The stored `h_crc` is treated as zero, the convention every
/// self-describing XFS structure uses.
///
/// # How this was established
///
/// Not from documentation, and not by guessing spans — ten candidate
/// layouts were tried against real records and all ten were wrong.
///
/// It came from a pair of filesystems built identically except for one
/// byte of file data. CRC32C is affine, so for two inputs of equal
/// length `crc(A) ^ crc(B)` depends only on where they differ; any
/// unknown seed or final xor cancels. One record in that pair differed
/// only in `h_cycle_data[0]`, and the single span length reproducing its
/// checksum difference was 840 — which is 328 + `h_len`, and 328 is the
/// header struct rather than the 512-byte block it lives in.
///
/// Verified against all 24 checksummed records across four filesystems
/// the kernel wrote.
///
/// `header` includes every basic block reserved by the record's `h_size`.
/// Version-2 payloads larger than 32 KiB also checksum the 260-byte
/// extended cycle-data structs needed by the payload length.
/// See Linux v6.1 `fs/xfs/xfs_log.c::xlog_cksum` and
/// `fs/xfs/libxfs/xfs_log_format.h::xlog_rec_ext_header`.
///
/// # Panics
/// If `header` omits checksum fields or required extended headers.
pub fn record_checksum(header: &[u8], data: &[u8]) -> u32 {
    let mut buf = header[..XLOG_REC_HEADER_SIZE.min(header.len())].to_vec();
    buf[offsets::CRC..offsets::CRC + 4].copy_from_slice(&[0, 0, 0, 0]);
    // Linux v6.1 xlog_cksum covers each additional cycle-data struct
    // needed by h_len, not every header reserved by h_size. Its extended
    // struct is a 4-byte cycle plus 64 saved words: 260 bytes, not 328.
    if be32(header, offsets::VERSION) & XLOG_VERSION_2 != 0 {
        for block in 1..data.len().div_ceil(XLOG_HEADER_CYCLE_SIZE as usize) {
            let start = block * BBSIZE;
            buf.extend_from_slice(&header[start..start + 260]);
        }
    }
    buf.extend_from_slice(data);
    crc32c::crc32c(&buf)
}

/// What the log says about how the filesystem was left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogState {
    /// Never written to — a log as `mkfs.xfs` leaves it.
    Empty,
    /// The newest record is an unmount record: nothing to replay.
    CleanlyUnmounted,
    /// The newest record is not an unmount record, so the log holds
    /// changes that were never applied to the filesystem.
    NeedsReplay,
}

/// One record header found in the ring.
pub(crate) struct Record {
    /// Basic-block offset from the start of the log.
    pub(crate) bb: u64,
    /// `h_lsn`, which orders records: cycle in the high half, block in
    /// the low. Comparing it as one `u64` therefore orders by cycle
    /// first, which is exactly the intended ordering.
    pub(crate) lsn: u64,
    pub(crate) num_logops: u32,
    /// `h_len` — payload bytes following the header blocks.
    pub(crate) len: u32,
    /// Basic blocks this record's header occupies before its data.
    pub(crate) header_blocks: u64,
    /// The record's header block, kept so its format field can be
    /// checked once the newest record is known.
    pub(crate) header: Vec<u8>,
}

/// Read the log and report whether anything in it is outstanding.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] when the log is on a separate device,
/// which this driver has no handle for — its state cannot be
/// established, and assuming it is clean would be a guess in the one
/// direction that loses data silently.
pub fn inspect(device: &dyn BlockRead, sb: &Superblock) -> Result<LogState> {
    if !sb.has_internal_log() {
        return Err(Error::UnsupportedFeature(
            "the log is on a separate device, so whether it needs replaying cannot be \
             established from this one"
                .into(),
        ));
    }

    let (log_start, log_bytes) = extent_in_device(device, sb)?;

    let Some(newest) = scan_for_newest_record(device, sb, log_start, log_bytes)? else {
        // No record anywhere in the ring. A log that has never been
        // written holds zeros, which is what mkfs leaves and what a
        // filesystem that has never been mounted still has.
        return Ok(LogState::Empty);
    };

    // A clean unmount writes a record holding exactly one operation, and
    // that operation carries the unmount flag. Both halves matter: a
    // record with more operations is ordinary work, whatever its first
    // operation happens to be flagged as.
    // A record we cannot interpret must not be treated as clean. The
    // header is big-endian so it reads anywhere, but the items inside
    // are memory images in the byte order of whatever wrote them, and
    // replaying those reversed would write plausible nonsense into
    // metadata. A cleanly unmounted volume moves between architectures
    // freely because it has nothing to replay; a dirty one does not.
    let fmt = be32(&newest.header, offsets::FMT);
    if fmt != format::native() {
        return Err(Error::UnsupportedFeature(format!(
            "the log was written in format {fmt}, and this machine writes {}; a log \
             holding unapplied records can only be read by a machine of matching byte \
             order",
            format::native()
        )));
    }

    if newest.num_logops != 1 {
        return Ok(LogState::NeedsReplay);
    }

    let op_at = log_start + (newest.bb + newest.header_blocks) * BBSIZE as u64;
    if op_at + BBSIZE as u64 > log_start + log_bytes {
        // The operation would fall outside the ring. Rather than wrap
        // and guess, treat it as needing replay: the conservative answer
        // is the one that refuses.
        return Ok(LogState::NeedsReplay);
    }
    let mut op = vec![0u8; BBSIZE];
    device.read_at(op_at, &mut op)?;

    if op[op_offsets::FLAGS] & XLOG_UNMOUNT_TRANS != 0 {
        Ok(LogState::CleanlyUnmounted)
    } else {
        Ok(LogState::NeedsReplay)
    }
}

/// Where the log lives on the device, as (byte offset, byte length).
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] for an external log, whose blocks this
/// driver has no handle for, and [`Error::BadSuperblock`] for a length
/// of zero, which no filesystem has.
pub(crate) fn extent(sb: &Superblock) -> Result<(u64, u64)> {
    if !sb.has_internal_log() {
        return Err(Error::UnsupportedFeature(
            "the log is on a separate device, so this driver cannot address it".into(),
        ));
    }
    let bytes = u64::from(sb.logblocks) * u64::from(sb.blocksize);
    if bytes == 0 {
        return Err(Error::BadSuperblock(
            "superblock places an internal log of zero length".into(),
        ));
    }
    Ok((sb.fsblock_offset(sb.logstart), bytes))
}

/// [`extent`], checked against what the backing device actually holds.
///
/// The superblock's `logblocks` is untrusted and bounded only by the
/// claimed allocation-group geometry, so a tiny image could otherwise
/// make the log scanner and replayer walk a range far past the end of the
/// device, or size allocations from it.
pub(crate) fn extent_in_device(device: &dyn BlockRead, sb: &Superblock) -> Result<(u64, u64)> {
    let (start, bytes) = extent(sb)?;
    let end = start.checked_add(bytes).ok_or_else(|| {
        Error::BadSuperblock(format!(
            "the internal log at byte {start} of {bytes} bytes overflows the byte address space"
        ))
    })?;
    let have = device.size_bytes();
    if end > have {
        return Err(Error::BadSuperblock(format!(
            "the internal log runs from byte {start} to {end}, past the {have}-byte device"
        )));
    }
    Ok((start, bytes))
}

/// Where the next record would go, and what it has to say about the one
/// before it.
///
/// The log is a ring, and a record's position in it is not recorded
/// anywhere: it is worked out from the newest record's own start, header
/// length and payload length. That makes this the counterpart of
/// [`inspect`] — the same scan, reporting where writing may continue
/// rather than what the last writer left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// Basic block within the log at which the next record starts.
    pub block: u32,
    /// Cycle the next record belongs to. It increments each time the
    /// head passes the end of the ring, which is what lets a reader
    /// order records that sit at lower addresses but were written
    /// later.
    pub cycle: u32,
    /// Where the newest record starts, for the next one's
    /// `h_prev_block`, or `u32::MAX` when the log holds no records.
    pub prev_block: u32,
    /// Basic blocks between [`Head::block`] and the end of the ring.
    ///
    /// A record may not straddle the wrap, so this — not the log's total
    /// free space — is what a record has to fit inside.
    pub free_blocks: u32,
    /// The in-core log buffer size every record repeats in `h_size`. A
    /// record's payload may not exceed it, less the header block.
    pub iclog_size: u32,
}

/// The `h_size` to assume for a log nothing has ever written to.
///
/// The kernel's default, and the only value that can be right when
/// there is no existing record to read one from. `mkfs` leaves the log
/// zeroed, so this case is a filesystem being written to for the first
/// time.
const DEFAULT_ICLOG_SIZE: u32 = 32 * 1024;

/// Whether an `h_size` is one this log can carry.
///
/// THE INVARIANT LIVES HERE SO THAT BOTH PATHS SHARE IT. `head` reaches
/// its answer two ways -- read off the newest record, or defaulted for a
/// log nothing has written to -- and the bound was applied only to the
/// first. The second returned [`DEFAULT_ICLOG_SIZE`] unchecked, and
/// `log_write::append_at` stamps whatever `head` returns into the record
/// it writes, so on a log smaller than 32 KiB the driver wrote a record
/// that this very function then refused. First journalled write fine,
/// every one after it permanently broken, against a record the driver
/// put there itself.
///
/// The three conditions are the kernel's own: the in-core buffer size is
/// a power of two, at least one basic block, and cannot exceed the log
/// it lives in.
fn iclog_size_fits(iclog_size: u32, log_bytes: u64) -> bool {
    iclog_size.is_power_of_two()
        && u64::from(iclog_size) >= BBSIZE as u64
        && u64::from(iclog_size) <= log_bytes
}

/// The `h_size` to write into the first record of a log nothing has
/// written to yet.
///
/// [`DEFAULT_ICLOG_SIZE`] is the kernel's default and the right answer
/// for every log big enough to hold it. It is the wrong answer for a
/// log smaller than itself, and clamping is what makes the value satisfy
/// [`iclog_size_fits`] -- the same bound the record path enforces --
/// rather than merely being unchecked.
///
/// It is a clamp rather than a refusal because the geometry is legal:
/// `Superblock::validate` puts no floor on `sb_logblocks` beyond fitting
/// inside its AG, so `logblocks=1, blocksize=4096` is a 4096-byte log
/// that parses cleanly. Refusing it would turn a working read-only mount
/// into a failure over a log the driver could have written correctly.
///
/// ROUNDED DOWN TO A POWER OF TWO, because a log's size is not required
/// to be one: a 3-block 4 KiB-block log is 12288 bytes, and 12288 is not
/// a value `h_size` may take.
///
/// # Errors
///
/// [`Error::BadSuperblock`] for a log too small to hold one basic block.
/// That is **not reachable through [`Superblock::parse`]** today --
/// `validate` bounds `blocksize` to 512..=65536 and [`extent`] refuses a
/// zero-length log, so `log_bytes` is at least 512 -- and it is here
/// because this function takes a byte count rather than a superblock,
/// and returning 0 would hand `log_write::max_payload` a value it would
/// have to refuse later and less clearly. Witnessed directly by
/// `tests::a_log_too_small_for_one_basic_block_has_no_usable_buffer_size`
/// rather than left as a branch nothing exercises.
fn default_iclog_size(log_bytes: u64) -> Result<u32> {
    let capped = u64::from(DEFAULT_ICLOG_SIZE).min(log_bytes);
    // `capped` is at most `DEFAULT_ICLOG_SIZE`, so the floor fits a u32.
    let floor = if capped == 0 {
        0
    } else {
        1u64 << (u64::BITS - 1 - capped.leading_zeros())
    };
    let size = floor as u32;
    if !iclog_size_fits(size, log_bytes) {
        return Err(Error::BadSuperblock(format!(
            "the log is {log_bytes} bytes, which cannot hold an in-core buffer of even \
             the {BBSIZE} bytes one basic block requires"
        )));
    }
    Ok(size)
}

/// Find where the next record may be written.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] for an external log and
/// [`Error::BadSuperblock`] for a log of zero length, as [`inspect`],
/// plus [`Error::CorruptLog`] if the newest record claims to end beyond
/// the ring — which is not a head this driver will guess its way past.
pub fn head(device: &dyn BlockRead, sb: &Superblock) -> Result<Head> {
    let (log_start, log_bytes) = extent_in_device(device, sb)?;
    let total = (log_bytes / BBSIZE as u64) as u32;

    let Some(newest) = scan_for_newest_record(device, sb, log_start, log_bytes)? else {
        return Ok(Head {
            block: 0,
            cycle: 1,
            prev_block: u32::MAX,
            free_blocks: total,
            // NOT `DEFAULT_ICLOG_SIZE` DIRECTLY. This value is stamped
            // into the record `append_at` writes, and the bound below
            // is what reads it back -- see `default_iclog_size`.
            iclog_size: default_iclog_size(log_bytes)?,
        });
    };

    let cycle = (newest.lsn >> 32) as u32;

    // H_SIZE IS BOUNDED HERE BECAUSE EVERY LATER USE ASSUMES IT ALREADY
    // WAS.
    //
    // Every other field this function reads off the newest record is
    // checked — the ring bound below, and the refusals in `inspect` —
    // and this one was not, while being the sole bound on how large a
    // checkpoint may be. `log_write::append_at` computes
    // `iclog_size - BBSIZE` from it, which underflows for anything below
    // one basic block: in debug that panics, and in release, which is
    // what CI runs and what ships, `0usize.wrapping_sub(512)` is
    // `usize::MAX - 511` and the size guard admits everything.
    //
    // A zero here is not exotic. A partially written record, a log left
    // behind by another filesystem, or a deliberately malformed image
    // all produce one.
    //
    // The three conditions are the kernel's own, and they live in
    // `iclog_size_fits` because the empty-log path above has to satisfy
    // the same bound rather than route around it.
    let iclog_size = be32(&newest.header, offsets::SIZE);
    if !iclog_size_fits(iclog_size, log_bytes) {
        return Err(Error::CorruptLog(format!(
            "the newest log record says its in-core buffers are {iclog_size} bytes, which              is not a power of two between {BBSIZE} and the log's own {log_bytes}"
        )));
    }

    let data_blocks = u64::from(newest.len).div_ceil(BBSIZE as u64);
    let next = newest.bb + newest.header_blocks + data_blocks;

    if next > u64::from(total) {
        return Err(Error::CorruptLog(format!(
            "the newest log record starts at block {} and claims {} header blocks and \
             {} bytes, which ends past the {total}-block ring",
            newest.bb, newest.header_blocks, newest.len
        )));
    }

    // Exactly at the end is a wrap, not an overrun: the next record
    // starts over at zero, in the following cycle. That increment is the
    // whole mechanism by which a reader tells a fresh record at block 0
    // from the stale one it overwrote.
    if next == u64::from(total) {
        // A wrap increments the cycle, and the increment has to be able
        // to happen. `cycle` comes off the disk, so a log whose newest
        // record carries `0xFFFF_FFFF` panicked here in debug and wrapped
        // to cycle 0 in release — and cycle 0 is the value that means
        // "not a record at all", so every record written afterwards
        // would have been invisible to a reader.
        let Some(next_cycle) = cycle.checked_add(1) else {
            return Err(Error::CorruptLog(format!(
                "the newest log record is in cycle {cycle}, and the next record would wrap                  to a cycle this log cannot express"
            )));
        };
        return Ok(Head {
            block: 0,
            cycle: next_cycle,
            prev_block: newest.bb as u32,
            free_blocks: total,
            iclog_size,
        });
    }

    Ok(Head {
        block: next as u32,
        cycle,
        prev_block: newest.bb as u32,
        free_blocks: total - next as u32,
        iclog_size,
    })
}

/// The record with the greatest sequence number in the ring, or `None`
/// if it holds no records at all.
///
/// Found by the cycle search in [`newest_record_by_cycle`] where that can
/// establish an answer, and by reading the whole ring where it cannot. See
/// the module documentation.
pub(crate) fn scan_for_newest_record(
    device: &dyn BlockRead,
    sb: &Superblock,
    log_start: u64,
    log_bytes: u64,
) -> Result<Option<Record>> {
    if let Some(found) = newest_record_by_cycle(device, sb, log_start, log_bytes)? {
        return Ok(Some(found));
    }
    scan_whole_ring(device, sb, log_start, log_bytes)
}

/// How far back from the head the cycle search confirms the ring, in basic
/// blocks: the kernel's `XLOG_TOTAL_REC_SHIFT`, eight in-core logs of the
/// largest record size, 256 KiB. That is 2 MiB.
///
/// The kernel writes up to eight in-core logs at once, and they can land
/// out of order. So a crash can leave a block of the previous cycle a
/// little before the point where the cycle appears to change. A window
/// that contains such a block is not a head this module will trust, and
/// the whole ring is scanned instead. The window is also where the last
/// record header is looked for, and a record is at most 256 KiB.
pub const HEAD_WINDOW_BLOCKS: u64 = (8 * 256 * 1024 / BBSIZE) as u64;

/// The cycle a basic block was written in.
///
/// A record header carries it in `h_cycle`, since its first word is the
/// magic number. Every other block has its first word replaced by it.
fn cycle_of(block: &[u8]) -> u32 {
    if be32(block, offsets::MAGICNO) == XLOG_HEADER_MAGIC {
        be32(block, offsets::CYCLE)
    } else {
        be32(block, 0)
    }
}

/// The newest record, found from the cycle numbers rather than by reading
/// the whole ring. It returns `None` whenever the log does not have the
/// shape the search relies on, and the caller then scans the ring.
///
/// Never returns "the log is empty". A log whose first block carries cycle
/// zero goes to the scan, which is the only thing that can say no header
/// is anywhere in it.
fn newest_record_by_cycle(
    device: &dyn BlockRead,
    sb: &Superblock,
    log_start: u64,
    log_bytes: u64,
) -> Result<Option<Record>> {
    let total = log_bytes / BBSIZE as u64;
    if total < 2 {
        return Ok(None);
    }
    let mut one = vec![0u8; BBSIZE];
    let mut cycle_at = |bb: u64| -> Result<u32> {
        device.read_at(log_start + bb * BBSIZE as u64, &mut one)?;
        Ok(cycle_of(&one))
    };

    let first = cycle_at(0)?;
    if first == 0 {
        return Ok(None);
    }
    let last = cycle_at(total - 1)?;

    // WHERE THE CYCLE CHANGES, and what the blocks before the window's
    // start (if the window wraps) must carry.
    //
    // - `last == first`: the whole ring is one cycle, and the head is at
    //   its end. The next record starts over at block 0.
    // - `last == 0`: the ring has not wrapped yet. The head is the first
    //   block never written.
    // - `last == first - 1`: it has wrapped. The head is the first block
    //   still carrying the previous cycle.
    //
    // Anything else is not a ring the kernel wrote.
    let (head, older) = if last == first {
        (total, None)
    } else if last == 0 || first.checked_sub(1) == Some(last) {
        // Binary search between a block known to be `first` and one known
        // to be `last`. A block that is neither is not this shape.
        let (mut lo, mut hi) = (0u64, total - 1);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let c = cycle_at(mid)?;
            if c == last {
                hi = mid;
            } else if c == first {
                lo = mid;
            } else {
                return Ok(None);
            }
        }
        (hi, (last != 0).then_some(last))
    } else {
        return Ok(None);
    };

    // THE WINDOW BEFORE THE HEAD, in the order it was written. When the
    // head is nearer the start than the window is long and the ring has
    // wrapped, the window continues from the end of the ring, and those
    // blocks belong to the previous cycle.
    let window = HEAD_WINDOW_BLOCKS.min(total);
    let mut blocks: Vec<(u64, u32, Vec<u8>)> = Vec::new();
    let mut read_run = |from: u64, count: u64, expect: u32| -> Result<bool> {
        let mut buf = vec![0u8; (count as usize) * BBSIZE];
        device.read_at(log_start + from * BBSIZE as u64, &mut buf)?;
        for (i, block) in buf.chunks_exact(BBSIZE).enumerate() {
            if cycle_of(block) != expect {
                return Ok(false);
            }
            blocks.push((from + i as u64, expect, block.to_vec()));
        }
        Ok(true)
    };
    if head < window {
        if let Some(older) = older {
            let wrapped = window - head;
            if !read_run(total - wrapped, wrapped, older)? {
                return Ok(None);
            }
        }
        if !read_run(0, head, first)? {
            return Ok(None);
        }
    } else if !read_run(head - window, window, first)? {
        return Ok(None);
    }

    // THE LAST RECORD HEADER BEFORE THE HEAD, which has to end exactly at
    // it. One that ends short or long means a record the head search does
    // not account for, and the scan decides instead.
    let Some((bb, _, header)) = blocks.iter().rev().find(|(_, _, b)| {
        be32(b, offsets::MAGICNO) == XLOG_HEADER_MAGIC && uuid_at(b, offsets::FS_UUID) == sb.uuid
    }) else {
        return Ok(None);
    };
    let header_blocks = header_blocks(header);
    let len = be32(header, offsets::LEN);
    let mut end = bb + header_blocks + u64::from(len).div_ceil(BBSIZE as u64);
    if end > total {
        end -= total;
    }
    if end != head {
        return Ok(None);
    }
    Ok(Some(Record {
        bb: *bb,
        lsn: be64(header, offsets::LSN),
        num_logops: be32(header, offsets::NUM_LOGOPS),
        len,
        header_blocks,
        header: header.clone(),
    }))
}

/// Walk the ring and return the record with the greatest sequence
/// number, or `None` if it holds no records at all.
fn scan_whole_ring(
    device: &dyn BlockRead,
    sb: &Superblock,
    log_start: u64,
    log_bytes: u64,
) -> Result<Option<Record>> {
    let mut newest: Option<Record> = None;
    let mut at = 0u64;
    let mut buf = vec![0u8; SCAN_CHUNK];

    while at < log_bytes {
        let want = SCAN_CHUNK.min((log_bytes - at) as usize);
        let chunk = &mut buf[..want];
        device.read_at(log_start + at, chunk)?;

        for (i, block) in chunk.chunks_exact(BBSIZE).enumerate() {
            if be32(block, offsets::MAGICNO) != XLOG_HEADER_MAGIC {
                continue;
            }
            // The magic alone is four bytes of a pattern that could
            // appear in a stale block the log has not yet overwritten.
            // The filesystem UUID makes a false match implausible.
            if uuid_at(block, offsets::FS_UUID) != sb.uuid {
                continue;
            }

            let bb = at / BBSIZE as u64 + i as u64;
            let lsn = be64(block, offsets::LSN);
            if newest.as_ref().is_some_and(|n| n.lsn >= lsn) {
                continue;
            }
            newest = Some(Record {
                bb,
                lsn,
                num_logops: be32(block, offsets::NUM_LOGOPS),
                len: be32(block, offsets::LEN),
                header_blocks: header_blocks(block),
                header: block.to_vec(),
            });
        }
        at += want as u64;
    }
    Ok(newest)
}

/// How many basic blocks this record's header occupies.
///
/// Version 1 records always use one. Version 2 records may describe more
/// log than a single header block can carry cycle data for, and then
/// spill into further blocks.
pub(crate) fn header_blocks(header: &[u8]) -> u64 {
    let version = be32(header, offsets::VERSION);
    if version & XLOG_VERSION_2 == 0 {
        return 1;
    }
    let size = be32(header, offsets::SIZE);
    if size <= XLOG_HEADER_CYCLE_SIZE {
        return 1;
    }
    u64::from(size.div_ceil(XLOG_HEADER_CYCLE_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // In memory on purpose: about 80 KiB, a superblock's worth of space
    // before a sixteen-block log and the log itself, never a volume.
    /// A device backed by a byte vector, so a log can be built exactly.
    struct MemDev(Mutex<Vec<u8>>);

    impl BlockRead for MemDev {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            let b = self.0.lock().unwrap();
            let start = offset as usize;
            let end = start + buf.len();
            assert!(end <= b.len(), "read past the end of the device");
            buf.copy_from_slice(&b[start..end]);
            Ok(())
        }
        fn size_bytes(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
    }

    const BLOCKSIZE: u32 = 4096;
    const LOGSTART_FSB: u64 = 4;
    const LOGBLOCKS: u32 = 16;
    const UUID: [u8; 16] = [0xAB; 16];

    /// A superblock whose only job is to place the log. Built by hand
    /// rather than through `Superblock::parse` so the geometry under
    /// test is stated outright.
    fn sb() -> Superblock {
        sb_with_logblocks(LOGBLOCKS)
    }

    /// The same superblock with the log sized explicitly, so a log
    /// smaller than `DEFAULT_ICLOG_SIZE` can be built. `logblocks` is
    /// the only field that moves; everything else is `sb`'s.
    fn sb_with_logblocks(logblocks: u32) -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&crate::superblock::XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&BLOCKSIZE.to_be_bytes());
        b[8..16].copy_from_slice(&4096u64.to_be_bytes()); // dblocks
        b[32..48].copy_from_slice(&UUID);
        b[48..56].copy_from_slice(&LOGSTART_FSB.to_be_bytes());
        b[56..64].copy_from_slice(&128u64.to_be_bytes()); // rootino
        b[84..88].copy_from_slice(&1024u32.to_be_bytes()); // agblocks
        b[88..92].copy_from_slice(&4u32.to_be_bytes()); // agcount
        b[96..100].copy_from_slice(&logblocks.to_be_bytes());
        b[100..102]
            .copy_from_slice(&(5u16 | crate::superblock::version_flags::MOREBITSBIT).to_be_bytes());
        b[102..104].copy_from_slice(&512u16.to_be_bytes()); // sectsize
        b[104..106].copy_from_slice(&512u16.to_be_bytes()); // inodesize
        b[106..108].copy_from_slice(&8u16.to_be_bytes()); // inopblock
        b[120] = 12; // blocklog
        b[121] = 9; // sectlog
        b[122] = 9; // inodelog
        b[123] = 3; // inopblog
        b[124] = 10; // agblklog
        let crc = crate::superblock::crc32c_with_zeroed_crc(&b, 224);
        b[224..228].copy_from_slice(&crc.to_le_bytes());
        Superblock::parse(&b).expect("superblock")
    }

    /// A device large enough to hold the log where the superblock says.
    fn device(sb: &Superblock) -> (MemDev, u64) {
        let log_at = sb.fsblock_offset(sb.logstart);
        let len = log_at + u64::from(sb.logblocks) * u64::from(sb.blocksize);
        (MemDev(Mutex::new(vec![0u8; len as usize])), log_at)
    }

    /// Write a record header into basic block `bb` of the log.
    fn put_record(dev: &MemDev, log_at: u64, bb: u64, cycle: u32, block: u32, num_logops: u32) {
        put_record_with_size(
            dev,
            log_at,
            bb,
            cycle,
            block,
            num_logops,
            XLOG_HEADER_CYCLE_SIZE,
        );
    }

    /// The same, with `h_size` stated rather than defaulted -- so a test
    /// can write back exactly what `head` offered and read it again.
    #[allow(clippy::too_many_arguments)]
    fn put_record_with_size(
        dev: &MemDev,
        log_at: u64,
        bb: u64,
        cycle: u32,
        block: u32,
        num_logops: u32,
        iclog_size: u32,
    ) {
        let mut b = dev.0.lock().unwrap();
        let at = (log_at + bb * BBSIZE as u64) as usize;
        let h = &mut b[at..at + BBSIZE];
        h[offsets::MAGICNO..offsets::MAGICNO + 4].copy_from_slice(&XLOG_HEADER_MAGIC.to_be_bytes());
        h[offsets::CYCLE..offsets::CYCLE + 4].copy_from_slice(&cycle.to_be_bytes());
        h[offsets::VERSION..offsets::VERSION + 4].copy_from_slice(&XLOG_VERSION_2.to_be_bytes());
        h[offsets::LEN..offsets::LEN + 4].copy_from_slice(&512u32.to_be_bytes());
        // h_lsn packs the cycle above the block, so ordering by the
        // whole u64 orders by cycle first.
        let lsn = (u64::from(cycle) << 32) | u64::from(block);
        h[offsets::LSN..offsets::LSN + 8].copy_from_slice(&lsn.to_be_bytes());
        h[offsets::NUM_LOGOPS..offsets::NUM_LOGOPS + 4].copy_from_slice(&num_logops.to_be_bytes());
        h[offsets::FS_UUID..offsets::FS_UUID + 16].copy_from_slice(&UUID);
        h[offsets::SIZE..offsets::SIZE + 4].copy_from_slice(&iclog_size.to_be_bytes());
        h[offsets::FMT..offsets::FMT + 4].copy_from_slice(&format::native().to_be_bytes());
    }

    /// Set the operation flags of the record whose header is at `bb`.
    fn put_op_flags(dev: &MemDev, log_at: u64, bb: u64, flags: u8) {
        let mut b = dev.0.lock().unwrap();
        let at = (log_at + (bb + 1) * BBSIZE as u64) as usize;
        b[at + op_offsets::FLAGS] = flags;
    }

    /// Total basic blocks in the test log, so the wrap arithmetic below
    /// is checkable rather than asserted against a number.
    const RING_BLOCKS: u32 = LOGBLOCKS * BLOCKSIZE / BBSIZE as u32;

    /// Overwrite a record's `h_len`, to place its end precisely.
    fn set_len(dev: &MemDev, log_at: u64, bb: u64, len: u32) {
        let mut b = dev.0.lock().unwrap();
        let at = (log_at + bb * BBSIZE as u64) as usize;
        b[at + offsets::LEN..at + offsets::LEN + 4].copy_from_slice(&len.to_be_bytes());
    }

    /// Overwrite a record's `h_size`, the in-core buffer size a mount
    /// declares and every later bound is taken from.
    fn set_h_size(dev: &MemDev, log_at: u64, bb: u64, size: u32) {
        let mut b = dev.0.lock().unwrap();
        let at = (log_at + bb * BBSIZE as u64) as usize;
        b[at + offsets::SIZE..at + offsets::SIZE + 4].copy_from_slice(&size.to_be_bytes());
    }

    /// Overwrite a record's cycle, in both `h_cycle` and `h_lsn`, so the
    /// record remains self-consistent.
    fn set_cycle(dev: &MemDev, log_at: u64, bb: u64, cycle: u32, block: u32) {
        let mut b = dev.0.lock().unwrap();
        let at = (log_at + bb * BBSIZE as u64) as usize;
        b[at + offsets::CYCLE..at + offsets::CYCLE + 4].copy_from_slice(&cycle.to_be_bytes());
        let lsn = (u64::from(cycle) << 32) | u64::from(block);
        b[at + offsets::LSN..at + offsets::LSN + 8].copy_from_slice(&lsn.to_be_bytes());
    }

    /// `h_size` is the sole bound on how large a checkpoint may be, and
    /// it comes off the disk. Anything below one basic block made
    /// `log_write::append_at` compute `iclog_size - BBSIZE` as
    /// `usize::MAX - 511` in a release build, which is the profile CI
    /// runs and the profile that ships — so the size guard admitted
    /// every payload there is.
    #[test]
    fn an_h_size_below_a_basic_block_is_refused() {
        for size in [0u32, 1, 256, 511] {
            let sb = sb();
            let (dev, log_at) = device(&sb);
            put_record(&dev, log_at, 0, 1, 0, 1);
            set_h_size(&dev, log_at, 0, size);
            let err = head(&dev, &sb).expect_err("h_size {size} must be refused");
            assert!(
                matches!(err, Error::CorruptLog(_)),
                "h_size {size} gave {err:?}"
            );
        }
    }

    /// The kernel's in-core buffer size is a power of two. A value that
    /// is not tells us the field was not written by a mount.
    #[test]
    fn an_h_size_that_is_not_a_power_of_two_is_refused() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        set_h_size(&dev, log_at, 0, 1536);
        let err = head(&dev, &sb).expect_err("1536 is not a power of two");
        assert!(matches!(err, Error::CorruptLog(_)), "got {err:?}");
    }

    /// And it cannot be larger than the log it lives in.
    #[test]
    fn an_h_size_larger_than_the_log_is_refused() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        let log_bytes = u64::from(sb.logblocks) * u64::from(sb.blocksize);
        put_record(&dev, log_at, 0, 1, 0, 1);
        set_h_size(&dev, log_at, 0, (log_bytes * 2) as u32);
        let err = head(&dev, &sb).expect_err("larger than the log");
        assert!(matches!(err, Error::CorruptLog(_)), "got {err:?}");
    }

    /// A wrap increments the cycle. From the last cycle a `u32` can
    /// express that panicked in debug and wrapped to cycle 0 in release
    /// — and cycle 0 means "not a record at all", so every record
    /// written afterwards would have been invisible to a reader.
    #[test]
    fn a_wrap_out_of_the_last_cycle_is_refused_rather_than_wrapping_to_zero() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        // One record whose payload runs exactly to the end of the ring,
        // so the next record would wrap and the cycle would increment.
        put_record(&dev, log_at, 0, u32::MAX, 0, 1);
        set_cycle(&dev, log_at, 0, u32::MAX, 0);
        set_len(&dev, log_at, 0, (RING_BLOCKS - 1) * BBSIZE as u32);
        let err = head(&dev, &sb).expect_err("the cycle cannot be incremented");
        assert!(matches!(err, Error::CorruptLog(_)), "got {err:?}");
    }

    /// The control: the ordinary `h_size` the rest of these tests use is
    /// still accepted, so none of the above can be satisfied by refusing
    /// every log.
    #[test]
    fn an_ordinary_h_size_is_accepted() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        let h = head(&dev, &sb).expect("an ordinary record must still be read");
        assert_eq!(h.iclog_size, XLOG_HEADER_CYCLE_SIZE);
    }

    /// BOTH EDGES OF THE RULE, NOT JUST ITS MIDDLE.
    ///
    /// The rule is "a power of two, at least one basic block, and no
    /// larger than the log". A control using an ordinary value proves
    /// only that the check does not refuse everything — it cannot tell
    /// `>= BBSIZE` from `> BBSIZE`, or `<= log_bytes` from
    /// `< log_bytes`, so an off-by-one at either end would pass
    /// unnoticed while refusing a log the kernel considers valid.
    ///
    /// Both edges are legal values. Exactly one basic block is an in-core
    /// buffer that holds a header and no payload — useless, but
    /// well-formed, and `max_payload` reports its capacity as zero rather
    /// than refusing it. Exactly the log's own size is what a very small
    /// log gives you.
    #[test]
    fn the_smallest_legal_h_size_is_accepted() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        set_h_size(&dev, log_at, 0, BBSIZE as u32);
        let h = head(&dev, &sb).expect("exactly one basic block is legal");
        assert_eq!(h.iclog_size, BBSIZE as u32);
    }

    #[test]
    fn an_h_size_equal_to_the_whole_log_is_accepted() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        let log_bytes = u64::from(sb.logblocks) * u64::from(sb.blocksize);
        assert!(
            log_bytes.is_power_of_two(),
            "the fixture's log must be a power of two for this to test the size bound \
             rather than the power-of-two bound"
        );
        put_record(&dev, log_at, 0, 1, 0, 1);
        set_h_size(&dev, log_at, 0, log_bytes as u32);
        let h = head(&dev, &sb).expect("exactly the log's size is legal");
        assert_eq!(h.iclog_size, log_bytes as u32);
    }

    /// And one past each edge is refused, so the pair brackets the bound
    /// rather than sitting on one side of it.
    #[test]
    fn one_past_each_edge_is_refused() {
        let sb = sb();
        let log_bytes = u64::from(sb.logblocks) * u64::from(sb.blocksize);
        // Below a basic block, and the next power of two above the log.
        for size in [(BBSIZE / 2) as u32, (log_bytes * 2) as u32] {
            let (dev, log_at) = device(&sb);
            put_record(&dev, log_at, 0, 1, 0, 1);
            set_h_size(&dev, log_at, 0, size);
            let err = head(&dev, &sb).expect_err("outside the rule");
            assert!(matches!(err, Error::CorruptLog(_)), "{size} gave {err:?}");
        }
    }

    /// Nothing written yet: the first record goes to the start of the
    /// ring, in cycle 1. Cycle 0 is not used — a zeroed block would be
    /// indistinguishable from a record of cycle 0.
    #[test]
    fn the_head_of_an_empty_log_is_its_start() {
        let sb = sb();
        let (dev, _) = device(&sb);
        let h = head(&dev, &sb).unwrap();
        assert_eq!(h.block, 0);
        assert_eq!(h.cycle, 1);
        assert_eq!(h.prev_block, u32::MAX, "there is no previous record");
        assert_eq!(h.free_blocks, RING_BLOCKS);
        assert_eq!(h.iclog_size, DEFAULT_ICLOG_SIZE);
    }

    /// A LOG SMALLER THAN THE DEFAULT BUFFER STILL GETS A HEAD ITS OWN
    /// READER ACCEPTS.
    ///
    /// The empty-log path returned `DEFAULT_ICLOG_SIZE` without applying
    /// the bound the record path enforces thirty lines below it.
    /// `log_write::append_at` stamps whatever `head` returns into the
    /// record it writes, so on a log smaller than 32 KiB the first
    /// journalled write succeeded and every one after it failed --
    /// permanently, because the refusing record is now on disk and the
    /// driver is the one that put it there.
    ///
    /// The round trip is the point. Asserting only that `iclog_size` is
    /// small enough would pass on a value the reader still refuses for
    /// not being a power of two, which is the case a 3-block log makes:
    /// 12288 bytes is under the limit and is not a legal `h_size`.
    #[test]
    fn the_head_of_a_small_empty_log_is_one_this_driver_can_read_back() {
        for logblocks in [1u32, 2, 3, 5, 8, LOGBLOCKS] {
            let sb = sb_with_logblocks(logblocks);
            let (dev, log_at) = device(&sb);
            let log_bytes = u64::from(logblocks) * u64::from(BLOCKSIZE);

            let first = head(&dev, &sb).expect("an empty log has a head");
            assert!(
                iclog_size_fits(first.iclog_size, log_bytes),
                "a {log_bytes}-byte log was offered h_size {}, which its own reader refuses",
                first.iclog_size
            );

            // Write back exactly what the head offered, the way
            // `append_at` does, and read it again.
            put_record_with_size(&dev, log_at, 0, 1, 0, 0, first.iclog_size);
            let second = head(&dev, &sb).unwrap_or_else(|e| {
                panic!("a {log_bytes}-byte log refused the record it just described: {e}")
            });
            assert_eq!(
                second.iclog_size, first.iclog_size,
                "the h_size read back is the one written"
            );
        }
    }

    /// The rounding is to a power of two, not to the log's size. Stated
    /// on the function directly because the geometries that show it are
    /// the ones a superblock cannot currently express.
    #[test]
    fn the_default_buffer_is_rounded_down_to_a_power_of_two() {
        for (log_bytes, expected) in [
            (512u64, 512u32),
            (1024, 1024),
            (4096, 4096),
            // Not powers of two: the answer is the one below, never the
            // log's own size, which is not a legal `h_size`.
            (12288, 8192),
            (5000, 4096),
            (32767, 16384),
            // At and above the kernel's default, the default wins.
            (32768, DEFAULT_ICLOG_SIZE),
            (65536, DEFAULT_ICLOG_SIZE),
        ] {
            let got = default_iclog_size(log_bytes).expect("a log of at least one basic block");
            assert_eq!(got, expected, "log of {log_bytes} bytes");
            assert!(
                iclog_size_fits(got, log_bytes),
                "log of {log_bytes} bytes produced {got}, which its own reader refuses"
            );
        }
    }

    /// The one refusal, exercised directly. It cannot be reached through
    /// `Superblock::parse` -- `validate` bounds `blocksize` to at least
    /// 512 -- so testing it through a superblock is impossible and
    /// leaving it untested would make it a branch nothing observes.
    #[test]
    fn a_log_too_small_for_one_basic_block_has_no_usable_buffer_size() {
        for log_bytes in [0u64, 1, 256, 511] {
            assert!(
                default_iclog_size(log_bytes).is_err(),
                "a {log_bytes}-byte log cannot hold a {BBSIZE}-byte header block"
            );
        }
    }

    /// The clamp is a clamp, not a floor applied to every log: a log
    /// with room for the kernel's default still gets the default. Both
    /// halves matter -- shrinking every log's buffer to fit the smallest
    /// one would pass the test above and change every real filesystem.
    #[test]
    fn a_log_with_room_for_the_default_buffer_still_gets_it() {
        for logblocks in [8u32, LOGBLOCKS, 64] {
            let sb = sb_with_logblocks(logblocks);
            let (dev, _) = device(&sb);
            assert_eq!(
                head(&dev, &sb).unwrap().iclog_size,
                DEFAULT_ICLOG_SIZE,
                "a {logblocks}-block log holds the kernel's default and should use it"
            );
        }
    }

    /// The head is past the newest record's header *and* its payload.
    /// Reading only the header's own block would put the next record on
    /// top of the previous one's data.
    #[test]
    fn the_head_clears_the_newest_record_entirely() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 3, 1, 3, 5);
        set_len(&dev, log_at, 3, 2000); // four basic blocks of payload

        let h = head(&dev, &sb).unwrap();
        assert_eq!(h.block, 3 + 1 + 4, "one header block, then ceil(2000/512)");
        assert_eq!(h.cycle, 1);
        assert_eq!(h.prev_block, 3);
        assert_eq!(h.free_blocks, RING_BLOCKS - 8);
        assert_eq!(h.iclog_size, XLOG_HEADER_CYCLE_SIZE);
    }

    /// A record ending exactly at the ring's end wraps to the start, in
    /// the next cycle. The increment is the only thing distinguishing a
    /// fresh record at block 0 from the stale one it overwrites, so
    /// getting it wrong loses the newer of the two.
    #[test]
    fn a_record_ending_at_the_ring_end_wraps_into_the_next_cycle() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        let bb = u64::from(RING_BLOCKS) - 2;
        put_record(&dev, log_at, bb, 7, bb as u32, 5);
        set_len(&dev, log_at, bb, 512); // header block + one data block

        let h = head(&dev, &sb).unwrap();
        assert_eq!(h.block, 0);
        assert_eq!(h.cycle, 8, "past the end of the ring is a new cycle");
        assert_eq!(h.prev_block, bb as u32);
        assert_eq!(h.free_blocks, RING_BLOCKS);
    }

    /// A record claiming to end past the ring is corruption, not a
    /// wrap. Treating it as one would put the next record at a position
    /// derived from a length that is already known to be wrong.
    #[test]
    fn a_record_ending_past_the_ring_is_refused() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        let bb = u64::from(RING_BLOCKS) - 2;
        put_record(&dev, log_at, bb, 7, bb as u32, 5);
        set_len(&dev, log_at, bb, 4096); // eight data blocks, only one fits

        let err = head(&dev, &sb).expect_err("this log cannot be appended to");
        assert!(
            matches!(err, Error::CorruptLog(_)),
            "expected a corrupt-log error, got {err:?}"
        );
    }

    #[test]
    fn a_log_of_zeros_has_never_been_written() {
        let sb = sb();
        let (dev, _) = device(&sb);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::Empty);
    }

    /// A log written by a machine of the other byte order must be
    /// refused rather than read reversed. This is what stops a dirty
    /// disk moved between an Intel and an ARM host from having its
    /// metadata rewritten with plausible nonsense.
    #[test]
    fn a_log_from_the_other_byte_order_is_refused() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        {
            // Whatever this host is, claim the opposite.
            let other = if format::native() == format::LINUX_LE {
                format::LINUX_BE
            } else {
                format::LINUX_LE
            };
            let mut b = dev.0.lock().unwrap();
            let at = log_at as usize + offsets::FMT;
            b[at..at + 4].copy_from_slice(&other.to_be_bytes());
        }
        let err = inspect(&dev, &sb).unwrap_err();
        assert!(
            format!("{err}").contains("matching byte order"),
            "got {err}"
        );
    }

    /// And a log in this machine's own format is read normally, so the
    /// check above cannot pass by refusing everything.
    #[test]
    fn a_log_in_this_machines_format_is_accepted() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::CleanlyUnmounted);
    }

    #[test]
    fn a_final_unmount_record_means_a_clean_shutdown() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::CleanlyUnmounted);
    }

    /// The crash case: the newest record is ordinary work, so the log
    /// holds changes the filesystem itself has not seen.
    #[test]
    fn a_final_ordinary_record_means_replay_is_outstanding() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        put_op_flags(&dev, log_at, 0, 0x02); // commit, not unmount
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::NeedsReplay);
    }

    /// The newest record is the one that decides, not the last one in
    /// address order — the ring wraps, so an older record sits after a
    /// newer one for most of the log's life.
    #[test]
    fn the_newest_record_decides_even_when_the_ring_has_wrapped() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        // Later in the ring but an older cycle: this is the stale one.
        put_record(&dev, log_at, 40, 1, 40, 1);
        put_op_flags(&dev, log_at, 40, 0x02);
        // Earlier in the ring, newer cycle: this is the current tail.
        put_record(&dev, log_at, 8, 2, 8, 1);
        put_op_flags(&dev, log_at, 8, XLOG_UNMOUNT_TRANS);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::CleanlyUnmounted);
    }

    /// And the same the other way round, so the test above cannot pass
    /// by simply preferring whichever record came first.
    #[test]
    fn a_newer_ordinary_record_outranks_an_older_unmount() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 8, 1, 8, 1);
        put_op_flags(&dev, log_at, 8, XLOG_UNMOUNT_TRANS);
        put_record(&dev, log_at, 40, 2, 40, 1);
        put_op_flags(&dev, log_at, 40, 0x02);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::NeedsReplay);
    }

    /// An unmount record holds exactly one operation. A record carrying
    /// more is ordinary work, whatever its first operation is flagged
    /// as — so the flag alone must not be enough.
    #[test]
    fn a_multi_operation_record_is_not_an_unmount() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 7);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::NeedsReplay);
    }

    /// Stale bytes in an unwritten part of the ring could carry the
    /// magic. The filesystem UUID is what stops them being read as a
    /// record.
    #[test]
    fn a_header_from_another_filesystem_is_not_a_record() {
        let sb = sb();
        let (dev, log_at) = device(&sb);
        put_record(&dev, log_at, 0, 1, 0, 1);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        {
            let mut b = dev.0.lock().unwrap();
            let at = (log_at) as usize + offsets::FS_UUID;
            b[at..at + 16].copy_from_slice(&[0x11; 16]);
        }
        assert_eq!(inspect(&dev, &sb).unwrap(), LogState::Empty);
    }

    #[test]
    fn a_version_2_header_larger_than_one_cycle_spans_several_blocks() {
        let mut h = vec![0u8; BBSIZE];
        h[offsets::VERSION..offsets::VERSION + 4].copy_from_slice(&XLOG_VERSION_2.to_be_bytes());
        h[offsets::SIZE..offsets::SIZE + 4]
            .copy_from_slice(&(XLOG_HEADER_CYCLE_SIZE * 4).to_be_bytes());
        assert_eq!(header_blocks(&h), 4);
    }

    #[test]
    fn a_version_1_header_always_occupies_one_block() {
        let mut h = vec![0u8; BBSIZE];
        h[offsets::VERSION..offsets::VERSION + 4].copy_from_slice(&1u32.to_be_bytes());
        h[offsets::SIZE..offsets::SIZE + 4]
            .copy_from_slice(&(XLOG_HEADER_CYCLE_SIZE * 4).to_be_bytes());
        assert_eq!(header_blocks(&h), 1);
    }

    // -----------------------------------------------------------------
    // The head search (#251)
    // -----------------------------------------------------------------

    /// A log big enough that the head window is a fraction of it: 1000
    /// blocks of 4 KiB, 8000 basic blocks, against a window of 4096.
    const BIG_LOGBLOCKS: u32 = 1000;

    /// Stamp `cycle` into the first word of every basic block in `bbs`,
    /// as the kernel does to every block of a record it writes.
    fn stamp(dev: &MemDev, log_at: u64, bbs: std::ops::Range<u64>, cycle: u32) {
        let mut b = dev.0.lock().unwrap();
        for bb in bbs {
            let at = (log_at + bb * BBSIZE as u64) as usize;
            b[at..at + 4].copy_from_slice(&cycle.to_be_bytes());
        }
    }

    /// A record as the kernel lays one down: a header at `bb` in `cycle`,
    /// `data` basic blocks of payload after it, and every block stamped.
    /// The payload may run past the end of the ring, and the part that
    /// wraps is stamped with the next cycle, as the kernel's
    /// `xlog_split_iclog` does.
    fn kernel_record(dev: &MemDev, log_at: u64, bb: u64, cycle: u32, data: u64, ops: u32) {
        let total = u64::from(ring_blocks_of(dev, log_at));
        put_record(dev, log_at, bb, cycle, bb as u32, ops);
        set_len(dev, log_at, bb, (data * BBSIZE as u64) as u32);
        for k in 1..=data {
            let at = bb + k;
            if at < total {
                stamp(dev, log_at, at..at + 1, cycle);
            } else {
                stamp(dev, log_at, at - total..at - total + 1, cycle + 1);
            }
        }
    }

    /// The ring's length in basic blocks, from the device the helpers
    /// above built for it.
    fn ring_blocks_of(dev: &MemDev, log_at: u64) -> u32 {
        ((dev.0.lock().unwrap().len() as u64 - log_at) / BBSIZE as u64) as u32
    }

    /// Fill `bbs` with one-block records of `cycle`, back to back, the
    /// last of them an unmount record when `clean`.
    fn fill(dev: &MemDev, log_at: u64, bbs: std::ops::Range<u64>, cycle: u32, clean: bool) {
        let last = bbs.end - 2;
        for bb in bbs.step_by(2) {
            let ops = if bb == last && clean { 1 } else { 3 };
            kernel_record(dev, log_at, bb, cycle, 1, ops);
            if bb == last && clean {
                put_op_flags(dev, log_at, bb, XLOG_UNMOUNT_TRANS);
            }
        }
    }

    /// A record found, as its basic block and sequence number.
    type Found = Option<(u64, u64)>;

    /// What the cycle search and the whole-ring scan each find, and how
    /// many bytes the search read.
    fn both(sb: &Superblock, dev: MemDev) -> (Found, Found, u64) {
        let (log_start, log_bytes) = extent(sb).unwrap();
        let dev: std::sync::Arc<dyn BlockRead> = std::sync::Arc::new(dev);
        let counting = fs_core::CountingDevice::new(dev.clone());
        let fast = newest_record_by_cycle(&counting, sb, log_start, log_bytes)
            .unwrap()
            .map(|r| (r.bb, r.lsn));
        let read = counting.bytes();
        let full = scan_whole_ring(dev.as_ref(), sb, log_start, log_bytes)
            .unwrap()
            .map(|r| (r.bb, r.lsn));
        (fast, full, read)
    }

    /// The most the search may read: the window, the two ends, and one
    /// basic block per step of a binary search over the ring.
    fn search_bound(sb: &Superblock) -> u64 {
        let total = u64::from(sb.logblocks) * u64::from(sb.blocksize) / BBSIZE as u64;
        (HEAD_WINDOW_BLOCKS + 2 + u64::from(64 - total.leading_zeros())) * BBSIZE as u64
    }

    /// A log as `mkfs.xfs` leaves it: one unmount record at block 0 and
    /// nothing after it. The head is the first block never written.
    #[test]
    fn the_head_of_a_log_that_has_not_wrapped_is_found_without_the_scan() {
        let sb = sb_with_logblocks(BIG_LOGBLOCKS);
        let (dev, log_at) = device(&sb);
        kernel_record(&dev, log_at, 0, 1, 1, 1);
        put_op_flags(&dev, log_at, 0, XLOG_UNMOUNT_TRANS);
        let (fast, full, read) = both(&sb, dev);
        assert_eq!(fast, Some((0, 1 << 32)), "the search found the record");
        assert_eq!(fast, full, "and it is the one the scan finds");
        assert!(read <= search_bound(&sb), "the search read {read} bytes");
    }

    /// A ring well into its first cycle, and one that has wrapped: every
    /// block written, the current cycle up to the head and the previous one
    /// after it. Both states, and a head far from the start and near it,
    /// where the window wraps back to the end of the ring.
    #[test]
    fn the_head_of_a_wrapped_log_is_the_newest_record_the_scan_finds() {
        let sb = sb_with_logblocks(BIG_LOGBLOCKS);
        let total = u64::from(BIG_LOGBLOCKS) * u64::from(BLOCKSIZE) / BBSIZE as u64;
        for head in [6u64, 2000, 6000, total - 2] {
            for clean in [true, false] {
                let (dev, log_at) = device(&sb);
                fill(&dev, log_at, 0..total, 4, false);
                fill(&dev, log_at, 0..head, 5, clean);
                let (fast, full, read) = both(&sb, dev);
                let want = Some((head - 2, (5u64 << 32) | (head - 2)));
                assert_eq!(fast, want, "head {head}: the search found the last record");
                assert_eq!(fast, full, "head {head}: and it is the one the scan finds");
                assert!(read <= search_bound(&sb), "head {head}: read {read} bytes");
            }
        }

        // A first cycle, not yet wrapped, and one that ends exactly at the
        // end of the ring.
        for head in [2000u64, total] {
            let (dev, log_at) = device(&sb);
            fill(&dev, log_at, 0..head, 1, true);
            let (fast, full, read) = both(&sb, dev);
            assert_eq!(fast, Some((head - 2, (1u64 << 32) | (head - 2))));
            assert_eq!(fast, full, "head {head}");
            assert!(read <= search_bound(&sb), "head {head}: read {read} bytes");
        }
    }

    /// A record the kernel split across the end of the ring: its header is
    /// in the last block and its payload continues at block 0, stamped with
    /// the next cycle.
    #[test]
    fn a_record_that_wraps_the_ring_is_found_from_its_header_at_the_end() {
        let sb = sb_with_logblocks(BIG_LOGBLOCKS);
        let total = u64::from(BIG_LOGBLOCKS) * u64::from(BLOCKSIZE) / BBSIZE as u64;
        let (dev, log_at) = device(&sb);
        fill(&dev, log_at, 0..total - 2, 4, false);
        stamp(&dev, log_at, total - 2..total - 1, 4);
        kernel_record(&dev, log_at, total - 1, 4, 3, 1);
        let (fast, full, _) = both(&sb, dev);
        assert_eq!(fast, Some((total - 1, (4u64 << 32) | (total - 1))));
        assert_eq!(fast, full);
    }

    /// Whatever the search cannot account for goes to the scan, and so
    /// answers as the scan always did: a block of the previous cycle
    /// inside the window (the kernel's out-of-order in-core log writes), a
    /// last record that ends short of the head, and a first block that was
    /// never written.
    #[test]
    fn a_log_the_search_cannot_account_for_is_left_to_the_scan() {
        let sb = sb_with_logblocks(BIG_LOGBLOCKS);
        let total = u64::from(BIG_LOGBLOCKS) * u64::from(BLOCKSIZE) / BBSIZE as u64;

        // A hole of the previous cycle just before the head.
        let (dev, log_at) = device(&sb);
        fill(&dev, log_at, 0..total, 4, false);
        fill(&dev, log_at, 0..3000, 5, true);
        stamp(&dev, log_at, 2991..2992, 4);
        let (fast, full, _) = both(&sb, dev);
        assert_eq!(fast, None, "a hole in the window is not a head to trust");
        assert!(full.is_some());

        // A last record claiming more payload than lies before the head.
        let (dev, log_at) = device(&sb);
        fill(&dev, log_at, 0..3000, 1, true);
        set_len(&dev, log_at, 2998, 4 * BBSIZE as u32);
        let (fast, _, _) = both(&sb, dev);
        assert_eq!(fast, None, "a record that does not end at the head");

        // A header in the middle of a ring whose first block is zero.
        let (dev, log_at) = device(&sb);
        kernel_record(&dev, log_at, 100, 1, 1, 1);
        let (fast, full, _) = both(&sb, dev);
        assert_eq!(fast, None, "a first block never written goes to the scan");
        assert_eq!(full.map(|(bb, _)| bb), Some(100));

        // Cycles that are neither one apart nor zero.
        let (dev, log_at) = device(&sb);
        fill(&dev, log_at, 0..total, 2, false);
        fill(&dev, log_at, 0..3000, 5, true);
        let (fast, _, _) = both(&sb, dev);
        assert_eq!(fast, None, "cycles 5 and 2 are not one ring");
    }

    /// `inspect` and `head` give the answers they gave before, through the
    /// search, on a wrapped ring.
    #[test]
    fn inspect_and_head_answer_through_the_search() {
        let sb = sb_with_logblocks(BIG_LOGBLOCKS);
        let total = u64::from(BIG_LOGBLOCKS) * u64::from(BLOCKSIZE) / BBSIZE as u64;
        for clean in [true, false] {
            let (dev, log_at) = device(&sb);
            fill(&dev, log_at, 0..total, 4, false);
            fill(&dev, log_at, 0..3000, 5, clean);
            let want = if clean {
                LogState::CleanlyUnmounted
            } else {
                LogState::NeedsReplay
            };
            assert_eq!(inspect(&dev, &sb).unwrap(), want);
            let h = head(&dev, &sb).unwrap();
            assert_eq!((h.block, h.cycle, h.prev_block), (3000, 5, 2998));
        }
    }
}
