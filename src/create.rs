//! Creating a file, through the log.
//!
//! The first transaction with **five** items in it, and the first that
//! touches two inodes and three metadata blocks at once. Creating a file
//! means taking an inode out of an allocation group's accounting, making
//! that inode into a file, and adding a name for it to a directory — and
//! none of the three is any use without the other two.
//!
//! ```text
//! op  what
//!  0   START
//!  1   transaction header
//!  2   the group's inode header, and its dirty chunk
//!  ..  the inode tree's root
//!  ..  the free-inode tree's root
//!  ..  the parent directory's format, core and entries
//!  ..  the new inode's format and core
//!  ..  COMMIT
//! ```
//!
//! Fourteen operations for the smallest case, which is what a create was
//! measured to produce.
//!
//! # A free inode is not an empty one
//!
//! XFS initialises a whole chunk of inodes when it allocates the chunk,
//! not when it hands one out. So the inode a create takes already has
//! its magic, its version, its own inode number and the filesystem UUID
//! on disk, all correct — and this reads it and changes what a file
//! needs changed, rather than building a core from nothing.
//!
//! That is not a shortcut. `di_ino` and `di_uuid` are the fields a v5
//! filesystem uses to catch a block that landed in the wrong place, and
//! a core built from scratch would have to reproduce them exactly to be
//! accepted. Reading what is already there cannot get them wrong.
//!
//! # What it will not do
//!
//! Each is refused before anything is written:
//!
//! - a v4 filesystem;
//! - a name no directory entry can hold: empty, longer than 255 bytes,
//!   `.` or `..`, or holding a `/` or a NUL;
//! - a name that is already in the directory;
//! - a file in a directory marked RTINHERIT, on a volume with a realtime
//!   section. The kernel makes that file realtime, and this driver can
//!   neither fill nor remove one. On the data device its data would be
//!   where the directory says it must not go (#777);
//! - a mode whose type bits are another kind's;
//! - a symlink target that is empty, longer than 1023 bytes, or holds a
//!   NUL;
//! - a parent that is not a directory;
//! - a new inode chunk, or a short-form directory's first block, that the
//!   **parent's own group** has no single free run for, even when another
//!   group has one. A long symlink target needs a run there too;
//! - a new inode chunk where a block holds more than the chunk's 64
//!   inodes, as 64 KiB blocks of 512-byte inodes do;
//! - a name in a short-form directory whose next entry offset is past the
//!   two bytes that hold it;
//! - an inode or a block past a quota's hard limit, or charged to an id
//!   whose quota record is not allocated;
//! - a parent, or a free inode, in a cluster of inodes an older release
//!   damaged (see `refuse_damaged_cluster`);
//! - a slot the inode trees call free that does not check out as a free
//!   inode, and any other group, inode or directory block that does not.
//!
//! What a parent's default ACL passes on is written after the create, in
//! records of its own, so a refusal there leaves the new inode behind,
//! with its mode already narrowed.
//!
//! A group with no free inode is not on the list: the create allocates a
//! chunk of 64. Nor is a parent past short form, or a short-form one with
//! no room left: the first is changed in whichever form it is in
//! (`edit_directory`), the second is moved to a block of its own
//! (`convert_to_block_form`). The group's trees are edited at whatever
//! depth they are.
//!
//! # What it is given, and what it makes of it
//!
//! **The mode.** `di_mode` holds the file type as well as the permissions,
//! and a caller asking for a file with mode `0o644` means a regular file
//! with those permissions, not an inode of no type. So a mode with no type
//! bits gets the kind's own, and a mode whose type bits name a different
//! kind is refused rather than written or quietly replaced (#276).
//!
//! **The timestamps.** atime, mtime, ctime and crtime are all the moment
//! of the create, which is what the kernel's `xfs_init_new_inode` does. The
//! free slot's own were left in place until #276, and on a fresh volume
//! that is zero: every file this driver made was dated 1970. The parent's
//! mtime and ctime are the same moment, because its entries changed then
//! and the kernel's `xfs_create` stamps them with it (#279).

use crate::attr::Xattr;
use crate::attr_write::{ParentChange, ParentFork};
use crate::dir;
use crate::dir_block;
use crate::error::{Error, Result};
use crate::format::log_items::inode_log_format::{XFS_ILOG_ADATA, XFS_ILOG_DDATA, XFS_ILOG_DEXT};
use crate::fs::Filesystem;
use crate::inode::{offsets as inode_offsets, stamp_change, Changed, Format, Timestamp};
use crate::inode_btree::{choose_free_inode, InodeChunk, Taken};
use crate::log_write::{
    inode_log_format, inode_log_format_with_fork, log_dinode_from_disk, trans_header, Op,
    XFS_ILOG_CORE, XFS_TRANS_CHECKPOINT, XLOG_COMMIT_TRANS, XLOG_START_TRANS,
};

/// An operation's payload is padded to four bytes; a fork's own length
/// is not.
const OP_ALIGN: usize = 4;

/// What is being created, and everything that differs between the two.
///
/// A directory is a file with a fork, a different link count and a
/// parent whose own link count moves — and nothing else about the
/// transaction changes, which is why the two share one path rather than
/// two that would drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An empty regular file: no fork, one link, no size.
    File,
    /// An empty directory: a short-form fork holding only its parent,
    /// and **two** links — its own `.` and the entry naming it.
    Directory,
    /// A symbolic link (#462): its target inline in the fork when it fits
    /// the inode's literal area, and in a block of its own, behind an
    /// `XSLM` header, when it does not. One link, and the size is the
    /// target's length.
    Symlink,
}

impl Kind {
    /// The fork format the new inode records.
    fn format(self) -> Format {
        match self {
            // An empty file keeps its extents inline, of which it has
            // none.
            Kind::File => Format::Extents,
            // A directory small enough lives inside its inode, and a
            // new one always is.
            Kind::Directory => Format::Local,
            // Inline. A target too long for the inode is moved to a block
            // by the create, which says so in the core it writes.
            Kind::Symlink => Format::Local,
        }
    }

    /// The new inode's link count.
    ///
    /// A directory starts with two: the entry naming it in its parent,
    /// and its own `.`. Getting this wrong is not caught by reading the
    /// directory back — only by a consistency check, or by the
    /// directory refusing to be removed later.
    fn nlink(self) -> u32 {
        match self {
            Kind::File | Kind::Symlink => 1,
            Kind::Directory => 2,
        }
    }

    /// What the parent's link count becomes, given what it was.
    ///
    /// A new subdirectory's `..` is a link to the parent, so the parent
    /// gains one. A file has no `..` and the parent does not move.
    fn parent_nlink(self, was: u32) -> u32 {
        match self {
            Kind::File | Kind::Symlink => was,
            Kind::Directory => was + 1,
        }
    }

    /// The `S_IFMT` bits of `di_mode` for this kind.
    fn type_bits(self) -> u16 {
        match self {
            Kind::File => S_IFREG,
            Kind::Directory => S_IFDIR,
            Kind::Symlink => S_IFLNK,
        }
    }

    /// The file type recorded in the directory entry.
    fn ftype(self) -> u8 {
        dir::ftype_to_raw(Some(match self {
            Kind::File => crate::inode::FileType::Regular,
            Kind::Directory => crate::inode::FileType::Directory,
            Kind::Symlink => crate::inode::FileType::Symlink,
        }))
    }
}

/// `S_IFMT`: the bits of `di_mode` that say what kind of inode it is.
const S_IFMT: u16 = 0o170000;
/// `S_IFREG`, a regular file.
const S_IFREG: u16 = 0o100000;
/// `S_IFDIR`, a directory.
const S_IFDIR: u16 = 0o040000;
/// `S_IFLNK`, a symbolic link.
const S_IFLNK: u16 = 0o120000;

/// The `di_mode` a create of `kind` writes, given the mode it was asked for.
///
/// A mode of permissions only is the ordinary reading of "mode", and it
/// gets the kind's type bits. A mode that already carries them is taken
/// as it is. A mode whose type bits name something else — a directory's
/// in a file create, a symlink's in either — is a caller that has confused
/// two things, and writing it, or replacing it, would hide that.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] for type bits that are not the kind's.
fn typed_mode(mode: u16, kind: Kind) -> Result<u16> {
    match mode & S_IFMT {
        0 => Ok(mode | kind.type_bits()),
        bits if bits == kind.type_bits() => Ok(mode),
        bits => Err(Error::UnsupportedFeature(format!(
            "mode {mode:#o} has type bits {bits:#o}, and creating {} makes type {:#o}; \
             pass the permissions alone, or with the matching type",
            match kind {
                Kind::File => "a regular file",
                Kind::Directory => "a directory",
                Kind::Symlink => "a symbolic link",
            },
            kind.type_bits()
        ))),
    }
}

/// The time now, as an inode timestamp.
///
/// A clock before 1970 is a clock that is wrong, and is represented as the
/// negative time it says rather than refused: a create is no place to
/// fail over the host's clock, and the kernel does not either.
pub(crate) fn clock_now() -> Timestamp {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => Timestamp {
            sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            nsec: d.subsec_nanos(),
        },
        Err(before) => {
            let d = before.duration();
            Timestamp {
                sec: -i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                nsec: 0,
            }
        }
    }
}

/// Offsets within the on-disk inode core that a create sets.
mod core_at {
    pub const MODE: usize = 2;
    pub const VERSION: usize = 4;
    pub const FORMAT: usize = 5;
    pub const NLINK: usize = 16;
    pub const NBLOCKS: usize = 64;
    pub const SIZE: usize = 56;
    pub const GEN: usize = 92;
    pub const CHANGECOUNT: usize = 104;
    /// `di_anextents`, `di_forkoff` and `di_aformat` — the attribute
    /// fork. A new file has none, and saying so is not the same as
    /// leaving the bytes alone: see `created_core`.
    pub const ANEXTENTS: usize = 80;
    pub const FORKOFF: usize = 82;
    pub const AFORMAT: usize = 83;
}

/// `XFS_DINODE_FMT_EXTENTS`, which is what an empty attribute fork is.
///
/// Not zero. Zero is `XFS_DINODE_FMT_DEV`, which belongs to device
/// inodes and is not a legal attribute format for anything —
/// `xfs_repair` reports `bad attribute format 0 in inode N, would reset
/// value`.
const AFORMAT_EXTENTS: u8 = 2;

/// The inode core of a newly created file or directory.
///
/// Read from the free inode rather than built, so the identity fields
/// that are already correct stay correct. `mode` is already typed — see
/// [`typed_mode`] — and `when` is the time the inode is stamped with.
fn created_core(raw: &[u8], mode: u16, kind: Kind, size: u64, when: Timestamp) -> Vec<u8> {
    let mut core = raw.to_vec();
    core[core_at::MODE..core_at::MODE + 2].copy_from_slice(&mode.to_be_bytes());
    core[core_at::FORMAT] = kind.format() as u8;
    core[core_at::NLINK..core_at::NLINK + 4].copy_from_slice(&kind.nlink().to_be_bytes());
    core[core_at::SIZE..core_at::SIZE + 8].copy_from_slice(&size.to_be_bytes());

    // The generation is what stops a stale reference to the inode's
    // previous life from resolving to its new one. Advancing it is the
    // whole of that protection, so it is advanced even though nothing
    // here would notice if it were not.
    let gen = u32::from_be_bytes(
        core[core_at::GEN..core_at::GEN + 4]
            .try_into()
            .expect("4 bytes"),
    );
    core[core_at::GEN..core_at::GEN + 4].copy_from_slice(&gen.wrapping_add(1).to_be_bytes());

    let at = core_at::CHANGECOUNT;
    let now = u64::from_be_bytes(core[at..at + 8].try_into().expect("8 bytes"));
    core[at..at + 8].copy_from_slice(&now.wrapping_add(1).to_be_bytes());

    // THE ATTRIBUTE FORK, STATED RATHER THAN INHERITED.
    //
    // This core starts as a copy of the free inode's slot, which is the
    // right default for the identity fields and the wrong one for
    // anything describing contents. A free slot carries zero here, and
    // zero is XFS_DINODE_FMT_DEV -- a device inode's format, and not a
    // legal attribute format for a file or a directory. The new inode
    // mounted and behaved; only the checker knew:
    //
    //     bad attribute format 0 in inode 138, would reset value
    //
    // A new file has an empty attribute fork, and the way to say that is
    // EXTENTS with no extents and no fork offset.
    core[core_at::AFORMAT] = AFORMAT_EXTENTS;
    core[core_at::FORKOFF] = 0;
    core[core_at::ANEXTENTS..core_at::ANEXTENTS + 2].copy_from_slice(&0u16.to_be_bytes());

    // NOTHING OF THE FILE BEFORE IT (#189). An inode this driver removed
    // kept its flags, so a file created in it came out immutable,
    // append-only, real-time or reflinked because the last one was. The
    // kernel sets both words afresh (`xfs_init_new_inode`). Of `di_flags2`,
    // only BIGTIME and NREXT64 describe the filesystem rather than the file,
    // and the timestamps and extent counts are encoded by them.
    reset_flags(&mut core);

    // OWNED BY ROOT, AND IN NO PROJECT (#762). A freed slot keeps its last
    // file's owner whoever freed it: the kernel's own `rm` leaves the uid,
    // gid and project id there, and its next create writes all three. The
    // quota charge is read from this core, so it follows.
    use crate::format::log_items::log_dinode::offsets;
    core[offsets::UID..offsets::UID + 4].fill(0);
    core[offsets::GID..offsets::GID + 4].fill(0);
    core[offsets::PROJID_LO..offsets::PROJID_LO + 2].fill(0);
    core[offsets::PROJID_HI..offsets::PROJID_HI + 2].fill(0);

    // THE TIME IT WAS MADE (#276). The slot's own times are its previous
    // life's, or zero on a fresh volume, and zero is 1970. The kernel
    // stamps all four with the current time (`xfs_init_new_inode`); crtime
    // exists only in the v3 core. Encoded after the flags are reset,
    // because BIGTIME in `di_flags2` is what says how they are stored.
    let bigtime = u64::from_be_bytes(core[FLAGS2..FLAGS2 + 8].try_into().expect("8 bytes"))
        & crate::format::log_items::log_dinode::flags2::DI_FLAGS2_BIGTIME
        != 0;
    for at in [
        inode_offsets::ATIME,
        inode_offsets::MTIME,
        inode_offsets::CTIME,
    ] {
        when.encode(&mut core, at, bigtime);
    }
    if core[core_at::VERSION] >= 3 {
        when.encode(&mut core, inode_offsets::CRTIME, bigtime);
    }
    core
}

/// Give a new inode what its parent directory passes on, as the kernel's
/// own create does (#767): the parent's project id, its flags and its
/// extent-size hints. Both cores are v3, in disk order.
///
/// Observed, not assumed: `tests/create_inherits_project_kernel.rs` holds
/// each row against files the kernel makes in the same directory. Only the
/// project id waits for PROJINHERIT, and it is all a symlink takes.
///
/// A hint the parent does not pass on is zeroed, because the slot may hold
/// its last file's; the kernel zeroes both there too.
///
/// A directory's RTINHERIT goes to a subdirectory and not to a file: a file
/// it would make realtime was refused before this (#777).
fn inherit_from_parent(core: &mut [u8], parent: &[u8], kind: Kind) {
    use crate::format::log_items::log_dinode::{flags, flags2, offsets};
    let be16 = |at| crate::endian::be16(parent, at);
    let parent_flags = be16(offsets::FLAGS);
    let parent_flags2 = crate::endian::be64(parent, offsets::FLAGS2);

    let mut new_flags = 0;
    let mut new_flags2 = 0;
    let mut extsize = 0;
    let mut cowextsize = 0;
    if parent_flags & flags::DI_FLAG_PROJINHERIT != 0 {
        for at in [offsets::PROJID_LO, offsets::PROJID_HI] {
            core[at..at + 2].copy_from_slice(&be16(at).to_be_bytes());
        }
        if kind == Kind::Directory {
            new_flags |= flags::DI_FLAG_PROJINHERIT;
        }
    }
    if kind != Kind::Symlink {
        new_flags |= parent_flags
            & (flags::DI_FLAG_SYNC
                | flags::DI_FLAG_NOATIME
                | flags::DI_FLAG_NODUMP
                | flags::DI_FLAG_NODEFRAG
                | flags::DI_FLAG_FILESTREAM);
        if kind == Kind::Directory {
            new_flags |= parent_flags & flags::DI_FLAG_RTINHERIT;
        }
        if parent_flags & flags::DI_FLAG_EXTSZINHERIT != 0 {
            new_flags |= match kind {
                Kind::Directory => flags::DI_FLAG_EXTSZINHERIT,
                _ => flags::DI_FLAG_EXTSIZE,
            };
            extsize = crate::endian::be32(parent, offsets::EXTSIZE);
        }
        new_flags2 = parent_flags2 & (flags2::DI_FLAGS2_DAX | flags2::DI_FLAGS2_COWEXTSIZE);
        if new_flags2 & flags2::DI_FLAGS2_COWEXTSIZE != 0 {
            cowextsize = crate::endian::be32(parent, offsets::COWEXTSIZE);
        }
    }

    let new_flags = crate::endian::be16(core, offsets::FLAGS) | new_flags;
    let new_flags2 = crate::endian::be64(core, offsets::FLAGS2) | new_flags2;
    core[offsets::FLAGS..offsets::FLAGS + 2].copy_from_slice(&new_flags.to_be_bytes());
    core[offsets::FLAGS2..offsets::FLAGS2 + 8].copy_from_slice(&new_flags2.to_be_bytes());
    core[offsets::EXTSIZE..offsets::EXTSIZE + 4].copy_from_slice(&u32::to_be_bytes(extsize));
    core[offsets::COWEXTSIZE..offsets::COWEXTSIZE + 4]
        .copy_from_slice(&u32::to_be_bytes(cowextsize));
}

/// `di_flags2`, in the v3 core.
const FLAGS2: usize = 120;

/// `di_flags` cleared, and `di_flags2` down to the bits that describe the
/// filesystem's encoding: what the kernel's `xfs_ifree` leaves in a free
/// inode and `xfs_init_new_inode` starts a new one from.
pub(crate) fn reset_flags(core: &mut [u8]) {
    use crate::format::log_items::log_dinode::flags2::{DI_FLAGS2_BIGTIME, DI_FLAGS2_NREXT64};
    const FLAGS: usize = 90;
    core[FLAGS..FLAGS + 2].copy_from_slice(&0u16.to_be_bytes());
    let flags2 = u64::from_be_bytes(core[FLAGS2..FLAGS2 + 8].try_into().expect("8 bytes"));
    core[FLAGS2..FLAGS2 + 8]
        .copy_from_slice(&(flags2 & (DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64)).to_be_bytes());
}

/// Give the slot a new inode is made in the encoding the volume uses (#773):
/// `BIGTIME` and `NREXT64` in `di_flags2` as `features_incompat` has them,
/// and extent counts of zero wherever either encoding keeps them.
///
/// The slot cannot be asked. One no file has used has both bits clear on
/// every volume, and the kernel's own create sets them there: see
/// `tests/create_encoding_flags_kernel.rs`. What a slot with other bits
/// holds at the counts belongs to the other encoding, so it is cleared
/// rather than carried over.
///
/// `core` is a v3 core, the only kind a create writes.
fn set_encoding_flags(core: &mut [u8], features_incompat: u32) {
    use crate::format::log_items::log_dinode::flags2::{DI_FLAGS2_BIGTIME, DI_FLAGS2_NREXT64};
    use crate::superblock::incompat;
    let mut flags2 = crate::endian::be64(core, FLAGS2) & !(DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64);
    for (feature, flag) in [
        (incompat::BIGTIME, DI_FLAGS2_BIGTIME),
        (incompat::NREXT64, DI_FLAGS2_NREXT64),
    ] {
        if features_incompat & feature != 0 {
            flags2 |= flag;
        }
    }
    core[FLAGS2..FLAGS2 + 8].copy_from_slice(&flags2.to_be_bytes());
    // `di_big_nextents`, then `di_nextents` or `di_big_anextents`, and
    // `di_anextents`.
    core[24..32].fill(0);
    core[inode_offsets::NEXTENTS..inode_offsets::ANEXTENTS + 2].fill(0);
}

/// A symlink's target, refused before anything is read if no symlink
/// can hold it: empty, longer than XFS stores, or holding a NUL, which
/// would end it early for every reader that takes it as a C string.
fn check_target(target: &[u8]) -> Result<()> {
    use crate::format::symlink::XFS_SYMLINK_MAX_TARGET;
    if target.is_empty() || target.len() > XFS_SYMLINK_MAX_TARGET || target.contains(&0) {
        return Err(Error::UnsupportedFeature(format!(
            "a symlink's target is 1 to {XFS_SYMLINK_MAX_TARGET} bytes with no NUL; this one is \
             {} bytes{}",
            target.len(),
            if target.contains(&0) {
                " and holds a NUL"
            } else {
                ""
            }
        )));
    }
    Ok(())
}

/// Where a new symlink keeps its target (#462).
struct SymlinkData {
    /// The inode's data fork: the target itself when it is inline, or one
    /// extent record naming the blocks that hold it.
    fork: Vec<u8>,
    /// The blocks taken for the target: none when it is inline.
    blocks: u64,
    /// The target's blocks, logged whole: empty when it is inline.
    items: Vec<crate::buf_write::BufferItem>,
}

/// What converting a directory to block form produced.
struct Converted {
    /// The parent's new data fork: a single extent record naming the
    /// block the directory now lives in.
    fork: Vec<u8>,
    /// Its new size, which is one directory block.
    size: u64,
    /// How many filesystem blocks the directory block took.
    ///
    /// Not always one: `sb_dirblklog` says how many a directory block
    /// spans, and mkfs.xfs defaults the directory block to 4 KiB
    /// whatever the filesystem block is. The inode's `di_nblocks` has to
    /// say the same number, and saying 1 regardless is what xfs_repair
    /// caught: `bad nblocks 1 for inode 262208, would reset to 4`.
    blocks: u64,

    /// The three items recording the allocation, then the directory
    /// block itself.
    items: Vec<crate::buf_write::BufferItem>,
}

/// Set `di_nextents`, wherever the inode's own feature bits put it.
fn set_nextents(core: &mut [u8], count: u64) {
    const NEXTENTS: usize = 76;
    const NEXTENTS64: usize = 24;
    const FLAGS2: usize = 120;

    let nrext64 = u64::from_be_bytes(core[FLAGS2..FLAGS2 + 8].try_into().expect("8 bytes"))
        & crate::format::log_items::log_dinode::flags2::DI_FLAGS2_NREXT64
        != 0;
    if nrext64 {
        core[NEXTENTS64..NEXTENTS64 + 8].copy_from_slice(&count.to_be_bytes());
    } else {
        core[NEXTENTS..NEXTENTS + 4].copy_from_slice(&(count as u32).to_be_bytes());
    }
}

/// The generation number stamped on a freshly made chunk.
///
/// The kernel uses a random one. It matters only for NFS file handles —
/// a stale handle must not resolve to whatever now occupies the inode —
/// and a deterministic value makes a record reproducible, which is worth
/// more here than unpredictability this driver does not depend on.
const NEW_CHUNK_GENERATION: u32 = 1;

impl Filesystem {
    /// Where symlink `ino`'s `target` goes: inline in the inode's literal
    /// area when it fits there, and otherwise in a run of blocks taken
    /// from group `agno`, which begins with the v5 header that says whose
    /// target it is and how much of it the run holds.
    ///
    /// # The remote target is metadata
    ///
    /// Unlike a file's data, a symlink's blocks are logged: the kernel
    /// logs the whole buffer, header and target, as a symlink buffer, and
    /// recovery writes it. So nothing is written here; the blocks go out
    /// with the record, and a crash before it leaves nothing at all.
    ///
    /// One run, so one header, with `sl_bytes` the whole target: see
    /// [`crate::format::symlink`] on why the unit is the extent and not
    /// the block. The checksum covers the run, every block of it.
    fn symlink_data<'a>(
        &'a self,
        allocations: &mut crate::group_write::Allocations<'a>,
        agno: u32,
        ino: u64,
        target: &[u8],
        attr_fork: Option<usize>,
    ) -> Result<SymlinkData> {
        use crate::format::log_items::buf_log_format::buf_type::BLFT_SYMLINK;
        use crate::format::symlink::{offsets as at, XFS_SYMLINK_HDR_SIZE, XFS_SYMLINK_MAGIC};

        // A new inode's data fork is the whole literal area behind the v3
        // core, or, beside a parent pointer's attribute fork (#373), what
        // the attribute fork leaves it.
        let literal = usize::from(self.sb.inodesize) - crate::inode::XFS_DINODE_V3_SIZE;
        let inline = match attr_fork {
            None => target.len() <= literal,
            Some(len) => crate::attr_write::shortform_forkoff(literal, target.len(), len).is_some(),
        };
        if inline {
            return Ok(SymlinkData {
                fork: target.to_vec(),
                blocks: 0,
                items: Vec::new(),
            });
        }

        let blocksize = self.sb.blocksize as usize;
        let blocks = (XFS_SYMLINK_HDR_SIZE + target.len()).div_ceil(blocksize);
        let agblock =
            allocations
                .group(&self.sb, self.device(), agno)?
                .take(blocks as u32, ino as i64, 0)?;
        let fsblock = (u64::from(agno) << self.sb.agblklog) | u64::from(agblock);
        let disk = self.block_offset(fsblock);
        let daddr = disk / crate::log::BBSIZE as u64;

        let mut buf = vec![0u8; blocks * blocksize];
        buf[at::MAGIC..at::MAGIC + 4].copy_from_slice(&XFS_SYMLINK_MAGIC.to_be_bytes());
        buf[at::OFFSET..at::OFFSET + 4].copy_from_slice(&0u32.to_be_bytes());
        buf[at::BYTES..at::BYTES + 4].copy_from_slice(&(target.len() as u32).to_be_bytes());
        buf[at::UUID..at::UUID + 16].copy_from_slice(&self.sb.meta_uuid);
        buf[at::OWNER..at::OWNER + 8].copy_from_slice(&ino.to_be_bytes());
        buf[at::BLKNO..at::BLKNO + 8].copy_from_slice(&daddr.to_be_bytes());
        buf[XFS_SYMLINK_HDR_SIZE..XFS_SYMLINK_HDR_SIZE + target.len()].copy_from_slice(target);
        crate::group_write::restamp_crc(&mut buf, at::CRC);
        let whole = buf.len();
        let mut item = crate::buf_write::BufferItem::new(daddr, buf, BLFT_SYMLINK, 0);
        item.mark(0, whole);

        let extent = crate::extent::Extent {
            startoff: 0,
            startblock: fsblock,
            blockcount: blocks as u64,
            unwritten: false,
        };
        Ok(SymlinkData {
            fork: extent.to_bytes()?.to_vec(),
            blocks: blocks as u64,
            items: vec![item],
        })
    }

    /// An inode as recovery will have written it, before anything is
    /// put in it.
    ///
    /// When a chunk is allocated in the same record, the icreate item
    /// tells recovery to make 64 of these and the inode item that
    /// follows changes one of them. So the change has to be built on
    /// top of what recovery makes, not on top of whatever the blocks
    /// happened to hold before they were free space.
    ///
    /// Everything is zero but the four fields that say which inode this
    /// is: the magic, the format version, its own number and the
    /// filesystem's uuid, plus the generation the icreate item names and an
    /// empty unlinked list.
    /// That is what `xfs_ialloc_inode_init` writes.
    fn freshly_initialised_inode(&self, ino: u64) -> Vec<u8> {
        use crate::inode::offsets as at;

        let mut raw = vec![0u8; usize::from(self.sb.inodesize)];
        raw[at::MAGIC..at::MAGIC + 2]
            .copy_from_slice(&crate::inode::XFS_DINODE_MAGIC.to_be_bytes());
        raw[at::VERSION] = 3;
        raw[at::GEN..at::GEN + 4].copy_from_slice(&NEW_CHUNK_GENERATION.to_be_bytes());
        // No inode is on an unlinked list: all ones, as a logged core always holds.
        // A replay of the icreate item sets it too. A sync or an unmount writes this
        // image home with nothing left to replay, and the kernel refuses a zero.
        raw[at::NEXT_UNLINKED..at::NEXT_UNLINKED + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        raw[at::INO..at::INO + 8].copy_from_slice(&ino.to_be_bytes());
        raw[at::UUID..at::UUID + 16].copy_from_slice(&self.sb.meta_uuid);
        raw
    }

    /// Move a short-form directory into a block of its own, with `new`
    /// added.
    ///
    /// This is what happens when one more entry will not fit inside the
    /// inode. A block is allocated, the whole directory is written into
    /// it — `.`, `..`, every existing name and the new one, plus a hash
    /// index — and the inode's fork becomes a single extent naming it.
    ///
    /// # The block is not written to disk
    ///
    /// It goes into the record as a buffer item, like every other
    /// metadata change here, and recovery writes it. That is what keeps
    /// the operation checkable: a directory that came out converted is
    /// one something replayed.
    ///
    /// That differs from an allocating file write, which does put the
    /// file's bytes on disk before logging — because file data is not
    /// journalled and directory blocks are.
    ///
    /// # Errors
    ///
    /// As [`crate::group_write::GroupAlloc::take`], and
    /// [`Error::UnsupportedFeature`] if the entries do not fit in one
    /// block — that is the leaf form.
    fn convert_to_block_form(
        &self,
        alloc: &mut crate::group_write::GroupAlloc<'_>,
        parent: u64,
        parsed: &dir::ShortFormDir,
        new: dir_block::Entry,
    ) -> Result<Converted> {
        use crate::extent::Extent;
        use crate::format::log_items::buf_log_format::buf_type::BLFT_DIR_BLOCK;
        use crate::group_write::changed_chunks;

        let dirblocksize = (u64::from(self.sb.blocksize) << self.sb.dirblklog) as usize;

        // A DIRECTORY BLOCK IS NOT ALWAYS A FILESYSTEM BLOCK.
        //
        // `sb_dirblklog` says how many filesystem blocks one directory
        // block spans, and mkfs.xfs defaults the directory block to 4 KiB
        // whatever the filesystem block is — so `-b size=1024`, an
        // ordinary choice, makes it four. This refused anything but one,
        // which meant a directory on such a filesystem could never leave
        // its inode.
        //
        // The run is contiguous, so it is one allocation and one buffer:
        // a buffer log item is addressed by its first basic block and
        // sized by its length, and nothing about it assumes a single
        // filesystem block.
        let blocks = 1u32 << self.sb.dirblklog;

        // The block comes from the directory's own group, which keeps it
        // near the inode that names it -- and the caller opened that
        // group, because this may not be the operation's only take.
        let (agno, _, _) = self.sb.split_ino(parent);
        // Which group a block is taken from decides where it lands on
        // disk, so this is an invariant about bytes and not about
        // tidiness. `debug_assert_eq!` never ran in any build produced
        // here.
        if alloc.agno() != agno {
            return Err(Error::Internal(format!(
                "the allocator is in group {} but the parent is in group {agno}",
                alloc.agno()
            )));
        }
        // The directory's own inode owns the block, at file offset 0:
        // this is the first block of a directory that had none.
        let agblock = alloc.take(blocks, parent as i64, 0)?;
        let fsblock = (u64::from(agno) << self.sb.agblklog) | u64::from(agblock);

        let entries = {
            let mut e = dir_block::entries_from_short_form(parsed, parent, None);
            e.push(new);
            e
        };
        let block = dir_block::build(&self.sb, fsblock, parent, &entries)?;

        // The block did not exist a moment ago, so every byte of it is a
        // change — but only the bytes that are not zero are worth
        // logging, and diffing against a block of zeros is what says
        // which those are. It comes to the header and entries at the
        // front and the index and tail at the back, with the free middle
        // left out, which is what the kernel logs too.
        let fresh = vec![0u8; dirblocksize];
        // Unpacked, not multiplied: `fsblock` above is built as
        // (agno << agblklog) | agblock, and the buffer log item is
        // addressed in basic blocks from the start of the device. The
        // two only coincide in group 0, or when agblocks happens to be a
        // power of two. Getting this wrong tells recovery to write the
        // block somewhere it does not belong.
        let blkno = crate::alloc_btree::blkno_of_fsbno(&self.sb, fsblock);
        let block_item = changed_chunks(blkno, &fresh, block, BLFT_DIR_BLOCK);

        let extent = Extent {
            startoff: 0,
            startblock: fsblock,
            blockcount: u64::from(blocks),
            unwritten: false,
        };

        // Only the block itself. What the allocation touched is logged
        // once for the whole operation, by whoever holds the allocator.
        let items = vec![block_item];
        Ok(Converted {
            fork: extent.to_bytes()?.to_vec(),
            size: dirblocksize as u64,
            blocks: u64::from(blocks),
            items,
        })
    }

    /// Create an empty regular file called `name` in `parent`.
    ///
    /// Returns the new file's inode number and the sequence number the
    /// record was given. Nothing on disk is touched: the record is the
    /// change.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// [`Error::AlreadyExists`] if the name is taken,
    /// [`Error::NotADirectory`] if `parent` is not one, and
    /// [`Error::UnsupportedFeature`] for each of the shapes listed in
    /// this module's documentation, among them a file the kernel would
    /// make realtime.
    pub fn create_file(&self, parent: u64, name: &[u8], mode: u16) -> Result<(u64, u64)> {
        self.create_inheriting(parent, name, mode, Kind::File)
    }

    /// Create an empty directory called `name` in `parent`.
    ///
    /// The new directory holds no entries: `.` and `..` are not entries
    /// in the short form, which keeps its parent in the header and its
    /// own identity in the inode. So its fork is the six-byte header
    /// alone, and its link count is two — the entry naming it, and its
    /// own `.`.
    ///
    /// The parent's link count goes up by one, because the new
    /// directory's `..` is a link to it. That is the whole difference
    /// between this and [`Filesystem::create_file`], and it is the part
    /// nothing catches by reading the directory back: a wrong link count
    /// shows up only in a consistency check, or later, when the
    /// directory refuses to be removed.
    ///
    /// Returns the new directory's inode number and the sequence number
    /// the record was given.
    ///
    /// # Errors
    ///
    /// As [`Filesystem::create_file`].
    pub fn create_directory(&self, parent: u64, name: &[u8], mode: u16) -> Result<(u64, u64)> {
        self.create_inheriting(parent, name, mode, Kind::Directory)
    }

    /// Create a symbolic link called `name` in `parent`, pointing at
    /// `target`, through the log (#462).
    ///
    /// A target that fits the inode's literal area is kept there; a longer
    /// one goes in a run of blocks taken from the parent's group, behind
    /// the v5 header that names its owner, and the inode's fork holds the
    /// one extent record that maps them. Either way the transaction is a
    /// create's, with the target's block logged beside it when there is
    /// one.
    ///
    /// The mode is `0777`, as every symlink's is, and nothing is inherited
    /// from a default ACL: a symlink's permissions are not consulted.
    ///
    /// Returns the new link's inode number and the sequence number the
    /// record was given.
    ///
    /// # Errors
    ///
    /// As [`Filesystem::create_file`],
    /// [`Error::SymlinksNotAllowed`] if `parent` is marked NOSYMLINKS, and
    /// [`Error::UnsupportedFeature`] for an empty target, one longer than
    /// the 1023 bytes XFS stores, or one holding a NUL.
    pub fn create_symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Result<(u64, u64)> {
        self.create(parent, name, 0o777, Kind::Symlink, target, &[])
    }

    /// Create an inode, giving it what `parent`'s default ACL passes on
    /// (#390, #284).
    ///
    /// The inode's mode is narrowed by the default, and the ACLs go in the
    /// create's own record: one that finds no block or quota refuses the
    /// create, and no name is left behind (#764).
    fn create_inheriting(
        &self,
        parent: u64,
        name: &[u8],
        mode: u16,
        kind: Kind,
    ) -> Result<(u64, u64)> {
        let inherited = self.inherited_acl(parent, mode & 0o7777, kind == Kind::Directory)?;
        let mode = inherited
            .as_ref()
            .map_or(mode, |(bits, _)| (mode & !0o7777) | bits);
        let acls = inherited.map_or_else(Vec::new, |(_, acls)| acls);
        self.create(parent, name, mode, kind, &[], &acls)
    }

    /// Refuse a cluster of inodes an older release damaged.
    ///
    /// It wrote a new chunk's inodes with a zero `di_next_unlinked`, which ends no
    /// unlinked list and names no inode. Linux reads the whole cluster at once and
    /// refuses all of it over one such inode, so a new file there, or a name in a
    /// directory there, would be lost to it: mending one slot alone is not enough.
    pub(crate) fn refuse_damaged_cluster(
        &self,
        ino: u64,
        change: Change,
        holder: Holder,
    ) -> Result<()> {
        use crate::inode::{offsets, XFS_DINODE_MAGIC};

        let size = usize::from(self.sb.inodesize);
        // The cluster Linux reads to get `ino` (`xfs_imap`'s arithmetic).
        let buffer = self.inode_buffer(ino)?;
        let mut cluster = vec![0u8; buffer.len as usize * 512];
        self.device().read_at(buffer.blkno * 512, &mut cluster)?;
        let first = ino - u64::from(buffer.boffset) / size as u64;
        for (i, slot) in cluster.chunks_exact(size).enumerate() {
            let at = offsets::NEXT_UNLINKED;
            let here = first + i as u64;
            let is_inode = slot[offsets::MAGIC..offsets::MAGIC + 2]
                == XFS_DINODE_MAGIC.to_be_bytes()
                && slot[offsets::INO..offsets::INO + 8] == here.to_be_bytes();
            if is_inode && slot[at..at + 4] == [0; 4] {
                let holder = match holder {
                    Holder::NewInode => {
                        format!("inode {ino}, which the {} would use", change.noun())
                    }
                    Holder::Folder => format!(
                        "the folder the {} would change (inode {ino})",
                        change.noun()
                    ),
                };
                // Not an error of its own: a new value in the public list of them
                // breaks callers that match on every one.
                return Err(Error::Io(format!(
                    "{}: inode {here} has a zero di_next_unlinked, and Linux cannot read it or \
                     the inodes stored beside it, among them {holder}. The {} was refused, and \
                     nothing was changed. Copy the files off with this driver, then reformat \
                     the volume and copy them back. Do not run xfs_repair on it: it deletes \
                     the names of the files Linux cannot read.",
                    crate::error::DAMAGED_VOLUME,
                    change.noun()
                )));
            }
        }
        Ok(())
    }

    fn create(
        &self,
        parent: u64,
        name: &[u8],
        mode: u16,
        kind: Kind,
        target: &[u8],
        acls: &[Xattr],
    ) -> Result<(u64, u64)> {
        self.writable_device()?;
        if !self.sb.is_v5() {
            return Err(Error::UnsupportedFeature(
                "creating writes v5 metadata; a v4 filesystem is not supported".into(),
            ));
        }
        if !dir::entry_name_is_valid(name) {
            return Err(Error::UnsupportedFeature(format!(
                "{:?} is not a name a directory entry can hold",
                String::from_utf8_lossy(name)
            )));
        }
        // Before anything is read: a refused mode must cost nothing.
        let mode = typed_mode(mode, kind)?;
        if kind == Kind::Symlink {
            check_target(target)?;
        }

        let (dir_inode, dir_raw) = self.read_inode_raw(parent)?;
        if !dir_inode.is_dir() {
            return Err(Error::NotADirectory);
        }
        // The create changes the directory, which Linux has to be able to read.
        self.refuse_damaged_cluster(parent, Change::Create, Holder::Folder)?;
        if kind == Kind::Symlink && dir_inode.flags & crate::inode::flags::NOSYMLINKS != 0 {
            // A name already there is the refusal the kernel gives first.
            return Err(match self.entry_ino(&dir_inode, &dir_raw, name)? {
                Some(_) => Error::AlreadyExists,
                None => Error::SymlinksNotAllowed,
            });
        }
        if kind == Kind::File
            && self.sb.rblocks != 0
            && dir_inode.flags & crate::format::log_items::log_dinode::flags::DI_FLAG_RTINHERIT != 0
        {
            // A taken name is reported as one, as anywhere else.
            return Err(match self.entry_ino(&dir_inode, &dir_raw, name)? {
                Some(_) => Error::AlreadyExists,
                None => Error::UnsupportedFeature(format!(
                    "directory inode {parent} makes new files realtime, and writing to the \
                     realtime device is not supported; nothing was created"
                )),
            });
        }
        // THE NEW INODE'S PARENT POINTER (#373). On a volume with parent
        // pointers every name an inode has is also an attribute of the
        // inode, naming the directory and its generation, so the new inode
        // starts with a short-form attribute fork holding that one.
        let parent_fork = if self.sb.features_incompat & crate::superblock::incompat::PARENT != 0 {
            Some(crate::attr_write::parent_fork(name, parent, dir_inode.gen)?)
        } else {
            None
        };
        // A directory past its inode is changed by `edit_directory`, in
        // block, leaf or node form (#366, #367), mapped by an extent list
        // or a B+tree.
        let in_block = match dir_inode.format {
            Format::Local => false,
            Format::Extents | Format::Btree => true,
            other => {
                return Err(Error::UnsupportedFeature(format!(
                    "inode {parent} keeps its entries in {other:?} form, which adding an \
                     entry here does not understand"
                )))
            }
        };

        let (fork_start, fork_end) = dir_inode.data_fork_range(usize::from(self.sb.inodesize));
        let parsed = if in_block {
            dir::ShortFormDir {
                parent_ino: parent,
                i8count: 0,
                entries: Vec::new(),
            }
        } else {
            dir::read_short_form(&dir_inode, &dir_raw[fork_start..fork_end], &self.sb)?
        };
        if parsed.entries.iter().any(|e| e.name == name) {
            return Err(Error::AlreadyExists);
        }

        // The new inode comes from the parent's own group, which is what
        // keeps a directory's files near the directory.
        let (agno, _, _) = self.sb.split_ino(parent);

        // ONE EDITOR FOR THE GROUP'S INODE TREES, at whatever depth they
        // are. This read the AGI, refused either tree deeper than one
        // block, edited a chunk and wrote both roots back. A 1 KiB root
        // holds 60 chunk records and a chunk is 64 inodes, so a group
        // with four thousand inodes already has a deeper tree and could
        // not be created in.
        let mut trees = crate::inode_btree::Trees::open(&self.sb, self.device(), agno)?;
        let mut chunks = trees.chunks().to_vec();

        // NO FREE INODE: MAKE SIXTY-FOUR MORE.
        //
        // Every chunk in the group is full, which on a filesystem in use
        // is ordinary rather than exceptional. A chunk is 64 inodes, so
        // this takes the blocks that hold them out of free space, says
        // in the record that they are to be made into inodes, and adds
        // the chunk to both inode trees.
        //
        // Measured against the kernel doing the same thing. Before: one
        // record [128,0,64,0,0], AGI count 64 freecount 0 newino 128.
        // After: a second record [192,0,64,63,0xfffffffffffffffe], count
        // 128, freecount 63, newino 192 -- and eight blocks gone from
        // the free space tree at block 24.
        //
        // 192 is not a coincidence: a chunk's first inode is its first
        // block times the inodes a block holds, 24 x 8, which is what
        // ties the two together and why nothing has to be searched for.
        // EVERY TAKE THIS OPERATION MAKES GOES THROUGH THIS.
        //
        // A create can allocate twice -- a new inode chunk, and the
        // block a short-form directory moves into when it overflows --
        // and nothing is on disk until the record is written, so two
        // allocators reading the group separately both pick the same
        // run. See `group_write::GroupAlloc`.
        let mut allocations = crate::group_write::Allocations::new();
        let mut icreate: Option<Vec<u8>> = None;
        // The chunk a new icreate makes, so the overlay can hold the inodes
        // recovery will write into it (#89).
        let mut new_chunk: Option<(u32, u32)> = None;
        let mut added_inodes = 0u32;

        let (index, slot) = match choose_free_inode(&chunks) {
            Some(found) => found,
            None => {
                let per_chunk = u32::from(crate::inode_btree::INODES_PER_CHUNK);
                let inopblock = u32::from(self.sb.inopblock);
                if inopblock == 0 || per_chunk % inopblock != 0 {
                    return Err(Error::UnsupportedFeature(format!(
                        "a chunk of {per_chunk} inodes does not divide into blocks of \
                         {inopblock}; a sparse chunk is not implemented"
                    )));
                }
                let blocks = per_chunk / inopblock;

                // The inodes own the blocks, which is what the reverse
                // map records: XFS_RMAP_OWN_INODES, the -7 that appears
                // beside the group's own headers and trees.
                // On the inode alignment, where the kernel looks for the
                // chunk's clusters (`xfs_ialloc_cluster_alignment`): when
                // the align bit is set and the alignment is at least a
                // cluster. Taken from the first free run long enough, the
                // chunk started wherever that run did. On 1 KiB blocks, where
                // the alignment is 32, the kernel then replayed its inodes
                // over the file data at the aligned block below.
                let cluster_blocks = self.sb.inode_cluster_bytes() / self.sb.blocksize;
                let align = if self.sb.versionnum & crate::superblock::version_flags::ALIGNBIT != 0
                    && self.sb.inoalignmt >= cluster_blocks
                {
                    self.sb.inoalignmt
                } else {
                    1
                };
                let agblock = allocations
                    .group(&self.sb, self.device(), agno)?
                    .take_aligned(blocks, align, crate::rmap::OWN_INODES, 0)?;
                let startino = agblock * inopblock;

                if chunks.iter().any(|c| c.startino == startino) {
                    return Err(Error::UnsupportedFeature(format!(
                        "allocation group {agno} already has an inode chunk at {startino}; \
                         the free space and the inode tree disagree"
                    )));
                }

                new_chunk = Some((agno, startino));
                icreate = Some(crate::format::log_items::icreate_log_format::build(
                    agno,
                    agblock,
                    per_chunk,
                    u32::from(self.sb.inodesize),
                    blocks,
                    NEW_CHUNK_GENERATION,
                ));
                added_inodes = per_chunk;

                let at = chunks
                    .iter()
                    .position(|c| c.startino > startino)
                    .unwrap_or(chunks.len());
                chunks.insert(
                    at,
                    InodeChunk {
                        startino,
                        holemask: 0,
                        count: crate::inode_btree::INODES_PER_CHUNK,
                        freecount: crate::inode_btree::INODES_PER_CHUNK,
                        free: u64::MAX,
                    },
                );
                (at, 0)
            }
        };
        let agino = chunks[index].startino + u32::from(slot);
        let outcome = chunks[index].take(slot)?;

        // The new inode's absolute number, which is what a directory
        // entry names and what the inode itself records.
        let ino = self.sb.join_ino(agno, agino);

        // The free-inode tree holds only the chunks with something
        // free, so a chunk that has just been filled leaves it -- and
        // the editor works that out from the chunks rather than being
        // told twice.
        // This decides whether the chunk leaves the free-inode tree, and
        // so what the AGI records. Two derivations of one fact that must
        // agree, guarded by an assertion no build ran.
        if (outcome == Taken::ChunkNowFull) != (chunks[index].freecount == 0) {
            return Err(Error::Internal(format!(
                "a chunk reported as {outcome:?} has {} inodes free; the free-inode \
                 tree and the chunk disagree",
                chunks[index].freecount
            )));
        }

        *trees.chunks_mut() = chunks.clone();
        let freecount: u32 = chunks.iter().map(|c| u32::from(c.freecount)).sum();
        if added_inodes > 0 {
            // The group holds more inodes than it did, and `agi_newino`
            // names the chunk a search should start from -- the kernel
            // set it to the new chunk's first inode.
            trees.set_counts(
                trees.agi().count + added_inodes,
                freecount,
                Some(chunks[index].startino),
            );
        } else {
            trees.set_counts(trees.agi().count, freecount, None);
        }
        // Through the operation's own allocator for the group: a new chunk
        // was taken from it, and the trees' blocks come from it too, so
        // the group's header is logged once (#423).
        let inode_tree_items = trees.into_items_in(&mut allocations)?;

        // A symlink's target, inline or in a block taken through the same
        // allocator as everything else this operation takes (#462).
        let symlink = match kind {
            Kind::Symlink => Some(self.symlink_data(
                &mut allocations,
                agno,
                ino,
                target,
                parent_fork.as_ref().map(Vec::len),
            )?),
            _ => None,
        };

        // The parent gains an entry, so its fork and its size change —
        // unless the entry will not fit, in which case the directory
        // leaves its inode entirely and this becomes a conversion.
        let fork_space = fork_end - fork_start;
        let short_form = if in_block {
            None
        } else {
            self.short_form_with_entry(&parsed, name, ino, kind.ftype(), fork_space)?
        };

        // A directory past its inode gains the entry in whichever form
        // holds it (#366, #367).
        let mut inserted = if in_block {
            Some(self.edit_directory(
                &mut allocations,
                parent,
                &dir_inode,
                &dir_raw,
                &[crate::dir_edit::DirEdit::Add(dir_block::Entry {
                    name: name.to_vec(),
                    ino,
                    ftype: kind.ftype(),
                })],
            )?)
        } else if short_form.is_none() {
            // An inode of 2 KiB holds more short names than one directory
            // block does, so leaving it can take more than that block.
            let entries = dir_block::entries_from_short_form(
                &parsed,
                parent,
                Some(dir_block::Entry {
                    name: name.to_vec(),
                    ino,
                    ftype: kind.ftype(),
                }),
            );
            let block = (self.sb.blocksize as usize) << self.sb.dirblklog;
            if dir_block::space_needed(&entries) > block {
                Some(self.rewrite_directory(
                    &mut allocations,
                    parent,
                    &dir_inode,
                    &dir_raw,
                    &entries,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        let converted = match (&short_form, inserted.is_some()) {
            (_, true) => None,
            (Some(_), _) => None,
            (None, _) => Some(self.convert_to_block_form(
                allocations.group(&self.sb, self.device(), self.sb.split_ino(parent).0)?,
                parent,
                &parsed,
                dir_block::Entry {
                    name: name.to_vec(),
                    ino,
                    ftype: kind.ftype(),
                },
            )?),
        };

        // Whichever it is, the parent's fork is these bytes and its size
        // is their length — a short-form directory's size is its fork,
        // and a converted one's is the block it now occupies.
        let (fork, dir_fields, dir_size, dir_blocks, dir_nextents, dir_format) =
            if let Some(rw) = &inserted {
                // The directory as it was changed: its map, its data space
                // and its blocks. A B+tree root is logged in another shape
                // than it is stored, and the log gets the logged one.
                (
                    rw.logged_fork.clone(),
                    rw.fields,
                    rw.size,
                    rw.blocks,
                    rw.nextents,
                    rw.format,
                )
            } else {
                match (&short_form, &converted) {
                    (Some(fork), _) => (
                        fork.clone(),
                        XFS_ILOG_DDATA,
                        fork.len() as u64,
                        dir_inode.nblocks,
                        dir_inode.nextents,
                        Format::Local,
                    ),
                    (None, Some(c)) => (
                        c.fork.clone(),
                        XFS_ILOG_DEXT,
                        c.size,
                        // One extent, however many blocks long.
                        c.blocks,
                        1,
                        Format::Extents,
                    ),
                    (None, None) => unreachable!("one of the two is always taken"),
                }
            };

        let mut dir_core = dir_raw.clone();
        dir_core[core_at::SIZE..core_at::SIZE + 8].copy_from_slice(&dir_size.to_be_bytes());
        dir_core[core_at::FORMAT] = dir_format as u8;
        dir_core[core_at::NBLOCKS..core_at::NBLOCKS + 8].copy_from_slice(&dir_blocks.to_be_bytes());
        set_nextents(&mut dir_core, dir_nextents);
        dir_core[core_at::NLINK..core_at::NLINK + 4]
            .copy_from_slice(&kind.parent_nlink(dir_inode.nlink).to_be_bytes());
        let at = core_at::CHANGECOUNT;
        let now = u64::from_be_bytes(dir_core[at..at + 8].try_into().expect("8 bytes"));
        dir_core[at..at + 8].copy_from_slice(&now.wrapping_add(1).to_be_bytes());
        // ONE CLOCK READING FOR BOTH (#279): the parent's entries changed at
        // the moment the child was made, and the kernel's `xfs_create` stamps
        // the parent's mtime and ctime with the time it gives the child.
        let when = clock_now();
        stamp_change(&mut dir_core, when, Changed::Contents);

        // The new inode, read rather than built — see the note at the
        // top on why the identity fields make that the safer of the two.
        // Read straight off the device rather than through
        // `read_inode_raw`: that validates, and a free inode has mode
        // zero and no fork, which is not a shape a file's parser should
        // have to accept.
        // A NEW CHUNK'S INODES ARE NOT ON DISK YET.
        //
        // The ordinary path reads the free inode's slot and changes what
        // it means to change, which keeps the identity fields that are
        // already right. There is nothing to read when the chunk was
        // allocated a moment ago: recovery writes those inodes when it
        // applies the icreate item, so this builds the same thing
        // recovery will and changes that instead.
        let mut new_raw = vec![0u8; usize::from(self.sb.inodesize)];
        if icreate.is_some() {
            new_raw = self.freshly_initialised_inode(ino);
        } else {
            self.device()
                .read_at(self.inode_offset(ino)?, &mut new_raw)?;
            // VERIFIED BEFORE IT IS BUILT ON (#92). The create keeps this
            // slot's magic, version, number and UUID, and the record it
            // writes replaces the rest, so a slot that is damaged, belongs
            // elsewhere, or still holds a file would come out of recovery as
            // a sound-looking new inode. This is the last point at which it
            // can be told apart.
            crate::inode::verify_free_slot(&new_raw, &self.sb, ino)?;
            self.refuse_damaged_cluster(ino, Change::Create, Holder::NewInode)?;
        }
        // Before the core is built: the times are encoded by these bits.
        set_encoding_flags(&mut new_raw, self.sb.features_incompat);
        // A new directory's fork is the short-form header alone: no
        // entries, and the parent it belongs to. `.` and `..` are not
        // entries in this form — the parent lives in the header and the
        // directory's own identity in the inode — so an empty directory
        // really is empty.
        let new_fork = match (kind, &symlink) {
            (Kind::Symlink, Some(s)) => s.fork.clone(),
            (Kind::Directory, _) => empty_short_form_dir(parent),
            _ => Vec::new(),
        };
        // A symlink's size is its target's length, whether the fork holds
        // the target or an extent record naming the block that does.
        let new_size = match kind {
            Kind::Symlink => target.len() as u64,
            _ => new_fork.len() as u64,
        };
        let mut new_core = created_core(&new_raw, mode, kind, new_size, when);
        inherit_from_parent(&mut new_core, &dir_raw, kind);
        let new_blocks = symlink.as_ref().map_or(0, |s| s.blocks);
        if new_blocks > 0 {
            new_core[core_at::FORMAT] = Format::Extents as u8;
            new_core[core_at::NBLOCKS..core_at::NBLOCKS + 8]
                .copy_from_slice(&new_blocks.to_be_bytes());
            set_nextents(&mut new_core, 1);
        }
        // The parent pointer's fork, placed in the literal area beside the
        // data fork as an attribute write places one (#373). The core then
        // holds it, which is what the overlay and the record both carry.
        //
        // With ACLs to inherit (#764), the fork holds those too, and is
        // rebuilt in blocks of this record's when the inode has no room.
        let mut inherited = None;
        if !acls.is_empty() {
            let mut changes = Vec::with_capacity(acls.len() + 1);
            if parent_fork.is_some() {
                changes.push(ParentChange::Add {
                    name,
                    parent,
                    generation: dir_inode.gen,
                });
            }
            changes.extend(acls.iter().map(ParentChange::Inherit));
            let mut fork = self.with_parent_pointers(&mut allocations, ino, &new_core, &changes)?;
            new_core = std::mem::take(&mut fork.core);
            inherited = Some(fork);
        } else if let Some(fork) = &parent_fork {
            let litino = new_core.len() - crate::inode::XFS_DINODE_V3_SIZE;
            let data_required = if new_blocks > 0 { 16 } else { new_fork.len() };
            let forkoff = crate::attr_write::shortform_forkoff(litino, data_required, fork.len())
                .ok_or_else(|| {
                Error::UnsupportedFeature(format!(
                    "inode {ino}: no room for its parent pointer beside its data fork"
                ))
            })?;
            new_core[core_at::FORKOFF] = (forkoff / 8) as u8;
            new_core[core_at::AFORMAT] = Format::Local as u8;
            let at = crate::inode::XFS_DINODE_V3_SIZE + forkoff;
            new_core[at..at + fork.len()].copy_from_slice(fork);
        }
        // The fork's bytes are its target, or a directory's header, inline;
        // or one extent record.
        let new_field = if new_blocks > 0 {
            XFS_ILOG_DEXT
        } else {
            XFS_ILOG_DDATA
        };
        let quota_block_delta = dir_blocks
            .checked_sub(dir_inode.nblocks)
            .and_then(|blocks| i64::try_from(blocks).ok())
            .ok_or_else(|| Error::UnsupportedFeature("quota block delta overflowed".into()))?;
        let mut quota_changes = vec![
            crate::quota::QuotaChange {
                uid: crate::endian::be32(
                    &new_core,
                    crate::format::log_items::log_dinode::offsets::UID,
                ),
                gid: crate::endian::be32(
                    &new_core,
                    crate::format::log_items::log_dinode::offsets::GID,
                ),
                project_id: crate::quota::project_id(&new_core),
                blocks_fs: i64::try_from(new_blocks).map_err(|_| {
                    Error::UnsupportedFeature("quota block delta overflowed".into())
                })?,
                inodes: 1,
            },
            crate::quota::QuotaChange {
                uid: dir_inode.uid,
                gid: dir_inode.gid,
                project_id: crate::quota::project_id(&dir_raw),
                blocks_fs: quota_block_delta,
                inodes: 0,
            },
        ];
        quota_changes.extend(inherited.as_ref().and_then(|f| f.quota));
        let quota_items = crate::quota::accounting_items(self, &quota_changes)?;

        let dir_logged = log_dinode_from_disk(&dir_core)
            .map_err(|why| Error::UnsupportedFeature(format!("inode {parent}: {why}")))?;
        let new_logged = log_dinode_from_disk(&new_core)
            .map_err(|why| Error::UnsupportedFeature(format!("inode {ino}: {why}")))?;

        // The new inode's chunk may be one this create adds, which the
        // device does not hold yet (#681).
        let dir_buf = self.inode_buffer_seeing(parent, Some((agno, &chunks)))?;
        let new_buf = self.inode_buffer_seeing(ino, Some((agno, &chunks)))?;

        let dsize = fork.len();
        let mut fork_op = fork;
        fork_op.resize(dsize.div_ceil(OP_ALIGN) * OP_ALIGN, 0);

        // The new inode's own fork operation, when it has one.
        let new_dsize = new_fork.len();
        let mut new_fork_op = new_fork;
        new_fork_op.resize(new_dsize.div_ceil(OP_ALIGN) * OP_ALIGN, 0);

        // Three operations for the parent — format, core and entries —
        // and two or three for the new inode, depending on whether it
        // has a fork. That one operation is the whole difference between
        // a create's fourteen and a mkdir's fifteen.
        let (mut new_attr_op, new_attr_field) = match &inherited {
            Some(f) => (f.fork.clone(), f.fields),
            None => (parent_fork.unwrap_or_default(), XFS_ILOG_ADATA),
        };
        let new_asize = new_attr_op.len();
        new_attr_op.resize(new_asize.div_ceil(OP_ALIGN) * OP_ALIGN, 0);
        let new_ops = 2 + usize::from(new_dsize > 0) + usize::from(new_asize > 0);

        // The conversion's own item, when there was one: the directory
        // block itself. Empty otherwise, which is why the ordinary
        // create's shape is unchanged by any of this. What the
        // allocation touched is not here -- it is in `allocation_items`,
        // once for the operation however many takes it made.
        let extra: Vec<crate::buf_write::BufferItem> = match (converted, &mut inserted) {
            (Some(c), _) => c.items,
            (_, Some(i)) => std::mem::take(&mut i.items),
            _ => Vec::new(),
        };

        let allocation_items = allocations.into_items()?;
        let symlink_items = symlink.map_or_else(Vec::new, |s| s.items);

        let item_ops = allocation_items.iter().map(|i| i.op_count()).sum::<usize>()
            + usize::from(icreate.is_some())
            + inode_tree_items.iter().map(|i| i.op_count()).sum::<usize>()
            + extra.iter().map(|i| i.op_count()).sum::<usize>()
            + symlink_items.iter().map(|i| i.op_count()).sum::<usize>()
            + inherited.as_ref().map_or(0, ParentFork::buffer_op_count)
            + quota_items.iter().map(|i| i.op_count()).sum::<usize>()
            + 3
            + new_ops;

        // Every refusal this operation has is behind us and the next
        // statement writes, so the mount's one checkpoint is claimed
        // here rather than on the way in: a refusal must not spend it.
        // Kept for the overlay, which needs the same bytes the record
        // carries (#89).
        let logged_fork = match &inserted {
            Some(rw) => rw.fork.clone(),
            None => fork_op[..dsize].to_vec(),
        };
        let logged_new_fork = new_fork_op[..new_dsize].to_vec();
        // An ACL stored in blocks of its own is not logged: it goes to the
        // device ahead of the record, into blocks free until it commits.
        let remote = || inherited.as_ref().map_or(Ok(()), |f| f.write_remote(self));
        let lsn = self.commit_record_after(remote, |tid| {
            let mut ops = vec![
                Op {
                    flags: XLOG_START_TRANS,
                    data: Vec::new(),
                },
                Op {
                    flags: 0,
                    data: trans_header(tid, XFS_TRANS_CHECKPOINT, item_ops as u32),
                },
            ];
            // The order the kernel wrote them in: what the allocation
            // touched, then the icreate that says what to do with it,
            // then the inode trees, then the inodes themselves.
            for item in &allocation_items {
                ops.extend(item.ops());
            }
            if let Some(data) = &icreate {
                ops.push(Op {
                    flags: 0,
                    data: data.clone(),
                });
            }
            for item in &inode_tree_items {
                ops.extend(item.ops());
            }
            for item in &extra {
                ops.extend(item.ops());
            }
            for item in &symlink_items {
                ops.extend(item.ops());
            }
            if let Some(f) = &inherited {
                ops.extend(f.buffer_ops());
            }
            for item in &quota_items {
                ops.extend(item.ops());
            }
            ops.push(Op {
                flags: 0,
                data: inode_log_format_with_fork(
                    parent,
                    // DDATA while the directory is still inline, DEXT
                    // once it has been moved into a block of its own.
                    XFS_ILOG_CORE | dir_fields,
                    &dir_buf,
                    dsize as u16,
                ),
            });
            ops.push(Op {
                flags: 0,
                data: dir_logged,
            });
            ops.push(Op {
                flags: 0,
                data: fork_op,
            });
            if new_asize > 0 {
                // With its attribute fork, a parent pointer (#373) or
                // inherited ACLs (#764): data fork, when there is one, then
                // the attribute fork.
                let fields =
                    XFS_ILOG_CORE | if new_dsize > 0 { new_field } else { 0 } | new_attr_field;
                ops.push(Op {
                    flags: 0,
                    data: crate::log_write::inode_log_format_with_forks(
                        ino,
                        fields,
                        &new_buf,
                        new_dsize as u16,
                        new_asize as u16,
                    ),
                });
                ops.push(Op {
                    flags: 0,
                    data: new_logged,
                });
                if new_dsize > 0 {
                    ops.push(Op {
                        flags: 0,
                        data: new_fork_op,
                    });
                }
                ops.push(Op {
                    flags: 0,
                    data: new_attr_op,
                });
            } else if new_dsize == 0 {
                ops.push(Op {
                    flags: 0,
                    data: inode_log_format(ino, XFS_ILOG_CORE, &new_buf),
                });
                ops.push(Op {
                    flags: 0,
                    data: new_logged,
                });
            } else {
                ops.push(Op {
                    flags: 0,
                    data: inode_log_format_with_fork(
                        ino,
                        XFS_ILOG_CORE | new_field,
                        &new_buf,
                        new_dsize as u16,
                    ),
                });
                ops.push(Op {
                    flags: 0,
                    data: new_logged,
                });
                ops.push(Op {
                    flags: 0,
                    data: new_fork_op,
                });
            }
            ops.push(Op {
                flags: XLOG_COMMIT_TRANS,
                data: Vec::new(),
            });
            ops
        })?;

        // WHAT THE RECORD SAYS IS NOW WHAT THIS MOUNT READS (#89). Nothing
        // is on disk, so the next operation would otherwise be built on the
        // state this one started from.
        self.logged_buffers(&allocation_items);
        self.logged_buffers(&inode_tree_items);
        self.logged_buffers(&extra);
        self.logged_buffers(&symlink_items);
        if let Some(f) = &inherited {
            self.logged_buffers(f.buffers());
        }
        for item in &quota_items {
            item.apply_overlay(self)?;
        }
        if let Some((agno, startino)) = new_chunk {
            // Recovery initialises every inode of a chunk an icreate item
            // names, not only the one being created, and the next create
            // takes its free slot from the same chunk.
            for slot in 0..u32::from(crate::inode_btree::INODES_PER_CHUNK) {
                let chunk_ino = self.sb.join_ino(agno, startino + slot);
                let fresh = self.freshly_initialised_inode(chunk_ino);
                self.logged_inode(chunk_ino, &fresh, &[])?;
            }
        }
        self.logged_inode(parent, &dir_core, &logged_fork)?;
        self.logged_inode(ino, &new_core, &logged_new_fork)?;

        Ok((ino, lsn))
    }
}

/// The data fork of a directory that has just been made: no entries,
/// and the parent it belongs to.
///
/// Six bytes when the parent's inode number fits in 32 bits and ten when
/// it does not, and which of those it is has to be recorded in
/// `i8count` — a reader takes the width from that field, so a wide
/// parent written as narrow is read as a different directory entirely.
fn empty_short_form_dir(parent: u64) -> Vec<u8> {
    let wide = parent > u64::from(u32::MAX);
    let mut out = Vec::with_capacity(if wide { 10 } else { 6 });
    out.push(0); // count: no entries
    out.push(u8::from(wide)); // i8count: how wide the inode numbers are
    if wide {
        out.extend_from_slice(&parent.to_be_bytes());
    } else {
        out.extend_from_slice(&(parent as u32).to_be_bytes());
    }
    out
}

/// What a change refused over a damaged cluster would have done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Create,
    Link,
    Rename,
}

impl Change {
    fn noun(self) -> &'static str {
        match self {
            Change::Create => "create",
            Change::Link => "link",
            Change::Rename => "rename",
        }
    }
}

/// Whose cluster a refusal looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder {
    /// The inode a create takes.
    NewInode,
    /// The folder a change puts a name in.
    Folder,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A time the tests below do not care about.
    const EPOCH: Timestamp = Timestamp { sec: 0, nsec: 0 };

    /// Permissions alone get the kind's type; the kind's own type is kept;
    /// anything else is refused (#276).
    #[test]
    fn a_mode_is_typed_by_what_is_being_made() {
        assert_eq!(typed_mode(0o644, Kind::File), Ok(0o100644));
        assert_eq!(typed_mode(0o755, Kind::Directory), Ok(0o040755));
        assert_eq!(typed_mode(0o100600, Kind::File), Ok(0o100600));
        assert_eq!(typed_mode(0o041777, Kind::Directory), Ok(0o041777));
        // The set-id and sticky bits are permissions, not type.
        assert_eq!(typed_mode(0o6755, Kind::File), Ok(0o106755));
        for (mode, kind) in [
            (0o040755, Kind::File),
            (0o120777, Kind::File),
            (0o100644, Kind::Directory),
            (0o020644, Kind::Directory),
        ] {
            assert!(
                matches!(typed_mode(mode, kind), Err(Error::UnsupportedFeature(_))),
                "{mode:#o} for {kind:?} was not refused"
            );
        }
    }

    /// All four times are the moment of the create, in whichever encoding
    /// the inode uses, and crtime only where the core has one (#276).
    #[test]
    fn a_created_core_is_stamped_with_the_time_given() {
        use crate::format::log_items::log_dinode::flags2::DI_FLAGS2_BIGTIME;
        let when = Timestamp {
            sec: 1_790_000_000,
            nsec: 123_456_789,
        };
        for bigtime in [false, true] {
            let mut raw = vec![0u8; 176];
            raw[core_at::VERSION] = 3;
            if bigtime {
                raw[FLAGS2..FLAGS2 + 8].copy_from_slice(&DI_FLAGS2_BIGTIME.to_be_bytes());
            }
            let core = created_core(&raw, 0o100644, Kind::File, 0, when);
            for (field, at) in [
                ("atime", inode_offsets::ATIME),
                ("mtime", inode_offsets::MTIME),
                ("ctime", inode_offsets::CTIME),
                ("crtime", inode_offsets::CRTIME),
            ] {
                assert_eq!(
                    Timestamp::parse(&core, at, bigtime),
                    when,
                    "bigtime={bigtime}: {field}"
                );
            }
        }

        // A v2 core ends before crtime, and nothing is written past it.
        let mut raw = vec![0u8; 176];
        raw[core_at::VERSION] = 2;
        let core = created_core(&raw, 0o100644, Kind::File, 0, when);
        assert_eq!(
            &core[inode_offsets::CRTIME..inode_offsets::CRTIME + 8],
            &[0u8; 8],
            "a v2 core has no crtime to stamp"
        );
    }

    /// A created file inherits none of its free inode's flags (#189).
    ///
    /// The kernel's `xfs_ifree` zeroes `di_flags` and resets `di_flags2` to
    /// the filesystem's defaults, but an inode this driver removed still
    /// carried them. A create read them back: the new file came out
    /// immutable, append-only, real-time or reflinked because the file
    /// before it was. Only `BIGTIME` and `NREXT64` describe the filesystem
    /// rather than the file.
    #[test]
    fn a_created_core_carries_none_of_the_free_inodes_flags() {
        use crate::format::log_items::log_dinode::flags2::{DI_FLAGS2_BIGTIME, DI_FLAGS2_NREXT64};
        const FLAGS: usize = 90;
        const FLAGS2: usize = 120;
        const REFLINK: u64 = 0x2;
        let mut raw = vec![0u8; 176];
        // IMMUTABLE | APPEND | REALTIME.
        raw[FLAGS..FLAGS + 2].copy_from_slice(&(0x0008u16 | 0x0010 | 0x0001).to_be_bytes());
        raw[FLAGS2..FLAGS2 + 8]
            .copy_from_slice(&(REFLINK | DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64).to_be_bytes());

        let core = created_core(&raw, 0o100644, Kind::File, 0, EPOCH);
        assert_eq!(
            u16::from_be_bytes(core[FLAGS..FLAGS + 2].try_into().unwrap()),
            0,
            "di_flags"
        );
        assert_eq!(
            u64::from_be_bytes(core[FLAGS2..FLAGS2 + 8].try_into().unwrap()),
            DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64,
            "di_flags2 keeps only what describes the filesystem"
        );
    }

    /// The slot's last file had both hints and the parent has neither, so
    /// the new inode has neither (#767). RTINHERIT reaches a subdirectory
    /// and does not make a file realtime.
    #[test]
    fn a_new_inode_keeps_no_hint_of_the_slots_last_file() {
        use crate::format::log_items::log_dinode::{flags, offsets};
        let mut parent = vec![0u8; 512];
        parent[offsets::FLAGS..offsets::FLAGS + 2]
            .copy_from_slice(&flags::DI_FLAG_RTINHERIT.to_be_bytes());
        for (kind, want) in [
            (Kind::File, 0),
            (Kind::Directory, flags::DI_FLAG_RTINHERIT),
            (Kind::Symlink, 0),
        ] {
            let mut core = vec![0u8; 512];
            core[offsets::EXTSIZE..offsets::EXTSIZE + 4].copy_from_slice(&16u32.to_be_bytes());
            core[offsets::COWEXTSIZE..offsets::COWEXTSIZE + 4]
                .copy_from_slice(&32u32.to_be_bytes());
            inherit_from_parent(&mut core, &parent, kind);
            assert_eq!(crate::endian::be32(&core, offsets::EXTSIZE), 0);
            assert_eq!(crate::endian::be32(&core, offsets::COWEXTSIZE), 0);
            assert_eq!(crate::endian::be16(&core, offsets::FLAGS), want);
        }
    }

    /// The volume decides the encoding bits, whatever the slot has, and a
    /// count the slot held in the other encoding does not survive (#773).
    #[test]
    fn the_encoding_flags_are_the_volumes() {
        use crate::format::log_items::log_dinode::flags2::{DI_FLAGS2_BIGTIME, DI_FLAGS2_NREXT64};
        use crate::superblock::incompat;
        for slot in [0, DI_FLAGS2_BIGTIME, DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64] {
            for (features, want) in [
                (0, 0),
                (incompat::BIGTIME, DI_FLAGS2_BIGTIME),
                (incompat::NREXT64, DI_FLAGS2_NREXT64),
                (
                    incompat::FTYPE | incompat::BIGTIME | incompat::NREXT64,
                    DI_FLAGS2_BIGTIME | DI_FLAGS2_NREXT64,
                ),
            ] {
                let mut core = vec![0u8; 176];
                core[FLAGS2..FLAGS2 + 8].copy_from_slice(&slot.to_be_bytes());
                core[24..32].fill(0xff);
                core[76..82].fill(0xff);
                set_encoding_flags(&mut core, features);
                assert_eq!(crate::endian::be64(&core, FLAGS2), want);
                assert_eq!(core[24..32], [0; 8], "di_big_nextents");
                assert_eq!(core[76..82], [0; 6], "di_nextents and di_anextents");
            }
        }
    }

    /// Under RTINHERIT on a volume with a realtime section the kernel's file
    /// is realtime. This driver cannot fill or remove one, so it refuses the
    /// create (#777). Without the section the flag asks for nothing.
    #[test]
    fn a_file_that_would_be_realtime_is_refused() {
        use crate::format::log_items::log_dinode::{flags, offsets};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
        std::fs::create_dir_all(&root).expect("make the volume root");
        let volume = fs_core::test_support::FileVolume::new_sparse(&root, 320 * 1024 * 1024)
            .expect("make a volume");
        let device = std::sync::Arc::new(
            fs_core::FileDevice::open_rw(volume.path()).expect("open the volume"),
        );
        crate::mkfs::format(device.as_ref(), &crate::mkfs::Options::default()).expect("format");
        let mut fs = Filesystem::mount_rw(device).expect("mount");
        let (dir, _) = fs
            .create_directory(fs.sb.rootino, b"inherit", 0o755)
            .expect("the parent");
        let (_, mut raw) = fs.read_inode_raw(dir).expect("read the parent");
        raw[offsets::FLAGS..offsets::FLAGS + 2]
            .copy_from_slice(&flags::DI_FLAG_RTINHERIT.to_be_bytes());
        fs.logged_inode(dir, &raw, &[]).expect("mark the parent");

        fs.create_file(dir, b"no-section", 0o644)
            .expect("no realtime section, so an ordinary file");
        fs.sb.rblocks = 16384;
        let made = fs.create_file(dir, b"file", 0o644);
        assert!(
            matches!(&made, Err(Error::UnsupportedFeature(why)) if why.contains("realtime")),
            "the file would be realtime to the kernel, and the create answered {made:?}"
        );
        fs.create_directory(dir, b"dir", 0o755)
            .expect("a directory is never realtime");
        fs.create_symlink(dir, b"link", b"target")
            .expect("a symlink is never realtime");
    }

    /// A created file is a regular file with one link and no contents,
    /// and its generation has moved on from whatever the free inode
    /// carried.
    #[test]
    fn a_created_core_is_an_empty_regular_file() {
        let mut raw = vec![0u8; 176];
        raw[core_at::GEN..core_at::GEN + 4].copy_from_slice(&7u32.to_be_bytes());

        let core = created_core(&raw, 0o100644, Kind::File, 0, EPOCH);
        assert_eq!(
            u16::from_be_bytes(core[core_at::MODE..core_at::MODE + 2].try_into().unwrap()),
            0o100644
        );
        assert_eq!(
            u32::from_be_bytes(core[core_at::NLINK..core_at::NLINK + 4].try_into().unwrap()),
            1
        );
        assert_eq!(
            u64::from_be_bytes(core[core_at::SIZE..core_at::SIZE + 8].try_into().unwrap()),
            0
        );
        assert_eq!(core[core_at::FORMAT], Format::Extents as u8);
        assert_eq!(
            u32::from_be_bytes(core[core_at::GEN..core_at::GEN + 4].try_into().unwrap()),
            8,
            "the generation must move on, so a stale reference to the inode's previous \
             life cannot resolve to its new one"
        );
    }

    /// The identity fields a v5 filesystem checks are carried across
    /// untouched, which is the whole reason the core is read rather than
    /// built.
    #[test]
    fn the_identity_fields_survive() {
        const DI_INO: usize = 152;
        const DI_UUID: usize = 160;

        let mut raw = vec![0u8; 176];
        raw[0..2].copy_from_slice(&0x494eu16.to_be_bytes());
        raw[4] = 3;
        raw[DI_INO..DI_INO + 8].copy_from_slice(&186u64.to_be_bytes());
        raw[DI_UUID..DI_UUID + 16].copy_from_slice(&[0xab; 16]);

        let core = created_core(&raw, 0o100644, Kind::File, 0, EPOCH);
        assert_eq!(&core[0..2], &0x494eu16.to_be_bytes(), "di_magic");
        assert_eq!(core[4], 3, "di_version");
        assert_eq!(
            u64::from_be_bytes(core[DI_INO..DI_INO + 8].try_into().unwrap()),
            186,
            "di_ino"
        );
        assert_eq!(&core[DI_UUID..DI_UUID + 16], &[0xab; 16], "di_uuid");
    }

    /// Linux counts an inode's cluster from the start of its allocation group
    /// (`xfs_imap`), not from the start of the device. The two differ in every group
    /// after the first when a group is not a whole number of clusters long, and a
    /// window counted from the device reads half of one Linux cluster and half of the
    /// next, missing damage in the other half.
    #[test]
    fn the_damaged_cluster_is_counted_from_the_start_of_its_group() {
        use crate::inode::{offsets, XFS_DINODE_MAGIC};
        use crate::mkfs::{format, Options};
        use fs_core::{BlockDevice, FileDevice};
        use std::sync::Arc;

        struct Removed(std::path::PathBuf);
        impl Drop for Removed {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        // 1 KiB blocks and 512-byte inodes: a cluster is 16 KiB, 16 blocks. Groups
        // of 262,152 blocks, 8 more than a whole number of clusters, so group 1
        // starts half a cluster into the device's count of them.
        const AGBLOCKS: u64 = 262_152;
        let image = Removed(
            std::env::temp_dir().join(format!("cluster-window-{}.img", std::process::id())),
        );
        let file = std::fs::File::create(&image.0).expect("create");
        file.set_len(2 * AGBLOCKS * 1024).expect("size");
        let device = || FileDevice::open_rw(image.0.to_str().unwrap()).expect("open");
        let opts = Options {
            block_size: 1024,
            agcount: Some(2),
            ..Options::default()
        };
        format(&device(), &opts).expect("format");
        let fs = Filesystem::mount_rw(Arc::new(device()) as Arc<dyn BlockDevice>).expect("mount");
        let sb = fs.superblock().clone();
        let blocks_per_cluster = u64::from(sb.inode_cluster_bytes() / sb.blocksize);
        assert_eq!((sb.agcount, u64::from(sb.agblocks)), (2, AGBLOCKS));
        assert_eq!(blocks_per_cluster, 16);
        assert_eq!(AGBLOCKS % blocks_per_cluster, 8);

        // A cluster of group 1 well inside the group, by Linux's count: blocks
        // 1600 to 1615 of the group. The device's count puts its window at 1592 to 1607.
        let ino_at = |agbno: u32| sb.join_ino(1, agbno << sb.inopblog);
        let damage = |ino: u64| {
            let mut slot = vec![0u8; usize::from(sb.inodesize)];
            slot[offsets::MAGIC..offsets::MAGIC + 2]
                .copy_from_slice(&XFS_DINODE_MAGIC.to_be_bytes());
            slot[offsets::INO..offsets::INO + 8].copy_from_slice(&ino.to_be_bytes());
            // `di_next_unlinked` stays zero, as the older releases wrote it.
            device()
                .write_at(fs.inode_offset(ino).expect("offset"), &slot)
                .expect("write");
        };
        let target = ino_at(1602);

        // In the target's own cluster, in the half a window counted from the device
        // missed: Linux refuses the target with it.
        damage(ino_at(1612));
        let why = fs
            .refuse_damaged_cluster(target, Change::Create, Holder::NewInode)
            .expect_err("a file was let into a cluster Linux cannot read");
        assert!(
            why.to_string()
                .contains(&format!("inode {} has a zero", ino_at(1612))),
            "{why}"
        );

        // In the cluster before the target's, by Linux's count (blocks 1616 to
        // 1631), though the device's count reads it with the target at 1634: Linux
        // reads the target's cluster without it, and the create is not refused.
        damage(ino_at(1628));
        fs.refuse_damaged_cluster(ino_at(1634), Change::Create, Holder::NewInode)
            .expect("damage in the cluster before is not the target's");
    }
}
