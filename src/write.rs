//! Overwriting file data in place.
//!
//! This is the only kind of write that XFS lets a driver make without a
//! journal, and the reason is worth stating precisely, because every
//! other write does need one.
//!
//! XFS journals **metadata**, not data. File contents go straight to
//! their blocks; the log holds the changes to inodes, extents,
//! allocation trees and directories. So an overwrite that touches no
//! metadata touches nothing the log is responsible for — and an
//! overwrite of bytes that already exist, inside an extent that is
//! already allocated and already written, is exactly that. The inode's
//! size does not change. Its extent list does not change. No block is
//! allocated or freed.
//!
//! What that buys is a write path that cannot corrupt a filesystem. If
//! the machine dies halfway through, the file holds a mixture of old and
//! new bytes — which is precisely what happens when the kernel's own
//! write is interrupted, and precisely what every application that
//! cares about already defends against. The filesystem itself remains
//! consistent, because nothing describing it was touched.
//!
//! # What this refuses, and why each one needs the journal
//!
//! Every refusal below is a case where completing the write would
//! require a metadata change, and a metadata change without a log entry
//! is how a filesystem gets corrupted rather than merely a file.
//!
//! | Refused | What it would take |
//! |---|---|
//! | Writing past the end of the file | growing `di_size` — an inode write |
//! | Writing into a hole | allocating blocks — free-space trees and the extent list |
//! | Writing into an unwritten extent | clearing the unwritten flag — an extent-list write |
//! | Writing to a reflinked inode | breaking the share — copy-on-write and refcount trees |
//! | Writing an inline (`Local`) file | the data *is* inode bytes, so writing it is a metadata write |
//! | Writing to a real-time inode | a device this driver does not address |
//!
//! Refusing is not a placeholder for these. It is the correct answer
//! until the log writer exists, and approximating any of them would
//! produce a filesystem that its own checker rejects.

use crate::error::{Error, Result};
use crate::extent;
use crate::inode::{offsets as inode_offsets, Format, Inode, Timestamp};
use crate::superblock::crc32c_with_zeroed_crc;
use crate::Filesystem;

impl Filesystem {
    /// Overwrite `data` into an existing file at `offset`.
    ///
    /// Returns the number of bytes written, which is always `data.len()`
    /// on success — a short write is not possible here, because every
    /// condition that would shorten it is checked before anything is
    /// written. Nothing is written at all unless the whole range can be.
    ///
    /// `raw` is the inode's on-disk bytes, as returned alongside the
    /// inode by the read path.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless the filesystem was opened with
    /// [`Filesystem::mount_rw`]. [`Error::NotAFile`] for anything that
    /// is not a regular file. [`Error::UnsupportedFeature`] for each of
    /// the cases in the table above, naming which one it was — a caller
    /// deciding whether to fall back needs to know whether it hit a
    /// hole or a shared extent, not merely that the write was declined.
    pub fn write_at(&self, inode: &Inode, raw: &[u8], offset: u64, data: &[u8]) -> Result<usize> {
        let mut done = 0;
        self.write_at_with(inode, raw, offset, data.len() as u64, |device, at, len| {
            let len = len as usize;
            device.write_at(at, &data[done..done + len])?;
            done += len;
            Ok(())
        })?;
        Ok(done)
    }

    /// Overwrite a range with exactly `len` bytes from a reader, using bounded
    /// payload memory. The entire destination is checked before any write.
    ///
    /// The caller must stage the source first if a failure reading the source
    /// must leave the file unchanged. A source or device I/O failure during
    /// the overwrite can leave some of the data updated.
    pub fn write_at_from(
        &self,
        inode: &Inode,
        raw: &[u8],
        offset: u64,
        len: u64,
        mut source: impl std::io::Read,
    ) -> Result<()> {
        let mut buf = vec![0; 64 * 1024];
        let mut completed = 0;
        self.write_at_with(inode, raw, offset, len, |device, mut at, mut left| {
            while left != 0 {
                let n = left.min(buf.len() as u64) as usize;
                source.read_exact(&mut buf[..n]).map_err(|e| {
                    if completed == 0 {
                        Error::Io(format!("read write source: {e}"))
                    } else {
                        Error::Io(format!(
                            "partial overwrite: wrote {completed} of {len} bytes before \
                             reading the write source failed: {e}"
                        ))
                    }
                })?;
                device.write_at(at, &buf[..n])?;
                completed += n as u64;
                at += n as u64;
                left -= n as u64;
            }
            Ok(())
        })
    }

    fn write_at_with(
        &self,
        inode: &Inode,
        raw: &[u8],
        offset: u64,
        len: u64,
        mut write: impl FnMut(&dyn fs_core::BlockDevice, u64, u64) -> Result<()>,
    ) -> Result<()> {
        let device = self.writable_device()?;
        if len == 0 {
            return Ok(());
        }
        self.refuse_after_checkpoint()?;
        self.refuse_internal_inode(inode.ino)?;

        // A symlink is excluded as well as the obvious non-files: a short
        // one lives inline in the inode, and a long one's target length
        // is inode state, so neither can be rewritten without a metadata
        // write.
        if !inode.is_regular_file() {
            return Err(Error::NotAFile);
        }
        if inode.is_realtime() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} keeps its data on the real-time device",
                inode.ino
            )));
        }
        if inode.has_shared_extents() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} has reflinked extents; writing one in place would change \
                 what another inode reads",
                inode.ino
            )));
        }
        if inode.format == Format::Local {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} stores its data inside the inode, so writing it is a \
                 metadata write",
                inode.ino
            )));
        }

        let end = offset.checked_add(len).ok_or_else(|| {
            Error::UnsupportedFeature(format!(
                "inode {}: write range overflows a 64-bit offset",
                inode.ino
            ))
        })?;
        if end > inode.size {
            return Err(Error::UnsupportedFeature(format!(
                "inode {}: writing to {end} would grow the file past its {} bytes, \
                 which changes the inode",
                inode.ino, inode.size
            )));
        }

        // THE INODE AS IT IS NOW, not only the caller's copy (#330). A copy
        // read before an in-place shrink still shows the old size and
        // extents, and the shrink keeps those blocks past the new end, so a
        // write judged against the copy alone lands where no read returns
        // it. The range is checked again against the inode re-read here,
        // and the destinations come from it.
        // The caller's bytes are superseded by the ones re-read here.
        let _ = raw;
        let (current, current_raw) = self.read_inode_raw(inode.ino)?;
        if end > current.size {
            return Err(Error::UnsupportedFeature(format!(
                "inode {}: writing to {end} would grow the file past its {} bytes, \
                 which changes the inode",
                current.ino, current.size
            )));
        }
        let (inode, raw) = (&current, current_raw.as_slice());

        // A whole-range preflight keeps logical refusals ahead of the first
        // write. Walking the same extents twice avoids a plan entry per block.
        let extents = self.data_extents(inode, raw)?;
        self.in_place_runs(inode, &extents, offset, end, |_, _| Ok(()))?;
        let block_size = u64::from(self.sb.blocksize);
        self.refuse_in_place(
            inode.ino,
            &extents,
            offset / block_size,
            (end - 1) / block_size,
        )?;
        self.in_place_runs(inode, &extents, offset, end, |at, len| {
            write(device.as_ref(), at, len)
        })?;
        device.flush()?;
        Ok(())
    }

    /// Refuse to write file blocks `first..=last` where `extents` maps them,
    /// if one is not inode `ino`'s to write: it holds a structure of the
    /// volume's own, or the reverse map gives it to another owner. What is
    /// read is the parts of each group's trees that cover the range.
    pub(crate) fn refuse_in_place(
        &self,
        ino: u64,
        extents: &[extent::Extent],
        first: u64,
        last: u64,
    ) -> Result<()> {
        use crate::ag::agf_btree::RMAP;
        use crate::alloc_btree::FreeExtent;
        use std::collections::btree_map::Entry;

        let mut groups = std::collections::BTreeMap::new();
        for e in extents {
            let (lo, hi) = (e.startoff.max(first), e.end_offset().min(last + 1));
            if lo >= hi {
                continue;
            }
            let (agno, agblock) =
                crate::group_write::split_fsblock(&self.sb, e.startblock + (lo - e.startoff));
            let range = FreeExtent {
                startblock: agblock,
                blockcount: (hi - lo) as u32,
            };
            let agf = self.read_agf(agno)?;
            if !self.sb.has_rmapbt() || agf.levels[RMAP] == 0 {
                let found = match groups.entry(agno) {
                    Entry::Occupied(found) => found.into_mut(),
                    Entry::Vacant(slot) => slot.insert(crate::structures::Structures::open(
                        &self.sb,
                        self.device(),
                        agno,
                    )?),
                };
                found.check(&format!("inode {ino} maps"), range)?;
                continue;
            }
            let end = range.end();
            let records = crate::ag_btree::walk_between(
                &self.sb,
                crate::rmap::shape(),
                agno,
                agf.roots[RMAP],
                agf.levels[RMAP],
                (agblock, (end - 1) as u32),
                self.ag_block_reader(agno),
                crate::rmap::decode,
            )?;
            let mut covered = 0;
            for r in records {
                let (r_start, r_end) = (
                    u64::from(r.startblock),
                    u64::from(r.startblock) + u64::from(r.blockcount),
                );
                let both = r_end
                    .min(end)
                    .saturating_sub(r_start.max(u64::from(agblock)));
                if both == 0 {
                    continue;
                }
                let of_data = r.flags() & !crate::rmap::OFF_UNWRITTEN == 0;
                if r.owner != ino as i64 || !of_data {
                    return Err(Error::BadSuperblock(format!(
                        "AG {agno}: inode {ino} maps group blocks {agblock}..{end}, and the \
                         reverse map gives {r_start}..{r_end} to {}",
                        r.owner
                    )));
                }
                covered += both;
            }
            if covered < u64::from(range.blockcount) {
                return Err(Error::BadSuperblock(format!(
                    "AG {agno}: inode {ino} maps group blocks {agblock}..{end}, and the reverse \
                     map gives it {covered} of them"
                )));
            }
        }
        Ok(())
    }

    fn in_place_runs(
        &self,
        inode: &Inode,
        extents: &[extent::Extent],
        mut pos: u64,
        end: u64,
        mut visit: impl FnMut(u64, u64) -> Result<()>,
    ) -> Result<()> {
        let block_size = u64::from(self.sb.blocksize);
        while pos < end {
            let file_block = pos / block_size;
            let within = pos % block_size;
            let Some(e) = extent::lookup(extents, file_block) else {
                return Err(Error::UnsupportedFeature(format!(
                    "inode {}: file block {file_block} is a hole, and filling it \
                     would allocate blocks",
                    inode.ino
                )));
            };
            if e.is_unwritten() {
                return Err(Error::UnsupportedFeature(format!(
                    "inode {}: file block {file_block} is in an unwritten extent, and \
                     writing it would clear that flag in the extent list",
                    inode.ino
                )));
            }

            let phys = e
                .map(file_block)
                .expect("lookup returned an extent covering this block");
            let blocks_left = e.blockcount - (file_block - e.startoff);
            let len = (blocks_left * block_size - within).min(end - pos);
            visit(self.block_offset(phys) + within, len)?;
            pos += len;
        }
        Ok(())
    }
}

/// A change to an inode's core fields.
///
/// Every field is optional and `None` means "leave it alone", so a
/// caller changing one thing does not have to read and restate the
/// others — restating them is how a concurrent change gets reverted by
/// a caller that never intended to touch it.
#[derive(Debug, Default, Clone)]
pub struct AttrChange {
    /// Permission bits only. The file-type bits are preserved from the
    /// inode as it stands: changing a file into a directory is not an
    /// attribute change, it is a different filesystem entirely, and
    /// accepting it here would let a caller do it by accident.
    pub permissions: Option<u16>,
    /// Owning user.
    pub uid: Option<u32>,
    /// Owning group.
    pub gid: Option<u32>,
    /// Last access time.
    pub atime: Option<Timestamp>,
    /// Last modification time.
    pub mtime: Option<Timestamp>,
    /// Inode change time. Normally left `None` and set automatically to
    /// the greatest of the times supplied, since it exists to record
    /// when the inode itself last changed — which is now, by definition.
    pub ctime: Option<Timestamp>,
}

impl AttrChange {
    fn is_empty(&self) -> bool {
        self.permissions.is_none()
            && self.uid.is_none()
            && self.gid.is_none()
            && self.atime.is_none()
            && self.mtime.is_none()
            && self.ctime.is_none()
    }
}

/// Permission bits within `di_mode`; everything above them is the type.
const MODE_PERM_MASK: u16 = 0o7777;

impl Filesystem {
    /// Change an inode's timestamps, permissions or ownership.
    ///
    /// # Why this needs no log entry, and what that does not cover
    ///
    /// XFS journals metadata so that a change spanning several
    /// structures either happens completely or not at all. An inode core
    /// field is not such a change: a timestamp or a permission bit
    /// belongs to one inode and is referenced by nothing else. There is
    /// no second structure that must agree with it, so there is no
    /// inconsistent intermediate state for a log to protect against —
    /// unlike an allocation, where two free-space trees must be updated
    /// together, or a rename, which touches two directories and a link
    /// count.
    ///
    /// The mount already refuses a volume whose log holds unapplied
    /// records, so there is also no pending logged version of this inode
    /// that a direct write could overwrite.
    ///
    /// **What it does not cover is a torn write.** The inode is written
    /// as one sector with a recomputed CRC, so a machine that dies
    /// mid-write leaves an inode whose checksum fails, and the volume
    /// then needs repair. Real devices write a sector atomically and
    /// XFS relies on that for its own superblock, so this is a narrow
    /// window — but it is a real one, and it is the window the log
    /// closes. Until the log writer exists, this is a metadata write
    /// that cannot leave the filesystem *inconsistent* but can leave one
    /// inode *unreadable*.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`].
    /// [`Error::UnsupportedFeature`] for a v1 or v2 inode, which has no
    /// CRC and predates the fields this writes.
    pub fn set_attributes(&self, inode: &Inode, change: &AttrChange) -> Result<()> {
        let device = self.writable_device()?;
        if change.is_empty() {
            return Ok(());
        }
        self.refuse_attribute_change(inode, change)?;

        // The mode's permission bits are an access ACL's owner, group-class
        // and other entries (#390), read only once every other
        // refusal has passed. Changing them here, in place, would leave
        // the ACL saying something else; `chmod` changes both in one record.
        if change.permissions.is_some()
            && self.acl(inode.ino, crate::acl::AclKind::Access)?.is_some()
        {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} has an access ACL; Filesystem::chmod keeps it in step with the \
                 mode",
                inode.ino
            )));
        }
        let _ = device;
        self.update_inode(inode.ino, |raw, current, bigtime| {
            apply_change(raw, current, bigtime, change);
            // `di_ctime` records when the inode last changed, which is
            // now. The caller's value wins; otherwise the latest time
            // being set, so it is never older than the fields it is
            // describing the change to.
            if let Some(t) = derived_ctime(change) {
                t.encode(raw, inode_offsets::CTIME, bigtime);
            }
            Ok(())
        })
    }

    /// Change an inode's timestamps, permissions or ownership through the
    /// log (#460).
    ///
    /// The logged counterpart of [`Filesystem::set_attributes`], and the
    /// one that still works after this mount has logged anything: from
    /// then on an in-place write is refused, because the disk it would
    /// read is out of date (#186). The new core is one record, as
    /// [`Filesystem::chmod`]'s is. A permission change on an inode with an
    /// access ACL goes through `chmod` first, so the ACL keeps step with
    /// the mode, and the rest of the change is a second record.
    ///
    /// `di_ctime` is the change's own `ctime` when it has one and the time
    /// now otherwise: the inode changed now, whatever times it was given.
    /// `di_changecount` goes up by one, as it does for every logged change
    /// to the core.
    ///
    /// Returns the sequence number of the last record written, or 0 when
    /// the change is empty and nothing is written.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// and [`Error::UnsupportedFeature`] on a v4 filesystem, for bits
    /// outside the permission mask, and for an ownership change while
    /// quota accounting is on. Every refusal comes before anything is
    /// written.
    pub fn change_attributes(&self, ino: u64, change: &AttrChange) -> Result<u64> {
        self.writable_device()?;
        if !self.sb.is_v5() {
            return Err(Error::UnsupportedFeature(
                "logging an attribute change writes v5 metadata; a v4 filesystem is not supported"
                    .into(),
            ));
        }
        if change.is_empty() {
            return Ok(0);
        }
        let (inode, _) = self.read_inode_raw(ino)?;
        self.refuse_attribute_change(&inode, change)?;

        let mut rest = change.clone();
        if let Some(perms) = change.permissions {
            if self.acl(ino, crate::acl::AclKind::Access)?.is_some() {
                let lsn = self.chmod(ino, perms)?;
                rest.permissions = None;
                if rest.is_empty() {
                    return Ok(lsn);
                }
            }
        }

        // Read again: a chmod above has just changed the core.
        let (current, mut core) = self.read_inode_raw(ino)?;
        let bigtime = current.flags2 & crate::inode::flags2::BIGTIME != 0;
        apply_change(&mut core, &current, bigtime, &rest);
        let at = inode_offsets::CHANGECOUNT;
        let count = u64::from_be_bytes(core[at..at + 8].try_into().expect("eight bytes"));
        core[at..at + 8].copy_from_slice(&count.wrapping_add(1).to_be_bytes());
        rest.ctime.unwrap_or_else(crate::create::clock_now).encode(
            &mut core,
            inode_offsets::CTIME,
            bigtime,
        );
        self.log_inode_core(ino, &core)
    }

    /// The refusals an attribute change has whichever way it is written:
    /// an ownership change under quota accounting, an inode with no CRC,
    /// and permission bits that would change the file's type.
    fn refuse_attribute_change(&self, inode: &Inode, change: &AttrChange) -> Result<()> {
        let quota_accounting = self.sb.qflags & ((1 << 0) | (1 << 3) | (1 << 6)) != 0;
        if quota_accounting
            && (change.uid.is_some_and(|uid| uid != inode.uid)
                || change.gid.is_some_and(|gid| gid != inode.gid))
        {
            return Err(Error::UnsupportedFeature(format!(
                "changing ownership of inode {} while quota accounting is enabled would move its usage; ownership transfer is not implemented",
                inode.ino
            )));
        }
        if inode.version < 3 {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} is version {}, which has no CRC and stores a different core",
                inode.ino, inode.version
            )));
        }
        if let Some(perms) = change.permissions {
            if perms & !MODE_PERM_MASK != 0 {
                return Err(Error::UnsupportedFeature(format!(
                    "inode {}: {perms:#o} sets bits outside the permission mask, which                      would change the file's type",
                    inode.ino
                )));
            }
        }
        Ok(())
    }

    /// Shorten a file, leaving its blocks allocated.
    ///
    /// # Why this needs no log entry either
    ///
    /// `di_size` is one inode field, and lowering it breaks no
    /// cross-structure invariant — the same argument as
    /// [`Filesystem::set_attributes`], with one extra step worth
    /// checking rather than assuming: it leaves the file's extents in
    /// place, so the inode now claims fewer bytes than it has blocks
    /// for.
    ///
    /// That is a legal XFS state. Blocks past end-of-file are ordinary —
    /// XFS keeps them routinely as speculative preallocation — and it
    /// was confirmed against the reference checker and a kernel mount
    /// before this was written, not reasoned about and hoped for.
    ///
    /// # What it does not do
    ///
    /// **It does not reclaim the space.** Freeing the blocks means
    /// returning them to the free-space trees and rewriting the extent
    /// list, which is the allocation work that does need the log. So a
    /// truncated file still occupies what it did before, and `du` will
    /// say so while `ls` does not.
    ///
    /// Growing is refused for the same reason: it needs blocks that are
    /// not there.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// [`Error::NotAFile`] for anything but a regular file, and
    /// [`Error::UnsupportedFeature`] for a grow, an inline file, a
    /// reflinked inode or a real-time inode.
    ///
    /// # This is not the smaller sibling of [`Filesystem::truncate_to_zero`]
    ///
    /// The names suggest one is a special case of the other. They are
    /// two different operations, and the differences are the ones that
    /// matter most:
    ///
    /// | | `truncate` | `truncate_to_zero` |
    /// |---|---|---|
    /// | journalled | **no** — writes straight to the device | **yes** — writes a log record and nothing else |
    /// | the blocks | **kept**, past end of file | **freed** into the group's free-space trees |
    /// | takes | an `&Inode` you already read | an inode number |
    /// | new size | any size not larger | zero |
    ///
    /// So `truncate_to_zero` is the *more* complete operation, not the
    /// narrower one: it does the allocation work this deliberately
    /// avoids, which is exactly why it needs the log and this does not.
    ///
    /// Neither name says any of that, and renaming a published function
    /// is a decision rather than a correction — so until one is made,
    /// each says it here.
    pub fn truncate(&self, inode: &Inode, new_size: u64, when: Option<Timestamp>) -> Result<()> {
        self.writable_device()?;
        self.refuse_internal_inode(inode.ino)?;
        if !inode.is_regular_file() {
            return Err(Error::NotAFile);
        }
        if inode.version < 3 {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} is version {}, which has no CRC and stores a different core",
                inode.ino, inode.version
            )));
        }
        if inode.is_realtime() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} keeps its data on the real-time device",
                inode.ino
            )));
        }
        if inode.has_shared_extents() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} has reflinked extents; zeroing the tail of one in place would \
                 change what another inode reads",
                inode.ino
            )));
        }
        if inode.format == Format::Local {
            return Err(Error::UnsupportedFeature(format!(
                "inode {} stores its data inside the inode, so its length is part of the \
                 fork rather than a size to lower",
                inode.ino
            )));
        }
        if new_size > inode.size {
            return Err(Error::UnsupportedFeature(format!(
                "inode {}: growing from {} to {new_size} needs blocks that are not \
                 allocated",
                inode.ino, inode.size
            )));
        }
        if new_size == inode.size {
            return Ok(());
        }

        // Judged again against the inode as it is now (#330). A copy read
        // before an earlier shrink still shows the old size, and a grow
        // measured against that copy alone would bring back the bytes the
        // shrink hid.
        let current = self.read_inode_raw(inode.ino)?.0;
        if new_size > current.size {
            return Err(Error::UnsupportedFeature(format!(
                "inode {}: growing from {} to {new_size} needs blocks that are not \
                 allocated",
                current.ino, current.size
            )));
        }
        if new_size == current.size {
            return Ok(());
        }

        // Clear what is left of the final partial block before lowering
        // the size. Those bytes stop being visible now, but they are
        // still on disk and the block is still the file's — so anything
        // that later extends the file over them, this driver or the
        // kernel, would expose data the file is no longer supposed to
        // hold. Zeroing costs one block write and closes that.
        let block_size = u64::from(self.sb.blocksize);
        let tail = new_size % block_size;
        if tail != 0 {
            let raw = self.read_inode_raw(inode.ino)?.1;
            let zeros = vec![0u8; (block_size - tail) as usize];
            match self.write_at(inode, &raw, new_size, &zeros) {
                Ok(_) => {}
                // A hole or an unwritten extent at the tail holds nothing
                // to leak, so there is nothing to clear and no reason to
                // refuse the truncate.
                Err(Error::UnsupportedFeature(_)) => {}
                Err(e) => return Err(e),
            }
        }

        self.update_inode(inode.ino, |raw, _current, bigtime| {
            raw[inode_offsets::SIZE..inode_offsets::SIZE + 8]
                .copy_from_slice(&new_size.to_be_bytes());
            // Shortening a file modifies it and changes the inode, so
            // both times move when the caller supplies one.
            if let Some(t) = when {
                t.encode(raw, inode_offsets::MTIME, bigtime);
                t.encode(raw, inode_offsets::CTIME, bigtime);
            }
            Ok(())
        })
    }

    /// Read one inode, let `edit` change its bytes, and write it back
    /// with a recomputed checksum.
    ///
    /// The inode is read here rather than taken from a caller's copy,
    /// because everything `edit` does not touch is written back verbatim
    /// — a stale buffer would silently revert whatever else had happened
    /// to that inode since it was read.
    ///
    /// The checksum is the reason this is one function rather than a
    /// pattern each caller repeats. It covers the whole inode with its
    /// own field zeroed, so it has to be recomputed after every other
    /// change and written last; a second copy of that sequence is a
    /// second place for it to drift.
    fn update_inode<F>(&self, ino: u64, edit: F) -> Result<()>
    where
        F: FnOnce(&mut [u8], &Inode, bool) -> Result<()>,
    {
        let device = self.writable_device()?;
        self.refuse_after_checkpoint()?;
        let at = self.inode_offset(ino)?;
        let mut raw = vec![0u8; usize::from(self.sb.inodesize)];
        device.read_at(at, &mut raw)?;
        let current = Inode::parse(&raw, &self.sb, ino)?;
        let bigtime = current.flags2 & crate::inode::flags2::BIGTIME != 0;

        edit(&mut raw, &current, bigtime)?;

        let isize_bytes = usize::from(self.sb.inodesize);
        raw[inode_offsets::CRC..inode_offsets::CRC + 4].copy_from_slice(&[0, 0, 0, 0]);
        let crc = crc32c_with_zeroed_crc(&raw[..isize_bytes], inode_offsets::CRC);
        raw[inode_offsets::CRC..inode_offsets::CRC + 4].copy_from_slice(&crc.to_le_bytes());

        device.write_at(at, &raw)?;
        device.flush()?;
        Ok(())
    }
}

/// What `di_ctime` should become for a given change.
///
/// It records when the inode last changed, which is now — so a caller's
/// explicit value wins, and otherwise it takes the latest of the times
/// being set. Leaving it behind the fields it describes would say the
/// inode was modified before its own modification time.
/// Write `change`'s mode, ownership, access and modification times into
/// an inode core. The file-type bits stay as they are; `di_ctime` is the
/// caller's, because the two ways of writing a change set it differently.
fn apply_change(raw: &mut [u8], current: &Inode, bigtime: bool, change: &AttrChange) {
    if let Some(perms) = change.permissions {
        let kept_type = current.mode & !MODE_PERM_MASK;
        let mode = kept_type | perms;
        raw[inode_offsets::MODE..inode_offsets::MODE + 2].copy_from_slice(&mode.to_be_bytes());
    }
    if let Some(uid) = change.uid {
        raw[inode_offsets::UID..inode_offsets::UID + 4].copy_from_slice(&uid.to_be_bytes());
    }
    if let Some(gid) = change.gid {
        raw[inode_offsets::GID..inode_offsets::GID + 4].copy_from_slice(&gid.to_be_bytes());
    }
    if let Some(t) = change.atime {
        t.encode(raw, inode_offsets::ATIME, bigtime);
    }
    if let Some(t) = change.mtime {
        t.encode(raw, inode_offsets::MTIME, bigtime);
    }
}

fn derived_ctime(change: &AttrChange) -> Option<Timestamp> {
    if let Some(c) = change.ctime {
        return Some(c);
    }
    match (change.mtime, change.atime) {
        (Some(m), Some(a)) => Some(if m.sec >= a.sec { m } else { a }),
        (Some(m), None) => Some(m),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superblock::Superblock;
    use fs_core::BlockDevice;
    use std::sync::{Arc, Mutex};

    // In memory on purpose: 1 MiB holding only the structures the cases
    // build by hand, never a formatted volume.
    /// A writable in-memory device, so the refusals can be exercised
    /// without a fixture and the accepted case can be read back.
    struct MemDev {
        bytes: Mutex<Vec<u8>>,
        writable: bool,
    }

    impl fs_core::BlockRead for MemDev {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            let b = self.bytes.lock().unwrap();
            let start = offset as usize;
            buf.copy_from_slice(&b[start..start + buf.len()]);
            Ok(())
        }
        fn size_bytes(&self) -> u64 {
            self.bytes.lock().unwrap().len() as u64
        }
    }

    impl BlockDevice for MemDev {
        fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
            if !self.writable {
                return Err(fs_core::Error::ReadOnly);
            }
            let mut b = self.bytes.lock().unwrap();
            let start = offset as usize;
            b[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn is_writable(&self) -> bool {
            self.writable
        }
    }

    /// A minimal, well-formed v5 superblock. Every refusal under test is
    /// decided from the inode and the mount mode alone, before an extent
    /// is resolved, so the geometry only has to parse.
    fn superblock() -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&crate::superblock::XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&4096u32.to_be_bytes()); // blocksize
        b[8..16].copy_from_slice(&4096u64.to_be_bytes()); // dblocks
        b[48..56].copy_from_slice(&4u64.to_be_bytes()); // logstart
        b[56..64].copy_from_slice(&128u64.to_be_bytes()); // rootino
        b[84..88].copy_from_slice(&1024u32.to_be_bytes()); // agblocks
        b[88..92].copy_from_slice(&4u32.to_be_bytes()); // agcount
        b[96..100].copy_from_slice(&16u32.to_be_bytes()); // logblocks
        let versionnum = 5u16 | crate::superblock::version_flags::MOREBITSBIT;
        b[100..102].copy_from_slice(&versionnum.to_be_bytes());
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

    /// A filesystem handle over `dev`, opened read-write or not.
    fn fs_over(dev: Arc<MemDev>, writable: bool) -> Filesystem {
        Filesystem {
            device: dev.clone(),
            writable: writable.then_some(dev as Arc<dyn BlockDevice>),
            replayed: false,
            sb: superblock(),
            overlay: None,
            oldest_record: std::sync::Mutex::new(None),
            next_head: std::sync::Mutex::new(None),
            wraps: std::sync::atomic::AtomicUsize::new(0),
            logged_anything: std::sync::atomic::AtomicBool::new(false),
            write_failed: std::sync::atomic::AtomicBool::new(false),
            realtime: None,
        }
    }

    fn dev() -> Arc<MemDev> {
        Arc::new(MemDev {
            bytes: Mutex::new(vec![0u8; 1 << 20]),
            writable: true,
        })
    }

    /// A regular file inode with an extent-format data fork. Built
    /// directly rather than parsed: the refusals under test read a
    /// handful of fields, and stating them outright is clearer than
    /// hiding them in a byte buffer.
    fn regular_inode(size: u64) -> Inode {
        Inode {
            ino: 133,
            mode: 0o100644,
            version: 3,
            format: Format::Extents,
            aformat: Format::Local,
            uid: 0,
            gid: 0,
            nlink: 1,
            size,
            nblocks: size.div_ceil(4096),
            nextents: 1,
            anextents: 0,
            forkoff: 0,
            flags: 0,
            flags2: 0,
            gen: 1,
            next_unlinked: u32::MAX,
            atime: epoch(),
            mtime: epoch(),
            ctime: epoch(),
            crtime: epoch(),
        }
    }

    fn epoch() -> crate::inode::Timestamp {
        crate::inode::Timestamp { sec: 0, nsec: 0 }
    }

    #[test]
    fn an_empty_extent_attribute_fork_needs_no_block_read() {
        let fs = fs_over(dev(), false);
        let mut inode = regular_inode(0);
        inode.forkoff = 20;
        inode.aformat = Format::Extents;
        let raw = vec![0; 512];
        assert!(fs.list_xattrs(&inode, &raw).unwrap().is_empty());
        assert_eq!(
            fs.get_xattr(&inode, &raw, b"system.posix_acl_default")
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_nonempty_extent_attribute_fork_cannot_omit_block_zero() {
        let fs = fs_over(dev(), false);
        let mut inode = regular_inode(0);
        inode.forkoff = 20;
        inode.aformat = Format::Extents;
        inode.anextents = 1;
        let mut raw = vec![0; 512];
        let (start, _) = inode.attr_fork_range(raw.len()).unwrap();
        raw[start..start + 16].copy_from_slice(
            &crate::extent::Extent {
                startoff: 1,
                startblock: 1,
                blockcount: 1,
                unwritten: false,
            }
            .to_bytes()
            .unwrap(),
        );
        let error = fs.list_xattrs(&inode, &raw).unwrap_err();
        assert!(error.to_string().contains("block 0 is a hole"), "{error}");
    }

    #[test]
    fn a_read_only_mount_refuses_to_write() {
        let fs = fs_over(dev(), false);
        let inode = regular_inode(4096);
        let err = fs.write_at(&inode, &[], 0, b"x").unwrap_err();
        assert!(matches!(err, Error::ReadOnly), "got {err}");
    }

    /// The write must be refused before anything reaches the device, not
    /// partway through it.
    #[test]
    fn a_write_past_the_end_of_the_file_is_refused() {
        let d = dev();
        let fs = fs_over(d.clone(), true);
        let inode = regular_inode(10);
        let err = fs.write_at(&inode, &[], 8, b"12345").unwrap_err();
        assert!(format!("{err}").contains("grow the file"), "got {err}");
        assert!(
            d.bytes.lock().unwrap().iter().all(|&b| b == 0),
            "a refused write still touched the device"
        );
    }

    #[test]
    fn a_reflinked_inode_is_refused() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.flags2 |= crate::inode::flags2::REFLINK;
        let err = fs.write_at(&inode, &[], 0, b"x").unwrap_err();
        assert!(format!("{err}").contains("reflinked"), "got {err}");
    }

    #[test]
    fn an_inline_file_is_refused() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(16);
        inode.format = Format::Local;
        let err = fs.write_at(&inode, &[], 0, b"x").unwrap_err();
        assert!(format!("{err}").contains("inside the inode"), "got {err}");
    }

    #[test]
    fn a_real_time_inode_is_refused() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.flags |= crate::inode::flags::REALTIME;
        let err = fs.write_at(&inode, &[], 0, b"x").unwrap_err();
        assert!(format!("{err}").contains("real-time"), "got {err}");
    }

    #[test]
    fn a_directory_is_not_a_file() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.mode = 0o040755;
        let err = fs.write_at(&inode, &[], 0, b"x").unwrap_err();
        assert!(matches!(err, Error::NotAFile), "got {err}");
    }

    fn ts(sec: i64) -> Timestamp {
        Timestamp { sec, nsec: 0 }
    }

    #[test]
    fn a_read_only_mount_refuses_an_attribute_change() {
        let fs = fs_over(dev(), false);
        let inode = regular_inode(4096);
        let change = AttrChange {
            permissions: Some(0o600),
            ..Default::default()
        };
        let err = fs.set_attributes(&inode, &change).unwrap_err();
        assert!(matches!(err, Error::ReadOnly), "got {err}");
    }

    /// A v1 or v2 inode has no CRC and a different core, so writing one
    /// with the v3 layout would corrupt it.
    #[test]
    fn an_older_inode_version_is_refused() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.version = 2;
        let change = AttrChange {
            permissions: Some(0o600),
            ..Default::default()
        };
        let err = fs.set_attributes(&inode, &change).unwrap_err();
        assert!(format!("{err}").contains("version 2"), "got {err}");
    }

    /// The type bits are not a permission, and accepting them here would
    /// let a caller turn a file into a directory by arithmetic.
    #[test]
    fn a_mode_carrying_type_bits_is_refused() {
        let fs = fs_over(dev(), true);
        let inode = regular_inode(4096);
        let change = AttrChange {
            permissions: Some(0o040755),
            ..Default::default()
        };
        let err = fs.set_attributes(&inode, &change).unwrap_err();
        assert!(
            format!("{err}").contains("outside the permission mask"),
            "got {err}"
        );
    }

    #[test]
    fn an_empty_attribute_change_touches_nothing() {
        let d = dev();
        let fs = fs_over(d.clone(), true);
        let inode = regular_inode(4096);
        fs.set_attributes(&inode, &AttrChange::default()).unwrap();
        assert!(d.bytes.lock().unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn a_read_only_mount_refuses_a_truncate() {
        let fs = fs_over(dev(), false);
        let inode = regular_inode(4096);
        let err = fs.truncate(&inode, 100, None).unwrap_err();
        assert!(matches!(err, Error::ReadOnly), "got {err}");
    }

    /// Growing needs blocks that are not allocated, which is allocation
    /// work and therefore needs the log.
    #[test]
    fn growing_is_refused() {
        let fs = fs_over(dev(), true);
        let inode = regular_inode(4096);
        let err = fs.truncate(&inode, 8192, None).unwrap_err();
        assert!(format!("{err}").contains("needs blocks"), "got {err}");
    }

    /// Truncating to the size it already is changes nothing, and must
    /// not be an error — a caller normalising a length should not have
    /// to check first.
    #[test]
    fn truncating_to_the_current_size_touches_nothing() {
        let d = dev();
        let fs = fs_over(d.clone(), true);
        let inode = regular_inode(4096);
        fs.truncate(&inode, 4096, None).unwrap();
        assert!(d.bytes.lock().unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn a_directory_cannot_be_truncated() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.mode = 0o040755;
        let err = fs.truncate(&inode, 0, None).unwrap_err();
        assert!(matches!(err, Error::NotAFile), "got {err}");
    }

    /// An inline file's length is part of its fork, not a size to lower.
    #[test]
    fn an_inline_file_cannot_be_truncated() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(64);
        inode.format = Format::Local;
        let err = fs.truncate(&inode, 16, None).unwrap_err();
        assert!(format!("{err}").contains("inside the inode"), "got {err}");
    }

    #[test]
    fn a_reflinked_inode_cannot_be_truncated() {
        let fs = fs_over(dev(), true);
        let mut inode = regular_inode(4096);
        inode.flags2 |= crate::inode::flags2::REFLINK;
        let err = fs.truncate(&inode, 100, None).unwrap_err();
        assert!(format!("{err}").contains("reflinked"), "got {err}");
    }

    #[test]
    fn ctime_follows_the_latest_time_being_set() {
        let m = ts(200);
        let a = ts(100);
        assert_eq!(
            derived_ctime(&AttrChange {
                mtime: Some(m),
                atime: Some(a),
                ..Default::default()
            }),
            Some(m),
            "the later of the two should win"
        );
        assert_eq!(
            derived_ctime(&AttrChange {
                mtime: Some(a),
                atime: Some(m),
                ..Default::default()
            }),
            Some(m),
            "and it should not depend on which field it came from"
        );
    }

    #[test]
    fn an_explicit_ctime_wins_over_the_derived_one() {
        let explicit = ts(5);
        assert_eq!(
            derived_ctime(&AttrChange {
                mtime: Some(ts(999)),
                ctime: Some(explicit),
                ..Default::default()
            }),
            Some(explicit)
        );
    }

    /// A change that sets no time leaves ctime alone rather than
    /// inventing one — this driver has no clock it should be trusting.
    #[test]
    fn a_permissions_only_change_derives_no_ctime() {
        assert_eq!(
            derived_ctime(&AttrChange {
                permissions: Some(0o600),
                ..Default::default()
            }),
            None
        );
    }

    /// An empty write is a no-op rather than an error, and must not be
    /// refused by any of the checks above — a caller looping over chunks
    /// should not have to special-case the last one.
    #[test]
    fn an_empty_write_succeeds_without_touching_anything() {
        let d = dev();
        let fs = fs_over(d.clone(), true);
        let inode = regular_inode(4096);
        assert_eq!(fs.write_at(&inode, &[], 0, b"").unwrap(), 0);
        assert!(d.bytes.lock().unwrap().iter().all(|&b| b == 0));
    }
}
