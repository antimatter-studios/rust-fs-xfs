//! Journalled extended attribute replacement (#389).
//!
//! A replacement is built in fresh blocks. Remote payloads reach the device
//! before the transaction publishes their map; metadata, allocation changes,
//! and the inode are committed together. The old fork remains recoverable
//! until that commit. Layouts are documented in [`crate::format::attr`].

use crate::alloc_btree::FreeExtent;
use crate::attr::Xattr;
use crate::buf_write::BufferItem;
use crate::endian::{be16, be32, be64};
use crate::error::{Error, Result};
use crate::extent::{self, Extent};
use crate::format::attr::{self, flags, hashname};
use crate::format::log_items::buf_log_format::buf_type::{BLFT_ATTR_LEAF, BLFT_DA_NODE};
use crate::format::log_items::inode_log_format::offsets as ilf;
use crate::format::log_items::inode_log_format::{XFS_ILOG_ADATA, XFS_ILOG_AEXT, XFS_ILOG_DBROOT};
use crate::fs::Filesystem;
use crate::group_write::{split_fsblock, Allocations};
use crate::inode::{stamp_change, Changed, Format, Inode, XFS_DINODE_V3_SIZE};
use crate::log_write::{
    inode_log_format, log_dinode_from_disk, trans_header, InodeBuffer, Op, XFS_ILOG_CORE,
    XFS_TRANS_CHECKPOINT, XLOG_COMMIT_TRANS, XLOG_START_TRANS,
};

/// Whether an attribute may already exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XattrMode {
    /// Insert or replace.
    Set,
    /// Insert; fail with [`Error::AlreadyExists`] if present.
    Create,
    /// Replace; fail with [`Error::NotFound`] if absent.
    Replace,
}

fn unsupported(message: &str) -> Error {
    Error::UnsupportedFeature(message.into())
}

fn name_parts(name: &[u8]) -> Result<(u8, &[u8])> {
    // A parent pointer kept through a rewrite of the fork (#373). Its name
    // is a directory entry's, which may hold any byte but NUL and `/`.
    if let Some(short) = name.strip_prefix(crate::attr::PARENT_PREFIX) {
        if short.is_empty() || short.len() > 255 {
            return Err(unsupported("a parent pointer's name must be 1..255 bytes"));
        }
        return Ok((flags::PARENT, short));
    }
    let (namespace, short) = if let Some(short) = name.strip_prefix(b"user.") {
        (0, short)
    } else if let Some(short) = name.strip_prefix(b"trusted.") {
        (flags::ROOT, short)
    } else if let Some(short) = name.strip_prefix(b"security.") {
        (flags::SECURE, short)
    } else {
        return Err(unsupported(
            "supported attribute namespaces are user, trusted and security",
        ));
    };
    if short.is_empty() || name.len() > 255 || name.contains(&0) {
        return Err(unsupported(
            "attribute names must contain 1..255 non-NUL bytes including the namespace",
        ));
    }
    Ok((namespace, short))
}

fn align4(n: usize) -> usize {
    n.div_ceil(4) * 4
}

// A bmbt root's pointer array begins after its maximum key capacity,
// not its current record count. Resize both arrays when adding a fork.
fn resized_data_root(fs: &Filesystem, inode: &Inode, raw: &[u8]) -> Result<Vec<u8>> {
    fs.data_extents(inode, raw)?;
    let (start, end) = inode.data_fork_range(raw.len());
    let old = &raw[start..end];
    let count = usize::from(be16(old, 2));
    let size = (4 + count * 16).div_ceil(8) * 8;
    let mut root = vec![0; size];
    let old_pointers = 4 + (old.len() - 4) / 16 * 8;
    let new_pointers = 4 + (size - 4) / 16 * 8;
    root[..4 + count * 8].copy_from_slice(&old[..4 + count * 8]);
    root[new_pointers..new_pointers + count * 8]
        .copy_from_slice(&old[old_pointers..old_pointers + count * 8]);
    Ok(root)
}

struct Entry<'a> {
    namespace: u8,
    name: &'a [u8],
    value: &'a [u8],
    hash: u32,
    local: bool,
    record_size: usize,
    remote: u32,
}

enum Block {
    Leaf(Vec<usize>),
    Node { children: Vec<usize>, level: u16 },
}

/// Hash tree topology and remote ranges, independent of physical allocation.
struct Layout<'a> {
    entries: Vec<Entry<'a>>,
    blocks: Vec<Block>,
    total: u32,
}

/// The hash a parent pointer is filed under (#488), the kernel's
/// `xfs_parent_hashval`: the hash its name has as a directory entry, case
/// folded on a volume that folds names, mixed with both halves of the
/// directory's inode number, so the same name in two directories files
/// apart. `value` is the pointer's record: that inode number, big-endian,
/// then the directory's generation. The pinned `xfs_repair -n` recomputes
/// it for every entry (`tests/parent_exchrange_oracle.rs`).
fn parent_hash(case_insensitive: bool, name: &[u8], value: &[u8]) -> Result<u32> {
    if value.len() != 12 {
        return Err(unsupported(&format!(
            "a parent pointer's value is twelve bytes, not {}",
            value.len()
        )));
    }
    let parent = be64(value, 0);
    Ok(crate::dir_block::hash_folded(case_insensitive, name)
        ^ (parent >> 32) as u32
        ^ parent as u32)
}

impl<'a> Layout<'a> {
    /// `case_insensitive` is whether the volume folds the case of
    /// directory names, which a parent pointer's hash follows.
    fn new(attrs: &'a [Xattr], bs: usize, case_insensitive: bool) -> Result<Self> {
        let mut entries = Vec::with_capacity(attrs.len());
        for attr in attrs {
            let (namespace, name) = name_parts(&attr.name)?;
            let parent = namespace == flags::PARENT;
            let hash = if parent {
                parent_hash(case_insensitive, name, &attr.value)?
            } else {
                hashname(name)
            };
            let local_size = align4(3 + name.len() + attr.value.len());
            let local = local_size < bs / 2 - 16;
            // The kernel never stores a parent pointer's value remotely,
            // and twelve bytes beside a 255-byte name always fit a leaf.
            if parent && !local {
                return Err(unsupported("a parent pointer is always stored in its leaf"));
            }
            entries.push(Entry {
                namespace,
                name,
                value: &attr.value,
                hash,
                local,
                record_size: if local {
                    local_size
                } else {
                    // The remote name starts at byte nine, but its record
                    // reserves the C format's twelve-byte minimum header.
                    align4(11 + name.len())
                },
                remote: 0,
            });
        }
        entries.sort_by_key(|e| (e.hash, e.namespace, e.name));
        let mut leaves: Vec<Block> = Vec::new();
        let mut indices = Vec::new();
        let mut used = 80;
        let mut at = 0;
        while at < entries.len() {
            let end = at + entries[at..].partition_point(|e| e.hash == entries[at].hash);
            let mut need: usize = entries[at..end].iter().map(|e| 8 + e.record_size).sum();
            // Keep a collision group in one leaf. Namespace prefixes are
            // not hashed, so three otherwise identical names can exhaust
            // a leaf with values individually below the local limit.
            if need > bs - 80 {
                for entry in &mut entries[at..end] {
                    if !entry.value.is_empty() && entry.namespace != flags::PARENT {
                        entry.local = false;
                        entry.record_size = align4(11 + entry.name.len());
                    }
                }
                need = entries[at..end].iter().map(|e| 8 + e.record_size).sum();
                if need > bs - 80 {
                    return Err(unsupported(
                        "attribute hash collision group exceeds one leaf",
                    ));
                }
            }
            if used + need > bs {
                leaves.push(Block::Leaf(std::mem::take(&mut indices)));
                used = 80;
            }
            indices.extend(at..end);
            used += need;
            at = end;
        }
        leaves.push(Block::Leaf(indices));
        let mut blocks = if leaves.len() == 1 {
            leaves
        } else {
            let mut blocks = vec![Block::Node {
                children: Vec::new(),
                level: 0,
            }];
            blocks.extend(leaves);
            let capacity = (bs - 64) / 8;
            let mut children: Vec<_> = (1..blocks.len()).collect();
            let mut level = 1;
            while children.len() > capacity {
                let mut parents = Vec::new();
                for chunk in children.chunks(capacity) {
                    parents.push(blocks.len());
                    blocks.push(Block::Node {
                        children: chunk.to_vec(),
                        level,
                    });
                }
                children = parents;
                level += 1;
                if usize::from(level) > attr::XFS_DA_NODE_MAXDEPTH as usize {
                    return Err(unsupported(
                        "attribute hash tree exceeds the supported depth",
                    ));
                }
            }
            blocks[0] = Block::Node { children, level };
            blocks
        };
        // Keep this bound before allocating: one packed map record is enough.
        let mut total =
            u32::try_from(blocks.len()).map_err(|_| unsupported("attribute fork too large"))?;
        for entry in &mut entries {
            if !entry.local {
                entry.remote = total;
                total = total
                    .checked_add(attr::rmt_blocks(entry.value.len() as u32, bs, true) as u32)
                    .ok_or_else(|| unsupported("attribute fork too large"))?;
            }
        }
        Extent {
            startoff: 0,
            startblock: 0,
            blockcount: u64::from(total),
            unwritten: false,
        }
        .to_bytes()?;
        Ok(Self {
            entries,
            blocks: std::mem::take(&mut blocks),
            total,
        })
    }

    fn highest_hash(&self, block: usize) -> u32 {
        match &self.blocks[block] {
            Block::Leaf(entries) => self.entries[*entries.last().expect("nonempty leaf")].hash,
            Block::Node { children, .. } => {
                self.highest_hash(*children.last().expect("nonempty node"))
            }
        }
    }

    fn metadata(&self, fs: &Filesystem, ino: u64, start: u64) -> Vec<BufferItem> {
        let bs = fs.sb.blocksize as usize;
        let mut items = Vec::with_capacity(self.blocks.len());
        for (number, block) in self.blocks.iter().enumerate() {
            let mut bytes = vec![0; bs];
            let leaf = matches!(block, Block::Leaf(_));
            let magic = if leaf {
                attr::XFS_ATTR3_LEAF_MAGIC
            } else {
                attr::XFS_DA3_NODE_MAGIC
            };
            bytes[8..10].copy_from_slice(&magic.to_be_bytes());
            let disk_block = fs.block_offset(start + number as u64) / 512;
            bytes[16..24].copy_from_slice(&disk_block.to_be_bytes());
            bytes[32..48].copy_from_slice(&fs.sb.meta_uuid);
            bytes[48..56].copy_from_slice(&ino.to_be_bytes());
            // Blocks of the same level form a sibling chain. The root has none.
            let same_level = |candidate: &Block| match (block, candidate) {
                (Block::Leaf(_), Block::Leaf(_)) => true,
                (Block::Node { level: a, .. }, Block::Node { level: b, .. }) => a == b,
                _ => false,
            };
            let previous = (0..number)
                .rev()
                .find(|&i| same_level(&self.blocks[i]))
                .unwrap_or(0);
            let next = (number + 1..self.blocks.len())
                .find(|&i| same_level(&self.blocks[i]))
                .unwrap_or(0);
            bytes[0..4].copy_from_slice(&(next as u32).to_be_bytes());
            bytes[4..8].copy_from_slice(&(previous as u32).to_be_bytes());
            match block {
                Block::Leaf(indices) => {
                    bytes[56..58].copy_from_slice(&(indices.len() as u16).to_be_bytes());
                    let mut first = bs;
                    for (i, &entry) in indices.iter().enumerate() {
                        let entry = &self.entries[entry];
                        first -= entry.record_size;
                        let index = 80 + i * 8;
                        bytes[index..index + 4].copy_from_slice(&entry.hash.to_be_bytes());
                        bytes[index + 4..index + 6].copy_from_slice(&(first as u16).to_be_bytes());
                        bytes[index + 6] =
                            entry.namespace | if entry.local { flags::LOCAL } else { 0 };
                        let name_at = if entry.local {
                            bytes[first..first + 2]
                                .copy_from_slice(&(entry.value.len() as u16).to_be_bytes());
                            bytes[first + 2] = entry.name.len() as u8;
                            first + 3
                        } else {
                            bytes[first..first + 4].copy_from_slice(&entry.remote.to_be_bytes());
                            bytes[first + 4..first + 8]
                                .copy_from_slice(&(entry.value.len() as u32).to_be_bytes());
                            bytes[first + 8] = entry.name.len() as u8;
                            first + 9
                        };
                        bytes[name_at..name_at + entry.name.len()].copy_from_slice(entry.name);
                        if entry.local {
                            let value_at = name_at + entry.name.len();
                            bytes[value_at..value_at + entry.value.len()]
                                .copy_from_slice(entry.value);
                        }
                    }
                    bytes[58..60].copy_from_slice(&((bs - first) as u16).to_be_bytes());
                    // 64KiB uses zero to represent the end of the block.
                    bytes[60..62].copy_from_slice(&(first as u16).to_be_bytes());
                    let free_base = 80 + indices.len() * 8;
                    bytes[64..66].copy_from_slice(&(free_base as u16).to_be_bytes());
                    bytes[66..68].copy_from_slice(&((first - free_base) as u16).to_be_bytes());
                }
                Block::Node { children, level } => {
                    bytes[56..58].copy_from_slice(&(children.len() as u16).to_be_bytes());
                    bytes[58..60].copy_from_slice(&level.to_be_bytes());
                    for (i, &child) in children.iter().enumerate() {
                        let at = 64 + i * 8;
                        bytes[at..at + 4].copy_from_slice(&self.highest_hash(child).to_be_bytes());
                        bytes[at + 4..at + 8].copy_from_slice(&(child as u32).to_be_bytes());
                    }
                }
            }
            let mut item = BufferItem::new(
                disk_block,
                bytes,
                if leaf { BLFT_ATTR_LEAF } else { BLFT_DA_NODE },
                0,
            );
            item.mark(0, bs);
            items.push(item);
        }
        items
    }

    /// Each remote value's blocks as they go to the device, with their byte
    /// addresses, for a fork whose blocks start at `start`.
    fn remote_blocks(&self, fs: &Filesystem, ino: u64, start: u64) -> Vec<(u64, Vec<u8>)> {
        let bs = fs.sb.blocksize as usize;
        let mut blocks = Vec::new();
        for entry in self.entries.iter().filter(|e| !e.local) {
            for (n, payload) in entry.value.chunks(bs - 56).enumerate() {
                let mut bytes = vec![0; bs];
                let address = fs.block_offset(start + u64::from(entry.remote) + n as u64);
                bytes[0..4].copy_from_slice(&attr::XFS_ATTR3_RMT_MAGIC.to_be_bytes());
                bytes[4..8].copy_from_slice(&((n * (bs - 56)) as u32).to_be_bytes());
                bytes[8..12].copy_from_slice(&(payload.len() as u32).to_be_bytes());
                bytes[16..32].copy_from_slice(&fs.sb.meta_uuid);
                bytes[32..40].copy_from_slice(&ino.to_be_bytes());
                bytes[40..48].copy_from_slice(&(address / 512).to_be_bytes());
                bytes[48..56].copy_from_slice(&u64::MAX.to_be_bytes());
                bytes[56..56 + payload.len()].copy_from_slice(payload);
                let crc = crate::superblock::crc32c_with_zeroed_crc(&bytes, 12);
                bytes[12..16].copy_from_slice(&crc.to_le_bytes());
                blocks.push((address, bytes));
            }
        }
        blocks
    }
}

/// Put remote value blocks on the device, ahead of the record that maps
/// them: a remote value is not logged.
fn write_remote(fs: &Filesystem, blocks: &[(u64, Vec<u8>)]) -> Result<()> {
    let device = fs.writable_device()?;
    for (address, bytes) in blocks {
        device.write_at(*address, bytes)?;
    }
    device.flush()?;
    Ok(())
}

/// The one extent record of a rebuilt fork: `total` blocks from `start`.
fn extent_record(start: u64, total: u32) -> Result<Vec<u8>> {
    Ok(Extent {
        startoff: 0,
        startblock: start,
        blockcount: u64::from(total),
        unwritten: false,
    }
    .to_bytes()?
    .to_vec())
}

fn shortform(attrs: &[Xattr], capacity: usize) -> Result<Option<Vec<u8>>> {
    if attrs.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if attrs.len() > 255 {
        return Ok(None);
    }
    let mut bytes = vec![0; 4];
    bytes[2] = attrs.len() as u8;
    for attr in attrs {
        let (namespace, name) = name_parts(&attr.name)?;
        if attr.value.len() > 255 || bytes.len() + 3 + name.len() + attr.value.len() > capacity {
            return Ok(None);
        }
        bytes.extend_from_slice(&[name.len() as u8, attr.value.len() as u8, namespace]);
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&attr.value);
    }
    let len = bytes.len() as u16;
    bytes[0..2].copy_from_slice(&len.to_be_bytes());
    Ok(Some(bytes))
}

impl Filesystem {
    /// Set an attribute in the user, trusted or security namespace.
    ///
    /// Values may contain 0..=65536 bytes. Names include the namespace and
    /// contain at most 255 non-NUL bytes. Returns the transaction's LSN.
    /// ACL policy names are reserved; changing ACLs also requires updating
    /// the inode's mode and is not a generic attribute operation.
    ///
    /// # Errors
    /// Read-only mounts, v4 metadata, invalid names/values, and unsupported
    /// allocation layouts are refused before publishing an inode change.
    pub fn set_xattr(&self, ino: u64, name: &[u8], value: &[u8], mode: XattrMode) -> Result<u64> {
        self.change_xattr(ino, name, Some((value, mode)))
    }

    /// Remove a stored attribute, returning its transaction's LSN.
    /// Returns [`Error::NotFound`] when the attribute does not exist.
    pub fn remove_xattr(&self, ino: u64, name: &[u8]) -> Result<u64> {
        self.change_xattr(ino, name, None)
    }

    fn change_xattr(
        &self,
        ino: u64,
        name: &[u8],
        change: Option<(&[u8], XattrMode)>,
    ) -> Result<u64> {
        if matches!(name, b"trusted.SGI_ACL_FILE" | b"trusted.SGI_ACL_DEFAULT") {
            return Err(unsupported("ACL attributes require an ACL operation"));
        }
        // Parent pointers follow the directory entries; no caller sets one.
        if name.starts_with(crate::attr::PARENT_PREFIX) {
            return Err(unsupported(
                "supported attribute namespaces are user, trusted and security",
            ));
        }
        self.write_xattr(ino, name, change, None)
    }

    /// Change one attribute, and with it the inode's permission bits when
    /// `permissions` is given, in one record (#390). The ACL operations
    /// come through here, because an access ACL and the mode it implies
    /// must not be written apart.
    pub(crate) fn write_xattr(
        &self,
        ino: u64,
        name: &[u8],
        change: Option<(&[u8], XattrMode)>,
        permissions: Option<u16>,
    ) -> Result<u64> {
        self.writable_device()?;
        if !self.sb.is_v5() {
            return Err(unsupported("attribute writes require v5 metadata"));
        }
        name_parts(name)?;
        if change.is_some_and(|(value, _)| value.len() > attr::XFS_ATTR_VALUE_MAX as usize) {
            return Err(unsupported("attribute values exceed 65536 bytes"));
        }
        let (inode, mut raw) = self.read_inode_raw(ino)?;
        let old_map = self.attribute_map(&inode, &raw)?;
        self.validate_attribute_fork(&inode, &raw, &old_map, false)?;
        let mut attrs = self.stored_xattrs(&inode, &raw)?;
        let existing = attrs.iter().position(|a| a.name == name);
        match (change, existing) {
            (Some((_, XattrMode::Create)), Some(_)) => return Err(Error::AlreadyExists),
            (Some((_, XattrMode::Replace)), None) | (None, None) => return Err(Error::NotFound),
            _ => {}
        }
        if let Some(index) = existing {
            attrs.remove(index);
        }
        if let Some((value, _)) = change {
            attrs.push(Xattr {
                name: name.to_vec(),
                value: value.to_vec(),
            });
        }
        let data_root = if inode.format == Format::Btree {
            Some(resized_data_root(self, &inode, &raw)?)
        } else {
            None
        };
        let data_required = match inode.format {
            Format::Local => {
                usize::try_from(inode.size).map_err(|_| unsupported("data fork too large"))?
            }
            Format::Extents => usize::try_from(inode.nextents)
                .map_err(|_| unsupported("data fork too large"))?
                .checked_mul(16)
                .ok_or_else(|| unsupported("data fork too large"))?,
            Format::Dev => 4,
            Format::Btree => data_root.as_ref().expect("data root").len(),
            _ => return Err(unsupported("unsupported inode data fork format")),
        }
        .max(8)
        .div_ceil(8)
            * 8;
        // WHERE THE ATTRIBUTE FORK GOES is the kernel's
        // `xfs_attr_shortform_bytesfit`: as far right as it fits, so the data
        // fork keeps every byte it can grow into, and never closer than the
        // room a small data-fork B+tree root needs (three pointers, 52 bytes,
        // rounded to 56). Placed straight after what the data fork uses, a
        // short-form directory that gained an attribute had no room left to
        // become an extent list (#390). A B+tree data fork keeps the root it
        // has, whose pointer offsets follow its size.
        // A device inode's attribute fork starts straight after its eight
        // bytes of device number: the kernel's verifier requires exactly
        // that offset (`xfs_dinode_verify_forkoff`), with no room kept for
        // a B+tree root it can never have.
        let fixed = matches!(inode.format, Format::Btree | Format::Dev);
        let min_data = if fixed {
            data_required
        } else {
            data_required.max(56)
        };
        let start = XFS_DINODE_V3_SIZE
            .checked_add(min_data)
            .filter(|&start| start + 16 <= raw.len())
            .ok_or_else(|| unsupported("no space for an attribute map beside the data fork"))?;
        let inline = shortform(&attrs, raw.len() - start)?;
        let layout = if inline.is_none() {
            Some(Layout::new(
                &attrs,
                self.sb.blocksize as usize,
                self.sb.has_case_insensitive_dirs(),
            )?)
        } else {
            None
        };
        // Flush earlier overlays before any formerly freed blocks can become
        // remote payload blocks. A later overlay push must not overwrite them.
        self.sync()?;
        let mut allocations = Allocations::new();
        let mut metadata = Vec::new();
        let mut remote_start = None;
        let fork = if let Some(inline) = inline {
            inline
        } else {
            let layout = layout.as_ref().expect("external layout");
            let location =
                self.place_attribute_blocks(&mut allocations, ino, layout.total, false)?;
            metadata = layout.metadata(self, ino, location);
            remote_start = Some(location);
            extent_record(location, layout.total)?
        };
        let old_blocks: u64 = old_map.iter().map(|e| e.blockcount).sum();
        let cancels = self.release_attribute_blocks(&mut allocations, ino, &old_map)?;
        let mut items = allocations.into_items()?;
        items.extend(metadata);
        let litino = raw.len() - XFS_DINODE_V3_SIZE;
        let forkoff = if fixed || fork.is_empty() {
            data_required
        } else {
            let offset = (litino - fork.len()) / 8 * 8;
            // The attribute fork keeps room for a root of two pointers.
            let max = (litino - 36) / 8 * 8;
            offset.min(max).max(min_data)
        };
        let start = XFS_DINODE_V3_SIZE + forkoff;
        if start + fork.len() > raw.len() {
            return Err(unsupported(
                "no space for an attribute map beside the data fork",
            ));
        }
        raw[XFS_DINODE_V3_SIZE + data_required..].fill(0);
        if let Some(root) = &data_root {
            raw[XFS_DINODE_V3_SIZE..start].copy_from_slice(root);
        }
        raw[start..start + fork.len()].copy_from_slice(&fork);
        raw[82] = (forkoff / 8) as u8;
        let count = u16::from(layout.is_some());
        raw[83] = if attrs.is_empty() || layout.is_some() {
            Format::Extents as u8
        } else {
            Format::Local as u8
        };
        crate::inode::set_attr_extent_count(&mut raw, count);
        let nblocks = inode
            .nblocks
            .checked_sub(old_blocks)
            .and_then(|n| n.checked_add(layout.as_ref().map_or(0, |l| u64::from(l.total))))
            .ok_or_else(|| {
                Error::BadSuperblock("attribute blocks exceed inode block count".into())
            })?;
        raw[64..72].copy_from_slice(&nblocks.to_be_bytes());
        if let Some(bits) = permissions {
            let mode = (be16(&raw, 2) & !0o7777) | (bits & 0o7777);
            raw[2..4].copy_from_slice(&mode.to_be_bytes());
        }
        // The attribute fork's blocks are the inode's, so its owners' quota
        // is charged for what it gains and credited for what it gives back,
        // and a hard limit refuses before anything is written.
        let quota_items = if nblocks == inode.nblocks {
            Vec::new()
        } else {
            crate::quota::accounting_items(
                self,
                &[crate::quota::QuotaChange {
                    uid: inode.uid,
                    gid: inode.gid,
                    project_id: crate::quota::project_id(&raw),
                    blocks_fs: nblocks as i64 - inode.nblocks as i64,
                    inodes: 0,
                }],
            )?
        };
        stamp_change(&mut raw, crate::create::clock_now(), Changed::Status);
        let changecount = be64(&raw, 104).wrapping_add(1);
        raw[104..112].copy_from_slice(&changecount.to_be_bytes());
        let core = log_dinode_from_disk(&raw).map_err(unsupported)?;
        let buffer =
            InodeBuffer::containing(self.inode_offset(ino)?, self.sb.inode_cluster_bytes());
        let fields = XFS_ILOG_CORE
            | if data_root.is_some() {
                XFS_ILOG_DBROOT
            } else {
                0
            }
            | if fork.is_empty() {
                0
            } else if layout.is_some() {
                XFS_ILOG_AEXT
            } else {
                XFS_ILOG_ADATA
            };
        let mut format = inode_log_format(ino, fields, &buffer);
        if !fork.is_empty() {
            format[ilf::ASIZE..ilf::ASIZE + 2].copy_from_slice(&(fork.len() as u16).to_le_bytes());
        }
        let logged_data_root = data_root
            .as_ref()
            .map(|root| crate::bmbt::inode_root_to_log(root, &self.sb, ino))
            .transpose()?;
        if let Some(root) = &logged_data_root {
            format[ilf::DSIZE..ilf::DSIZE + 2].copy_from_slice(&(root.len() as u16).to_le_bytes());
        }
        let inode_ops = 2 + usize::from(data_root.is_some()) + usize::from(!fork.is_empty());
        format[ilf::SIZE..ilf::SIZE + 2].copy_from_slice(&(inode_ops as u16).to_le_bytes());
        let item_ops = items
            .iter()
            .chain(&cancels)
            .map(BufferItem::op_count)
            .sum::<usize>()
            + quota_items.iter().map(|i| i.op_count()).sum::<usize>()
            + inode_ops;
        // All fallible preparation precedes the ordered remote writes.
        let remote = || -> Result<()> {
            if let Some(location) = remote_start {
                let layout = layout.as_ref().expect("external layout");
                write_remote(self, &layout.remote_blocks(self, ino, location))?;
            }
            Ok(())
        };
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
            for item in items.iter().chain(&cancels) {
                ops.extend(item.ops());
            }
            for item in &quota_items {
                ops.extend(item.ops());
            }
            ops.push(Op {
                flags: 0,
                data: format,
            });
            ops.push(Op {
                flags: 0,
                data: core,
            });
            if let Some(root) = logged_data_root {
                ops.push(Op {
                    flags: 0,
                    data: root,
                });
            }
            if !fork.is_empty() {
                let mut logged = fork;
                logged.resize(align4(logged.len()), 0);
                ops.push(Op {
                    flags: 0,
                    data: logged,
                });
            }
            ops.push(Op {
                flags: XLOG_COMMIT_TRANS,
                data: Vec::new(),
            });
            ops
        })?;
        self.logged_buffers(&items);
        for item in &quota_items {
            item.apply_overlay(self)?;
        }
        self.logged_inode(ino, &raw, &[])?;
        Ok(lsn)
    }

    /// Where a rebuilt attribute fork's `total` blocks go: one free run,
    /// in the inode's own group first, then each other group in turn.
    /// With `settled`, only a run free before the record began (#501),
    /// for a fork whose remote values go to the device ahead of it.
    fn place_attribute_blocks<'a>(
        &'a self,
        allocations: &mut Allocations<'a>,
        ino: u64,
        total: u32,
        settled: bool,
    ) -> Result<u64> {
        let preferred = self.sb.split_ino(ino).0;
        for attempt in 0..self.sb.agcount {
            let agno = (preferred + attempt) % self.sb.agcount;
            let group = allocations.group(&self.sb, self.device(), agno)?;
            let owner = ino as i64;
            let taken = if settled {
                group.take_settled(total, owner, crate::rmap::OFF_ATTR_FORK)
            } else {
                group.take(total, owner, crate::rmap::OFF_ATTR_FORK)
            };
            match taken {
                Ok(block) => return Ok((u64::from(agno) << self.sb.agblklog) | u64::from(block)),
                Err(Error::UnsupportedFeature(message))
                    if message.contains("has no single free run") =>
                {
                    continue
                }
                Err(error) => return Err(error),
            }
        }
        Err(unsupported(
            "no allocation group has a contiguous run for the attribute fork",
        ))
    }

    /// Give an attribute fork's old blocks back to free space and take
    /// them out of the reverse map. Returns a cancellation for each block,
    /// so recovery replays no earlier record's image of one over what the
    /// block holds next.
    fn release_attribute_blocks<'a>(
        &'a self,
        allocations: &mut Allocations<'a>,
        ino: u64,
        old_map: &[Extent],
    ) -> Result<Vec<BufferItem>> {
        let mut cancels = Vec::new();
        for extent in old_map {
            let (agno, agblock) = split_fsblock(&self.sb, extent.startblock);
            let group = allocations.group(&self.sb, self.device(), agno)?;
            group.forget_rmap(crate::rmap::Rmap {
                startblock: agblock,
                blockcount: extent.blockcount as u32,
                owner: ino as i64,
                offset: extent.startoff | crate::rmap::OFF_ATTR_FORK,
            })?;
            group.give_back(FreeExtent {
                startblock: agblock,
                blockcount: extent.blockcount as u32,
            })?;
            // Cancel individual blocks: earlier metadata items name one block,
            // and the recovery cancellation table matches addresses and lengths.
            for n in 0..extent.blockcount {
                cancels.push(BufferItem::cancel(
                    self.block_offset(extent.startblock + n) / 512,
                    self.sb.blocksize / 512,
                ));
            }
        }
        Ok(cancels)
    }

    /// Give back every block the attribute fork of `inode`, which is being
    /// freed, holds (#495): its leaf, node and remote-value blocks, and the
    /// blocks of the B+tree that maps them when the fork is one. Each goes
    /// back to free space and out of the reverse map, and a cancellation
    /// for each is returned, as `xfs_attr_inactive` invalidates them.
    ///
    /// A fork with no blocks of its own, short form or none, gives back
    /// nothing. The fork's entries are not read: an inode being freed keeps
    /// none of them. Its owners' quota and its block count are the caller's,
    /// which credit everything the inode held at once.
    ///
    /// Call this only once every block the record takes has been taken. A
    /// block freed here and handed out again in the same record would be
    /// cancelled in that record, and recovery would not replay what it
    /// newly holds.
    pub(crate) fn release_freed_attribute_fork<'a>(
        &'a self,
        allocations: &mut Allocations<'a>,
        inode: &Inode,
        raw: &[u8],
    ) -> Result<Vec<BufferItem>> {
        let map = self.attribute_map(inode, raw)?;
        self.release_attribute_blocks(allocations, inode.ino, &map)
    }

    fn attribute_map(&self, inode: &Inode, raw: &[u8]) -> Result<Vec<Extent>> {
        let Some((start, end)) = inode.attr_fork_range(raw.len()) else {
            return Ok(Vec::new());
        };
        let fork = &raw[start..end];
        let (mut extents, mut blocks) = match inode.aformat {
            Format::Local => return Ok(Vec::new()),
            Format::Extents => (
                extent::parse_list(fork, u64::from(inode.anextents))?,
                Vec::new(),
            ),
            Format::Btree => crate::bmbt::walk_with_blocks(
                fork,
                u64::from(inode.anextents),
                &self.sb,
                inode.ino,
                |block| self.read_fsblock(block),
            )?,
            _ => return Err(unsupported("unsupported attribute fork format")),
        };
        self.check_extents_in_bounds(inode.ino, &extents)?;
        if extents.iter().any(|e| e.unwritten) {
            return Err(unsupported("unwritten attribute extent"));
        }
        blocks.sort_unstable();
        for block in blocks {
            if let Some(last) = extents.last_mut().filter(|e| {
                e.startoff == crate::rmap::OFF_BMBT_BLOCK
                    && e.startblock + e.blockcount == block
                    && split_fsblock(&self.sb, e.startblock).0 == split_fsblock(&self.sb, block).0
            }) {
                last.blockcount += 1;
            } else {
                extents.push(Extent {
                    startoff: crate::rmap::OFF_BMBT_BLOCK,
                    startblock: block,
                    blockcount: 1,
                    unwritten: false,
                });
            }
        }
        Ok(extents)
    }

    /// Refuse a fork this writer would not rebuild faithfully: a block
    /// whose checksum or identity is wrong, and an entry in a namespace it
    /// does not know or left incomplete, which a rebuild would drop. A
    /// parent pointer is one it knows only when `parents` is set (#488),
    /// for the namespace changes that keep them.
    fn validate_attribute_fork(
        &self,
        inode: &Inode,
        raw: &[u8],
        extents: &[Extent],
        parents: bool,
    ) -> Result<()> {
        let Some((start, end)) = inode.attr_fork_range(raw.len()) else {
            return Ok(());
        };
        let known = |namespace: u8| {
            namespace & !(flags::ROOT | flags::SECURE) == 0
                || (parents && namespace == flags::PARENT)
        };
        if inode.aformat == Format::Local {
            let fork = &raw[start..end];
            let mut at = 4;
            for _ in 0..usize::from(
                *fork
                    .get(2)
                    .ok_or_else(|| unsupported("short attribute header"))?,
            ) {
                let header = fork
                    .get(at..at + 3)
                    .ok_or_else(|| unsupported("short attribute entry"))?;
                if !known(header[2]) {
                    return Err(unsupported("unrecognized or incomplete stored attribute"));
                }
                at += 3 + usize::from(header[0]) + usize::from(header[1]);
            }
        }
        for extent in extents
            .iter()
            .filter(|e| e.startoff != crate::rmap::OFF_BMBT_BLOCK)
        {
            for n in 0..extent.blockcount {
                let physical = extent.startblock + n;
                let block = self.read_fsblock(physical)?;
                let remote = be32(&block, 0) == attr::XFS_ATTR3_RMT_MAGIC;
                let magic = be16(&block, 8);
                self.verify_attr_block(inode.ino, physical, &block)?;
                if !remote && magic == attr::XFS_ATTR3_LEAF_MAGIC {
                    let count = usize::from(be16(&block, 56));
                    if 80 + count * 8 > block.len() {
                        return Err(unsupported("attribute leaf entries exceed their block"));
                    }
                    for entry in block[80..80 + count * 8].chunks_exact(8) {
                        if !known(entry[6] & !flags::LOCAL) {
                            return Err(unsupported("unrecognized or incomplete stored attribute"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Where a short-form attribute fork of `fork_len` bytes goes in an
/// inode's literal area of `litino` bytes, beside a data fork that needs
/// `data_required` bytes: as far right as it fits, never closer than the
/// 56 bytes a small data-fork B+tree root needs, and leaving the 36 an
/// attribute B+tree root needs (`xfs_attr_shortform_bytesfit`, the rule
/// [`Filesystem::set_xattr`] places a fork by). The byte offset into the
/// literal area, or `None` when the two forks do not fit (#373).
pub(crate) fn shortform_forkoff(
    litino: usize,
    data_required: usize,
    fork_len: usize,
) -> Option<usize> {
    let data_required = data_required.max(8).div_ceil(8) * 8;
    let min_data = data_required.max(56);
    let offset = litino.checked_sub(fork_len)? / 8 * 8;
    let max = litino.checked_sub(36)? / 8 * 8;
    let forkoff = offset.min(max).max(min_data);
    (forkoff + fork_len <= litino).then_some(forkoff)
}

/// The short-form attribute fork of a new inode on a volume with parent
/// pointers (#373): its one parent pointer, naming `name` in directory
/// `parent`, whose generation is `generation`.
pub(crate) fn parent_fork(name: &[u8], parent: u64, generation: u32) -> Result<Vec<u8>> {
    let mut value = parent.to_be_bytes().to_vec();
    value.extend_from_slice(&generation.to_be_bytes());
    let mut internal = crate::attr::PARENT_PREFIX.to_vec();
    internal.extend_from_slice(name);
    shortform(
        &[Xattr {
            name: internal,
            value,
        }],
        usize::MAX,
    )?
    .ok_or_else(|| unsupported("a parent pointer does not fit a short-form attribute fork"))
}

/// A parent pointer to take out of an inode's attribute fork, or to put in
/// (#373): the directory entry's name, the directory, and for one put in,
/// the directory's generation.
pub(crate) enum ParentChange<'a> {
    Remove {
        name: &'a [u8],
        parent: u64,
    },
    Add {
        name: &'a [u8],
        parent: u64,
        generation: u32,
    },
}

/// An inode's attribute fork rebuilt around its changed parent pointers
/// (#373, #488), prepared against a record's allocations and not yet
/// written.
///
/// A fork that fits short form is logged as `ADATA`, inside the inode item.
/// One past it is rebuilt in fresh blocks the way an attribute write
/// rebuilds one -- a leaf, or a node over leaves, holding every attribute
/// the fork had, each parent pointer filed under its own hash -- and the
/// inode item logs the fork's one extent record as `AEXT`, beside each new
/// block logged whole. A value stored in blocks of its own is not logged:
/// [`ParentFork::write_remote`] puts it on the device before the record
/// commits, in blocks that were free before the record began (#501).
pub(crate) struct ParentFork {
    /// The whole inode: the caller's core and data fork, and the new
    /// attribute fork with its offset, format, extent count and the block
    /// count that goes with it.
    pub(crate) core: Vec<u8>,
    /// The attribute fork as the inode item logs it; empty for none.
    pub(crate) fork: Vec<u8>,
    /// `XFS_ILOG_ADATA` or `XFS_ILOG_AEXT` for `fork`, 0 when it is empty.
    pub(crate) fields: u32,
    /// The owners' quota change for the blocks the fork took or gave back.
    pub(crate) quota: Option<crate::quota::QuotaChange>,
    /// The new fork's leaf and node blocks.
    items: Vec<BufferItem>,
    /// The new fork's remote value blocks, with their byte addresses.
    remote: Vec<(u64, Vec<u8>)>,
    /// A cancellation for each of the old fork's blocks, once released.
    cancels: Vec<BufferItem>,
    ino: u64,
    old_map: Vec<Extent>,
}

impl ParentFork {
    /// Give the old fork's blocks back. A record calls this only once every
    /// fork it rebuilds has taken its new blocks: a block freed here and
    /// handed out again in the same record would be cancelled in that
    /// record, and recovery would not replay what it newly holds.
    pub(crate) fn release<'a>(
        &mut self,
        fs: &'a Filesystem,
        allocations: &mut Allocations<'a>,
    ) -> Result<()> {
        let old = std::mem::take(&mut self.old_map);
        self.cancels = fs.release_attribute_blocks(allocations, self.ino, &old)?;
        Ok(())
    }

    /// How many operations [`ParentFork::buffer_ops`] adds to a record.
    pub(crate) fn buffer_op_count(&self) -> usize {
        self.items
            .iter()
            .chain(&self.cancels)
            .map(BufferItem::op_count)
            .sum()
    }

    /// The new blocks, then the old blocks' cancellations.
    pub(crate) fn buffer_ops(&self) -> Vec<Op> {
        self.items
            .iter()
            .chain(&self.cancels)
            .flat_map(BufferItem::ops)
            .collect()
    }

    /// The new blocks, for the overlay once the record is written.
    pub(crate) fn buffers(&self) -> &[BufferItem] {
        &self.items
    }

    /// Put the new fork's remote values on the device (#501). A record
    /// calls this after everything that can refuse it and before it
    /// commits, since a remote value is not logged and has to be in place
    /// when the record that maps it is. Earlier records' buffers are
    /// pushed first, so that none is written home over a value afterwards.
    /// The blocks were free before the record began, so one that never
    /// commits has overwritten nothing anyone reads.
    pub(crate) fn write_remote(&self, fs: &Filesystem) -> Result<()> {
        if self.remote.is_empty() {
            return Ok(());
        }
        fs.sync()?;
        write_remote(fs, &self.remote)
    }
}

impl Filesystem {
    /// Inode `raw` with its parent pointers changed (#373): each of
    /// `changes` applied in order to its attribute fork, every other
    /// attribute kept, and the fork placed again as an attribute write
    /// places one. Short form while everything fits it; past it (#488),
    /// rebuilt in blocks taken from `allocations`.
    ///
    /// Nothing is written here. The caller logs [`ParentFork::core`] with
    /// the fork and [`ParentFork::buffer_ops`], calls
    /// [`ParentFork::release`] once every fork of its record has its
    /// blocks, adds [`ParentFork::quota`] to its quota changes, and calls
    /// [`ParentFork::write_remote`] last before it commits.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedFeature`] for a fork holding an entry a rebuild
    /// would not keep, a data fork whose root is laid out by the fork
    /// offset (a B+tree or a device number) with no room behind it for the
    /// attribute fork, a rebuilt fork that finds no single free run -- for
    /// one holding a remote value, no run that was free before the record
    /// began (#501) -- and a parent pointer to remove that the inode does
    /// not have.
    pub(crate) fn with_parent_pointers<'a>(
        &'a self,
        allocations: &mut Allocations<'a>,
        ino: u64,
        raw: &[u8],
        changes: &[ParentChange],
    ) -> Result<ParentFork> {
        // The inode as `raw` has it, data fork included: a caller may have
        // changed the core already (a moved directory's `..`), and its CRC
        // is stamped only when the record is written, so a copy is stamped
        // to be read here.
        let mut probe = raw.to_vec();
        let crc = crate::superblock::crc32c_with_zeroed_crc(&probe, crate::inode::offsets::CRC);
        probe[crate::inode::offsets::CRC..crate::inode::offsets::CRC + 4]
            .copy_from_slice(&crc.to_le_bytes());
        let parsed = Inode::parse(&probe, &self.sb, ino)?;
        let inode = &parsed;
        let old_map = self.attribute_map(inode, raw)?;
        self.validate_attribute_fork(inode, raw, &old_map, true)?;
        let mut attrs = self.stored_xattrs(inode, raw)?;
        for change in changes {
            match change {
                ParentChange::Remove { name, parent } => {
                    let at = attrs
                        .iter()
                        .position(|a| {
                            a.name.strip_prefix(crate::attr::PARENT_PREFIX) == Some(*name)
                                && a.value.get(..8) == Some(&parent.to_be_bytes()[..])
                        })
                        .ok_or_else(|| {
                            unsupported(&format!(
                                "inode {ino} has no parent pointer for {:?} in directory \
                                 {parent}",
                                String::from_utf8_lossy(name)
                            ))
                        })?;
                    attrs.remove(at);
                }
                ParentChange::Add {
                    name,
                    parent,
                    generation,
                } => {
                    let mut internal = crate::attr::PARENT_PREFIX.to_vec();
                    internal.extend_from_slice(name);
                    let mut value = parent.to_be_bytes().to_vec();
                    value.extend_from_slice(&generation.to_be_bytes());
                    attrs.push(Xattr {
                        name: internal,
                        value,
                    });
                }
            }
        }
        let litino = raw.len() - XFS_DINODE_V3_SIZE;
        let current = usize::from(inode.forkoff) * 8;
        let fixed = matches!(inode.format, Format::Btree | Format::Dev);
        let data_required = match inode.format {
            Format::Local => usize::try_from(inode.size).unwrap_or(usize::MAX),
            Format::Extents => usize::try_from(inode.nextents)
                .unwrap_or(usize::MAX)
                .saturating_mul(16),
            _ => 0,
        };
        // Where an attribute fork of `len` bytes goes. A B+tree root or a
        // device number is laid out by the offset, so it stays where it
        // is and the fork must fit behind it; anything else moves as an
        // attribute write moves it.
        let place = |len: usize| {
            if fixed {
                (current != 0 && current + len <= litino).then_some(current)
            } else {
                shortform_forkoff(litino, data_required, len)
            }
        };
        let short = match shortform(&attrs, usize::MAX)? {
            Some(fork) => place(fork.len()).map(|at| (fork, at)),
            None => None,
        };
        // Past short form: the fork rebuilt in blocks, and only its extent
        // record in the inode.
        let mut layout = None;
        let (forkoff, fork_len) = if attrs.is_empty() {
            (0, 0)
        } else if let Some((fork, at)) = &short {
            (*at, fork.len())
        } else {
            layout = Some(Layout::new(
                &attrs,
                self.sb.blocksize as usize,
                self.sb.has_case_insensitive_dirs(),
            )?);
            let record = extent::EXTENT_RECORD_SIZE;
            let at = place(record).ok_or_else(|| {
                unsupported(&format!(
                    "inode {ino}: no room for its attribute fork's extent record beside its \
                     data fork"
                ))
            })?;
            (at, record)
        };
        let data_end = XFS_DINODE_V3_SIZE + data_required.max(8).div_ceil(8) * 8;
        let fork_at = XFS_DINODE_V3_SIZE + forkoff;
        if !attrs.is_empty() && fork_at < data_end.min(raw.len()) && !fixed {
            return Err(unsupported(&format!(
                "inode {ino}: no room for its parent pointers beside its data fork"
            )));
        }
        if fork_at + fork_len > raw.len() {
            return Err(unsupported(&format!(
                "inode {ino}: its attribute fork does not fit in the inode"
            )));
        }

        let mut items = Vec::new();
        let mut remote = Vec::new();
        let mut new_blocks = 0;
        let fork = match (&layout, short) {
            _ if attrs.is_empty() => Vec::new(),
            (Some(layout), _) => {
                // A remote value is not logged: it goes to the device ahead
                // of the record that maps it. This record may already have
                // given blocks back -- a directory laid out again, a
                // replaced inode's data -- that stay live until it commits,
                // and a value written into one of them would overwrite them
                // if it never did. So a fork holding one takes only blocks
                // that were free before the record began (#501).
                let settled = layout.entries.iter().any(|e| !e.local);
                let location =
                    self.place_attribute_blocks(allocations, ino, layout.total, settled)?;
                items = layout.metadata(self, ino, location);
                remote = layout.remote_blocks(self, ino, location);
                new_blocks = u64::from(layout.total);
                extent_record(location, layout.total)?
            }
            (None, Some((fork, _))) => fork,
            (None, None) => unreachable!("a fork is short form or rebuilt in blocks"),
        };
        let old_blocks: u64 = old_map.iter().map(|e| e.blockcount).sum();
        let nblocks = inode
            .nblocks
            .checked_sub(old_blocks)
            .and_then(|n| n.checked_add(new_blocks))
            .ok_or_else(|| {
                Error::BadSuperblock(format!(
                    "inode {ino}: attribute blocks exceed the inode's block count"
                ))
            })?;

        let mut new = raw.to_vec();
        let extents = u16::from(layout.is_some());
        if attrs.is_empty() {
            new[83] = Format::Extents as u8;
            new[82] = 0;
        } else {
            // Behind what the data fork may use, everything is the
            // attribute fork's: cleared, then the fork at its offset.
            new[fork_at..].fill(0);
            new[fork_at..fork_at + fork.len()].copy_from_slice(&fork);
            new[82] = (forkoff / 8) as u8;
            new[83] = if layout.is_some() {
                Format::Extents as u8
            } else {
                Format::Local as u8
            };
        }
        // Where the inode's own flag keeps the count, not the volume's:
        // an inode this driver made carries no NREXT64 flag (#510).
        crate::inode::set_attr_extent_count(&mut new, extents);
        new[64..72].copy_from_slice(&nblocks.to_be_bytes());
        // The attribute fork's blocks are the inode's, so its owners are
        // charged for what it gains and credited for what it gives back.
        let quota = (nblocks != inode.nblocks).then(|| crate::quota::QuotaChange {
            uid: inode.uid,
            gid: inode.gid,
            project_id: crate::quota::project_id(raw),
            blocks_fs: nblocks as i64 - inode.nblocks as i64,
            inodes: 0,
        });
        let fields = if fork.is_empty() {
            0
        } else if layout.is_some() {
            XFS_ILOG_AEXT
        } else {
            XFS_ILOG_ADATA
        };
        Ok(ParentFork {
            core: new,
            fork,
            fields,
            quota,
            items,
            remote,
            cancels: Vec::new(),
            ino,
            old_map,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_core::{BlockDevice, BlockRead};
    use std::collections::BTreeMap;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    #[derive(Default)]
    struct SparseDevice {
        sectors: Mutex<BTreeMap<u64, [u8; 512]>>,
        fail_remote: AtomicBool,
    }

    impl BlockRead for SparseDevice {
        fn size_bytes(&self) -> u64 {
            crate::mkfs::MIN_DEVICE_BYTES
        }

        fn read_at(&self, mut offset: u64, mut bytes: &mut [u8]) -> fs_core::Result<()> {
            assert!(offset + bytes.len() as u64 <= self.size_bytes());
            let sectors = self.sectors.lock().unwrap();
            while !bytes.is_empty() {
                let within = offset as usize % 512;
                let count = bytes.len().min(512 - within);
                if let Some(sector) = sectors.get(&(offset / 512)) {
                    bytes[..count].copy_from_slice(&sector[within..within + count]);
                } else {
                    bytes[..count].fill(0);
                }
                offset += count as u64;
                bytes = &mut bytes[count..];
            }
            Ok(())
        }
    }

    impl BlockDevice for SparseDevice {
        fn is_writable(&self) -> bool {
            true
        }

        fn write_at(&self, mut offset: u64, mut bytes: &[u8]) -> fs_core::Result<()> {
            if bytes.starts_with(&attr::XFS_ATTR3_RMT_MAGIC.to_be_bytes())
                && self.fail_remote.load(Ordering::Relaxed)
            {
                return Err(fs_core::Error::Custom(
                    "injected remote write failure".into(),
                ));
            }
            assert!(offset + bytes.len() as u64 <= self.size_bytes());
            let mut sectors = self.sectors.lock().unwrap();
            while !bytes.is_empty() {
                let within = offset as usize % 512;
                let count = bytes.len().min(512 - within);
                let key = offset / 512;
                if bytes[..count].iter().any(|&b| b != 0) || sectors.contains_key(&key) {
                    sectors.entry(key).or_insert([0; 512])[within..within + count]
                        .copy_from_slice(&bytes[..count]);
                }
                offset += count as u64;
                bytes = &bytes[count..];
            }
            Ok(())
        }
    }

    fn formatted_device(block_size: u32) -> Arc<SparseDevice> {
        let device = Arc::new(SparseDevice::default());
        crate::mkfs::format(
            device.as_ref(),
            &crate::mkfs::Options {
                block_size,
                uuid: Some([0x38; 16]),
                ..Default::default()
            },
        )
        .unwrap();
        device
    }

    #[test]
    fn public_mutations_replay_across_fork_transitions() {
        let device = formatted_device(1024);
        let fs = Filesystem::mount_rw(device.clone()).unwrap();
        let ino = fs.superblock().rootino;
        fs.set_xattr(ino, b"user.keep", b"inline", XattrMode::Create)
            .unwrap();
        assert_eq!(
            fs.set_xattr(ino, b"user.keep", b"wrong", XattrMode::Create),
            Err(Error::AlreadyExists)
        );
        for i in 0..24 {
            fs.set_xattr(
                ino,
                format!("user.entry{i:02}").as_bytes(),
                &[i; 200],
                XattrMode::Set,
            )
            .unwrap();
        }
        fs.set_xattr(ino, b"user.keep", &[0x7b; 65536], XattrMode::Replace)
            .unwrap();
        let replay = Filesystem::mount(device.clone()).unwrap();
        let (inode, raw) = replay.read_inode_raw(ino).unwrap();
        assert_eq!(replay.list_xattrs(&inode, &raw).unwrap().len(), 25);
        assert_eq!(
            replay.get_xattr(&inode, &raw, b"user.keep").unwrap(),
            Some(vec![0x7b; 65536])
        );
        drop(replay);
        for i in 0..24 {
            fs.remove_xattr(ino, format!("user.entry{i:02}").as_bytes())
                .unwrap();
        }
        fs.set_xattr(ino, b"user.keep", b"small again", XattrMode::Replace)
            .unwrap();
        fs.remove_xattr(ino, b"user.keep").unwrap();
        assert_eq!(fs.remove_xattr(ino, b"user.keep"), Err(Error::NotFound));
        fs.sync().unwrap();
        drop(fs);
        let fs = Filesystem::mount(device).unwrap();
        let (inode, raw) = fs.read_inode_raw(ino).unwrap();
        assert!(fs.list_xattrs(&inode, &raw).unwrap().is_empty());
        assert_eq!(inode.nblocks, 0);
    }

    #[test]
    fn failed_remote_write_preserves_the_committed_attribute() {
        let device = formatted_device(4096);
        let fs = Filesystem::mount_rw(device.clone()).unwrap();
        let ino = fs.superblock().rootino;
        fs.set_xattr(ino, b"user.keep", b"committed", XattrMode::Set)
            .unwrap();
        device.fail_remote.store(true, Ordering::Relaxed);
        assert!(fs
            .set_xattr(ino, b"user.keep", &[3; 65536], XattrMode::Replace)
            .is_err());
        let (inode, raw) = fs.read_inode_raw(ino).unwrap();
        assert_eq!(
            fs.get_xattr(&inode, &raw, b"user.keep").unwrap(),
            Some(b"committed".to_vec())
        );
        drop(fs);
        device.fail_remote.store(false, Ordering::Relaxed);
        let fs = Filesystem::mount(device).unwrap();
        let (inode, raw) = fs.read_inode_raw(ino).unwrap();
        assert_eq!(
            fs.get_xattr(&inode, &raw, b"user.keep").unwrap(),
            Some(b"committed".to_vec())
        );
    }

    /// A fork rebuilt around a parent pointer keeps a value stored in
    /// blocks of its own (#501), and puts it only where nothing was before
    /// the record began. Here the record has already given back a file's
    /// data, ahead of every other free run long enough for the fork, which
    /// a plain take would hand out: the data is live until the record
    /// commits, and the value goes to the device before it does.
    ///
    /// The value is the largest there is, seventeen blocks beside the
    /// leaf, so that no gap a fresh volume has in front of the data is
    /// long enough for the fork.
    #[test]
    fn a_remote_value_beside_parent_pointers_takes_no_block_the_record_gave_back() {
        let device = formatted_device(4096);
        let fs = Filesystem::mount_rw(device).unwrap();
        let root = fs.superblock().rootino;
        let (data, _) = fs.create_file(root, b"data", 0o100644).unwrap();
        fs.write(data, 0, &[0x11; 32 * 4096]).unwrap();
        let (file, _) = fs.create_file(root, b"file", 0o100644).unwrap();
        let value: Vec<u8> = (0..attr::XFS_ATTR_VALUE_MAX).map(|i| i as u8).collect();
        fs.set_xattr(file, b"user.big", &value, XattrMode::Create)
            .unwrap();

        let (inode, raw) = fs.read_inode_raw(data).unwrap();
        let freed = fs.data_extents(&inode, &raw).unwrap();
        assert!(!freed.is_empty(), "the data file has blocks");
        // The data file's blocks, given back as a truncate in the same
        // record gives them back.
        fn give_back<'a>(
            fs: &'a Filesystem,
            allocations: &mut Allocations<'a>,
            owner: u64,
            freed: &[Extent],
        ) {
            for extent in freed {
                let (agno, agblock) = split_fsblock(&fs.sb, extent.startblock);
                let group = allocations.group(&fs.sb, fs.device(), agno).unwrap();
                group
                    .forget_rmap(crate::rmap::Rmap {
                        startblock: agblock,
                        blockcount: extent.blockcount as u32,
                        owner: owner as i64,
                        offset: extent.startoff
                            | if extent.unwritten {
                                crate::rmap::OFF_UNWRITTEN
                            } else {
                                0
                            },
                    })
                    .unwrap();
                group
                    .give_back(FreeExtent {
                        startblock: agblock,
                        blockcount: extent.blockcount as u32,
                    })
                    .unwrap();
            }
        }
        let overlaps_freed = |start: u64, count: u64| {
            freed
                .iter()
                .any(|e| start < e.startblock + e.blockcount && e.startblock < start + count)
        };

        let (_, raw) = fs.read_inode_raw(file).unwrap();
        let add = [ParentChange::Add {
            name: b"file",
            parent: root,
            generation: 0,
        }];
        // What the test is about: a plain take would reuse the data's blocks.
        let mut plain = Allocations::new();
        give_back(&fs, &mut plain, data, &freed);
        let total = fs
            .with_parent_pointers(&mut Allocations::new(), file, &raw, &add)
            .map(|fork| extent::parse_list(&fork.fork, 1).unwrap()[0].blockcount)
            .unwrap();
        let reused = fs
            .place_attribute_blocks(&mut plain, file, total as u32, false)
            .unwrap();
        assert!(
            overlaps_freed(reused, total),
            "premise: a plain take of {total} blocks lands in the freed data {freed:?}, not at \
             {reused}"
        );

        let mut allocations = Allocations::new();
        give_back(&fs, &mut allocations, data, &freed);
        let fork = fs
            .with_parent_pointers(&mut allocations, file, &raw, &add)
            .expect("a remote value beside a parent pointer is rebuilt");
        let placed = extent::parse_list(&fork.fork, 1).unwrap()[0];
        assert!(
            !overlaps_freed(placed.startblock, placed.blockcount),
            "the rebuilt fork {placed:?} took blocks the record gave back: {freed:?}"
        );
        let per_block = fs.sb.blocksize as usize - 56;
        assert_eq!(
            fork.remote.len(),
            value.len().div_ceil(per_block),
            "the value's remote blocks"
        );
        let mut kept = Vec::new();
        for (address, bytes) in &fork.remote {
            assert!(
                (placed.startblock..placed.startblock + placed.blockcount)
                    .any(|b| fs.block_offset(b) == *address),
                "the remote block at byte {address} is outside the fork {placed:?}"
            );
            kept.extend_from_slice(&bytes[56..56 + be32(bytes, 8) as usize]);
        }
        assert!(
            kept == value,
            "the value comes through the rebuild unchanged"
        );
    }

    fn attribute(name: &str, size: usize) -> Xattr {
        Xattr {
            name: name.as_bytes().to_vec(),
            value: vec![0xa5; size],
        }
    }

    #[test]
    fn names_require_a_known_namespace_and_a_nonempty_suffix() {
        for (name, namespace) in [
            ("user.a", 0),
            ("trusted.a", flags::ROOT),
            ("security.a", flags::SECURE),
        ] {
            assert_eq!(
                name_parts(name.as_bytes()).unwrap(),
                (namespace, b"a".as_slice())
            );
        }
        for name in [b"user.".as_slice(), b"user.a\0b", b"system.a", b"a"] {
            assert!(name_parts(name).is_err());
        }
        let mut name = b"user.".to_vec();
        name.resize(255, b'x');
        assert!(name_parts(&name).is_ok());
        name.push(b'x');
        assert!(name_parts(&name).is_err());
    }

    #[test]
    fn local_limit_is_exclusive_and_remote_values_strip_their_headers() {
        // With eight name bytes, 2017 rounds to 2028; 2018 rounds to
        // 2032, exactly the exclusive 4KiB leaf local limit.
        let attrs = vec![
            attribute("user.boundary", 2017),
            attribute("trusted.boundary", 2018),
            attribute("security.maximum", 65536),
        ];
        let layout = Layout::new(&attrs, 4096, false).unwrap();
        let local = layout.entries.iter().find(|e| e.namespace == 0).unwrap();
        let remote = layout
            .entries
            .iter()
            .find(|e| e.namespace == flags::ROOT)
            .unwrap();
        assert!(local.local);
        assert!(!remote.local);
        assert_eq!(attr::rmt_blocks(65536, 4096, true), 17);
        assert_eq!(layout.total as usize, layout.blocks.len() + 1 + 17);
    }

    #[test]
    fn shortform_checks_entry_width_capacity_and_count() {
        assert!(shortform(&[attribute("user.a", 255)], 263)
            .unwrap()
            .is_some());
        assert!(shortform(&[attribute("user.a", 255)], 262)
            .unwrap()
            .is_none());
        assert!(shortform(&[attribute("user.a", 256)], 4096)
            .unwrap()
            .is_none());
        let attrs: Vec<_> = (0..256)
            .map(|i| attribute(&format!("user.n{i}"), 0))
            .collect();
        assert!(shortform(&attrs, 65536).unwrap().is_none());
        assert_eq!(shortform(&[], 16).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn hash_tree_adds_levels_without_losing_equal_hash_namespaces() {
        let mut attrs: Vec<_> = (0..2000)
            .map(|i| attribute(&format!("user.n{i:04}"), 64))
            .collect();
        attrs.extend([
            attribute("user.same", 3),
            attribute("trusted.same", 3),
            attribute("security.same", 3),
        ]);
        let layout = Layout::new(&attrs, 512, false).unwrap();
        assert!(matches!(layout.blocks[0], Block::Node { level: 2, .. }));
        let count: usize = layout
            .blocks
            .iter()
            .map(|b| match b {
                Block::Leaf(entries) => entries.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(count, attrs.len());
        let equal: Vec<_> = layout
            .entries
            .iter()
            .filter(|e| e.name == b"same")
            .collect();
        assert_eq!(equal.len(), 3);
        assert!(equal.iter().all(|e| e.hash == equal[0].hash));
        assert!(layout
            .entries
            .windows(2)
            .all(|pair| pair[0].hash <= pair[1].hash));
    }
}
