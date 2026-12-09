//! Building log records.
//!
//! XFS records a metadata change in the log before applying it, so that
//! a change spanning several structures either happens completely or not
//! at all. Everything this driver cannot yet do — allocation, directory
//! changes, create, unlink, rename — is blocked on being able to write
//! one of these correctly.
//!
//! # What a transaction looks like
//!
//! A record's payload is a sequence of operations, each with a 12-byte
//! header. A transaction opens with an empty operation flagged
//! `XLOG_START_TRANS`, carries a transaction header and then one or more
//! items, and closes with an empty operation flagged
//! `XLOG_COMMIT_TRANS`. An inode-core change is:
//!
//! ```text
//! op  len   what
//!  0    0   START
//!  1   16   transaction header
//!  2   56   xfs_inode_log_format — which inode, which fields
//!  3  176   the inode core, as the log stores it
//!  4    0   COMMIT
//! ```
//!
//! # Two things that are easy to get wrong
//!
//! **The logged inode is native-endian.** The on-disk inode is
//! big-endian throughout; the copy in the log is not. It is the same
//! 176-byte shape with the same field offsets, byte-swapped. Writing the
//! on-disk form into a record produces something that parses and is
//! entirely wrong.
//!
//! **The cycle stamp is applied last.** Each 512-byte block of the
//! payload has its first four bytes replaced by the cycle number, and
//! the displaced word kept in the header's `h_cycle_data`. The checksum
//! is computed over the stamped form, so the order is: build, stamp,
//! then checksum.
//!
//! # Why a mistake here is survivable
//!
//! A record whose checksum does not verify is treated by the kernel as a
//! torn write: it truncates the log head back and discards that record
//! and everything after it. So a wrong encoding does not corrupt a
//! filesystem — the transaction simply never happened. That is what
//! makes this safe to develop incrementally, and it is why the encoder
//! is checked against records the kernel wrote rather than against its
//! own output.

use crate::error::{Error, Result};
use crate::format::log_items::rec_header::XLOG_CYCLE_DATA_ENTRIES;
use crate::fs::Filesystem;
use crate::log::{
    record_checksum, Head, BBSIZE, XLOG_HEADER_CYCLE_SIZE, XLOG_HEADER_MAGIC, XLOG_REC_HEADER_SIZE,
};
use crate::superblock::Superblock;

/// The log's own layout constants, defined once in
/// [`crate::format::log_items`] alongside the structures this encoder
/// does not write yet. Re-exported rather than restated: a magic number
/// that appears twice is a magic number that can disagree with itself.
pub use crate::format::log_items::{
    inode_log_format::{INODE_LOG_FORMAT_SIZE, XFS_ILOG_CORE},
    item_types::XFS_LI_INODE,
    log_dinode::{LOG_DINODE_SIZE, V2_LOG_DINODE_SIZE},
    op_header::{
        OP_HEADER_SIZE, XFS_LOG, XFS_TRANSACTION, XLOG_COMMIT_TRANS, XLOG_START_TRANS,
        XLOG_UNMOUNT_TRANS, XLOG_UNMOUNT_TYPE,
    },
    trans_header::{TRANS_HEADER_SIZE, XFS_TRANS_HEADER_MAGIC},
};

use crate::format::log_items::log_dinode::flags2::{DI_FLAGS2_BIGTIME, DI_FLAGS2_NREXT64};
use crate::format::log_items::rec_header::XLOG_VERSION_2;

/// One operation: its flags and its payload.
#[derive(Clone)]
pub struct Op {
    pub flags: u8,
    pub data: Vec<u8>,
}

/// The transaction header that opens every transaction's items.
///
/// `item_ops` counts **operations belonging to items**, not items, and
/// not the START and COMMIT that bracket them. An inode item spans two
/// operations and contributes two.
///
/// This is worth stating because the natural reading of the field's
/// name is wrong, and nothing catches it: a record with the wrong count
/// still encodes, still checksums, and is simply discarded on replay.
/// The arithmetic settles it — a create is 14 operations, START and
/// COMMIT and the header included, and its count reads 11 while the
/// transaction carries only 5 items.
///
/// For a lone inode-core change — format op plus core — the count is 2.
pub fn trans_header(tid: u32, kind: u32, item_ops: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(TRANS_HEADER_SIZE);
    v.extend_from_slice(&XFS_TRANS_HEADER_MAGIC.to_le_bytes());
    v.extend_from_slice(&kind.to_le_bytes());
    v.extend_from_slice(&tid.to_le_bytes());
    v.extend_from_slice(&item_ops.to_le_bytes());
    v
}

/// Where an inode's cluster buffer is, which is how a logged inode is
/// addressed.
///
/// A logged inode does not name its own disk address. It names the
/// cluster that holds it and its offset inside that cluster, and the
/// replayer reads the whole cluster to apply the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeBuffer {
    /// Basic-block address of the cluster.
    pub blkno: u64,
    /// Length of the cluster, in basic blocks.
    pub len: u32,
    /// The inode's byte offset within the cluster.
    pub boffset: u32,
}

impl InodeBuffer {
    /// The cluster holding the inode at device offset `at`, counted from the
    /// start of the device.
    ///
    /// Exact only where that is also how Linux counts: in group 0, or in a
    /// volume whose groups are a whole number of clusters long, with chunks on
    /// the inode alignment and `cluster_bytes` the cluster Linux uses. In any
    /// other group the buffer can straddle two of Linux's clusters, and
    /// recovery then replays the wrong range (#670).
    #[deprecated(
        note = "counts from the start of the device, which is Linux's cluster only in \
                group 0 or when groups are whole clusters; use `Filesystem::inode_buffer`, \
                or `InodeBuffer::in_chunk` with the chunk's start"
    )]
    pub fn containing(at: u64, cluster_bytes: u32) -> Self {
        let cluster = u64::from(cluster_bytes);
        let start = at - at % cluster;
        InodeBuffer {
            blkno: start / BBSIZE as u64,
            len: cluster_bytes / BBSIZE as u32,
            boffset: (at - start) as u32,
        }
    }

    /// The cluster Linux reads to get inode `ino`, given the group block its
    /// chunk starts at: `xfs_imap`'s arithmetic once it knows the chunk.
    ///
    /// The cluster is [`Superblock::inode_cluster_bytes`] (Linux's, with its
    /// fallback to 8 KiB), counted in whole clusters from `chunk_agbno` in the
    /// inode's own allocation group, never from the start of the device. With
    /// one block or less to a cluster it is simply the inode's block.
    ///
    /// Neither the group nor the chunk is checked: [`Filesystem::inode_buffer`]
    /// finds the chunk and refuses a buffer outside the group.
    pub fn in_chunk(sb: &Superblock, ino: u64, chunk_agbno: u32) -> Self {
        let (ag, agbno, index) = sb.split_ino(ino);
        let cluster_bytes = sb.inode_cluster_bytes();
        let per_cluster = (cluster_bytes / sb.blocksize).max(1);
        let cluster_agbno = chunk_agbno + (agbno - chunk_agbno) / per_cluster * per_cluster;
        let block = u64::from(sb.blocksize);
        let start = sb.ag_offset(ag) + u64::from(cluster_agbno) * block;
        let boffset =
            u64::from(agbno - cluster_agbno) * block + u64::from(index) * u64::from(sb.inodesize);
        InodeBuffer {
            blkno: start / BBSIZE as u64,
            len: (u64::from(per_cluster) * block / BBSIZE as u64) as u32,
            boffset: boffset as u32,
        }
    }
}

/// `xfs_ialloc_setup_geometry`'s `inoalign_mask`, or `None` where it is 0:
/// the align bit set and `sb_inoalignmt` at least a cluster.
fn inode_alignment(sb: &Superblock) -> Option<u32> {
    let per_cluster = (sb.inode_cluster_bytes() / sb.blocksize).max(1);
    (sb.versionnum & crate::superblock::version_flags::ALIGNBIT != 0
        && sb.inoalignmt >= per_cluster
        && sb.inoalignmt > 1)
        .then_some(sb.inoalignmt - 1)
}

/// The group block of the chunk holding group-relative inode `agino`, found
/// as `xfs_imap_lookup` finds it: one descent of the group's inode B+tree to
/// the record with the greatest start at or below the inode
/// ([`crate::inode_btree::lookup`]), and `None` when that record's 64 inodes
/// do not reach it. Linux refuses that case rather than look further, so this
/// does not take another record that holds the inode (#677).
///
/// # Errors
///
/// As [`crate::inode_btree::lookup`], and
/// [`crate::inode_btree::check_chunk_starts`] for a record that does not
/// describe inodes in a group of `length` blocks.
pub(crate) fn chunk_block_of<F>(
    sb: &Superblock,
    agi: &crate::ag::Agi,
    length: u32,
    agino: u32,
    read_agblock: F,
) -> Result<Option<u32>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
{
    let Some(chunk) = crate::inode_btree::lookup(sb, agi, agino, read_agblock)? else {
        return Ok(None);
    };
    crate::inode_btree::check_chunk_starts(sb, agi.seqno, length, std::slice::from_ref(&chunk))?;
    let reaches = agino
        .checked_sub(chunk.startino)
        .is_some_and(|n| n < u32::from(crate::inode_btree::INODES_PER_CHUNK));
    Ok(reaches.then_some(chunk.startino >> sb.inopblog))
}

/// [`chunk_block_of`] over records already in memory: those of a group whose
/// inode B+tree the current operation changes, as it leaves them (#681). The
/// record with the greatest start at or below the inode, and `None` unless its
/// 64 inodes reach it.
pub(crate) fn chunk_block_in(
    sb: &Superblock,
    chunks: &[crate::inode_btree::InodeChunk],
    agino: u32,
) -> Option<u32> {
    let chunk = chunks
        .iter()
        .filter(|c| c.startino <= agino)
        .max_by_key(|c| c.startino)?;
    (agino - chunk.startino < u32::from(crate::inode_btree::INODES_PER_CHUNK))
        .then_some(chunk.startino >> sb.inopblog)
}

impl Filesystem {
    /// The cluster buffer an inode log item names for `ino`, found as
    /// `xfs_imap` finds it.
    ///
    /// With one block or less to a cluster, the inode's block. With the inode
    /// alignment in force (every volume `mkfs.xfs` makes with v5 metadata),
    /// the chunk starts at the inode's block masked to the alignment.
    /// Otherwise the chunk is looked up in the group's inode B+tree. The
    /// cluster is then counted from the chunk, inside the inode's allocation
    /// group ([`InodeBuffer::in_chunk`]).
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] for an inode in a group the volume does not
    /// have, a block past its group's end, a cluster that would run past the
    /// group's end (Linux refuses to map those too), or an unaligned inode no
    /// chunk in the inode B+tree holds; and as [`chunk_block_of`] when that
    /// tree is read, which reads the AGI and one path from the tree's root to
    /// a leaf (#676). Nothing is written in any of these cases.
    pub fn inode_buffer(&self, ino: u64) -> Result<InodeBuffer> {
        self.inode_buffer_seeing(ino, None)
    }

    /// [`Filesystem::inode_buffer`] inside an operation that changes a
    /// group's inode B+tree: where the chunk is looked up, the records of
    /// group `pending.0` are `pending.1`, the tree as the operation leaves
    /// it, not as the device holds it. Linux's lookup runs inside the
    /// transaction and sees a chunk that transaction adds (#681).
    pub(crate) fn inode_buffer_seeing(
        &self,
        ino: u64,
        pending: Option<(u32, &[crate::inode_btree::InodeChunk])>,
    ) -> Result<InodeBuffer> {
        self.inode_offset(ino)?;
        let sb = &self.sb;
        let (ag, agbno, index) = sb.split_ino(ino);
        let length = sb
            .dblocks
            .saturating_sub(u64::from(ag) * u64::from(sb.agblocks))
            .min(u64::from(sb.agblocks));
        if u64::from(agbno) >= length {
            return Err(Error::BadSuperblock(format!(
                "inode {ino} is at block {agbno} of group {ag}, past the end of the group's \
                 {length} blocks"
            )));
        }
        let per_cluster = (sb.inode_cluster_bytes() / sb.blocksize).max(1);
        let chunk = if per_cluster == 1 {
            agbno
        } else if let Some(mask) = inode_alignment(sb) {
            agbno & !mask
        } else {
            let agino = (agbno << sb.inopblog) | index;
            let found = match pending {
                Some((group, chunks)) if group == ag => chunk_block_in(sb, chunks, agino),
                _ => {
                    let agi = self.read_agi(ag)?;
                    let start = sb.ag_offset(ag);
                    let read = |agblock: u32| -> Result<Vec<u8>> {
                        let mut raw = vec![0u8; sb.blocksize as usize];
                        self.device().read_at(
                            start + u64::from(agblock) * u64::from(sb.blocksize),
                            &mut raw,
                        )?;
                        Ok(raw)
                    };
                    // At most `agblocks`, so it fits.
                    let length = u32::try_from(length).unwrap_or(sb.agblocks);
                    chunk_block_of(sb, &agi, length, agino, read)?
                }
            };
            found.ok_or_else(|| {
                Error::BadSuperblock(format!(
                    "inode {ino} is in no chunk the inode B+tree of group {ag} records, so \
                     Linux could not find its cluster"
                ))
            })?
        };
        let buffer = InodeBuffer::in_chunk(sb, ino, chunk);
        let block = u64::from(sb.blocksize);
        let end = (buffer.blkno * BBSIZE as u64 + u64::from(buffer.len) * BBSIZE as u64
            - sb.ag_offset(ag))
            / block;
        if end > length {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}'s cluster ends at block {end} of group {ag}, past the end of the \
                 group's {length} blocks"
            )));
        }
        Ok(buffer)
    }
}

/// `xfs_inode_log_format` — which inode is being logged, which parts of
/// it, and where its cluster buffer lives.
///
/// The buffer is not decoration. With those three fields zero the record
/// checksums, is found, is trusted, and fails in recovery reading block
/// zero for zero bytes — an I/O error that names neither the inode nor
/// the record.
pub fn inode_log_format(ino: u64, fields: u32, buffer: &InodeBuffer) -> Vec<u8> {
    use crate::format::log_items::inode_log_format::offsets as at;

    let mut v = vec![0u8; INODE_LOG_FORMAT_SIZE];
    v[at::TYPE..at::TYPE + 2].copy_from_slice(&XFS_LI_INODE.to_le_bytes());
    // The item spans two operations: this format, then the core.
    v[at::SIZE..at::SIZE + 2].copy_from_slice(&2u16.to_le_bytes());
    v[at::FIELDS..at::FIELDS + 4].copy_from_slice(&fields.to_le_bytes());
    v[at::INO..at::INO + 8].copy_from_slice(&ino.to_le_bytes());
    v[at::BLKNO..at::BLKNO + 8].copy_from_slice(&buffer.blkno.to_le_bytes());
    v[at::LEN..at::LEN + 4].copy_from_slice(&buffer.len.to_le_bytes());
    v[at::BOFFSET..at::BOFFSET + 4].copy_from_slice(&buffer.boffset.to_le_bytes());
    v
}

/// `xfs_inode_log_format` for an item that logs a data fork too.
///
/// `dsize` is the fork's own length, not its operation's — the operation
/// is padded to four bytes and this field is not.
pub fn inode_log_format_with_fork(
    ino: u64,
    fields: u32,
    buffer: &InodeBuffer,
    dsize: u16,
) -> Vec<u8> {
    use crate::format::log_items::inode_log_format::offsets as at;

    let mut v = inode_log_format(ino, fields, buffer);
    // Three operations: this format, the core, then the fork.
    v[at::SIZE..at::SIZE + 2].copy_from_slice(&3u16.to_le_bytes());
    v[at::DSIZE..at::DSIZE + 2].copy_from_slice(&dsize.to_le_bytes());
    v
}

/// [`inode_log_format_with_fork`] for an inode whose short-form attribute
/// fork is logged as well (#373): after the format and the core, `dsize`
/// bytes of data fork when it is not zero, then `asize` of attribute fork,
/// each its own operation.
pub fn inode_log_format_with_forks(
    ino: u64,
    fields: u32,
    buffer: &InodeBuffer,
    dsize: u16,
    asize: u16,
) -> Vec<u8> {
    use crate::format::log_items::inode_log_format::offsets as at;

    let mut v = inode_log_format(ino, fields, buffer);
    let ops = 2 + u16::from(dsize > 0) + u16::from(asize > 0);
    v[at::SIZE..at::SIZE + 2].copy_from_slice(&ops.to_le_bytes());
    v[at::DSIZE..at::DSIZE + 2].copy_from_slice(&dsize.to_le_bytes());
    v[at::ASIZE..at::ASIZE + 2].copy_from_slice(&asize.to_le_bytes());
    v
}

/// The operations that log inode `ino`'s core, and after it its attribute
/// fork when `afork` is not empty (#373): two operations, or three.
/// `afields` says what the fork is, `XFS_ILOG_ADATA` for a short-form fork
/// and `XFS_ILOG_AEXT` for the extent record of one in blocks (#488).
pub(crate) fn inode_ops_with_attr(
    ino: u64,
    buffer: &InodeBuffer,
    logged_core: Vec<u8>,
    afork: &[u8],
    afields: u32,
) -> Vec<Op> {
    if afork.is_empty() {
        return vec![
            Op {
                flags: 0,
                data: inode_log_format(ino, XFS_ILOG_CORE, buffer),
            },
            Op {
                flags: 0,
                data: logged_core,
            },
        ];
    }
    let mut attr = afork.to_vec();
    attr.resize(afork.len().div_ceil(4) * 4, 0);
    vec![
        Op {
            flags: 0,
            data: inode_log_format_with_forks(
                ino,
                XFS_ILOG_CORE | afields,
                buffer,
                0,
                afork.len() as u16,
            ),
        },
        Op {
            flags: 0,
            data: logged_core,
        },
        Op {
            flags: 0,
            data: attr,
        },
    ]
}

/// Assemble a record's payload from its operations.
///
/// Every operation carries the same transaction id; that is what ties
/// them together across a record boundary.
pub fn payload(tid: u32, ops: &[Op]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops {
        out.extend_from_slice(&tid.to_be_bytes());
        out.extend_from_slice(&(op.data.len() as u32).to_be_bytes());
        // The unmount operation is the log's own, not a transaction's.
        out.push(if op.flags & XLOG_UNMOUNT_TRANS != 0 {
            XFS_LOG
        } else {
            XFS_TRANSACTION
        });
        out.push(op.flags);
        out.extend_from_slice(&[0, 0]); // oh_res2
        out.extend_from_slice(&op.data);
    }
    out
}

/// The one operation of the record a clean unmount ends the log with
/// (#439): `xfs_unmount_log_format`, its magic and padding, in this
/// machine's byte order as every logged item is.
pub fn unmount_op() -> Op {
    let mut data = vec![0u8; 8];
    data[0..2].copy_from_slice(&XLOG_UNMOUNT_TYPE.to_ne_bytes());
    Op {
        flags: XLOG_UNMOUNT_TRANS,
        data,
    }
}

/// Where a record is going, and what the log looked like before it.
pub struct Placement {
    /// Basic block within the log at which the record starts.
    pub block: u32,
    /// Cycle this record belongs to.
    pub cycle: u32,
    /// Start block of the previous record, or `u32::MAX` for none.
    pub prev_block: u32,
    /// Oldest record still needed, as a log sequence number.
    pub tail_lsn: u64,
    /// The filesystem's UUID, which every record carries.
    pub uuid: [u8; 16],
    /// The log's iclog size, from an existing record's `h_size`.
    pub iclog_size: u32,
}

/// Encode one complete record: header block, then the stamped payload.
///
/// Returns the bytes to write at `placement.block`, padded to whole
/// basic blocks. The checksum is computed last, over the header struct
/// and the stamped payload, because that is what the kernel verifies.
///
/// # Panics
///
/// If `payload` pads to more than [`XLOG_CYCLE_DATA_ENTRIES`] basic
/// blocks, which is more than the one header block this writes can
/// describe (#131). It is an `assert!`, not a `debug_assert!`, on
/// purpose: a record past that limit would be laid down with blocks that
/// recovery replays as garbage, and the artifacts this crate ships are
/// release builds, where a `debug_assert!` would compile to nothing. The
/// debug-profile test run in CI and local builds see the same panic.
///
/// It is a precondition a caller can check first: [`max_payload`] gives
/// the largest payload a record of `placement.iclog_size` bytes may
/// carry, or refuses an `iclog_size` this writer cannot describe at all,
/// and a payload no longer than that never reaches the panic.
pub fn encode_record(placement: &Placement, num_logops: u32, payload: &[u8]) -> Vec<u8> {
    let padded = payload.len().div_ceil(BBSIZE) * BBSIZE;
    let mut data = vec![0u8; padded];
    data[..payload.len()].copy_from_slice(payload);

    let mut header = vec![0u8; BBSIZE];
    header[0..4].copy_from_slice(&XLOG_HEADER_MAGIC.to_be_bytes());
    header[4..8].copy_from_slice(&placement.cycle.to_be_bytes());
    header[8..12].copy_from_slice(&XLOG_VERSION_2.to_be_bytes());
    header[12..16].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    let lsn = (u64::from(placement.cycle) << 32) | u64::from(placement.block);
    header[16..24].copy_from_slice(&lsn.to_be_bytes());
    header[24..32].copy_from_slice(&placement.tail_lsn.to_be_bytes());
    header[36..40].copy_from_slice(&placement.prev_block.to_be_bytes());
    header[40..44].copy_from_slice(&num_logops.to_be_bytes());
    // `h_fmt`, and it must be this machine's order rather than a
    // constant: the items below are memory images, and a reader on the
    // other byte order has to be able to tell that it may not replay
    // them. `crate::log::inspect` refuses on exactly this field.
    header[300..304].copy_from_slice(&crate::log::format::native().to_be_bytes());
    header[304..320].copy_from_slice(&placement.uuid);
    header[320..324].copy_from_slice(&placement.iclog_size.to_be_bytes());

    // Stamp each payload block's first word with the cycle, keeping the
    // displaced word in the header. A reader undoes this to recover the
    // payload; the checksum covers the stamped form.
    // AN ASSERTION, NOT A CLAMP. `h_cycle_data` in a single header block
    // holds 64 entries, and this used to write `blocks.min(64)` — a
    // silent truncation, leaving blocks 64 and beyond neither
    // cycle-stamped nor with their displaced first word saved anywhere.
    // `max_payload` refuses every input that could reach here with more,
    // so this states that invariant rather than papering over its
    // failure. `assert!` and not `debug_assert!`, because every build
    // this crate ships is `--release`.
    let blocks = padded / BBSIZE;
    assert!(
        blocks <= XLOG_CYCLE_DATA_ENTRIES,
        "a record of {blocks} basic blocks needs more cycle-data entries than the \
         {XLOG_CYCLE_DATA_ENTRIES} a single header block holds; max_payload should have \
         refused it"
    );
    for k in 0..blocks {
        let at = k * BBSIZE;
        let original: [u8; 4] = data[at..at + 4].try_into().expect("4 bytes");
        header[44 + k * 4..48 + k * 4].copy_from_slice(&original);
        data[at..at + 4].copy_from_slice(&placement.cycle.to_be_bytes());
    }

    let crc = record_checksum(&header, &data[..payload.len()]);
    header[32..36].copy_from_slice(&crc.to_le_bytes());

    let mut out = header;
    out.extend_from_slice(&data);
    // `assert!`, NOT `debug_assert!`. This guards the length of a record
    // about to be written into the journal, where being wrong is a
    // filesystem the kernel replays into an inconsistent state — and
    // nothing here builds in debug, so the debug form never ran. The
    // function returns `Vec<u8>` rather than `Result`, so a refusal has
    // to be a panic; release still raises this one.
    assert!(
        out.len() >= XLOG_REC_HEADER_SIZE,
        "a log record of {} bytes is shorter than its own {XLOG_REC_HEADER_SIZE}-byte header",
        out.len()
    );
    out
}

/// Convert an inode's on-disk bytes into the form the log stores.
///
/// The two are the same structure at the same offsets. They differ in
/// exactly two ways, and both are easy to get wrong in a way that parses
/// cleanly and is entirely incorrect:
///
/// - **Byte order.** The on-disk inode is big-endian throughout. The log
///   copy is **native**-endian — the published format document says so
///   outright: *"All on-disk values are in big-endian format except the
///   journaling log which is in native endian format."* So this is a
///   swap on a little-endian host and a copy on a big-endian one, which
///   is why it goes through `to_native` rather than reversing
///   unconditionally. Only the UUID and the padding are carried across
///   untouched in either case.
/// - **The checksum is blank.** `di_crc` is a real value on disk and
///   always zero in the log. Whatever replays the record recomputes it,
///   so copying the disk value across would be wrong even though nothing
///   would complain.
///
/// A version-2 inode logs a **96-byte** core rather than 176, so the
/// length is taken from `di_version` rather than assumed.
///
/// **Only the core is converted.** A fork logged alongside it — a
/// shortform directory, an extent list — stays big-endian inside a
/// native-endian record, which is not what anyone would guess and is
/// why this function stops at the core rather than taking the whole
/// inode. Observed directly: a shortform directory's parent inode read
/// `00 00 00 80` for 128 in a record whose surrounding core was
/// little-endian.
///
/// Two features move fields, and both are read from `di_flags2` in the
/// inode itself rather than from the superblock, because it is the
/// inode's own encoding that matters:
///
/// - `bigtime` stores each timestamp as one 64-bit count; without it
///   they are a pair of 32-bit halves, which swap differently.
/// - `nrext64` moves the data-extent count to offset 24 as a 64-bit
///   field and the attribute count to 76, leaving 80 as padding.
pub fn log_dinode_from_disk(raw: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    if raw.len() < V2_LOG_DINODE_SIZE {
        return Err("inode is shorter than a v2 core");
    }
    let version = raw[offsets::VERSION];
    let size = match version {
        1 | 2 => V2_LOG_DINODE_SIZE,
        3 => LOG_DINODE_SIZE,
        _ => return Err("unrecognised inode version"),
    };
    if raw.len() < size {
        return Err("inode is shorter than its version's core");
    }

    let flags2 = if version >= 3 {
        u64::from_be_bytes(
            raw[offsets::FLAGS2..offsets::FLAGS2 + 8]
                .try_into()
                .unwrap(),
        )
    } else {
        0
    };
    let bigtime = flags2 & DI_FLAGS2_BIGTIME != 0;
    let nrext64 = flags2 & DI_FLAGS2_NREXT64 != 0;

    let mut out = raw[..size].to_vec();
    if cfg!(target_endian = "little") {
        // The disk is big-endian and the log is native, so on a
        // little-endian host every multi-byte field is reversed. On a
        // big-endian host the two agree and the copy stands as it is.
        for &(at, width) in field_layout(version, bigtime, nrext64) {
            if at + width > size {
                continue;
            }
            out[at..at + width].reverse();
        }
    }
    if version >= 3 {
        out[offsets::CRC..offsets::CRC + 4].copy_from_slice(&[0, 0, 0, 0]);
    }
    Ok(out)
}

/// The inverse of [`log_dinode_from_disk`]: the core a record holds, as
/// the disk would hold it (#90).
///
/// Recovery's half of the same conversion. The two forms are the same
/// structure at the same offsets and differ only in byte order, so this
/// is the same table of fields reversed the other way — which is why it
/// lives beside the encoder rather than in the replayer, where the two
/// could drift apart without anything noticing.
///
/// `di_crc` is left as the log holds it, which is zero: whatever writes
/// the inode out computes it, because the value depends on every field
/// this conversion has just changed.
///
/// # Errors
///
/// A core shorter than the version it declares, or a version this
/// driver does not know — both of which are a record that cannot be
/// applied rather than one to guess at.
pub fn log_dinode_to_disk(logged: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    if logged.len() < V2_LOG_DINODE_SIZE {
        return Err("logged core is shorter than a v2 core");
    }
    let version = logged[offsets::VERSION];
    let size = match version {
        1 | 2 => V2_LOG_DINODE_SIZE,
        3 => LOG_DINODE_SIZE,
        _ => return Err("unrecognised inode version"),
    };
    if logged.len() < size {
        return Err("logged core is shorter than its version's core");
    }

    // READ FROM THE LOGGED FORM, which is native — the flags that say
    // where the later fields are have not been swapped yet.
    let flags2 = if version >= 3 {
        u64::from_ne_bytes(
            logged[offsets::FLAGS2..offsets::FLAGS2 + 8]
                .try_into()
                .expect("8 bytes"),
        )
    } else {
        0
    };
    let bigtime = flags2 & DI_FLAGS2_BIGTIME != 0;
    let nrext64 = flags2 & DI_FLAGS2_NREXT64 != 0;

    let mut out = logged[..size].to_vec();
    if cfg!(target_endian = "little") {
        for &(at, width) in field_layout(version, bigtime, nrext64) {
            if at + width > size {
                continue;
            }
            out[at..at + width].reverse();
        }
    }
    Ok(out)
}

/// Offsets within the inode core, shared by the on-disk and logged forms.
mod offsets {
    pub const VERSION: usize = 4;
    pub const CRC: usize = 100;
    pub const FLAGS2: usize = 120;
}

/// Every multi-byte field, as `(offset, width)`.
///
/// Padding and the UUID are absent deliberately: they are the only spans
/// carried across without swapping, so leaving them out of the table is
/// what makes them stay put.
fn field_layout(version: u8, bigtime: bool, nrext64: bool) -> &'static [(usize, usize)] {
    // The core up to offset 96, which is all a v2 inode has.
    const COMMON: &[(usize, usize)] = &[
        (0, 2),  // di_magic
        (2, 2),  // di_mode
        (6, 2),  // unused
        (8, 4),  // di_uid
        (12, 4), // di_gid
        (16, 4), // di_nlink
        (20, 2), // di_projid_lo
        (22, 2), // di_projid_hi
        (56, 8), // di_size
        (64, 8), // di_nblocks
        (72, 4), // di_extsize
        (84, 4), // di_dmevmask
        (88, 2), // di_dmstate
        (90, 2), // di_flags
        (92, 4), // di_gen
    ];
    // v3 adds everything past di_next_unlinked.
    const V3_TAIL: &[(usize, usize)] = &[
        (96, 4),  // di_next_unlinked
        (104, 8), // di_changecount
        (112, 8), // di_lsn
        (120, 8), // di_flags2
        (128, 4), // di_cowextsize
        (152, 8), // di_ino
    ];

    // Built once per shape rather than per call. The combinations are
    // few and fixed, so the alternative is allocating on every inode.
    macro_rules! shape {
        ($name:ident, $extra:expr) => {{
            static TABLE: std::sync::OnceLock<Vec<(usize, usize)>> = std::sync::OnceLock::new();
            TABLE
                .get_or_init(|| {
                    let mut v = COMMON.to_vec();
                    v.extend_from_slice($extra);
                    v
                })
                .as_slice()
        }};
    }

    // Timestamps: one 64-bit count under bigtime, two 32-bit halves
    // otherwise. They swap differently, so the shape has to know.
    let times: &[(usize, usize)] = if bigtime {
        &[(32, 8), (40, 8), (48, 8), (144, 8)]
    } else {
        &[
            (32, 4),
            (36, 4),
            (40, 4),
            (44, 4),
            (48, 4),
            (52, 4),
            (144, 4),
            (148, 4),
        ]
    };
    // Extent counts move under nrext64.
    let counts: &[(usize, usize)] = if nrext64 {
        &[(24, 8), (76, 4)]
    } else {
        &[(76, 4), (80, 2)]
    };

    match (version >= 3, bigtime, nrext64) {
        (false, _, _) => {
            // A v2 core stops at 96 and has no bigtime or nrext64.
            shape!(
                v2,
                &[
                    (32, 4),
                    (36, 4),
                    (40, 4),
                    (44, 4),
                    (48, 4),
                    (52, 4),
                    (76, 4),
                    (80, 2)
                ]
            )
        }
        (true, true, false) => shape!(v3_bt, &[V3_TAIL, times, counts].concat()),
        (true, true, true) => shape!(v3_bt_nr, &[V3_TAIL, times, counts].concat()),
        (true, false, false) => shape!(v3_lt, &[V3_TAIL, times, counts].concat()),
        (true, false, true) => shape!(v3_lt_nr, &[V3_TAIL, times, counts].concat()),
    }
}

/// The transaction header's type field.
///
/// It read `0x28` in all 53 transactions measured, across twelve
/// different filesystem operations, so it does not identify the
/// operation. It identifies the checkpoint — see
/// [`crate::log_write`]'s note on what a record actually contains.
pub const XFS_TRANS_CHECKPOINT: u32 = 0x28;

/// The largest payload one record may carry on a log whose in-core
/// buffers are `iclog_size` bytes.
///
/// # WHY IT IS CHECKED RATHER THAN SUBTRACTED
///
/// This was `head.iclog_size as usize - BBSIZE` inline. `log::head` now
/// refuses an `h_size` below one basic block, so the underflow should be
/// unreachable through that path — but [`Head`] has public fields and can
/// be built by a caller, and a guard that switches itself off on exactly
/// the input it exists to catch is worse than no guard at all.
///
/// The failure was profile-dependent and worst in the profile that ships.
/// In debug `0usize - 512` panics; in release, which is what CI runs and
/// what `chores.yml` builds, it is `usize::MAX - 511`, so the size check
/// below it admits every payload there is and the record goes out sized
/// against an `h_size` the kernel will size its recovery buffer from.
///
/// # Public, so that `encode_record`'s precondition can be checked
///
/// [`encode_record`] panics past this size, and a documented panic a
/// caller cannot test for is only half a contract (#131).
pub fn max_payload(iclog_size: u32) -> Result<usize> {
    // A RECORD THIS WRITER CANNOT DESCRIBE IS REFUSED, NOT TRUNCATED.
    //
    // `encode_record` emits exactly one header block. A reader — this
    // crate's own `log::header_blocks`, and the kernel's
    // `l_iclog_heads` — works out how many header blocks a record has
    // from `h_size` ALONE, and `encode_record` writes `h_size` straight
    // back out of `placement.iclog_size`. So on a log whose `h_size` is
    // above 32 KiB, which `logbsize=64k` and larger produce and which is
    // an ordinary mount option, every record this writer emits declares
    // two header blocks and carries one — whatever its payload size.
    //
    // That is worth being precise about, because it is not the
    // payload-dependent problem it looks like: capping the payload does
    // not make such a record well-formed, since the header still
    // declares the larger `h_size`. Nothing short of emitting the extra
    // header blocks does, and until that exists the honest answer is to
    // refuse the write rather than lay down a record that recovery will
    // reject or, worse, replay with its payload's first words replaced
    // by cycle numbers.
    if iclog_size > XLOG_HEADER_CYCLE_SIZE {
        return Err(Error::UnsupportedFeature(format!(
            "the log's records are {iclog_size} bytes, so their headers span more than \
             one basic block; writing a multi-block record header is not implemented"
        )));
    }
    (iclog_size as usize).checked_sub(BBSIZE).ok_or_else(|| {
        Error::CorruptLog(format!(
            "the log's records are {iclog_size} bytes, which cannot hold even the \
             {BBSIZE}-byte header block"
        ))
    })
}

/// Write one checkpoint into the log at `head`.
///
/// Returns the sequence number the record was given, which is what
/// orders it against everything already there.
///
/// # What this does not do
///
/// It does not wrap. A record that will not fit between `head.block`
/// and the end of the ring is refused rather than split, because the
/// two halves would need separate cycle numbers and a reader that gets
/// that wrong replays a record that was never committed. A log with
/// room only past the wrap therefore reports full.
///
/// It also does not move the tail: `h_tail_lsn` is whatever the caller
/// names. [`append_at`] names the record itself, which is correct while it
/// is the only outstanding checkpoint; a mount writing several passes the
/// first of them through [`append_at_with_tail`], because a tail past a
/// record recovery still needs is how a filesystem loses a transaction it
/// was told had committed (#89).
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] when the record does not fit before the
/// wrap or exceeds the in-core buffer size, and [`Error::Io`] from the
/// device.
pub fn append_at(
    device: &dyn fs_core::BlockDevice,
    sb: &Superblock,
    head: &Head,
    tid: u32,
    ops: &[Op],
) -> Result<u64> {
    append_at_with_tail(device, sb, head, tid, ops, lsn_of(head))
}

/// The empty transaction [`append_pad`] fills the end of the ring with.
fn pad_ops(tid: u32) -> Vec<Op> {
    vec![
        Op {
            flags: XLOG_START_TRANS,
            data: Vec::new(),
        },
        Op {
            flags: 0,
            data: trans_header(tid, XFS_TRANS_CHECKPOINT, 0),
        },
        Op {
            flags: XLOG_COMMIT_TRANS,
            data: Vec::new(),
        },
    ]
}

/// Whether a checkpoint of `needed` basic blocks starts again at the
/// beginning of the ring rather than at a head with `free` left before
/// the wrap.
///
/// It does when it does not fit, and also when it would fit but leave a
/// gap no [`append_pad`] record fits in: the next wrap has to fill that
/// gap, and a header block alone holds no transaction. Wrapping now pads
/// the larger gap in front of it instead.
pub fn wraps_first(needed: u32, free: u32, tid: u32) -> bool {
    let pad = 1 + payload(tid, &pad_ops(tid)).len().div_ceil(BBSIZE) as u32;
    needed > free || (free > needed && free - needed < pad)
}

/// Refuse, before anything is written, a checkpoint whose first record
/// would start at `block` off the log's stripe unit, or whose wrap leaves a
/// gap of `gap` basic blocks too small for the pad record.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`], with the reason [`append_at`] or
/// [`append_pad`] would give.
pub fn check_placement(sb: &Superblock, block: u32, gap: u32, tid: u32) -> Result<()> {
    let alignment_blocks = sb.logsunit.max(BBSIZE as u32) / BBSIZE as u32;
    if !block.is_multiple_of(alignment_blocks) {
        return Err(Error::UnsupportedFeature(format!(
            "log head block {block} is not aligned to the {}-byte log stripe unit",
            sb.logsunit
        )));
    }
    if gap > 0 {
        let want = (gap as usize - 1) * BBSIZE;
        let needs = payload(tid, &pad_ops(tid)).len();
        if needs > want {
            return Err(Error::UnsupportedFeature(format!(
                "the gap at the end of the log is {want} bytes and an empty record needs {needs}"
            )));
        }
    }
    Ok(())
}

/// Fill the ring from `head` to its end with one record that does nothing.
///
/// A record may not straddle the wrap, so a writer that will not split one
/// has to leave the blocks at the end of the ring unused — and a gap is not
/// something a reader can cross. The kernel's log head search walks the
/// cycle number stamped in every block and expects exactly one place where
/// it changes; blocks never written carry cycle zero, and a reader that
/// meets them reports `failed to locate log tail` and refuses the mount.
///
/// So the gap is filled rather than left: an empty transaction, padded out
/// to the end of the ring, in the cycle the records before it belong to.
/// Recovery reads it, finds a transaction with no items, and applies
/// nothing (#89).
///
/// # Errors
///
/// As [`append_at`], and [`Error::UnsupportedFeature`] if the gap is larger
/// than one record's payload can cover.
pub fn append_pad(
    device: &dyn fs_core::BlockDevice,
    sb: &Superblock,
    head: &Head,
    tid: u32,
    tail_lsn: u64,
) -> Result<u64> {
    let ops = pad_ops(tid);
    let payload = payload(tid, &ops);
    // The header block, then everything left of the ring.
    let want = (head.free_blocks as usize - 1) * BBSIZE;
    if payload.len() > want {
        return Err(Error::UnsupportedFeature(format!(
            "the gap at the end of the log is {want} bytes and an empty record needs {}",
            payload.len()
        )));
    }
    let mut padded = payload;
    padded.resize(want, 0);
    let lsn = lsn_of(head);
    let placement = Placement {
        block: head.block,
        cycle: head.cycle,
        prev_block: head.prev_block,
        tail_lsn,
        uuid: sb.uuid,
        iclog_size: head.iclog_size,
    };
    let bytes = encode_record(&placement, ops.len() as u32, &padded);
    let at = sb.fsblock_offset(sb.logstart) + u64::from(head.block) * BBSIZE as u64;
    device.write_at(at, &bytes)?;
    device.flush()?;
    Ok(lsn)
}

/// How many basic blocks a record of `ops` occupies: its header block, and
/// its payload rounded up.
///
/// A caller that has to decide whether the record fits in what is left of
/// the ring needs this before it writes anything (#89).
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] when the payload exceeds what an in-core
/// buffer of `iclog_size` can hold, which is the same refusal appending it
/// would give.
pub fn record_blocks(tid: u32, ops: &[Op], iclog_size: u32) -> Result<u32> {
    let payload = payload(tid, ops);
    let max_payload = max_payload(iclog_size)?;
    if payload.len() > max_payload {
        return Err(Error::UnsupportedFeature(format!(
            "the checkpoint is {} bytes and the log's records hold at most {max_payload}; \
             splitting one across records is not implemented",
            payload.len()
        )));
    }
    Ok(1 + payload.len().div_ceil(BBSIZE) as u32)
}

/// Reserve the log's stripe padding as well as the header and operations.
/// Linux v6.1's xlog_calc_iclog_size and xlog_state_switch_iclogs round
/// both the write and the next record position to sb_logsunit.
pub(crate) fn record_blocks_for_log(
    tid: u32,
    ops: &[Op],
    iclog_size: u32,
    logsunit: u32,
) -> Result<u32> {
    let alignment = logsunit.max(BBSIZE as u32);
    if !alignment.is_multiple_of(BBSIZE as u32) {
        return Err(Error::UnsupportedFeature(format!(
            "log stripe unit {logsunit} is not a whole basic block"
        )));
    }
    let blocks = record_blocks(tid, ops, iclog_size)?;
    let aligned =
        (u64::from(blocks) * BBSIZE as u64).div_ceil(u64::from(alignment)) * u64::from(alignment);
    if aligned > u64::from(iclog_size) {
        return Err(Error::UnsupportedFeature(format!(
            "stripe-aligned log record needs {aligned} bytes but the log buffer holds {iclog_size}"
        )));
    }
    Ok((aligned / BBSIZE as u64) as u32)
}

/// Divide one checkpoint's operations into records, each of which fits
/// an in-core log buffer (#216).
///
/// A checkpoint is not required to fit one record. The kernel writes a
/// large one as a sequence of them, and this driver refused it instead —
/// so a truncate that frees three thousand separate runs, which is what
/// an ordinary fragmented file leaves behind, could not be performed at
/// all.
///
/// # What ties the records together
///
/// The transaction id. Every operation carries it, recovery gathers
/// operations by it, and the transaction is applied when its `COMMIT`
/// arrives — which is in the last record. So the split needs no marker
/// of its own at an operation boundary: the first record holds the
/// `START`, the last holds the `COMMIT`, and the ones between are
/// ordinary records whose operations happen to belong to a transaction
/// that began earlier.
///
/// # Why the division is at operation boundaries
///
/// An operation split in the middle is a different thing again: the two
/// halves carry `XLOG_OP_TRUNCATED` and `XLOG_OP_CONTINUATION`, and
/// recovery joins them before reading the item. Nothing this driver
/// writes needs it — the largest operation it emits is one filesystem
/// block of a tree, and a record holds several — so an operation that
/// alone exceeds a record is refused, which is a far narrower refusal
/// than the one this replaces and says which operation it was.
pub fn split_into_records(ops: &[Op], iclog_size: u32) -> Result<Vec<Vec<Op>>> {
    let max_payload = max_payload(iclog_size)?;
    let mut out: Vec<Vec<Op>> = Vec::new();
    let mut current: Vec<Op> = Vec::new();
    let mut used = 0usize;

    for op in ops {
        let cost = OP_HEADER_SIZE + op.data.len();
        if cost > max_payload {
            return Err(Error::UnsupportedFeature(format!(
                "one operation of this checkpoint is {cost} bytes and the log's records \
                 hold at most {max_payload}; splitting a single operation across records \
                 is not implemented"
            )));
        }
        if used + cost > max_payload {
            out.push(std::mem::take(&mut current));
            used = 0;
        }
        used += cost;
        current.push(op.clone());
    }
    if !current.is_empty() {
        out.push(current);
    }
    // A checkpoint with no operations is not one; the caller always
    // builds at least a start and a commit.
    if out.is_empty() {
        out.push(Vec::new());
    }
    Ok(out)
}

/// How many basic blocks the records of `groups` occupy in total.
pub fn blocks_for_records(tid: u32, groups: &[Vec<Op>]) -> usize {
    groups
        .iter()
        .map(|ops| 1 + payload(tid, ops).len().div_ceil(BBSIZE))
        .sum()
}

/// The sequence number a record written at `head` is given: its cycle and
/// its block, which is what orders it against everything already there.
pub fn lsn_of(head: &Head) -> u64 {
    (u64::from(head.cycle) << 32) | u64::from(head.block)
}

/// [`append_at`], naming `tail_lsn` as the oldest record recovery still
/// needs rather than assuming it is this one.
///
/// # Errors
///
/// As [`append_at`].
pub fn append_at_with_tail(
    device: &dyn fs_core::BlockDevice,
    sb: &Superblock,
    head: &Head,
    tid: u32,
    ops: &[Op],
    tail_lsn: u64,
) -> Result<u64> {
    let payload = payload(tid, ops);

    // The kernel sizes its in-core buffers from `h_size` and reads a
    // record into one of them, so a payload larger than a buffer less
    // its header block cannot be read back however well it is written.
    let max_payload = max_payload(head.iclog_size)?;
    if payload.len() > max_payload {
        return Err(Error::UnsupportedFeature(format!(
            "the checkpoint is {} bytes and the log's records hold at most {max_payload}; \
             splitting one across records is not implemented",
            payload.len()
        )));
    }

    let record_blocks = record_blocks_for_log(tid, ops, head.iclog_size, sb.logsunit)? as usize;
    let alignment_blocks = sb.logsunit.max(BBSIZE as u32) / BBSIZE as u32;
    if !head.block.is_multiple_of(alignment_blocks) {
        return Err(Error::UnsupportedFeature(format!(
            "log head block {} is not aligned to the {}-byte log stripe unit",
            head.block, sb.logsunit
        )));
    }
    if record_blocks > head.free_blocks as usize {
        return Err(Error::UnsupportedFeature(format!(
            "the checkpoint needs {record_blocks} basic blocks and only {} remain before \
             the log wraps; writing across the wrap is not implemented",
            head.free_blocks
        )));
    }

    // Include stripe padding in h_len, as Linux does. The header plus
    // payload occupies a whole log stripe; h_num_logops excludes padding.
    let padded = (record_blocks - 1) * BBSIZE;
    let mut payload = payload;
    payload.resize(padded, 0);

    let lsn = lsn_of(head);
    let placement = Placement {
        block: head.block,
        cycle: head.cycle,
        prev_block: head.prev_block,
        tail_lsn,
        uuid: sb.uuid,
        iclog_size: head.iclog_size,
    };
    let bytes = encode_record(&placement, ops.len() as u32, &payload);

    let at = sb.fsblock_offset(sb.logstart) + u64::from(head.block) * BBSIZE as u64;
    device.write_at(at, &bytes)?;
    device.flush()?;
    Ok(lsn)
}

/// Find the head and write one checkpoint there.
///
/// `build` receives the transaction id, because the id has to be woven
/// into every operation and is derived from where the record lands —
/// which is not known until the head has been found.
///
/// # Errors
///
/// As [`crate::log::head`] and [`append_at`].
pub fn append<F>(device: &dyn fs_core::BlockDevice, sb: &Superblock, build: F) -> Result<u64>
where
    F: FnOnce(u32) -> Vec<Op>,
{
    let head = crate::log::head(device, sb)?;
    let tid = transaction_id(&head);
    append_at(device, sb, &head, tid, &build(tid))
}

/// A transaction id for a checkpoint written at `head`.
///
/// The id only has to tie a checkpoint's operations to each other and
/// differ from its neighbours', so deriving it from the position gives
/// both properties without a counter to keep. The high bit is set so it
/// can never come out zero, which the kernel treats as no transaction at
/// all.
pub fn transaction_id(head: &Head) -> u32 {
    0x8000_0000 | (head.cycle.rotate_left(16) ^ head.block) & 0x7fff_ffff
}

impl Filesystem {
    /// Log a new core for `ino` without writing it to the inode itself.
    ///
    /// `disk_core` is the core in its **on-disk** big-endian form, as
    /// [`Filesystem::read_inode_raw`] returns it; the conversion to
    /// what the log stores happens here.
    ///
    /// The inode on disk is deliberately left alone. That is what the
    /// log is for: the record is the durable statement of the change,
    /// and whatever mounts the filesystem next applies it. It also makes
    /// the operation checkable — if the core on disk changes, something
    /// replayed the record, and if it does not, nothing did.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// and as [`append`] otherwise.
    pub fn log_inode_core(&self, ino: u64, disk_core: &[u8]) -> Result<u64> {
        self.writable_device()?;
        let core = log_dinode_from_disk(disk_core).map_err(|why| {
            Error::UnsupportedFeature(format!("inode {ino} cannot be logged: {why}"))
        })?;
        let buffer = self.inode_buffer(ino)?;

        // Every refusal this operation has is behind us and the next
        // statement writes. See `Filesystem::commit_record`.
        let lsn = self.commit_record(|tid| {
            vec![
                Op {
                    flags: XLOG_START_TRANS,
                    data: Vec::new(),
                },
                Op {
                    flags: 0,
                    data: trans_header(tid, XFS_TRANS_CHECKPOINT, 2),
                },
                Op {
                    flags: 0,
                    data: inode_log_format(ino, XFS_ILOG_CORE, &buffer),
                },
                Op {
                    flags: 0,
                    data: core,
                },
                Op {
                    flags: XLOG_COMMIT_TRANS,
                    data: Vec::new(),
                },
            ]
        })?;

        // What the record says is now what this mount reads (#89).
        self.logged_inode(ino, disk_core, &[])?;

        Ok(lsn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------
    // The cycle-data assertion stays unreachable
    // -----------------------------------------------------------------

    /// `encode_record` asserts that a record fits in the 64 cycle-data
    /// entries one header block holds, and says in its comment that
    /// `max_payload` refuses everything that could break it. That is
    /// true, and this is what keeps it true.
    ///
    /// The assertion cannot be reached from any argument, so there is no
    /// test that trips it. What can go wrong instead is the gate moving:
    /// raise `XLOG_HEADER_CYCLE_SIZE`, or relax the refusal to admit a
    /// bigger `iclog_size`, and the assertion starts firing on ordinary
    /// writes -- a panic in a shipped build, on a mount option as
    /// ordinary as `logbsize=64k`.
    ///
    /// So the bound gets asserted directly, over every size the refusal
    /// admits.
    #[test]
    fn no_payload_the_refusal_admits_needs_more_cycle_entries_than_exist() {
        // The range is a fixed 128 KiB and NOT derived from
        // `XLOG_HEADER_CYCLE_SIZE`, because the constant is one of the
        // things being policed. A range that stops where the gate
        // currently stops asks nothing about a gate that moved, and
        // would pass unchanged after the exact edit this test exists to
        // catch. 128 KiB covers `logbsize` up to twice the largest the
        // kernel accepts.
        let mut accepted = 0;
        for iclog_size in (BBSIZE as u32..=128 * 1024).step_by(BBSIZE) {
            let Ok(payload) = max_payload(iclog_size) else {
                continue;
            };
            accepted += 1;
            let blocks = payload.div_ceil(BBSIZE);
            assert!(
                blocks <= XLOG_CYCLE_DATA_ENTRIES,
                "a {iclog_size}-byte record admits a {payload}-byte payload, which is \
                 {blocks} basic blocks against the {XLOG_CYCLE_DATA_ENTRIES} entries a \
                 single header block holds"
            );
        }
        // Without this the loop above passes by admitting nothing, which
        // is the shape of vacuous test this repository keeps finding.
        assert!(accepted > 1, "the refusal admitted {accepted} sizes");
    }

    /// And the refusal really does refuse, at both ends. A `max_payload`
    /// that returned `Ok` for everything would satisfy the bound above
    /// only by accident of the loop's own range.
    #[test]
    fn a_record_size_outside_the_admitted_range_is_refused() {
        // Above: the header would span more than one basic block.
        let err = max_payload(XLOG_HEADER_CYCLE_SIZE + BBSIZE as u32)
            .expect_err("a record whose header spans two blocks is refused");
        assert!(
            format!("{err}").contains("more than one basic block"),
            "{err}"
        );

        // Below: too small to hold even the header block.
        let err = max_payload(BBSIZE as u32 / 2)
            .expect_err("a record smaller than its own header is refused");
        assert!(format!("{err}").contains("cannot hold even"), "{err}");
    }

    /// The buffer is counted in whole clusters from the inode chunk's start
    /// in its allocation group, as `xfs_imap` counts it, and the remainder
    /// is the offset inside it. The groups here are 262,152 one-KiB blocks,
    /// not a whole number of 16-block clusters, so counting from the start
    /// of the device would put group 1's buffers 8 blocks early (#670).
    #[test]
    fn the_cluster_is_counted_from_the_chunk_in_its_group() {
        let plan = crate::mkfs::plan(
            2 * 262_152 * 1024,
            &crate::mkfs::Options {
                block_size: 1024,
                agcount: Some(2),
                ..Default::default()
            },
        )
        .expect("plan");
        let sb = plan.superblock();
        assert_eq!(
            (sb.agblocks, sb.inoalignmt, sb.inode_cluster_bytes()),
            (262_152, 32, 16384)
        );

        // (group, block in group, inode in block) -> (blkno, boffset).
        for ((ag, agbno, index), blkno, boffset) in [
            ((0u32, 64u32, 0u32), 128u64, 0u32), // a chunk's first inode
            ((0, 69, 1), 128, 5632),             // inside its first cluster
            ((1, 64, 0), 524_432, 0),            // group 1 starts mid-cluster
            ((1, 69, 1), 524_432, 5632),
            ((1, 83, 1), 524_464, 3584), // the chunk's second cluster
        ] {
            let ino = sb.join_ino(ag, (agbno << sb.inopblog) | index);
            let got = InodeBuffer::in_chunk(sb, ino, agbno - agbno % 32);
            assert_eq!(
                got,
                InodeBuffer {
                    blkno,
                    len: 16384 / BBSIZE as u32,
                    boffset,
                },
                "inode {ino} (group {ag}, block {agbno}, inode {index})"
            );
            let at = sb.ag_offset(ag) + u64::from(agbno) * 1024 + u64::from(index) * 512;
            assert_eq!(
                got.blkno * BBSIZE as u64 + u64::from(got.boffset),
                at,
                "the buffer and the offset within it must add back up to the inode"
            );
        }
    }

    /// A v5 volume with 4 KiB blocks, 512-byte inodes and no useful inode
    /// alignment (`sb_inoalignmt` 1), as `xfs_ialloc_setup_geometry` sees it:
    /// the scaled 16 KiB cluster needs an alignment of 4 blocks, so the
    /// cluster falls back to 8 KiB (2 blocks), and with the alignment below a
    /// cluster `inoalign_mask` is 0.
    fn unaligned_4k() -> Superblock {
        let plan = crate::mkfs::plan(
            512 * 1024 * 1024,
            &crate::mkfs::Options {
                block_size: 4096,
                agcount: Some(1),
                ..Default::default()
            },
        )
        .expect("plan");
        let mut sb = plan.superblock().clone();
        assert_eq!(sb.inodesize, 512);
        sb.inoalignmt = 1;
        sb
    }

    #[test]
    fn the_cluster_size_falls_back_when_the_alignment_cannot_hold_the_scaled_one() {
        let sb = unaligned_4k();
        assert_eq!(sb.inode_cluster_bytes(), 8192);
    }

    /// Linux's example: the chunk the inode B+tree records at group block 65,
    /// off any cluster boundary counted from the group's start. Its first
    /// inode is in the 2-block cluster at 65, basic block 520.
    #[test]
    fn an_unaligned_chunk_is_counted_from_its_own_start() {
        let sb = unaligned_4k();
        let ino = sb.join_ino(0, 65 << sb.inopblog);
        assert_eq!(
            InodeBuffer::in_chunk(&sb, ino, 65),
            InodeBuffer {
                blkno: 520,
                len: 16,
                boffset: 0
            }
        );
        // Block 68, inode 3: the chunk's second cluster, 67..69.
        let ino = sb.join_ino(0, (68 << sb.inopblog) | 3);
        assert_eq!(
            InodeBuffer::in_chunk(&sb, ino, 65),
            InodeBuffer {
                blkno: 67 * 8,
                len: 16,
                boffset: (8 + 3) * 512
            }
        );
    }

    /// The inode B+tree over `starts` (full chunks, in the order given),
    /// laid out by the writer's own builder at group blocks from 1000 up, and
    /// the AGI that points at it.
    fn inode_tree(
        sb: &Superblock,
        starts: &[u32],
    ) -> (crate::ag::Agi, std::collections::HashMap<u32, Vec<u8>>) {
        use crate::inode_btree::{encode, encode_key, shape, InodeChunk, Which};
        let shape = shape(Which::All, sb.is_v5());
        let chunks: Vec<InodeChunk> = starts
            .iter()
            .map(|&startino| InodeChunk {
                startino,
                holemask: 0,
                count: 64,
                freecount: 0,
                free: 0,
            })
            .collect();
        let levels = crate::ag_btree::plan(shape, sb.blocksize, sb.is_v5(), chunks.len())
            .expect("plan the tree");
        let blocks: Vec<u32> = (1000..).take(levels.iter().sum()).collect();
        let sparse = sb.has_sparse_inodes();
        let built = crate::ag_btree::build(
            sb,
            shape,
            0,
            &chunks,
            &blocks,
            |buf, at, c| encode(buf, at, c, sparse),
            |buf, at, below| encode_key(buf, at, &below[0]),
        )
        .expect("build the tree");
        let agi = crate::ag::Agi {
            seqno: 0,
            length: sb.agblocks,
            count: 64 * starts.len() as u32,
            root: *blocks.last().unwrap(),
            level: levels.len() as u32,
            freecount: 0,
            newino: starts[0],
            free_root: 0,
            free_level: 0,
            unlinked: [u32::MAX; crate::ag::XFS_AGI_UNLINKED_BUCKETS],
        };
        (
            agi,
            built.into_iter().map(|b| (b.agblock, b.bytes)).collect(),
        )
    }

    /// `chunk_block_of` over `tree`, and how many of its blocks it read.
    fn looked_up(
        sb: &Superblock,
        (agi, tree): &(crate::ag::Agi, std::collections::HashMap<u32, Vec<u8>>),
        agino: u32,
    ) -> (Option<u32>, usize) {
        let mut reads = 0;
        let found = chunk_block_of(sb, agi, sb.agblocks, agino, |b| {
            reads += 1;
            Ok(tree[&b].clone())
        })
        .expect("look the inode up");
        (found, reads)
    }

    /// Where the alignment does not say where a chunk starts, the inode
    /// B+tree does: the record with the greatest start at or below the inode.
    #[test]
    fn the_chunk_of_an_unaligned_inode_comes_from_the_inode_tree() {
        let sb = unaligned_4k();
        let tree = inode_tree(
            &sb,
            &[9 << sb.inopblog, 65 << sb.inopblog, 130 << sb.inopblog],
        );
        let agino = (68 << sb.inopblog) | 3;
        assert_eq!(looked_up(&sb, &tree, agino), (Some(65), 1));
        assert_eq!(looked_up(&sb, &tree, 8 << sb.inopblog).0, None);
        // Past the chunk's 64 inodes: no record holds it.
        assert_eq!(looked_up(&sb, &tree, (73 << sb.inopblog) | 1).0, None);
    }

    /// The lookup reads one block per level of the tree, not the tree (#676),
    /// and answers as the greatest start at or below the inode does. Three
    /// levels on 1 KiB blocks: 7,300 chunks, every other 32-block stretch.
    #[test]
    fn an_unaligned_inode_is_found_by_reading_one_path_of_a_three_level_tree() {
        let plan = crate::mkfs::plan(
            512 * 1024 * 1024,
            &crate::mkfs::Options {
                block_size: 1024,
                agcount: Some(1),
                ..Default::default()
            },
        )
        .expect("plan");
        let mut sb = plan.superblock().clone();
        sb.inoalignmt = 1;
        let first = 2000 << sb.inopblog;
        let starts: Vec<u32> = (0..7300).map(|k| first + k * 128).collect();
        let tree = inode_tree(&sb, &starts);
        assert_eq!(tree.0.level, 3, "the tree is three levels deep");
        assert!(tree.1.len() > 100, "{} blocks", tree.1.len());

        let expect = |agino: u32| {
            starts
                .iter()
                .rev()
                .find(|&&s| s <= agino)
                .filter(|&&s| agino - s < 64)
                .map(|&s| s >> sb.inopblog)
        };
        for agino in (first - 64..first + 7300 * 128 + 64).step_by(37) {
            let (found, reads) = looked_up(&sb, &tree, agino);
            assert_eq!(found, expect(agino), "inode {agino}");
            assert_eq!(reads, 3, "inode {agino}: one block per level");
        }
    }

    /// Linux takes the record its binary search stops at, the greatest start
    /// at or below the inode on a block in order, and refuses when that one
    /// does not hold the inode (#677). On a leaf out of order it stops at 64,
    /// whose chunk ends at 127, so inode 200 is refused although the record
    /// at 192 holds it; the old scan took 192.
    #[test]
    fn the_record_is_the_one_linux_stops_at_even_when_another_holds_the_inode() {
        let sb = unaligned_4k();
        let tree = inode_tree(&sb, &[64, 320, 192]);
        assert_eq!(looked_up(&sb, &tree, 200), (None, 1));
        assert_eq!(looked_up(&sb, &tree, 100), (Some(64 >> sb.inopblog), 1));
    }

    /// The published 0.14.2 call still builds and still answers as it did:
    /// the device offset rounded down to the cluster.
    #[test]
    #[allow(deprecated)]
    fn the_device_counted_cluster_is_kept_for_callers_of_0_14() {
        assert_eq!(
            InodeBuffer::containing(65536u64, 16384u32),
            InodeBuffer {
                blkno: 128,
                len: 32,
                boffset: 0
            }
        );
        assert_eq!(
            InodeBuffer::containing(0x13e00, 16384),
            InodeBuffer {
                blkno: 128,
                len: 32,
                boffset: 15872
            }
        );
    }

    /// The in-memory lookup a create uses for the records it is changing
    /// (#681) answers as `xfs_imap_lookup` does: the greatest start at or
    /// below the inode, and nothing when that record does not reach it, even
    /// if an overlapping earlier one would.
    #[test]
    fn a_pending_record_is_found_as_linux_finds_it() {
        let sb = unaligned_4k();
        let chunk = |block: u32| crate::inode_btree::InodeChunk {
            startino: block << sb.inopblog,
            holemask: 0,
            count: 64,
            freecount: 64,
            free: u64::MAX,
        };
        let chunks = [chunk(9), chunk(24), chunk(65)];
        assert_eq!(chunk_block_in(&sb, &chunks, 24 << sb.inopblog), Some(24));
        assert_eq!(
            chunk_block_in(&sb, &chunks, (27 << sb.inopblog) | 5),
            Some(24)
        );
        assert_eq!(chunk_block_in(&sb, &chunks, 8 << sb.inopblog), None);
        assert_eq!(chunk_block_in(&sb, &chunks, 40 << sb.inopblog), None);
        // Overlapping records, blocks 9..=16 and 12..=19: block 16 is in both,
        // and the greatest start, 12, is the one taken. Block 18, after a record
        // ending at 16 and before one starting at 20, is in neither.
        let overlapping = [chunk(9), chunk(12)];
        assert_eq!(
            chunk_block_in(&sb, &overlapping, 16 << sb.inopblog),
            Some(12)
        );
        assert_eq!(
            chunk_block_in(&sb, &[chunk(9), chunk(20)], 18 << sb.inopblog),
            None
        );
    }

    fn placement(iclog_size: u32) -> Placement {
        Placement {
            block: 0,
            cycle: 1,
            prev_block: u32::MAX,
            tail_lsn: 0,
            uuid: [0xAB; 16],
            iclog_size,
        }
    }

    /// THE RECORD THIS WRITER CANNOT DESCRIBE, AND IT IS NOT ABOUT THE
    /// PAYLOAD.
    ///
    /// `encode_record` emits one header block and writes `h_size`
    /// straight back out of `placement.iclog_size`. A reader works out
    /// how many header blocks a record has from `h_size` alone. So on a
    /// log whose `h_size` is above 32 KiB — `logbsize=64k`, an ordinary
    /// mount option — a record with a ONE-BLOCK payload already declares
    /// two header blocks and carries one.
    ///
    /// This is the measurement that says capping the payload is not a
    /// fix, and that refusing the write is.
    #[test]
    fn a_64k_log_makes_even_a_tiny_record_claim_two_header_blocks() {
        let bytes = encode_record(&placement(64 * 1024), 1, &[0x11; 64]);
        assert_eq!(
            crate::log::header_blocks(&bytes[..BBSIZE]),
            2,
            "the reader expects two header blocks"
        );
        // ...while the writer emitted one, followed immediately by the
        // payload it stamped.
        assert_eq!(
            bytes.len(),
            BBSIZE * 2,
            "one header block plus one payload block"
        );
    }

    /// So `max_payload` refuses such a log outright rather than handing
    /// back a capacity for a record that cannot be written correctly.
    #[test]
    fn a_log_whose_headers_span_more_than_one_block_is_refused() {
        for size in [64 * 1024u32, 128 * 1024, 256 * 1024] {
            let err = max_payload(size).expect_err("must be refused");
            assert!(
                matches!(err, Error::UnsupportedFeature(_)),
                "iclog_size {size} gave {err:?}"
            );
        }
    }

    /// The control, and the boundary: 32 KiB is the largest log whose
    /// record headers fit in one block, and it must still work.
    #[test]
    fn a_32k_log_is_still_written_with_one_header_block() {
        let capacity = max_payload(XLOG_HEADER_CYCLE_SIZE).expect("32 KiB is writable");
        assert_eq!(capacity, XLOG_HEADER_CYCLE_SIZE as usize - BBSIZE);

        let bytes = encode_record(&placement(XLOG_HEADER_CYCLE_SIZE), 1, &[0x22; 64]);
        assert_eq!(
            crate::log::header_blocks(&bytes[..BBSIZE]),
            1,
            "a 32 KiB log's records have a single header block"
        );
    }

    /// THE LAST ACCEPTED PAYLOAD, which is the edge the refusal test
    /// below cannot reach.
    ///
    /// `XLOG_CYCLE_DATA_ENTRIES` payload blocks is exactly what one
    /// header block's `h_cycle_data` array describes, so it is legal and
    /// must encode. `the_largest_admitted_payload_still_fits_the_cycle_data`
    /// looks like it covers this and does not: it goes through
    /// `max_payload(32 KiB)`, which is `32768 - 512` and therefore 63
    /// blocks — one short. The refusal test uses 65, the first refused.
    /// Without this, `blocks <= ENTRIES` could become `blocks <` and
    /// nothing would fail.
    #[test]
    fn exactly_the_cycle_data_capacity_is_accepted() {
        let payload = vec![0x55u8; XLOG_CYCLE_DATA_ENTRIES * BBSIZE];
        let bytes = encode_record(&placement(XLOG_HEADER_CYCLE_SIZE), 1, &payload);
        assert_eq!(
            bytes.len(),
            (XLOG_CYCLE_DATA_ENTRIES + 1) * BBSIZE,
            "one header block plus {XLOG_CYCLE_DATA_ENTRIES} payload blocks"
        );
        // Every one of them stamped, including the last — the entry the
        // array only just has room for.
        for k in 0..XLOG_CYCLE_DATA_ENTRIES {
            let at = BBSIZE + k * BBSIZE;
            assert_eq!(
                &bytes[at..at + 4],
                &1u32.to_be_bytes(),
                "payload block {k} was not cycle-stamped"
            );
        }
    }

    /// `encode_record` is `pub`, so a caller can reach it without going
    /// through `append_at`'s bound — the same reachability that made
    /// `max_payload` worth extracting.
    ///
    /// It must refuse loudly rather than clamp. The clamp was silent:
    /// blocks 64 and beyond were neither cycle-stamped nor had their
    /// displaced first word saved anywhere, so recovery would replay
    /// them with four bytes of cycle number in place of the item bytes
    /// that belong there — a corrupt replay from a write that reported
    /// success.
    #[test]
    #[should_panic(expected = "cycle-data entries")]
    fn a_payload_past_the_cycle_data_is_refused_rather_than_truncated() {
        // 65 payload blocks: one more than a single header block can
        // describe.
        let payload = vec![0x44u8; 65 * BBSIZE];
        let _ = encode_record(&placement(XLOG_HEADER_CYCLE_SIZE), 1, &payload);
    }

    /// Every payload `max_payload` admits must fit the 64 cycle-data
    /// entries a single header block holds, so the assertion in
    /// `encode_record` can never fire. This walks the largest one.
    #[test]
    fn the_largest_admitted_payload_still_fits_the_cycle_data() {
        let capacity = max_payload(XLOG_HEADER_CYCLE_SIZE).expect("capacity");
        let bytes = encode_record(&placement(XLOG_HEADER_CYCLE_SIZE), 1, &vec![0x33; capacity]);
        let blocks = (bytes.len() / BBSIZE) - 1;
        assert!(
            blocks <= XLOG_CYCLE_DATA_ENTRIES,
            "{blocks} payload blocks against {XLOG_CYCLE_DATA_ENTRIES} cycle-data entries"
        );
        // And every one of them was stamped: no block keeps its original
        // first word, which is what the silent `.min(64)` truncation used
        // to leave behind.
        for k in 0..blocks {
            let at = BBSIZE + k * BBSIZE;
            assert_eq!(
                &bytes[at..at + 4],
                &1u32.to_be_bytes(),
                "payload block {k} was not cycle-stamped"
            );
        }
    }

    /// `Head` has public fields, so a caller can hand `append_at` an
    /// in-core buffer size that `log::head` would have refused. The
    /// bound must fail rather than wrap: in release
    /// `0usize.wrapping_sub(512)` is `usize::MAX - 511`, which turns the
    /// size guard into a no-op on exactly the input it exists to catch.
    #[test]
    fn a_buffer_too_small_for_a_header_block_has_no_payload_capacity() {
        for size in [0u32, 1, 256, 511] {
            let err = max_payload(size).expect_err("must be refused");
            assert!(
                matches!(err, Error::CorruptLog(_)),
                "iclog_size {size} gave {err:?}"
            );
        }
    }

    /// The control: an ordinary buffer size still yields its capacity,
    /// so the guard cannot be satisfied by refusing everything.
    #[test]
    fn an_ordinary_buffer_size_yields_its_capacity() {
        assert_eq!(max_payload(BBSIZE as u32).expect("exactly a header"), 0);
        assert_eq!(max_payload(32 * 1024).expect("32 KiB"), 32 * 1024 - BBSIZE);
    }

    /// The gap a checkpoint leaves at the end of the ring is filled by a
    /// pad record before the next one wraps, so it has to be nothing or
    /// room for one: a header block alone holds no transaction, and a
    /// mount that left one stopped with "the gap at the end of the log is
    /// 0 bytes".
    #[test]
    fn no_checkpoint_leaves_a_gap_too_small_to_pad() {
        let tid = 0x1234_5678;
        let pad = 1 + payload(tid, &pad_ops(tid)).len().div_ceil(BBSIZE) as u32;
        assert!(pad >= 2, "a pad is a header and a transaction");
        for needed in 1..40u32 {
            for free in 0..80u32 {
                if wraps_first(needed, free, tid) {
                    continue;
                }
                let gap = free - needed;
                assert!(
                    gap == 0 || gap >= pad,
                    "{needed} blocks at a head with {free} free leave {gap}, and a pad needs {pad}"
                );
            }
        }
    }

    /// An identifier that ties a checkpoint's operations together, and
    /// which the kernel treats as absent if it is zero.
    #[test]
    fn a_transaction_id_is_never_zero() {
        for cycle in [0u32, 1, 0xffff_ffff] {
            for block in [0u32, 1, 0xffff_ffff] {
                let head = Head {
                    block,
                    cycle,
                    prev_block: 0,
                    free_blocks: 1024,
                    iclog_size: 32768,
                };
                assert_ne!(transaction_id(&head), 0, "cycle {cycle}, block {block}");
            }
        }
    }
}
