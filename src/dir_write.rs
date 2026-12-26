//! Renaming an entry inside one directory.
//!
//! In a short-form directory this is the smallest change a journalled
//! filesystem can make that is not a single inode's core. Two items, five item operations, no buffer item,
//! no allocator metadata — see `docs/transaction-shapes.md`, where the
//! shapes of twelve operations are compared and this is the one to write
//! first.
//!
//! Nothing here touches the inodes on disk. The record is the durable
//! statement of the change, and whatever mounts the filesystem next
//! applies it — which is also what makes the result checkable, since a
//! replay that did not happen is then distinguishable from one that did.
//!
//! # What it will not do yet
//!
//! Only within one directory, and only when the new name is free:
//! [`Filesystem::rename`] moves a name between directories and over an
//! existing target. In a short-form directory the new name has to fit the
//! inode, since a rename does not move the directory to a block. A
//! directory past short form is changed in whichever form it is in
//! (#366, #367), and logs its blocks as well.
//!
//! # The two things the record said that guessing would not have
//!
//! **The fork operation is padded and its recorded size is not.**
//! `ilf_dsize` held 30 for a 30-byte directory whose operation was 32
//! bytes long. Operations round up to four bytes; the fork does not.
//!
//! **A rename appends rather than replacing.** Each entry carries an
//! offset, and they increase through the list. Renaming `aaaa` to `cccc`
//! in a directory holding `aaaa` at `0x60` and `bbbb` at `0x70` left
//! `bbbb` at `0x70` and `cccc` at `0x80` — the old entry removed and a
//! new one appended past everything else, though the replacement name
//! was the same length and would have fit exactly where the old one was.
//! Those offsets are readdir cookies rather than positions in the fork.
//!
//! # The offsets run out, and are given out again
//!
//! An offset is also the place the entry would have in the block the
//! directory becomes, so it has to leave that block room for its index.
//! `xfs_repair` calls one past that "offsets too high" and the kernel
//! refuses to read the directory (#763, #768). `place` keeps to it.

use crate::create::clock_now;
use crate::dir;
use crate::error::{Error, Result};
use crate::format::dir::{
    XFS_DIR2_BLOCK_TAIL_SIZE, XFS_DIR2_DATA_ALIGN, XFS_DIR2_LEAF_ENTRY_SIZE,
    XFS_DIR2_SF_HDR_SIZE_4, XFS_DIR2_SF_HDR_SIZE_8, XFS_DIR3_DATA_HDR_SIZE,
};
use crate::format::log_items::inode_log_format::{XFS_ILOG_CORE, XFS_ILOG_DDATA};
use crate::fs::Filesystem;
use crate::inode::{stamp_change, Changed, Format};
use crate::log_write::{
    inode_log_format_with_fork, log_dinode_from_disk, trans_header, Op, XFS_TRANS_CHECKPOINT,
    XLOG_COMMIT_TRANS, XLOG_START_TRANS,
};

/// Log operations round up to this; the data they carry does not.
const OP_ALIGN: usize = 4;

/// Bytes an entry occupies in the data block a directory becomes when it
/// outgrows the inode.
///
/// Not the entry's size in the fork — this is what the offset cookies
/// are spaced by. An entry there is the inode number, the name's length
/// byte, the name, the file-type byte where the filesystem has one, and
/// a two-byte tag repeating the entry's own position, rounded up to the
/// directory's eight-byte alignment.
fn cookie_span(namelen: usize, has_ftype: bool) -> u32 {
    let raw = 8 + 1 + namelen + usize::from(has_ftype) + 2;
    let aligned = raw.div_ceil(XFS_DIR2_DATA_ALIGN) * XFS_DIR2_DATA_ALIGN;
    aligned as u32
}

impl Filesystem {
    /// Rename `from` to `to` within the directory `dir_ino`.
    ///
    /// Returns the sequence number of the record written. The inodes on
    /// disk are left alone; the change takes effect when the log is
    /// replayed.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// [`Error::NotADirectory`], [`Error::NotFound`] if `from` is not
    /// there, [`Error::AlreadyExists`] if `to` is,
    /// [`Error::CrossesProjects`] if the directory passes on a project the
    /// inode is not in, and
    /// [`Error::UnsupportedFeature`] naming which restriction was met
    /// for a directory this cannot yet rewrite.
    pub fn rename_in_directory(&self, dir_ino: u64, from: &[u8], to: &[u8]) -> Result<u64> {
        self.writable_device()?;
        // The v5 gate every other journalled entry point has, and this
        // one did not. Renaming journals the same metadata that
        // creating, removing, truncating and writing do — v5
        // self-describing headers with CRCs and owner fields that a v4
        // filesystem has nowhere to put — so without this it was the
        // one write path that would stamp them onto a v4 image.
        if !self.sb.is_v5() {
            return Err(Error::UnsupportedFeature(
                "renaming writes v5 metadata; a v4 filesystem is not supported".into(),
            ));
        }
        // THE NAME AS WELL AS ITS LENGTH. A `/` or NUL is what
        // `xfs_dir2_namecheck` refuses and `xfs_repair` reports as an
        // illegal character, and `.` or `..` would shadow the entries every
        // directory answers for itself. Only the length was checked, and
        // anything else went into the record.
        if !dir::entry_name_is_valid(to) {
            return Err(Error::UnsupportedFeature(format!(
                "{:?} ({} bytes) is not a name a directory entry can hold",
                String::from_utf8_lossy(to),
                to.len()
            )));
        }

        let (dir, dir_raw) = self.read_inode_raw(dir_ino)?;
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        self.refuse_damaged_cluster(
            dir_ino,
            crate::create::Change::Rename,
            crate::create::Holder::Folder,
        )?;
        let (fork_start, fork_end) = dir.data_fork_range(usize::from(self.sb.inodesize));
        let mut allocations = crate::group_write::Allocations::new();
        // A directory in its inode is renamed in its fork; one past its
        // inode is renamed in whichever form it is in (#366, #367).
        let (
            moved_ino,
            fork,
            disk_fork,
            dir_flags,
            dir_format,
            dir_size,
            dir_blocks,
            dir_nextents,
            dir_items,
        ) = match dir.format {
            Format::Local => {
                let parsed = dir::read_short_form(&dir, &dir_raw[fork_start..fork_end], &self.sb)?;
                if parsed.entries.iter().any(|e| e.name == to) {
                    return Err(Error::AlreadyExists);
                }
                let Some(target) = parsed.entries.iter().find(|e| e.name == from) else {
                    return Err(Error::NotFound);
                };
                let moved = target.ino;
                let fork =
                    self.short_form_after_rename(&parsed, from, to, fork_end - fork_start)?;
                let size = fork.len() as u64;
                (
                    moved,
                    fork.clone(),
                    fork,
                    XFS_ILOG_DDATA,
                    Format::Local,
                    size,
                    dir.nblocks,
                    dir.nextents,
                    Vec::new(),
                )
            }
            Format::Extents | Format::Btree => {
                let rw = self.edit_directory(
                    &mut allocations,
                    dir_ino,
                    &dir,
                    &dir_raw,
                    &[crate::dir_edit::DirEdit::Rename(from, to)],
                )?;
                // Nothing is written yet, so the name still finds it.
                let moved_ino = self.lookup(&dir, &dir_raw, from)?.ino;
                (
                    moved_ino,
                    rw.logged_fork,
                    rw.fork,
                    rw.fields,
                    rw.format,
                    rw.size,
                    rw.blocks,
                    rw.nextents,
                    rw.items,
                )
            }
            other => {
                return Err(Error::UnsupportedFeature(format!(
                    "inode {dir_ino} keeps its entries in {other:?} form, which renaming \
                         in does not understand"
                )))
            }
        };

        // The directory's core changes: its size follows the fork, and
        // its timestamps follow the change.
        // One clock reading for both, as the kernel's `xfs_rename` stamps
        // both with one (#279).
        let when = clock_now();
        let mut dir_core = dir_raw[..].to_vec();
        set_size(&mut dir_core, dir_size);
        dir_core[5] = dir_format as u8;
        dir_core[64..72].copy_from_slice(&dir_blocks.to_be_bytes());
        set_nextents(&mut dir_core, dir_nextents);
        bump_changecount(&mut dir_core, self.sb.is_v5());
        stamp_change(&mut dir_core, when, Changed::Contents);

        // The renamed inode's core changes only in its ctime — a rename
        // alters the entry naming it, not the inode's contents, so its
        // mtime stays. It is logged all the same, because the kernel logs
        // it and a replay that found only one of the two items would leave
        // the pair disagreeing about when the change happened.
        let (_, mut moved_core) = self.read_inode_raw(moved_ino)?;
        crate::rename::refuse_another_project(&dir_raw, &moved_core)?;
        bump_changecount(&mut moved_core, self.sb.is_v5());
        stamp_change(&mut moved_core, when, Changed::Status);
        // The moved inode's parent pointer follows its new name (#373), in
        // whatever form its attribute fork is in (#488).
        let mut parents = None;
        if self.sb.features_incompat & crate::superblock::incompat::PARENT != 0 {
            let mut fork = self.with_parent_pointers(
                &mut allocations,
                moved_ino,
                &moved_core,
                &[
                    crate::attr_write::ParentChange::Remove {
                        name: from,
                        parent: dir_ino,
                    },
                    crate::attr_write::ParentChange::Add {
                        name: to,
                        parent: dir_ino,
                        generation: dir.gen,
                    },
                ],
            )?;
            fork.release(self, &mut allocations)?;
            moved_core = std::mem::take(&mut fork.core);
            parents = Some(fork);
        }
        let allocation_items = allocations.into_items()?;
        let mut quota_changes = Vec::new();
        if dir_blocks != dir.nblocks {
            quota_changes.push(crate::quota::QuotaChange {
                uid: dir.uid,
                gid: dir.gid,
                project_id: crate::quota::project_id(&dir_raw),
                blocks_fs: dir_blocks as i64 - dir.nblocks as i64,
                inodes: 0,
            });
        }
        quota_changes.extend(parents.as_ref().and_then(|p| p.quota));
        let quota_items = if quota_changes.is_empty() {
            Vec::new()
        } else {
            crate::quota::accounting_items(self, &quota_changes)?
        };

        let dir_logged = log_dinode_from_disk(&dir_core)
            .map_err(|why| Error::UnsupportedFeature(format!("inode {dir_ino}: {why}")))?;
        let moved_logged = log_dinode_from_disk(&moved_core)
            .map_err(|why| Error::UnsupportedFeature(format!("inode {moved_ino}: {why}")))?;

        let dir_buf = self.inode_buffer(dir_ino)?;
        let moved_buf = self.inode_buffer(moved_ino)?;
        let (moved_afork, moved_afields) = parents
            .as_ref()
            .map_or((&[][..], 0), |p| (p.fork.as_slice(), p.fields));
        let moved_ops = crate::log_write::inode_ops_with_attr(
            moved_ino,
            &moved_buf,
            moved_logged,
            moved_afork,
            moved_afields,
        );

        // The fork travels big-endian inside a native-endian record, and
        // its operation is padded while `ilf_dsize` is not.
        let dsize = fork.len();
        let mut fork_op = fork;
        fork_op.resize(dsize.div_ceil(OP_ALIGN) * OP_ALIGN, 0);

        // Every refusal this operation has is behind us and the next
        // statement writes. See `Filesystem::commit_record`.
        let logged_fork = disk_fork;
        let item_ops = allocation_items.iter().map(|i| i.op_count()).sum::<usize>()
            + dir_items.iter().map(|i| i.op_count()).sum::<usize>()
            + parents.as_ref().map_or(0, |p| p.buffer_op_count())
            + quota_items.iter().map(|i| i.op_count()).sum::<usize>()
            // The directory's format, core and fork, then the moved inode's
            // format and core, and its attribute fork when its parent pointer
            // moved with it.
            + 3
            + moved_ops.len();
        // A remote value in a rebuilt attribute fork is on the device
        // before the record that maps it (#501).
        if let Some(p) = &parents {
            p.write_remote(self)?;
        }
        let lsn = self.commit_record(|tid| {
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
            for item in allocation_items.iter().chain(&dir_items) {
                ops.extend(item.ops());
            }
            if let Some(p) = &parents {
                ops.extend(p.buffer_ops());
            }
            for item in &quota_items {
                ops.extend(item.ops());
            }
            ops.extend([
                Op {
                    flags: 0,
                    data: inode_log_format_with_fork(
                        dir_ino,
                        XFS_ILOG_CORE | dir_flags,
                        &dir_buf,
                        dsize as u16,
                    ),
                },
                Op {
                    flags: 0,
                    data: dir_logged,
                },
                Op {
                    flags: 0,
                    data: fork_op,
                },
            ]);
            ops.extend(moved_ops.clone());
            ops.push(Op {
                flags: XLOG_COMMIT_TRANS,
                data: Vec::new(),
            });
            ops
        })?;

        // What the record says is now what this mount reads (#89).
        self.logged_buffers(&allocation_items);
        self.logged_buffers(&dir_items);
        if let Some(p) = &parents {
            self.logged_buffers(p.buffers());
        }
        for item in &quota_items {
            item.apply_overlay(self)?;
        }
        self.logged_inode(dir_ino, &dir_core, &logged_fork)?;
        self.logged_inode(moved_ino, &moved_core, &[])?;

        Ok(lsn)
    }

    /// The directory's fork with `from` removed and `to` appended.
    ///
    /// Built rather than edited in place, because an equal-length
    /// replacement still moves: the new entry goes at the end with a
    /// fresh cookie, which is what the kernel does and what keeps the
    /// cookies increasing.
    fn short_form_after_rename(
        &self,
        parsed: &dir::ShortFormDir,
        from: &[u8],
        to: &[u8],
        fork_space: usize,
    ) -> Result<Vec<u8>> {
        let has_ftype = self.sb.has_ftype();
        let moved = parsed
            .entries
            .iter()
            .find(|e| e.name == from)
            .expect("the caller checked this");
        let added = SfEntry {
            name: to,
            ino: moved.ino,
            ftype: dir::ftype_to_raw(moved.ftype),
            cookie: 0,
        };
        let entries = place(
            kept_entries(parsed, Some(from)),
            vec![added],
            next_cookie(parsed, has_ftype),
            has_ftype,
            self.dir_block_bytes(),
        )
        .ok_or_else(|| past_one_block(parsed.entries.len()))?;

        encode_short_form(parsed, has_ftype, &entries, fork_space)
    }

    /// Bytes in one directory block.
    fn dir_block_bytes(&self) -> usize {
        (self.sb.blocksize as usize) << self.sb.dirblklog
    }

    /// The directory's fork with `name` added at the end, or `None` if
    /// it will not fit.
    ///
    /// The new entry goes last with a fresh cookie, the same as a
    /// rename's replacement does, until those run out; see [`place`].
    ///
    /// # Why not fitting is an answer rather than an error
    ///
    /// It is what triggers the conversion to block form, which is a
    /// thing the caller does rather than a failure. The alternative —
    /// returning an error and having the caller decide which errors mean
    /// "convert" — puts that decision behind a string comparison, and
    /// the same error type is also how a genuine refusal arrives.
    ///
    /// The size comes from encoding it rather than from arithmetic
    /// repeated here: the fork is built against no limit and its length
    /// is then compared, so there is one description of the layout and
    /// not two that can disagree.
    /// A short-form fork holding exactly `entries`, with `..` naming
    /// `parent`, or `None` if it does not fit (#383).
    ///
    /// A name the directory already had keeps its cookie and a name new to
    /// it is given the next one, in the order given; see [`place`].
    pub(crate) fn short_form_of(
        &self,
        parsed: &dir::ShortFormDir,
        parent: u64,
        entries: &[crate::dir_block::Entry],
        fork_space: usize,
    ) -> Result<Option<Vec<u8>>> {
        let has_ftype = self.sb.has_ftype();
        let (mut kept, mut added) = (Vec::new(), Vec::new());
        for e in entries {
            let had = parsed
                .entries
                .iter()
                .find(|p| p.name == e.name && p.ino == e.ino);
            let entry = SfEntry {
                name: &e.name,
                ino: e.ino,
                ftype: e.ftype,
                cookie: had.map_or(0, |p| p.offset),
            };
            if had.is_some() {
                kept.push(entry);
            } else {
                added.push(entry);
            }
        }
        let next = next_cookie(parsed, has_ftype);
        let Some(sf) = place(kept, added, next, has_ftype, self.dir_block_bytes()) else {
            return Ok(None);
        };
        let header = dir::ShortFormDir {
            parent_ino: parent,
            i8count: parsed.i8count,
            entries: Vec::new(),
        };
        let fork = encode_short_form(&header, has_ftype, &sf, usize::MAX)?;
        Ok((fork.len() <= fork_space).then_some(fork))
    }

    pub(crate) fn short_form_with_entry(
        &self,
        parsed: &dir::ShortFormDir,
        name: &[u8],
        ino: u64,
        ftype: u8,
        fork_space: usize,
    ) -> Result<Option<Vec<u8>>> {
        let has_ftype = self.sb.has_ftype();
        let added = SfEntry {
            name,
            ino,
            ftype,
            cookie: 0,
        };
        // No room in one directory block even when packed: the directory
        // has outgrown short form, whatever the inode could still hold.
        let Some(entries) = place(
            kept_entries(parsed, None),
            vec![added],
            next_cookie(parsed, has_ftype),
            has_ftype,
            self.dir_block_bytes(),
        ) else {
            return Ok(None);
        };

        // Encoded against no limit, then measured.
        let fork = encode_short_form(parsed, has_ftype, &entries, usize::MAX)?;
        Ok((fork.len() <= fork_space).then_some(fork))
    }

    /// The directory's fork with `name` taken out.
    ///
    /// The entries that remain keep their cookies: a cookie is a reader's
    /// place in the directory, and moving the survivors down would hide
    /// ones a reader part-way through has not reached. Only cookies the
    /// kernel refuses to read are given out again; see [`place`].
    pub(crate) fn short_form_without_entry(
        &self,
        parsed: &dir::ShortFormDir,
        name: &[u8],
        fork_space: usize,
    ) -> Result<Vec<u8>> {
        let has_ftype = self.sb.has_ftype();
        if !parsed.entries.iter().any(|e| e.name == name) {
            return Err(Error::NotFound);
        }

        let entries = place(
            kept_entries(parsed, Some(name)),
            Vec::new(),
            next_cookie(parsed, has_ftype),
            has_ftype,
            self.dir_block_bytes(),
        )
        .ok_or_else(|| past_one_block(parsed.entries.len()))?;

        encode_short_form(parsed, has_ftype, &entries, fork_space)
    }
}

/// One entry, as the encoder below wants it.
#[derive(Clone, Debug, PartialEq)]
struct SfEntry<'a> {
    name: &'a [u8],
    ino: u64,
    ftype: u8,
    cookie: u32,
}

impl SfEntry<'_> {
    /// Where the entry would end in the directory's block.
    fn end(&self, has_ftype: bool) -> u32 {
        self.cookie + cookie_span(self.name.len(), has_ftype)
    }
}

/// The directory's entries with the cookies they have, `without` one.
fn kept_entries<'a>(parsed: &'a dir::ShortFormDir, without: Option<&[u8]>) -> Vec<SfEntry<'a>> {
    parsed
        .entries
        .iter()
        .filter(|e| Some(e.name.as_slice()) != without)
        .map(|e| SfEntry {
            name: &e.name,
            ino: e.ino,
            ftype: dir::ftype_to_raw(e.ftype),
            cookie: e.offset,
        })
        .collect()
}

fn past_one_block(entries: usize) -> Error {
    Error::UnsupportedFeature(format!(
        "a short-form directory of {entries} entries needs more than one directory block, \
         and this change does not move it out of its inode"
    ))
}

/// Give the entries of a short-form directory cookies it can have, in the
/// order they are to be stored, or `None` if one directory block could not
/// hold them all.
///
/// A cookie is the place the entry would have in the block of `block`
/// bytes the directory becomes. So the cookies increase, no two entries
/// overlap, and the last ends before that block's index: eight bytes for
/// each entry, `.` and `..` included, and an eight-byte tail. Measured with
/// `xfs_db`, `xfs_repair -n` and a mount: three entries may end at 4048 of
/// 4096, and at 4056 the kernel no longer lists the directory (#768).
///
/// `kept` have cookies already, `added` are given theirs, and `next` is
/// past every cookie in use before the change. Three ways, the first that
/// works:
///
/// 1. **After everything**, from `next`. A reader part-way through sees
///    every other entry once, and meets the new one ahead of it.
/// 2. **In the first gap that holds it**, once the end is reached, which is
///    what the kernel does. No kept entry moves, so a reader part-way
///    through still sees each of them exactly once. It may miss the new
///    name, as it may miss any name made behind it.
/// 3. **All of them again from the start**, in their order, when no gap is
///    large enough or the cookies found are ones the kernel refuses. The
///    entries only move down, so a reader part-way through is never shown
///    one twice, but it may miss one that moved behind it. That is the cost
///    of the change being possible at all, and the last resort for it.
fn place<'a>(
    mut kept: Vec<SfEntry<'a>>,
    added: Vec<SfEntry<'a>>,
    next: u32,
    has_ftype: bool,
    block: usize,
) -> Option<Vec<SfEntry<'a>>> {
    let index = XFS_DIR2_BLOCK_TAIL_SIZE
        + (kept.len() + added.len() + UNWRITTEN_ENTRIES) * XFS_DIR2_LEAF_ENTRY_SIZE;
    let limit = u32::try_from(block.checked_sub(index)?).ok()?;
    let first = first_cookie(has_ftype);
    // `from` onwards, one after the other.
    let lay = |entries: &mut [SfEntry<'a>], from: u32| -> u32 {
        entries.iter_mut().fold(from, |at, e| {
            e.cookie = at;
            e.end(has_ftype)
        })
    };

    kept.sort_by_key(|e| e.cookie);
    let sound = kept.iter().all(|e| e.cookie >= first)
        && kept.windows(2).all(|w| w[0].end(has_ftype) <= w[1].cookie)
        && kept.last().map_or(first, |e| e.end(has_ftype)) <= limit;
    if sound {
        let mut last = added.clone();
        if last.is_empty() || lay(&mut last, next) <= limit {
            kept.extend(last);
            return Some(kept);
        }
        if let Some(placed) = in_gaps(&kept, &added, first, limit, has_ftype) {
            return Some(placed);
        }
    }
    kept.extend(added);
    (lay(&mut kept, first) <= limit).then_some(kept)
}

/// `kept` where they are and each of `added` in the first gap that holds
/// it, or `None` if one fits in none.
fn in_gaps<'a>(
    kept: &[SfEntry<'a>],
    added: &[SfEntry<'a>],
    first: u32,
    limit: u32,
    has_ftype: bool,
) -> Option<Vec<SfEntry<'a>>> {
    let mut placed = kept.to_vec();
    for entry in added {
        let span = cookie_span(entry.name.len(), has_ftype);
        let (at, cookie) = (0..=placed.len()).find_map(|at| {
            let from = at
                .checked_sub(1)
                .map_or(first, |before| placed[before].end(has_ftype));
            let to = placed.get(at).map_or(limit, |after| after.cookie);
            (from + span <= to).then_some((at, from))
        })?;
        let mut entry = entry.clone();
        entry.cookie = cookie;
        placed.insert(at, entry);
    }
    Some(placed)
}

/// `.` and `..`, which short form does not store and a block does.
const UNWRITTEN_ENTRIES: usize = 2;

/// Where the first entry of an empty directory sits.
///
/// A short-form directory stores neither `.` nor `..` — the parent is in
/// the header and the directory's own number is its inode — but both
/// still occupy the offset space, because that space describes the BLOCK
/// the directory would become. So the first real entry does not start at
/// zero; it starts past the block's header and past the two entries that
/// are not written down.
///
/// Measured rather than derived, then checked against the derivation. A
/// directory the kernel added one file to:
///
/// ```text
/// list[0].namelen = 5   offset = 0x60   name = "first"
/// list[1].namelen = 6   offset = 0x78   name = "second"
/// ```
///
/// 0x60 is 96: a 64-byte v5 data header, then `.` and `..` at 16 bytes
/// each. And 0x78 − 0x60 is 24, which is `cookie_span(5, true)` — so the
/// span arithmetic was right all along and only the starting point was
/// wrong.
///
/// Getting it wrong is not a crash. The entries are all there and the
/// directory lists correctly; the offsets are simply not the ones the
/// kernel would have written, and `xfs_repair` says so:
/// `would have corrected entry offsets in directory 786496`.
fn first_cookie(has_ftype: bool) -> u32 {
    XFS_DIR3_DATA_HDR_SIZE as u32 + cookie_span(1, has_ftype) + cookie_span(2, has_ftype)
}

/// The cookie the next entry appended to this directory should carry.
///
/// One past the highest any existing entry reaches, so it can never
/// collide with one already handed out. It may be past what the directory
/// can hold, which is [`place`]'s to answer.
fn next_cookie(parsed: &dir::ShortFormDir, has_ftype: bool) -> u32 {
    parsed
        .entries
        .iter()
        .map(|e| e.offset + cookie_span(e.name.len(), has_ftype))
        .max()
        // An empty directory: the next entry is the FIRST one, and a
        // first entry does not begin at zero.
        .unwrap_or_else(|| first_cookie(has_ftype))
}

/// `XFS_DIR2_MAX_SHORT_INUM` — the largest inode number the kernel will
/// store in a four-byte short-form entry.
///
/// Not `u32::MAX`, which is what the field physically holds. Between the
/// two a truncating writer is lucky rather than right: the value
/// round-trips, and the kernel would still have widened the directory.
/// Above it the top half is simply gone (#235).
const MAX_SHORT_INUM: u64 = 0x7fff_ffff;

/// Encode a short-form directory from its header and a final list of
/// entries.
///
/// Shared by rename and create because the encoding is the same work:
/// what differs is only which entries end up in the list. The entry
/// count comes from the list rather than from `parsed`, which is the one
/// thing that would otherwise be right for a rename and wrong for
/// everything else.
fn encode_short_form(
    parsed: &dir::ShortFormDir,
    has_ftype: bool,
    entries: &[SfEntry],
    fork_space: usize,
) -> Result<Vec<u8>> {
    // THE WIDTH COMES FROM THE NUMBERS, NOT FROM THE HEADER THAT WAS
    // READ (#235).
    //
    // This was `parsed.i8count != 0`, so a directory made while the
    // inode numbers were small stayed four bytes wide however large the
    // next one was, and `e.ino as u32` dropped the top half of it. A
    // create in the third allocation group of a volume with
    // terabyte-sized groups wrote inode 4294967437 as 141 — an entry
    // naming a different, existing inode, with nothing reported.
    //
    // So the count is recomputed from what is about to be written, as
    // `xfs_dir2_sf_check` computes it: every inode number past
    // `MAX_SHORT_INUM`, the parent included. When it is non-zero every
    // number in the directory is stored in eight bytes, which is what
    // makes a conversion out of an addition — the kernel's
    // `xfs_dir2_sf_toino8`. It also means a removal narrows the
    // directory again when the last wide entry goes, rather than
    // leaving a count that no longer matches its entries.
    let wide_numbers = usize::from(parsed.parent_ino > MAX_SHORT_INUM)
        + entries.iter().filter(|e| e.ino > MAX_SHORT_INUM).count();
    let i8count = u8::try_from(wide_numbers).map_err(|_| {
        Error::UnsupportedFeature(format!(
            "a short-form directory holds {wide_numbers} inode numbers past \
             {MAX_SHORT_INUM} and the count field holds {}",
            u8::MAX
        ))
    })?;
    let wide = i8count != 0;
    let header = if wide {
        XFS_DIR2_SF_HDR_SIZE_8
    } else {
        XFS_DIR2_SF_HDR_SIZE_4
    };

    // Sized from the entries rather than from `fork_space`: callers
    // measuring a fork against no limit pass `usize::MAX`, and a
    // capacity hint of that is a panic rather than a large allocation.
    let mut out =
        Vec::with_capacity(header + entries.iter().map(|e| 12 + e.name.len()).sum::<usize>());
    out.push(u8::try_from(entries.len()).map_err(|_| {
        Error::UnsupportedFeature(format!(
            "a short-form directory cannot hold {} entries",
            entries.len()
        ))
    })?);
    out.push(i8count);
    if wide {
        out.extend_from_slice(&parsed.parent_ino.to_be_bytes());
    } else {
        out.extend_from_slice(&(parsed.parent_ino as u32).to_be_bytes());
    }
    // The encoded header's length is the offset every entry below is
    // written at, so a mismatch lays the entries down in the wrong
    // place. Same class as the log-item encoders, same dead assertion.
    if out.len() != header {
        return Err(Error::Internal(format!(
            "a short-form directory header encoded to {} bytes, not the {header} its \
             entries are placed against",
            out.len()
        )));
    }

    for e in entries {
        // A cookie is two bytes, and `place` keeps every one far below
        // that for a block of up to 64 KiB. Checked all the same: a
        // truncated cookie collides with an existing entry's.
        if e.cookie > u32::from(u16::MAX) {
            return Err(Error::UnsupportedFeature(format!(
                "a directory offset of {} is past what the two-byte field holds",
                e.cookie
            )));
        }
        out.push(e.name.len() as u8);
        out.extend_from_slice(&(e.cookie as u16).to_be_bytes());
        out.extend_from_slice(e.name);
        if has_ftype {
            out.push(e.ftype);
        }
        if wide {
            out.extend_from_slice(&e.ino.to_be_bytes());
        } else {
            out.extend_from_slice(&(e.ino as u32).to_be_bytes());
        }
    }

    if out.len() > fork_space {
        return Err(Error::UnsupportedFeature(format!(
            "the directory needs {} bytes and the inode's fork holds {fork_space}; \
             growing it past the inode is not implemented",
            out.len()
        )));
    }
    Ok(out)
}

/// Set `di_size` in an on-disk inode's bytes.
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

fn set_size(raw: &mut [u8], size: u64) {
    const DI_SIZE: usize = 56;
    raw[DI_SIZE..DI_SIZE + 8].copy_from_slice(&size.to_be_bytes());
}

/// Advance an inode's change counter, the way a metadata change does.
///
/// `di_changecount` is what says this inode has moved on, and the
/// `log_dinode` oracle uses it to tell a record that predates the disk
/// from a conversion fault. Leaving it still would make a rename look,
/// to that test, like a record that had already been applied.
///
/// The timestamps are [`stamp_change`]'s. They were left alone here once,
/// on the reasoning that an old time is less wrong than an invented one;
/// the kernel stamps them, and a directory whose mtime did not move is
/// one no tool rescans (#279).
fn bump_changecount(raw: &mut [u8], v5: bool) {
    /// `di_changecount` in the v3 core, immediately after `di_crc`.
    const DI_CHANGECOUNT: usize = 104;

    if !v5 {
        return;
    }
    let at = DI_CHANGECOUNT;
    let now = u64::from_be_bytes(raw[at..at + 8].try_into().expect("8 bytes"));
    raw[at..at + 8].copy_from_slice(&now.wrapping_add(1).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_dir() -> dir::ShortFormDir {
        dir::ShortFormDir {
            parent_ino: 128,
            i8count: 0,
            entries: Vec::new(),
        }
    }

    /// The call site, not just the constant.
    ///
    /// `next_cookie` returned zero for a directory with no entries, and
    /// a unit test on `first_cookie` alone does not notice — reverting
    /// the call site left that test passing. This is the one that fails.
    #[test]
    fn the_first_entry_of_an_empty_directory_does_not_start_at_zero() {
        assert_eq!(
            next_cookie(&empty_dir(), true),
            0x60,
            "an empty directory's next entry is its first, and the kernel puts that at 0x60"
        );
        assert_ne!(
            next_cookie(&empty_dir(), true),
            0,
            "zero is where this used to put it, and xfs_repair rewrote every one"
        );
    }

    /// And a directory that already has entries carries on from them,
    /// which is what it always did correctly.
    #[test]
    fn a_later_entry_follows_the_ones_before_it() {
        let mut d = empty_dir();
        d.entries.push(dir::DirEntry {
            name: b"first".to_vec(),
            ino: 132,
            ftype: None,
            offset: 0x60,
        });
        assert_eq!(
            next_cookie(&d, true),
            0x78,
            "0x60 plus the five-letter name's span, exactly as the kernel wrote it"
        );
    }

    /// The offset the kernel gives a first entry, pinned.
    ///
    /// Read off a directory the kernel added two files to:
    ///
    /// ```text
    /// list[0].namelen = 5   offset = 0x60   name = "first"
    /// list[1].namelen = 6   offset = 0x78   name = "second"
    /// ```
    ///
    /// This started at zero, and every directory this driver added a
    /// first entry to came out with offsets the kernel would not have
    /// written. Nothing failed and the directory listed correctly --
    /// `xfs_repair` was the only thing that knew.
    #[test]
    fn a_first_entry_starts_past_the_header_and_the_two_unwritten_entries() {
        // 64-byte v5 data header, then `.` and `..` at 16 bytes each.
        assert_eq!(
            first_cookie(true),
            0x60,
            "measured on a v5 filesystem with ftype"
        );
        assert_eq!(
            first_cookie(true),
            XFS_DIR3_DATA_HDR_SIZE as u32 + 16 + 16,
            "and it is the header plus the two entries short form does not store"
        );

        // The step from the first entry to the second is the first
        // entry's own span, which is what says the span arithmetic was
        // never the problem.
        assert_eq!(
            first_cookie(true) + cookie_span(5, true),
            0x78,
            "the kernel put a six-letter name after a five-letter one at 0x78"
        );

        // Without the file-type byte the two unwritten entries are one
        // byte shorter each -- and it makes no difference, because
        // eight-byte alignment absorbs it at these name lengths. Worth
        // asserting rather than assuming: I assumed the opposite and
        // this caught it.
        assert_eq!(
            first_cookie(false),
            first_cookie(true),
            "one byte per entry disappears into the alignment"
        );

        // The ftype byte does change the span once a name is long
        // enough to push the entry over an alignment boundary.
        assert_eq!(cookie_span(4, false), 16);
        assert_eq!(cookie_span(4, true), 16, "13 and 14 bytes both round to 16");
        assert_eq!(cookie_span(6, false), 24, "17 rounds to 24");
        assert_eq!(cookie_span(5, false), 16, "16 is already aligned");
        assert_eq!(
            cookie_span(5, true),
            24,
            "and the ftype byte pushes it over"
        );
    }

    fn at(name: &'static [u8], cookie: u32) -> SfEntry<'static> {
        SfEntry {
            name,
            ino: 132,
            ftype: 1,
            cookie,
        }
    }

    /// Names and cookies as [`place`] stores them.
    fn placed(
        kept: Vec<SfEntry<'static>>,
        added: Vec<SfEntry<'static>>,
        next: u32,
    ) -> Option<Vec<(&'static [u8], u32)>> {
        place(kept, added, next, true, 4096)
            .map(|all| all.into_iter().map(|e| (e.name, e.cookie)).collect())
    }

    /// The kernel's own boundary: with three entries the last may end at
    /// 4048 of 4096, and the next entry after that goes to a gap.
    #[test]
    fn a_cookie_is_the_next_one_until_the_index_would_begin() {
        let kept = || vec![at(b"keep", 0x60), at(b"tail", 0x90)];
        let new = || vec![at(b"00000000000000000122", 0)];
        assert_eq!(
            placed(kept(), new(), 0xfb0).unwrap()[2],
            (&b"00000000000000000122"[..], 0xfb0)
        );
        // Where the kernel put its 122nd rename: between the two.
        assert_eq!(
            placed(kept(), new(), 0xfb8).unwrap(),
            [
                (&b"keep"[..], 0x60),
                (&b"00000000000000000122"[..], 0x70),
                (&b"tail"[..], 0x90),
            ]
        );
    }

    #[test]
    fn entries_are_packed_when_no_gap_holds_the_new_one() {
        const LONG: &[u8] = &[b'x'; 250];
        let kept: Vec<_> = (0..15).map(|i| at(b"k", 0x60 + i * 256)).collect();
        let all = placed(kept, vec![at(LONG, 0)], 0x1000).expect("they fit packed");
        let mut want: Vec<(&[u8], u32)> = (0..15).map(|i| (&b"k"[..], 0x60 + i * 16)).collect();
        want.push((LONG, 0x60 + 15 * 16));
        assert_eq!(all, want);
    }

    /// A directory an earlier release left past the block, or out of
    /// order, is one the kernel refuses; any change to it puts it right.
    #[test]
    fn cookies_the_kernel_refuses_are_given_out_again() {
        let want = [(&b"b"[..], 0x60), (&b"a"[..], 0x70)];
        assert_eq!(
            placed(vec![at(b"a", 0x2000), at(b"b", 0x60)], vec![], 0x2010).unwrap(),
            want
        );
        assert_eq!(
            placed(vec![at(b"a", 0x68), at(b"b", 0x60)], vec![], 0x78).unwrap(),
            want
        );
    }

    /// 165 short names and their index are the most a 4096-byte block holds.
    #[test]
    fn more_entries_than_a_block_holds_are_not_placed() {
        let packed = |n: u32| (0..n).map(|i| at(b"k", 0x60 + i * 16)).collect::<Vec<_>>();
        assert!(placed(packed(164), vec![at(b"k", 0)], 0x60 + 164 * 16).is_some());
        assert!(placed(packed(165), vec![at(b"k", 0)], 0x60 + 165 * 16).is_none());
    }
}
