//! On-disk inode (`xfs_dinode`) parsing.
//!
//! # Layout
//!
//! An inode is a fixed-size record — `sb_inodesize`, 512 bytes by
//! default — beginning with a core of 176 bytes on v3 (96 bytes of v2
//! core, `di_next_unlinked`, then the v3 extension). Everything after
//! the core is fork data: the data fork immediately follows, and when
//! `di_forkoff` is non-zero an attribute fork begins at that offset.
//!
//! # Byte order
//!
//! Big-endian throughout, as everywhere in XFS — with the standing
//! exception that `di_crc` is little-endian. See [`crate::superblock`].
//!
//! # Self-describing fields
//!
//! A v3 inode records its own inode number (`di_ino`) and the filesystem
//! UUID. Both are checked here against what the caller asked for, so an
//! inode read from the wrong offset is rejected rather than returned as
//! plausible-looking garbage.

use crate::endian::{be16, be32, be64, le32, uuid_at};
use crate::error::{Error, Result};
use crate::superblock::{crc32c_with_zeroed_crc, Superblock};

/// `IN` — inode magic.
pub const XFS_DINODE_MAGIC: u16 = 0x494e;

/// Byte offsets within the on-disk inode (`xfs_dinode`).
///
/// Named for the same reason the superblock's and the AG headers' are.
/// The inode core is the densest structure in the format — several
/// fields change position depending on feature flags — so an unnamed
/// literal here is especially hard to check by eye.
pub mod offsets {
    /// `di_magic` — `IN`.
    pub const MAGIC: usize = 0;
    /// `di_mode` — file type and permission bits.
    pub const MODE: usize = 2;
    /// `di_version` — 1, 2 or 3.
    pub const VERSION: usize = 4;
    /// `di_format` — how the data fork stores its contents.
    pub const FORMAT: usize = 5;
    /// `di_uid` — owning user.
    pub const UID: usize = 8;
    /// `di_gid` — owning group.
    pub const GID: usize = 12;
    /// `di_nlink` — hard link count.
    pub const NLINK: usize = 16;
    /// `di_big_nextents` — 64-bit data-fork extent count. Only meaningful
    /// when the NREXT64 feature is set; otherwise this span is padding.
    pub const BIG_NEXTENTS: usize = 24;
    /// `di_atime` — last access.
    pub const ATIME: usize = 32;
    /// `di_mtime` — last modification.
    pub const MTIME: usize = 40;
    /// `di_ctime` — last inode change.
    pub const CTIME: usize = 48;
    /// `di_size` — file size in bytes.
    pub const SIZE: usize = 56;
    /// `di_nblocks` — blocks allocated across both forks.
    pub const NBLOCKS: usize = 64;
    /// `di_extsize` — extent size hint.
    pub const EXTSIZE: usize = 72;
    /// `di_nextents` — 32-bit data-fork extent count, without NREXT64.
    pub const NEXTENTS: usize = 76;
    /// `di_anextents` — attribute-fork extent count, without NREXT64.
    pub const ANEXTENTS: usize = 80;
    /// `di_forkoff` — attribute fork start, in 8-byte units past the core.
    pub const FORKOFF: usize = 82;
    /// `di_aformat` — how the attribute fork stores its contents.
    pub const AFORMAT: usize = 83;
    /// `di_flags` — inode flags.
    pub const FLAGS: usize = 90;
    /// `di_gen` — generation, bumped on reuse.
    pub const GEN: usize = 92;
    /// `di_next_unlinked` — next inode in the AGI unlinked list.
    pub const NEXT_UNLINKED: usize = 96;
    /// `di_crc` — CRC32C, stored little-endian. v3 only.
    pub const CRC: usize = 100;
    /// `di_changecount` — v3 only.
    pub const CHANGECOUNT: usize = 104;
    /// `di_lsn` — log sequence number of the last write. v3 only.
    pub const LSN: usize = 112;
    /// `di_flags2` — v3 only.
    pub const FLAGS2: usize = 120;
    /// `di_cowextsize` — copy-on-write extent size hint. v3 only.
    pub const COWEXTSIZE: usize = 128;
    /// `di_crtime` — creation time. v3 only.
    pub const CRTIME: usize = 144;
    /// `di_ino` — the inode's own number. v3 only.
    pub const INO: usize = 152;
    /// `di_uuid` — owning filesystem. v3 only.
    pub const UUID: usize = 160;
}

/// Size of the v3 inode core, in bytes. Fork data begins here.
pub const XFS_DINODE_V3_SIZE: usize = 176;

/// Size of the v1/v2 inode core, in bytes.
pub const XFS_DINODE_V2_SIZE: usize = 100;

/// Byte offset of `di_crc` within the inode.
const DI_CRC_OFFSET: usize = offsets::CRC;

/// How the data in a fork is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Device number, for character and block devices.
    Dev,
    /// Data lives inline in the fork itself — short-form directories,
    /// short symlink targets.
    Local,
    /// An array of extent records.
    Extents,
    /// A B+tree of extent records, for files too fragmented to inline.
    Btree,
    /// Unused in modern XFS.
    Uuid,
    /// Reverse-mapping fork.
    Rmap,
}

impl Format {
    fn from_raw(v: u8) -> Result<Self> {
        Ok(match v {
            0 => Format::Dev,
            1 => Format::Local,
            2 => Format::Extents,
            3 => Format::Btree,
            4 => Format::Uuid,
            5 => Format::Rmap,
            other => {
                return Err(Error::BadSuperblock(format!(
                    "inode fork format {other} is not a defined value"
                )))
            }
        })
    }
}

/// File type, decoded from the mode's format bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// Regular file.
    Regular,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
    /// Character device.
    CharDevice,
    /// Block device.
    BlockDevice,
    /// FIFO.
    Fifo,
    /// Unix domain socket.
    Socket,
}

/// A timestamp. XFS stores these either as a seconds/nanoseconds pair or,
/// with the `bigtime` feature, as a single 64-bit nanosecond count from a
/// different epoch — so the raw value is kept alongside the decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    /// Seconds since the Unix epoch. Negative values predate 1970.
    pub sec: i64,
    /// Nanoseconds within the second.
    pub nsec: u32,
}

/// The `bigtime` epoch is 1901-12-13 20:45:52 UTC, chosen so the 64-bit
/// nanosecond counter starts where the old signed 32-bit second counter
/// would have underflowed.
const BIGTIME_EPOCH_OFFSET_SECS: i64 = -2_147_483_648;

const NSEC_PER_SEC: u64 = 1_000_000_000;

impl Timestamp {
    /// Decode a timestamp from `buf` at `off`.
    ///
    /// `bigtime` selects the representation: a 64-bit nanosecond counter
    /// from the 1901 epoch, or the legacy pair of 32-bit seconds and
    /// nanoseconds.
    pub(crate) fn parse(buf: &[u8], off: usize, bigtime: bool) -> Self {
        if bigtime {
            let ns = be64(buf, off);
            Timestamp {
                sec: BIGTIME_EPOCH_OFFSET_SECS + (ns / NSEC_PER_SEC) as i64,
                nsec: (ns % NSEC_PER_SEC) as u32,
            }
        } else {
            Timestamp {
                sec: i64::from(be32(buf, off) as i32),
                nsec: be32(buf, off + 4),
            }
        }
    }

    /// Encode into `buf` at `off`, in whichever representation the
    /// inode uses — the exact inverse of [`Timestamp::parse`].
    ///
    /// A time outside the range the chosen representation can hold is
    /// clamped rather than wrapped. Wrapping would store a date decades
    /// away from the one asked for and look entirely plausible on the
    /// way back out; a clamp is wrong by a knowable amount and shows up
    /// as an extreme value rather than a believable one.
    pub(crate) fn encode(&self, buf: &mut [u8], off: usize, bigtime: bool) {
        if bigtime {
            let from_epoch = self.sec.saturating_sub(BIGTIME_EPOCH_OFFSET_SECS);
            let ns = from_epoch
                .saturating_mul(NSEC_PER_SEC as i64)
                .saturating_add(i64::from(self.nsec))
                .max(0) as u64;
            buf[off..off + 8].copy_from_slice(&ns.to_be_bytes());
        } else {
            let sec = self.sec.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            buf[off..off + 4].copy_from_slice(&sec.to_be_bytes());
            buf[off + 4..off + 8].copy_from_slice(&self.nsec.to_be_bytes());
        }
    }
}

/// Which of an inode's times a change moves: the kernel's
/// `xfs_trans_ichgtime` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Changed {
    /// `XFS_ICHGTIME_CHG` alone: what the inode says about itself changed
    /// and its contents did not, as for a file that is renamed.
    Status,
    /// `XFS_ICHGTIME_MOD | XFS_ICHGTIME_CHG`: its contents changed, as a
    /// directory's do when an entry is added, removed or renamed.
    Contents,
}

/// Stamp an inode core with the time of a change to it (#279).
///
/// ctime always, and mtime too when the contents changed, in whichever
/// encoding the core uses. A directory whose entries changed and kept its
/// old mtime is one every tool that decides from the mtime whether to
/// rescan — `make`, `rsync --update`, a backup — never looks at again.
pub(crate) fn stamp_change(core: &mut [u8], when: Timestamp, changed: Changed) {
    let bigtime = core[offsets::VERSION] >= 3 && be64(core, offsets::FLAGS2) & flags2::BIGTIME != 0;
    when.encode(core, offsets::CTIME, bigtime);
    if changed == Changed::Contents {
        when.encode(core, offsets::MTIME, bigtime);
    }
}

/// Inode flags (`di_flags`) this driver acts on.
pub mod flags {
    /// The inode's extents are on the real-time device.
    pub const REALTIME: u16 = 1 << 0;
    /// Extent size hint is set, matching the independently measured
    /// [`crate::format::log_items::log_dinode::flags::DI_FLAG_EXTSIZE`].
    pub const EXTSIZE: u16 = 1 << 11;
    /// No symlink may be created in this directory (`chattr +n`).
    pub const NOSYMLINKS: u16 = 1 << 10;
}

/// `di_flags2` bits.
pub mod flags2 {
    /// Extents may be shared with another inode (reflink).
    pub const REFLINK: u64 = 1 << 1;
    /// Timestamps use the 64-bit `bigtime` encoding.
    pub const BIGTIME: u64 = 1 << 3;
}

/// A parsed inode core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    /// Inode number.
    pub ino: u64,
    /// Raw mode, including permission and type bits.
    pub mode: u16,
    /// On-disk inode version: 1, 2 or 3.
    pub version: u8,
    /// How the data fork stores its contents.
    pub format: Format,
    /// How the attribute fork stores its contents.
    pub aformat: Format,
    /// Owning user id.
    pub uid: u32,
    /// Owning group id.
    pub gid: u32,
    /// Hard link count.
    pub nlink: u32,
    /// File size in bytes. For a directory, the size of its data fork.
    pub size: u64,
    /// Blocks allocated to this inode, data and attribute forks together.
    pub nblocks: u64,
    /// Number of extents in the data fork.
    pub nextents: u64,
    /// Number of extents in the attribute fork.
    pub anextents: u32,
    /// Attribute fork offset, in units of 8 bytes from the end of the
    /// inode core. Zero means there is no attribute fork.
    pub forkoff: u8,
    /// `di_flags`.
    pub flags: u16,
    /// `di_flags2` (v3 only).
    pub flags2: u64,
    /// Generation number, bumped on reuse.
    pub gen: u32,
    /// Next inode in the AGI unlinked list, or `u32::MAX` for none.
    pub next_unlinked: u32,
    /// Last access time.
    pub atime: Timestamp,
    /// Last modification time.
    pub mtime: Timestamp,
    /// Last inode-change time.
    pub ctime: Timestamp,
    /// Creation time (v3 only).
    pub crtime: Timestamp,
}

/// Whether the inode core `core` keeps its extent counts wide: a version 3
/// core with `XFS_DIFLAG2_NREXT64` in its own `di_flags2`, the test the
/// kernel's `xfs_dinode_has_large_extent_counts` makes (#510).
///
/// The superblock's NREXT64 bit only allows the layout. A slot that never
/// carried the flag -- every unused slot of a chunk `mkfs.xfs` or the kernel
/// initialised, and an inode this driver made in one before #773 -- keeps `di_nextents`
/// at 76 and `di_anextents` at 80 on a volume with the feature, and the
/// kernel, `xfs_db` and this driver's writers all put them there.
pub(crate) fn has_large_extent_counts(core: &[u8]) -> bool {
    use crate::format::log_items::log_dinode::flags2::DI_FLAGS2_NREXT64;
    core.get(offsets::VERSION)
        .is_some_and(|&version| version >= 3)
        && core.len() >= offsets::FLAGS2 + 8
        && be64(core, offsets::FLAGS2) & DI_FLAGS2_NREXT64 != 0
}

/// Set the attribute fork's extent count in the inode core `core`, where
/// [`has_large_extent_counts`] says the core keeps it: `di_big_anextents`,
/// four bytes at 76, when it is wide, and `di_anextents`, two bytes at 80,
/// when it is not (#510).
pub(crate) fn set_attr_extent_count(core: &mut [u8], count: u16) {
    if has_large_extent_counts(core) {
        core[offsets::NEXTENTS..offsets::NEXTENTS + 4]
            .copy_from_slice(&u32::from(count).to_be_bytes());
    } else {
        core[offsets::ANEXTENTS..offsets::ANEXTENTS + 2].copy_from_slice(&count.to_be_bytes());
    }
}

impl Inode {
    /// Parse the inode expected to have number `ino` from `buf`, which
    /// must hold at least `sb.inodesize` bytes starting at the inode.
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] for a bad magic, an undefined fork
    /// format, or an internally inconsistent core;
    /// [`Error::ChecksumMismatch`] if a v3 inode fails its CRC; and
    /// [`Error::BlockIdentityMismatch`] if a v3 inode records a
    /// different inode number or filesystem UUID than expected.
    pub fn parse(buf: &[u8], sb: &Superblock, ino: u64) -> Result<Self> {
        let isize = usize::from(sb.inodesize);
        if buf.len() < isize {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: need {isize} bytes, got {}",
                buf.len()
            )));
        }

        let magic = be16(buf, offsets::MAGIC);
        if magic != XFS_DINODE_MAGIC {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: magic {magic:#06x}, expected {XFS_DINODE_MAGIC:#06x}"
            )));
        }

        let version = buf[offsets::VERSION];
        if !(1..=3).contains(&version) {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: version {version} is not 1, 2 or 3"
            )));
        }
        // THE FILESYSTEM DECIDES THE VERSION, NOT THE RECORD (#92). A v5
        // filesystem's inodes are all version 3 and a v4 filesystem's are 1
        // or 2, as the kernel's `xfs_dinode_good_version` requires. Taking
        // the record's word for it let one flipped bit -- 3 is 0b11, 2 is
        // 0b10 -- switch off the checksum and identity checks below, and
        // move the data fork 76 bytes into the v3 core, whose checksum, LSN
        // and UUID were then decoded as extents.
        let expected_v3 = sb.is_v5();
        if (version == 3) != expected_v3 {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: version {version} on a {} filesystem, whose inodes are {}",
                if expected_v3 { "v5" } else { "v4" },
                if expected_v3 {
                    "version 3"
                } else {
                    "version 1 or 2"
                }
            )));
        }
        let is_v3 = version == 3;

        // v3 inodes are CRC32C protected over the whole inode record.
        // Verify before trusting any other field, as with the superblock.
        if is_v3 {
            verify_v3_integrity(buf, sb, ino, "inode")?;
        }

        let inode = Self::fields(buf, ino, version)?;
        inode.validate(sb)?;
        Ok(inode)
    }

    /// Decode an inode for salvage: the checks [`Inode::parse`] needs to
    /// know where the fields are, and none of the ones that say whether
    /// they are right.
    ///
    /// The magic, a version the volume allows and defined fork formats are
    /// still required, because without them the fields are not an inode's.
    /// The v3 checksum, the inode's own number and UUID, and the structural
    /// checks are not made: a salvage read reports those beside the fields.
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] when `buf` is shorter than an inode, the
    /// magic is wrong, the version is not one this volume's inodes have,
    /// or a fork format is undefined.
    pub fn decode_unverified(buf: &[u8], sb: &Superblock, ino: u64) -> Result<Self> {
        let isize = usize::from(sb.inodesize);
        if buf.len() < isize {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: need {isize} bytes, got {}",
                buf.len()
            )));
        }
        let magic = be16(buf, offsets::MAGIC);
        if magic != XFS_DINODE_MAGIC {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: magic {magic:#06x}, expected {XFS_DINODE_MAGIC:#06x}"
            )));
        }
        let version = buf[offsets::VERSION];
        let allowed = if sb.is_v5() { 3..=3 } else { 1..=2 };
        if !allowed.contains(&version) {
            return Err(Error::BadSuperblock(format!(
                "inode {ino}: version {version} on a {} filesystem",
                if sb.is_v5() { "v5" } else { "v4" }
            )));
        }
        Self::fields(buf, ino, version)
    }

    /// The fields of a core whose magic and version have been checked.
    fn fields(buf: &[u8], ino: u64, version: u8) -> Result<Self> {
        let flags2 = if version == 3 {
            be64(buf, offsets::FLAGS2)
        } else {
            0
        };
        let bigtime = flags2 & flags2::BIGTIME != 0;

        // With 64-bit extent counters the fields at 24 and 76 widen,
        // displacing the attribute count. Without them, 24 is padding and
        // the counts sit at 76 and 80. WHICH ONE IS THE INODE'S OWN WORD
        // (#510), not the volume's: the superblock's NREXT64 only permits
        // the wide layout, and an inode takes it by carrying the flag in
        // its own `di_flags2`, as `has_large_extent_counts` reads it.
        let nrext64 = has_large_extent_counts(buf);
        let (nextents, anextents) = if nrext64 {
            (
                be64(buf, offsets::BIG_NEXTENTS),
                be32(buf, offsets::NEXTENTS),
            )
        } else {
            (
                u64::from(be32(buf, offsets::NEXTENTS)),
                u32::from(be16(buf, offsets::ANEXTENTS)),
            )
        };

        Ok(Inode {
            ino,
            mode: be16(buf, offsets::MODE),
            version,
            format: Format::from_raw(buf[offsets::FORMAT])?,
            aformat: Format::from_raw(buf[offsets::AFORMAT])?,
            uid: be32(buf, offsets::UID),
            gid: be32(buf, offsets::GID),
            nlink: be32(buf, offsets::NLINK),
            size: be64(buf, offsets::SIZE),
            nblocks: be64(buf, offsets::NBLOCKS),
            nextents,
            anextents,
            forkoff: buf[offsets::FORKOFF],
            flags: be16(buf, offsets::FLAGS),
            flags2,
            gen: be32(buf, offsets::GEN),
            next_unlinked: be32(buf, offsets::NEXT_UNLINKED),
            atime: Timestamp::parse(buf, offsets::ATIME, bigtime),
            mtime: Timestamp::parse(buf, offsets::MTIME, bigtime),
            ctime: Timestamp::parse(buf, offsets::CTIME, bigtime),
            crtime: if version == 3 {
                Timestamp::parse(buf, offsets::CRTIME, bigtime)
            } else {
                Timestamp { sec: 0, nsec: 0 }
            },
        })
    }

    /// Structural checks that catch a misread core.
    pub(crate) fn validate(&self, sb: &Superblock) -> Result<()> {
        let isize = u64::from(sb.inodesize);

        // The attribute fork offset is measured in 8-byte units from the
        // end of the core; it cannot run past the end of the inode.
        if self.forkoff != 0 {
            let core = if self.version == 3 {
                XFS_DINODE_V3_SIZE
            } else {
                XFS_DINODE_V2_SIZE
            } as u64;
            let attr_start = core + u64::from(self.forkoff) * 8;
            if attr_start > isize {
                return Err(Error::BadSuperblock(format!(
                    "inode {}: attribute fork starts at {attr_start}, past the {isize}-byte inode",
                    self.ino
                )));
            }
        }
        // A local-format fork stores its data inside the inode, so the
        // size cannot exceed what the inode can hold.
        if self.format == Format::Local && self.size > isize {
            return Err(Error::BadSuperblock(format!(
                "inode {}: local-format fork claims {} bytes, larger than the {isize}-byte inode",
                self.ino, self.size
            )));
        }
        // A device has no data extents, but its attribute fork can own
        // blocks; di_nblocks includes both forks (#389).
        if self.format == Format::Dev
            && (self.nextents != 0 || (self.nblocks != 0 && self.forkoff == 0))
        {
            return Err(Error::BadSuperblock(format!(
                "inode {}: device inode has {} blocks and {} extents",
                self.ino, self.nblocks, self.nextents
            )));
        }
        Ok(())
    }

    /// Decode the file type from the mode's format bits.
    pub fn file_type(&self) -> Option<FileType> {
        Some(match self.mode & 0xF000 {
            0x8000 => FileType::Regular,
            0x4000 => FileType::Directory,
            0xA000 => FileType::Symlink,
            0x2000 => FileType::CharDevice,
            0x6000 => FileType::BlockDevice,
            0x1000 => FileType::Fifo,
            0xC000 => FileType::Socket,
            _ => return None,
        })
    }

    /// Permission bits only.
    pub fn permissions(&self) -> u16 {
        self.mode & 0o7777
    }

    /// Whether this inode is a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type() == Some(FileType::Directory)
    }

    /// Whether this inode is a regular file.
    pub fn is_regular_file(&self) -> bool {
        self.file_type() == Some(FileType::Regular)
    }

    /// Whether this inode is a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.file_type() == Some(FileType::Symlink)
    }

    /// Byte offset of the data fork within the inode record.
    pub fn data_fork_offset(&self) -> usize {
        if self.version == 3 {
            XFS_DINODE_V3_SIZE
        } else {
            XFS_DINODE_V2_SIZE
        }
    }

    /// Byte range of the data fork within the inode record, given the
    /// inode size. The data fork runs to the start of the attribute fork
    /// when one is present, and to the end of the inode otherwise.
    pub fn data_fork_range(&self, inodesize: usize) -> (usize, usize) {
        let start = self.data_fork_offset();
        let end = if self.forkoff == 0 {
            inodesize
        } else {
            start + usize::from(self.forkoff) * 8
        };
        (start, end.min(inodesize))
    }

    /// Byte range of the attribute fork, or `None` when absent.
    pub fn attr_fork_range(&self, inodesize: usize) -> Option<(usize, usize)> {
        if self.forkoff == 0 {
            return None;
        }
        let start = self.data_fork_offset() + usize::from(self.forkoff) * 8;
        if start >= inodesize {
            return None;
        }
        Some((start, inodesize))
    }

    /// Whether any of this inode's extents may be shared with another
    /// inode through reflink. Shared extents must never be written in
    /// place.
    pub fn has_shared_extents(&self) -> bool {
        self.flags2 & flags2::REFLINK != 0
    }

    /// Whether this inode's data lives on the real-time device, which
    /// this driver does not address.
    pub fn is_realtime(&self) -> bool {
        self.flags & flags::REALTIME != 0
    }
}

/// The checks a v3 inode's own header makes possible: its CRC32C, the
/// inode number it records, and its filesystem's UUID.
///
/// The checksum catches damaged bits. The other two catch an intact record
/// read from the wrong offset, or one left behind by a previous filesystem
/// — neither of which the checksum can detect, since such a record is
/// internally perfect.
fn verify_v3_integrity(buf: &[u8], sb: &Superblock, ino: u64, what: &'static str) -> Result<()> {
    let isize = usize::from(sb.inodesize);
    let stored = le32(buf, DI_CRC_OFFSET);
    let computed = crc32c_with_zeroed_crc(&buf[..isize], DI_CRC_OFFSET);
    if stored != computed {
        return Err(Error::ChecksumMismatch { what, block: ino });
    }
    let self_ino = be64(buf, offsets::INO);
    if self_ino != ino {
        return Err(Error::BlockIdentityMismatch {
            what,
            expected: ino,
            found: self_ino,
        });
    }
    if uuid_at(buf, offsets::UUID) != sb.meta_uuid {
        return Err(Error::BlockIdentityMismatch {
            what,
            expected: ino,
            found: u64::MAX,
        });
    }
    Ok(())
}

/// Check that `buf` is the free v3 inode `ino`, before a create builds a
/// file on it (#92).
///
/// A create keeps the slot's identity fields rather than writing its own,
/// so the slot is the one record whose word is taken for where it is and
/// whose it is. And the inode trees' free bit is the only thing saying
/// it holds no file. The kernel checks both before it hands one out: the
/// inode verifier checks the record, and `xfs_iget` with `XFS_IGET_CREATE`
/// refuses a slot whose `di_mode` is not zero ("Free inode ... not marked
/// free on disk"). Without that check, a free bit that is stale or misread
/// gives out a live file's inode, the create's record replaces it, and
/// recovery stamps a fresh checksum on the result.
///
/// # Errors
///
/// [`Error::BadSuperblock`] for a record that is not an inode, is not v3,
/// or holds a file; [`Error::ChecksumMismatch`] and
/// [`Error::BlockIdentityMismatch`] for one that is damaged or belongs
/// somewhere else.
pub(crate) fn verify_free_slot(buf: &[u8], sb: &Superblock, ino: u64) -> Result<()> {
    let isize = usize::from(sb.inodesize);
    if buf.len() < isize {
        return Err(Error::BadSuperblock(format!(
            "free inode {ino}: need {isize} bytes, got {}",
            buf.len()
        )));
    }
    let magic = be16(buf, offsets::MAGIC);
    if magic != XFS_DINODE_MAGIC {
        return Err(Error::BadSuperblock(format!(
            "free inode {ino}: magic {magic:#06x}, expected {XFS_DINODE_MAGIC:#06x}"
        )));
    }
    let version = buf[offsets::VERSION];
    if version != 3 {
        return Err(Error::BadSuperblock(format!(
            "free inode {ino}: version {version}, where a v5 filesystem's inodes are version 3"
        )));
    }
    verify_v3_integrity(buf, sb, ino, "free inode")?;
    let mode = be16(buf, offsets::MODE);
    if mode != 0 {
        return Err(Error::BadSuperblock(format!(
            "inode {ino}: the inode trees say it is free, but its slot holds mode {mode:#o}; \
             creating over it would replace a file that is still there"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! These fixtures are built in-process, so they prove the parser is
    //! self-consistent and nothing more. Correctness is established by
    //! `tests/oracle_vm_fixtures.rs`, which compares this parser against
    //! real filesystems built by `mkfs.xfs`. See AGENTS.md.

    use super::*;
    use crate::superblock::XFS_SB_MAGIC;

    fn sb_v5() -> Superblock {
        sb_v5_with_incompat(0)
    }

    /// [`sb_v5`] with `incompat` in `sb_features_incompat`.
    fn sb_v5_with_incompat(incompat: u32) -> Superblock {
        let mut b = vec![0u8; 512];
        b[crate::superblock::offsets::FEATURES_INCOMPAT
            ..crate::superblock::offsets::FEATURES_INCOMPAT + 4]
            .copy_from_slice(&incompat.to_be_bytes());
        b[0..4].copy_from_slice(&XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&4096u32.to_be_bytes());
        b[8..16].copy_from_slice(&4000u64.to_be_bytes());
        b[48..56].copy_from_slice(&100u64.to_be_bytes());
        b[56..64].copy_from_slice(&128u64.to_be_bytes());
        b[84..88].copy_from_slice(&1000u32.to_be_bytes());
        b[88..92].copy_from_slice(&4u32.to_be_bytes());
        b[100..102].copy_from_slice(&5u16.to_be_bytes());
        b[102..104].copy_from_slice(&512u16.to_be_bytes());
        b[104..106].copy_from_slice(&512u16.to_be_bytes());
        b[106..108].copy_from_slice(&8u16.to_be_bytes());
        b[120] = 12;
        b[121] = 9;
        b[122] = 9;
        b[123] = 3;
        b[124] = 10;
        for (i, slot) in b[32..48].iter_mut().enumerate() {
            *slot = i as u8;
        }
        let crc = crc32c_with_zeroed_crc(&b, 224);
        b[224..228].copy_from_slice(&crc.to_le_bytes());
        Superblock::parse(&b).unwrap()
    }

    /// A v3 directory inode, 512 bytes, correctly checksummed.
    fn v3_inode(sb: &Superblock, ino: u64) -> Vec<u8> {
        let mut b = vec![0u8; usize::from(sb.inodesize)];
        b[0..2].copy_from_slice(&XFS_DINODE_MAGIC.to_be_bytes());
        b[2..4].copy_from_slice(&0o040755u16.to_be_bytes()); // dir, rwxr-xr-x
        b[4] = 3; // version
        b[5] = 1; // format: local
        b[8..12].copy_from_slice(&1000u32.to_be_bytes()); // uid
        b[12..16].copy_from_slice(&1000u32.to_be_bytes()); // gid
        b[16..20].copy_from_slice(&2u32.to_be_bytes()); // nlink
        b[32..36].copy_from_slice(&1_700_000_000u32.to_be_bytes()); // atime sec
        b[40..44].copy_from_slice(&1_700_000_001u32.to_be_bytes()); // mtime sec
        b[48..52].copy_from_slice(&1_700_000_002u32.to_be_bytes()); // ctime sec
        b[56..64].copy_from_slice(&64u64.to_be_bytes()); // size
        b[83] = 2; // aformat: extents
        b[92..96].copy_from_slice(&7u32.to_be_bytes()); // gen
        b[96..100].copy_from_slice(&u32::MAX.to_be_bytes()); // next_unlinked
        b[144..148].copy_from_slice(&1_699_999_999u32.to_be_bytes()); // crtime
        b[152..160].copy_from_slice(&ino.to_be_bytes());
        b[160..176].copy_from_slice(&sb.meta_uuid);
        let crc = crc32c_with_zeroed_crc(&b, DI_CRC_OFFSET);
        b[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// A free slot as `mkfs.xfs` and `xfs_ifree` leave one: the identity
    /// fields and the checksum, and mode zero.
    fn free_slot(sb: &Superblock, ino: u64) -> Vec<u8> {
        let mut b = v3_inode(sb, ino);
        b[2..4].copy_from_slice(&0u16.to_be_bytes());
        b[5] = 2;
        b[16..20].copy_from_slice(&0u32.to_be_bytes());
        b[56..64].copy_from_slice(&0u64.to_be_bytes());
        let crc = crc32c_with_zeroed_crc(&b, DI_CRC_OFFSET);
        b[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// The slot a create builds on is checked as the kernel checks it
    /// (#92): a sound free slot passes, and each way of not being one is
    /// refused -- a live file, a damaged record, another inode's record,
    /// another filesystem's, a record that is not an inode, and a v2 core
    /// on a v5 filesystem.
    #[test]
    fn a_free_slot_is_verified_before_a_create_builds_on_it() {
        let sb = sb_v5();
        let good = free_slot(&sb, 131);
        verify_free_slot(&good, &sb, 131).expect("a sound free slot is accepted");

        let restamp = |mut b: Vec<u8>| {
            let crc = crc32c_with_zeroed_crc(&b, DI_CRC_OFFSET);
            b[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
            b
        };
        let damaged: [(&str, Vec<u8>, u64); 6] = [
            ("a live file", v3_inode(&sb, 131), 131),
            (
                "a bad checksum",
                {
                    let mut b = good.clone();
                    b[92] ^= 0x5a;
                    b
                },
                131,
            ),
            ("another inode's record", good.clone(), 132),
            (
                "another filesystem's UUID",
                restamp({
                    let mut b = good.clone();
                    b[160] ^= 0xff;
                    b
                }),
                131,
            ),
            (
                "not an inode",
                restamp({
                    let mut b = good.clone();
                    b[0] ^= 0xff;
                    b
                }),
                131,
            ),
            (
                "a v2 core",
                restamp({
                    let mut b = good.clone();
                    b[4] = 2;
                    b
                }),
                131,
            ),
        ];
        for (what, buf, ino) in damaged {
            assert!(
                verify_free_slot(&buf, &sb, ino).is_err(),
                "a free slot that is {what} was accepted"
            );
        }
    }

    /// The same superblock as v4, which has no CRCs and v1 or v2 inodes.
    fn sb_v4() -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&4096u32.to_be_bytes());
        b[8..16].copy_from_slice(&4000u64.to_be_bytes());
        b[48..56].copy_from_slice(&100u64.to_be_bytes());
        b[56..64].copy_from_slice(&128u64.to_be_bytes());
        b[84..88].copy_from_slice(&1000u32.to_be_bytes());
        b[88..92].copy_from_slice(&4u32.to_be_bytes());
        b[100..102].copy_from_slice(&4u16.to_be_bytes());
        b[102..104].copy_from_slice(&512u16.to_be_bytes());
        b[104..106].copy_from_slice(&512u16.to_be_bytes());
        b[106..108].copy_from_slice(&8u16.to_be_bytes());
        b[120] = 12;
        b[121] = 9;
        b[122] = 9;
        b[123] = 3;
        b[124] = 10;
        Superblock::parse(&b).unwrap()
    }

    /// The filesystem decides an inode's version, not the record (#92), as
    /// the kernel's `xfs_dinode_good_version` does. One flipped bit turns 3
    /// into 2, and a v2 record skips the checksum and identity checks and
    /// has its fork 76 bytes earlier.
    #[test]
    fn an_inode_version_the_filesystem_does_not_use_is_refused() {
        let v5 = sb_v5();
        for version in [1u8, 2] {
            let mut buf = v3_inode(&v5, 128);
            buf[offsets::VERSION] = version;
            assert!(
                Inode::parse(&buf, &v5, 128).is_err(),
                "a version {version} record was accepted on a v5 filesystem"
            );
        }

        let v4 = sb_v4();
        assert!(
            Inode::parse(&v3_inode(&v5, 128), &v4, 128).is_err(),
            "a version 3 record was accepted on a v4 filesystem"
        );
        let mut v2 = v3_inode(&v5, 128);
        v2[offsets::VERSION] = 2;
        let inode = Inode::parse(&v2, &v4, 128).expect("a v2 record is a v4 filesystem's own");
        assert_eq!(inode.version, 2);
    }

    #[test]
    fn parses_v3_directory_inode() {
        let sb = sb_v5();
        let inode = Inode::parse(&v3_inode(&sb, 128), &sb, 128).unwrap();
        assert_eq!(inode.ino, 128);
        assert_eq!(inode.version, 3);
        assert_eq!(inode.format, Format::Local);
        assert_eq!(inode.uid, 1000);
        assert_eq!(inode.nlink, 2);
        assert_eq!(inode.size, 64);
        assert_eq!(inode.gen, 7);
        assert!(inode.is_dir());
        assert_eq!(inode.permissions(), 0o755);
        assert_eq!(inode.file_type(), Some(FileType::Directory));
    }

    #[test]
    fn decodes_timestamps() {
        let sb = sb_v5();
        let inode = Inode::parse(&v3_inode(&sb, 128), &sb, 128).unwrap();
        assert_eq!(inode.atime.sec, 1_700_000_000);
        assert_eq!(inode.mtime.sec, 1_700_000_001);
        assert_eq!(inode.ctime.sec, 1_700_000_002);
    }

    /// An inode read from the wrong offset is internally perfect but
    /// records a different number. The checksum cannot catch this.
    #[test]
    fn rejects_inode_with_wrong_self_number() {
        let sb = sb_v5();
        let buf = v3_inode(&sb, 128);
        match Inode::parse(&buf, &sb, 129) {
            Err(Error::BlockIdentityMismatch {
                expected, found, ..
            }) => {
                assert_eq!(expected, 129);
                assert_eq!(found, 128);
            }
            other => panic!("expected identity mismatch, got {other:?}"),
        }
    }

    /// An inode left behind by a previous filesystem on the same device.
    #[test]
    fn rejects_inode_from_foreign_filesystem() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[160] ^= 0xFF;
        let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
        buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            Inode::parse(&buf, &sb, 128),
            Err(Error::BlockIdentityMismatch { .. })
        ));
    }

    #[test]
    fn rejects_bad_crc() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[56] ^= 0xFF; // change the size without fixing the checksum
        assert!(matches!(
            Inode::parse(&buf, &sb, 128),
            Err(Error::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn rejects_wrong_magic() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[0..2].copy_from_slice(&0xDEADu16.to_be_bytes());
        assert!(matches!(
            Inode::parse(&buf, &sb, 128),
            Err(Error::BadSuperblock(_))
        ));
    }

    #[test]
    fn rejects_undefined_fork_format() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[5] = 9;
        let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
        buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            Inode::parse(&buf, &sb, 128),
            Err(Error::BadSuperblock(_))
        ));
    }

    #[test]
    fn rejects_attr_fork_past_end_of_inode() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[82] = 200; // 200 * 8 = 1600 bytes past a 512-byte inode
        let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
        buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            Inode::parse(&buf, &sb, 128),
            Err(Error::BadSuperblock(_))
        ));
    }

    #[test]
    fn fork_ranges_without_attributes() {
        let sb = sb_v5();
        let inode = Inode::parse(&v3_inode(&sb, 128), &sb, 128).unwrap();
        assert_eq!(inode.data_fork_range(512), (XFS_DINODE_V3_SIZE, 512));
        assert_eq!(inode.attr_fork_range(512), None);
    }

    #[test]
    fn fork_ranges_with_attributes() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[82] = 20; // attribute fork 160 bytes past the core
        let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
        buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        let inode = Inode::parse(&buf, &sb, 128).unwrap();
        let split = XFS_DINODE_V3_SIZE + 160;
        assert_eq!(inode.data_fork_range(512), (XFS_DINODE_V3_SIZE, split));
        assert_eq!(inode.attr_fork_range(512), Some((split, 512)));
    }

    /// On a volume with NREXT64, an inode keeps its extent counts where
    /// its own `di_flags2` says (#510). One without the flag -- every inode
    /// this driver creates, in a slot the kernel initialised -- has them at
    /// 76 and 80, where the kernel and `xfs_db` read and write them; one
    /// with it has them at 24 and 76. Reading the narrow one as wide took
    /// a directory's one extent for none and an attribute fork's for the
    /// data fork's zero.
    #[test]
    fn the_extent_counts_are_where_the_inodes_own_flag_puts_them() {
        use crate::format::log_items::log_dinode::flags2::DI_FLAGS2_NREXT64;
        let sb = sb_v5_with_incompat(crate::superblock::incompat::NREXT64);
        let stamped = |mut buf: Vec<u8>| {
            let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
            buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
            buf
        };

        let mut narrow = v3_inode(&sb, 128);
        narrow[offsets::FORMAT] = 2; // extents
        narrow[offsets::FORKOFF] = 20;
        narrow[offsets::NEXTENTS..offsets::NEXTENTS + 4].copy_from_slice(&3u32.to_be_bytes());
        narrow[offsets::ANEXTENTS..offsets::ANEXTENTS + 2].copy_from_slice(&1u16.to_be_bytes());
        assert!(!has_large_extent_counts(&narrow));
        let inode = Inode::parse(&stamped(narrow.clone()), &sb, 128).unwrap();
        assert_eq!(
            (inode.nextents, inode.anextents),
            (3, 1),
            "without the flag"
        );

        let mut wide = v3_inode(&sb, 128);
        wide[offsets::FORMAT] = 2;
        wide[offsets::FORKOFF] = 20;
        wide[offsets::FLAGS2..offsets::FLAGS2 + 8]
            .copy_from_slice(&DI_FLAGS2_NREXT64.to_be_bytes());
        wide[offsets::BIG_NEXTENTS..offsets::BIG_NEXTENTS + 8].copy_from_slice(&5u64.to_be_bytes());
        wide[offsets::NEXTENTS..offsets::NEXTENTS + 4].copy_from_slice(&2u32.to_be_bytes());
        assert!(has_large_extent_counts(&wide));
        let inode = Inode::parse(&stamped(wide.clone()), &sb, 128).unwrap();
        assert_eq!((inode.nextents, inode.anextents), (5, 2), "with the flag");

        // The attribute count is written where it is read from.
        set_attr_extent_count(&mut narrow, 7);
        assert_eq!(be16(&narrow, offsets::ANEXTENTS), 7);
        assert_eq!(
            be32(&narrow, offsets::NEXTENTS),
            3,
            "the data count is kept"
        );
        set_attr_extent_count(&mut wide, 7);
        assert_eq!(be32(&wide, offsets::NEXTENTS), 7);
        assert_eq!(
            be64(&wide, offsets::BIG_NEXTENTS),
            5,
            "the data count is kept"
        );
    }

    #[test]
    fn bigtime_timestamps_use_the_1901_epoch() {
        let sb = sb_v5();
        let mut buf = v3_inode(&sb, 128);
        buf[120..128].copy_from_slice(&flags2::BIGTIME.to_be_bytes());
        // One second past the bigtime epoch.
        buf[32..40].copy_from_slice(&NSEC_PER_SEC.to_be_bytes());
        let crc = crc32c_with_zeroed_crc(&buf, DI_CRC_OFFSET);
        buf[DI_CRC_OFFSET..DI_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        let inode = Inode::parse(&buf, &sb, 128).unwrap();
        assert_eq!(inode.atime.sec, BIGTIME_EPOCH_OFFSET_SECS + 1);
        assert_eq!(inode.atime.nsec, 0);
    }

    /// A contents change moves mtime and ctime, a status change ctime
    /// alone, and neither touches atime, in either encoding (#279). The
    /// kernel's reading of the result is `tests/*_oracle.rs`'s to check.
    #[test]
    fn a_change_stamps_the_times_it_moves() {
        let when = Timestamp {
            sec: 1_790_000_000,
            nsec: 5,
        };
        let old = Timestamp {
            sec: 1_000,
            nsec: 0,
        };
        for bigtime in [false, true] {
            for (changed, mtime) in [(Changed::Contents, when), (Changed::Status, old)] {
                let mut core = vec![0u8; XFS_DINODE_V3_SIZE];
                core[offsets::VERSION] = 3;
                if bigtime {
                    core[offsets::FLAGS2..offsets::FLAGS2 + 8]
                        .copy_from_slice(&flags2::BIGTIME.to_be_bytes());
                }
                for at in [offsets::ATIME, offsets::MTIME, offsets::CTIME] {
                    old.encode(&mut core, at, bigtime);
                }
                stamp_change(&mut core, when, changed);
                let at = |off| Timestamp::parse(&core, off, bigtime);
                assert_eq!(at(offsets::CTIME), when, "{changed:?} bigtime={bigtime}");
                assert_eq!(at(offsets::MTIME), mtime, "{changed:?} bigtime={bigtime}");
                assert_eq!(at(offsets::ATIME), old, "{changed:?} bigtime={bigtime}");
            }
        }
    }
}
