//! The four short-form B+trees a group keeps, and one way to walk them.
//!
//! An allocation group carries a free-space tree by block, a second by
//! length, a reverse-mapping tree and a reference-count tree. All four
//! use the same block: the same header, the same self-describing
//! identity fields, keys packed forwards from the body and child
//! pointers packed backwards from the end of the maximum key array.
//! They differ in three numbers — the magic they carry, how wide a
//! record is, and how wide a key is — and in nothing else.
//!
//! So the descent lives here once, parameterised by those three, and
//! each tree supplies its own [`Shape`] and its own record decoder.
//! Writing it per tree is what let `bb_numrecs` go unchecked in three
//! places at once: the identity checks below are the ones that catch a
//! block belonging to another group, sitting at another depth, or read
//! from somewhere other than where it says it lives.

use crate::endian::{be16, be32, be64, le32, uuid_at};
use crate::error::{Error, Result};
use crate::superblock::{crc32c_with_zeroed_crc, Superblock};

/// The v4 short-form header: magic, level, record count and two
/// siblings.
pub const V4_HEADER_LEN: usize = 16;

/// The v5 short-form header, which adds the block's own address, a
/// sequence number, the filesystem UUID, the owning group and a
/// checksum.
pub const V5_HEADER_LEN: usize = 56;

/// A child pointer is an allocation-group block number.
pub const PTR_LEN: usize = 4;

/// A tree deeper than this is not a tree, and the bound stops a cycle
/// in a corrupt image from being walked forever.
pub const MAX_LEVELS: u16 = 9;

/// Byte offsets within the short-form block header.
pub mod offsets {
    pub const MAGIC: usize = 0;
    pub const LEVEL: usize = 4;
    pub const NUMRECS: usize = 6;
    pub const BLKNO: usize = 16;
    pub const UUID: usize = 32;
    pub const OWNER: usize = 48;
    pub const CRC: usize = 52;
}

/// What tells one of the group's trees from another.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    /// What to call it when reporting a problem.
    pub name: &'static str,
    /// The magic a v4 block carries, where the tree exists on v4 at
    /// all. The reverse-mapping and reference-count trees are v5
    /// features and have none.
    pub magic_v4: Option<u32>,
    /// The magic a v5 block carries.
    pub magic_v5: u32,
    /// How wide one record is, in a leaf.
    pub record_len: usize,
    /// How wide one key is, in a node. Not always the record's width:
    /// a reference-count record is twelve bytes and its key is four.
    pub key_len: usize,
    /// Whether a node entry carries TWO keys rather than one.
    ///
    /// The reverse-mapping tree is an interval tree: a node entry holds
    /// the lowest key in the subtree below it AND the highest, so that a
    /// search for an overlapping range can tell whether it need descend
    /// at all. Measured on a real filesystem -- `xfs_db` prints its node
    /// keys as `[startblock,owner,offset,attrfork,bmbtblock,
    /// startblock_hi,owner_hi,offset_hi,attrfork_hi,bmbtblock_hi]`,
    /// which is two twenty-byte keys and not one forty-byte one.
    ///
    /// It changes two things: how many entries fit in a node, and where
    /// the pointer array starts. Getting the second wrong reads a
    /// pointer out of the middle of the key array -- which came back as
    /// block zero, and block zero is the superblock.
    pub overlapping: bool,
}

impl Shape {
    /// One key per node entry, or two where the tree is an interval
    /// tree.
    pub fn keys_per_entry(self) -> usize {
        if self.overlapping {
            2
        } else {
            1
        }
    }
}

/// A header that has been read and checked.
pub struct Node {
    pub level: u16,
    pub numrecs: u16,
    /// Where the records or keys begin.
    pub body: usize,
    /// How many records the block could hold.
    pub maxrecs: usize,
}

/// How many entries fit in `space` bytes when each one is `per` bytes
/// wide.
///
/// A leaf's entry is a record; an internal node's is a key and the
/// pointer that follows it, which is why the caller decides the width
/// rather than this. `per` cannot be zero for any tree the group keeps
/// -- every [`Shape`] states both widths -- but the floor is here so
/// that a shape added later with a zero in it reports a block with room
/// for nothing rather than dividing by zero.
pub fn maxrecs(space: usize, per: usize) -> usize {
    space / per.max(1)
}

/// Read and check one block of one of the group's trees.
///
/// `expect_level` is the level the parent said this child sits at and
/// `agno` the group the tree belongs to. Checking both is what makes
/// the descent self-verifying: a block that belongs to another group,
/// or sits at a different depth than its parent believed, is rejected
/// before its contents are read.
pub fn parse_block(
    buf: &[u8],
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    agblock: u32,
    expect_level: u16,
) -> Result<Node> {
    let header = if sb.is_v5() {
        V5_HEADER_LEN
    } else {
        V4_HEADER_LEN
    };
    let what = shape.name;
    if buf.len() < header {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} is {} bytes, shorter than its {header}-byte header",
            buf.len()
        )));
    }

    let want = if sb.is_v5() {
        shape.magic_v5
    } else {
        shape.magic_v4.ok_or_else(|| {
            Error::UnsupportedFeature(format!(
                "AG {agno}: a {what} is a v5 feature and this filesystem is v4"
            ))
        })?
    };
    let magic = be32(buf, offsets::MAGIC);
    if magic != want {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} has magic {magic:#010x}, expected {want:#010x}"
        )));
    }

    if sb.is_v5() {
        let stored = le32(buf, offsets::CRC);
        if stored != crc32c_with_zeroed_crc(buf, offsets::CRC) {
            return Err(Error::ChecksumMismatch {
                what: "group btree block",
                block: u64::from(agblock),
            });
        }
        if uuid_at(buf, offsets::UUID) != sb.meta_uuid {
            return Err(Error::BlockIdentityMismatch {
                what: "group btree block",
                expected: u64::from(agblock),
                found: u64::MAX, // a UUID mismatch says nothing about the address
            });
        }
        // The owner is the group. A block from a different group would
        // otherwise decode into entirely plausible records belonging to
        // somewhere else.
        let owner = be32(buf, offsets::OWNER);
        if owner != agno {
            return Err(Error::BlockIdentityMismatch {
                what: "group btree block owner",
                expected: u64::from(agno),
                found: u64::from(owner),
            });
        }
        // The block records its own address, so a block read from the
        // wrong place says so rather than being believed.
        let stated = be64(buf, offsets::BLKNO);
        let expected = crate::alloc_btree::expected_blkno(sb, agno, agblock);
        if stated != expected {
            return Err(Error::BlockIdentityMismatch {
                what: "group btree block address",
                expected,
                found: stated,
            });
        }
    }

    let level = be16(buf, offsets::LEVEL);
    if level != expect_level {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} is at level {level}, but its parent points to it \
             as level {expect_level}"
        )));
    }

    let space = buf.len() - header;
    let per = if level == 0 {
        shape.record_len
    } else {
        shape.keys_per_entry() * shape.key_len + PTR_LEN
    };
    let max = maxrecs(space, per);
    let numrecs = be16(buf, offsets::NUMRECS);
    if usize::from(numrecs) > max {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} claims {numrecs} records but has room for {max}"
        )));
    }

    Ok(Node {
        level,
        numrecs,
        body: header,
        maxrecs: max,
    })
}

/// Collect every record in one of a group's trees, in the order the
/// tree keeps them.
///
/// `read_agblock` fetches one block of the group by its group-relative
/// number; the walker never assumes a block is where a cache would put
/// it. `decode` turns one record's bytes into whatever the caller keeps.
///
/// # Errors
///
/// [`Error::BadSuperblock`] for a malformed block or an impossible
/// depth, [`Error::ChecksumMismatch`] and [`Error::BlockIdentityMismatch`]
/// for a block that is not the one that was asked for, and whatever
/// `read_agblock` returns.
pub fn walk<T, F, D>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    read_agblock: F,
    decode: D,
) -> Result<Vec<T>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
    D: Fn(&[u8], usize) -> T,
{
    Ok(walk_blocks(sb, shape, agno, root, levels, read_agblock, decode)?.0)
}

/// The records, and every block the tree occupies.
///
/// The blocks matter to a writer rather than a reader: laying the tree
/// out again writes over the blocks it already has and gives back or
/// takes the difference, and it cannot do either without knowing which
/// they were. Leaves first and in the order the walk met them, which is
/// the order [`build`] wants them in.
pub fn walk_blocks<T, F, D>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    mut read_agblock: F,
    decode: D,
) -> Result<(Vec<T>, Vec<u32>)>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
    D: Fn(&[u8], usize) -> T,
{
    if levels == 0 || levels > u32::from(MAX_LEVELS) {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {} claims {levels} levels, which is not a tree",
            shape.name
        )));
    }

    let mut out = Vec::new();
    // Every block met, kept by the level it sits at, so they can be
    // handed back leaves-first however the walk found them.
    let mut seen: Vec<Vec<u32>> = vec![Vec::new(); levels as usize];
    // Depth-first, left to right, so records arrive in the tree's own
    // order and a caller can check that ordering rather than impose it.
    let mut stack = vec![(root, (levels - 1) as u16)];
    // HOW MANY BLOCKS THE WALK MAY VISIT.
    //
    // `MAX_LEVELS` bounds how deep the tree goes and says nothing about
    // how wide it is, and the two are not the same bound. Nine blocks,
    // each at its own address, each stating a level one below its
    // parent's and pointing every one of its slots at the block below,
    // pass the magic, CRC, owner, level and self-address checks --
    // because each one genuinely is the block at its own address -- and
    // cost 336^8 visits at a 4 KiB block size. The record vector grows
    // per leaf, so it is memory exhaustion within seconds rather than a
    // pure hang.
    //
    // A tree inside an allocation group cannot have more blocks than
    // the group has.
    let mut budget = u64::from(sb.agblocks).max(64);

    while let Some((agblock, expect_level)) = stack.pop() {
        budget = budget.checked_sub(1).ok_or_else(|| {
            Error::BadSuperblock(format!(
                "AG {agno}: the walk visited more blocks than the group holds; the \
                 tree points back into itself"
            ))
        })?;
        let buf = read_agblock(agblock)?;
        let node = parse_block(&buf, sb, shape, agno, agblock, expect_level)?;
        seen[usize::from(node.level)].push(agblock);

        if node.level == 0 {
            let end = node.body + usize::from(node.numrecs) * shape.record_len;
            if end > buf.len() {
                return Err(Error::BadSuperblock(format!(
                    "AG {agno}: {} leaf {agblock} needs {end} bytes for its {} records \
                     but is only {} long",
                    shape.name,
                    node.numrecs,
                    buf.len()
                )));
            }
            for i in 0..usize::from(node.numrecs) {
                out.push(decode(&buf, node.body + i * shape.record_len));
            }
            continue;
        }

        // The pointers start after room for the maximum number of keys,
        // not after the keys in use -- and an overlapping tree has two
        // keys per entry, so there is twice as much of that room.
        let first = node.body + node.maxrecs * shape.keys_per_entry() * shape.key_len;
        let end = first + usize::from(node.numrecs) * PTR_LEN;
        if end > buf.len() {
            return Err(Error::BadSuperblock(format!(
                "AG {agno}: {} node {agblock} needs {end} bytes for its pointer array \
                 but is only {} long",
                shape.name,
                buf.len()
            )));
        }
        // Pushed in reverse so the leftmost child is visited first.
        for i in (0..usize::from(node.numrecs)).rev() {
            stack.push((be32(&buf, first + i * PTR_LEN), node.level - 1));
        }
    }

    Ok((out, seen.concat()))
}

/// Every block one of a group's trees occupies, without its leaves read: a
/// level-1 node names them.
pub(crate) fn tree_blocks(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    mut read_agblock: impl FnMut(u32) -> Result<Vec<u8>>,
) -> Result<Vec<u32>> {
    check_levels(shape, agno, levels)?;
    let mut out = vec![root];
    let mut stack = vec![(root, (levels - 1) as u16)];
    while let Some((agblock, level)) = stack.pop() {
        if level == 0 {
            continue;
        }
        let buf = read_agblock(agblock)?;
        let node = parse_block(&buf, sb, shape, agno, agblock, level)?;
        for child in pointers(&buf, shape, &node) {
            // A tree has no more blocks than its group, as in `walk_blocks`.
            if out.len() as u64 >= u64::from(sb.agblocks).max(64) {
                return Err(points_back(agno));
            }
            out.push(child);
            stack.push((child, level - 1));
        }
    }
    Ok(out)
}

/// The records that can hold something in `lo..=hi`, where a key's first
/// word and a record's are the same number: a leaf is read only when its
/// parent's keys say it can hold one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_between<T>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    (lo, hi): (u32, u32),
    mut read_agblock: impl FnMut(u32) -> Result<Vec<u8>>,
    decode: impl Fn(&[u8], usize) -> T,
) -> Result<Vec<T>> {
    check_levels(shape, agno, levels)?;
    let mut out = Vec::new();
    let mut stack = vec![(root, (levels - 1) as u16)];
    let mut budget = u64::from(sb.agblocks).max(64);
    while let Some((agblock, level)) = stack.pop() {
        budget = budget.checked_sub(1).ok_or_else(|| points_back(agno))?;
        let buf = read_agblock(agblock)?;
        let node = parse_block(&buf, sb, shape, agno, agblock, level)?;
        let n = usize::from(node.numrecs);
        if level == 0 {
            out.extend((0..n).map(|i| decode(&buf, node.body + i * shape.record_len)));
            continue;
        }
        let stride = shape.keys_per_entry() * shape.key_len;
        for (i, child) in pointers(&buf, shape, &node).into_iter().enumerate().rev() {
            let key = node.body + i * stride;
            // An interval tree's second key is the last block below the
            // child. Otherwise the next child's first key ends this one.
            let past = if shape.overlapping {
                be32(&buf, key + shape.key_len) < lo
            } else {
                i + 1 < n && be32(&buf, key + stride) <= lo
            };
            if be32(&buf, key) <= hi && !past {
                stack.push((child, level - 1));
            }
        }
    }
    Ok(out)
}

fn check_levels(shape: Shape, agno: u32, levels: u32) -> Result<()> {
    if levels == 0 || levels > u32::from(MAX_LEVELS) {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {} claims {levels} levels, which is not a tree",
            shape.name
        )));
    }
    Ok(())
}

fn points_back(agno: u32) -> Error {
    Error::BadSuperblock(format!(
        "AG {agno}: the walk visited more blocks than the group holds; the tree points back \
         into itself"
    ))
}

/// A node's child pointers. `parse_block` has checked that they fit.
fn pointers(buf: &[u8], shape: Shape, node: &Node) -> Vec<u32> {
    let first = node.body + node.maxrecs * shape.keys_per_entry() * shape.key_len;
    (0..usize::from(node.numrecs))
        .map(|i| be32(buf, first + i * PTR_LEN))
        .collect()
}

/// What a damage-tolerant walk of one of a group's trees reached.
#[derive(Debug)]
pub(crate) struct SalvageWalk<T> {
    /// Records from every leaf reached, in the order visited.
    pub records: Vec<T>,
    /// The tree's blocks that were read and used.
    pub blocks: Vec<u32>,
    /// What was wrong, and where: the group block, the kind, and what was
    /// seen.
    pub problems: Vec<(u32, crate::salvage::DamageKind, String)>,
    /// A pointer led back to a block already visited.
    pub cycle: bool,
}

/// Walk one of a group's trees for salvage, keeping what can be read.
///
/// The checks are [`parse_block`]'s, made one at a time: a block whose
/// magic is wrong, which belongs to another volume or group, records
/// another address, or sits at a level its parent did not expect is
/// reported and not decoded. A block that fails only its checksum is
/// reported and used. A record count larger than the block holds is cut
/// to what it holds, and a record `decode` refuses is reported and
/// skipped. `read_agblock` returns `None` for a block that cannot be read.
pub(crate) fn walk_salvage<T, F, D>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    mut read_agblock: F,
    decode: D,
) -> SalvageWalk<T>
where
    F: FnMut(u32) -> Option<Vec<u8>>,
    D: Fn(&[u8], usize) -> std::result::Result<T, String>,
{
    use crate::salvage::DamageKind;
    let mut out = SalvageWalk {
        records: Vec::new(),
        blocks: Vec::new(),
        problems: Vec::new(),
        cycle: false,
    };
    let what = shape.name;
    if levels == 0 || levels > u32::from(MAX_LEVELS) {
        out.problems.push((
            root,
            DamageKind::Malformed,
            format!("{what} claims {levels} levels"),
        ));
        return out;
    }
    let header = if sb.is_v5() {
        V5_HEADER_LEN
    } else {
        V4_HEADER_LEN
    };
    let Some(want) = (if sb.is_v5() {
        Some(shape.magic_v5)
    } else {
        shape.magic_v4
    }) else {
        return out;
    };
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(root, (levels - 1) as u16)];
    while let Some((agblock, expect_level)) = stack.pop() {
        if !seen.insert(agblock) {
            out.cycle = true;
            out.problems.push((
                agblock,
                DamageKind::Broken,
                format!("{what} block {agblock} is reached a second time"),
            ));
            continue;
        }
        if seen.len() as u64 > u64::from(sb.agblocks) {
            break;
        }
        let Some(buf) = read_agblock(agblock) else {
            out.problems.push((
                agblock,
                DamageKind::Unreadable,
                format!("{what} block {agblock} could not be read"),
            ));
            continue;
        };
        let mut problem = |kind, detail: String| out.problems.push((agblock, kind, detail));
        if buf.len() < header {
            problem(
                DamageKind::Malformed,
                format!("{what} block {agblock} is short"),
            );
            continue;
        }
        let magic = be32(&buf, offsets::MAGIC);
        if magic != want {
            problem(
                DamageKind::Signature,
                format!("{what} block {agblock} has magic {magic:#010x}, expected {want:#010x}"),
            );
            continue;
        }
        if sb.is_v5() {
            let stored = le32(&buf, offsets::CRC);
            let computed = crc32c_with_zeroed_crc(&buf, offsets::CRC);
            if stored != computed {
                problem(
                    DamageKind::Checksum,
                    format!("{what} block {agblock}: stored CRC {stored:#010x}, computed {computed:#010x}"),
                );
            }
            let owner = be32(&buf, offsets::OWNER);
            let stated = be64(&buf, offsets::BLKNO);
            let expected = crate::alloc_btree::expected_blkno(sb, agno, agblock);
            let foreign = if uuid_at(&buf, offsets::UUID) != sb.meta_uuid {
                Some("belongs to another volume".to_string())
            } else if owner != agno {
                Some(format!("belongs to group {owner}"))
            } else if stated != expected {
                Some(format!("records address {stated}, not {expected}"))
            } else {
                None
            };
            if let Some(why) = foreign {
                problem(
                    DamageKind::Mismatch,
                    format!("{what} block {agblock} {why}"),
                );
                continue;
            }
        }
        let level = be16(&buf, offsets::LEVEL);
        if level != expect_level {
            problem(
                DamageKind::Malformed,
                format!(
                    "{what} block {agblock} is at level {level}; its parent expects {expect_level}"
                ),
            );
            continue;
        }
        let per = if level == 0 {
            shape.record_len
        } else {
            shape.keys_per_entry() * shape.key_len + PTR_LEN
        };
        let max = maxrecs(buf.len() - header, per);
        let mut numrecs = usize::from(be16(&buf, offsets::NUMRECS));
        if numrecs > max {
            problem(
                DamageKind::Malformed,
                format!("{what} block {agblock} claims {numrecs} records and holds {max}"),
            );
            numrecs = max;
        }
        out.blocks.push(agblock);
        if level == 0 {
            for i in 0..numrecs {
                match decode(&buf, header + i * shape.record_len) {
                    Ok(record) => out.records.push(record),
                    Err(e) => problem(
                        DamageKind::Malformed,
                        format!("{what} block {agblock} record {i}: {e}"),
                    ),
                }
            }
        } else {
            let first = header + max * shape.keys_per_entry() * shape.key_len;
            for i in (0..numrecs).rev() {
                stack.push((be32(&buf, first + i * PTR_LEN), level - 1));
            }
        }
    }
    out
}

/// How a tree of `records` records is laid out: how many blocks each
/// level holds, leaves first, root last.
///
/// The root is the last entry and is always one block. A tree of no
/// records is one empty leaf, which is what an empty group's root is.
///
/// # How full each block is
///
/// Evenly, not greedily. Filling each leaf to its maximum and leaving
/// the remainder in the last one produces a final leaf that can hold as
/// little as one record, and `xfs_repair` requires every block below
/// the root to hold at least `maxrecs / 2`. Spreading the records
/// across the leaves satisfies that without a special case: with `l`
/// leaves each holds `n / l` or one more, and `n` is above
/// `(l - 1) * maxrecs`, so `n / l` cannot fall below half.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] when the records need a tree deeper
/// than [`MAX_LEVELS`], which no allocation group can have.
pub fn plan(shape: Shape, blocksize: u32, is_v5: bool, records: usize) -> Result<Vec<usize>> {
    let header = if is_v5 { V5_HEADER_LEN } else { V4_HEADER_LEN };
    let space = blocksize as usize - header;
    let per_leaf = maxrecs(space, shape.record_len);
    let per_node = maxrecs(space, shape.keys_per_entry() * shape.key_len + PTR_LEN);
    if per_leaf == 0 || per_node < 2 {
        return Err(Error::UnsupportedFeature(format!(
            "a {} block of {blocksize} bytes holds {per_leaf} records and {per_node} \
             pointers, which cannot make a tree",
            shape.name
        )));
    }

    let mut levels = vec![records.div_ceil(per_leaf).max(1)];
    while *levels.last().expect("never empty") > 1 {
        let below = *levels.last().expect("never empty");
        levels.push(below.div_ceil(per_node));
        if levels.len() > usize::from(MAX_LEVELS) {
            return Err(Error::UnsupportedFeature(format!(
                "{records} {} records need a tree more than {MAX_LEVELS} levels deep",
                shape.name
            )));
        }
    }
    Ok(levels)
}

/// How many records each block at one level holds, given how many
/// entries that level has to carry between how many blocks.
fn share(entries: usize, blocks: usize) -> Vec<usize> {
    if blocks == 0 {
        return Vec::new();
    }
    let each = entries / blocks;
    let extra = entries % blocks;
    (0..blocks).map(|i| each + usize::from(i < extra)).collect()
}

/// One block of a laid-out tree, ready to be written.
#[derive(Debug)]
pub struct Built {
    /// Where in the group it goes.
    pub agblock: u32,
    /// Its contents.
    pub bytes: Vec<u8>,
}

/// Lay `records` out as a whole tree over `blocks`.
///
/// `blocks` is the group-relative block number for every block of the
/// tree, leaves first and in the order [`plan`] describes; the caller
/// owns where they come from, because taking one and giving one back
/// are the group's business rather than the tree's. `encode_record`
/// writes one record at an offset.
///
/// `write_keys` is handed the records beneath one child and writes the
/// key or keys that stand for them. One key for three of the trees --
/// the key of the first record, and not always its first bytes: a
/// reference-count record is twelve bytes and its key is the four-byte
/// start block. Two for the reverse map, which is an interval tree: the
/// lowest key below the child and the highest, and the highest is the
/// maximum over the whole subtree rather than any one record's. Giving
/// the callback the subtree rather than its first record is what lets
/// it say so.
///
/// Blocks come back in the same order as `blocks`, so the caller can
/// diff each against what was there before.
///
/// # Errors
///
/// [`Error::UnsupportedFeature`] when `blocks` is not the number of
/// blocks the records need, which is a caller that did not ask [`plan`]
/// first.
pub fn build<T, E, K>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    records: &[T],
    blocks: &[u32],
    encode_record: E,
    write_keys: K,
) -> Result<Vec<Built>>
where
    E: Fn(&mut [u8], usize, &T),
    K: Fn(&mut [u8], usize, &[T]),
{
    let levels = plan(shape, sb.blocksize, sb.is_v5(), records.len())?;
    let wanted: usize = levels.iter().sum();
    if blocks.len() != wanted {
        return Err(Error::UnsupportedFeature(format!(
            "laying out {} {} records needs {wanted} blocks and {} were given",
            records.len(),
            shape.name,
            blocks.len()
        )));
    }

    let header = if sb.is_v5() {
        V5_HEADER_LEN
    } else {
        V4_HEADER_LEN
    };
    let space = sb.blocksize as usize - header;
    let per_node = maxrecs(space, shape.keys_per_entry() * shape.key_len + PTR_LEN);
    let keys_wide = shape.keys_per_entry() * shape.key_len;

    let mut out: Vec<Built> = Vec::with_capacity(wanted);
    // Where each level's blocks start in `blocks`, and how many entries
    // each of those blocks carries.
    let mut at = 0usize;

    // The leaves, in record order.
    let counts = share(records.len(), levels[0]);
    let mut taken = 0usize;
    for (i, &count) in counts.iter().enumerate() {
        let agblock = blocks[at + i];
        let mut buf = vec![0u8; sb.blocksize as usize];
        for (j, record) in records[taken..taken + count].iter().enumerate() {
            encode_record(&mut buf, header + j * shape.record_len, record);
        }
        // The first record of each leaf, kept for the level above.
        stamp(&mut buf, sb, shape, agno, agblock, 0, count as u16);
        out.push(Built {
            agblock,
            bytes: buf,
        });
        taken += count;
    }
    // A LAYOUT THAT DID NOT CONSUME WHAT IT WAS GIVEN IS NOT A LAYOUT.
    //
    // This was `debug_assert_eq!`, and nothing here builds in debug —
    // CI is `cargo test --locked --release` throughout and the shipped
    // artifact is `cargo build --release`. So the invariant was a
    // comment, on the path that decides how many records the tree on
    // disk claims to hold.
    if taken != records.len() {
        return Err(Error::Internal(format!(
            "the leaf layout consumed {taken} of {} records; the tree on disk would \
             claim a size it does not have",
            records.len()
        )));
    }

    // Each level above indexes the level below it. `first` is the index
    // into `records` of the first record under each block of the level
    // below, which is the key that stands for it.
    let mut below_span: Vec<(usize, usize)> = Vec::new();
    let mut running = 0usize;
    for &count in &counts {
        below_span.push((running, running + count));
        running += count;
    }
    let mut below_blocks: Vec<u32> = blocks[at..at + levels[0]].to_vec();
    at += levels[0];

    for (up, &count_of_blocks) in levels.iter().enumerate().skip(1) {
        let counts = share(below_blocks.len(), count_of_blocks);
        let mut this_span: Vec<(usize, usize)> = Vec::new();
        let mut this_blocks: Vec<u32> = Vec::new();
        let mut taken = 0usize;
        for (i, &count) in counts.iter().enumerate() {
            let agblock = blocks[at + i];
            let mut buf = vec![0u8; sb.blocksize as usize];
            for j in 0..count {
                let child = taken + j;
                let (from, to) = below_span[child];
                write_keys(&mut buf, header + j * keys_wide, &records[from..to]);
                let ptr = header + per_node * keys_wide + j * PTR_LEN;
                buf[ptr..ptr + PTR_LEN].copy_from_slice(&below_blocks[child].to_be_bytes());
            }
            stamp(&mut buf, sb, shape, agno, agblock, up as u16, count as u16);
            this_span.push((below_span[taken].0, below_span[taken + count - 1].1));
            this_blocks.push(agblock);
            out.push(Built {
                agblock,
                bytes: buf,
            });
            taken += count;
        }
        // Same reasoning as the leaf check above: a node level that did
        // not point at every block below it writes a tree whose depth
        // and contents disagree.
        if taken != below_blocks.len() {
            return Err(Error::Internal(format!(
                "the node layout consumed {taken} of {} child blocks",
                below_blocks.len()
            )));
        }
        below_span = this_span;
        below_blocks = this_blocks;
        at += count_of_blocks;
    }

    Ok(out)
}

/// Where a tree laid out again gets the blocks it grows by, and where the
/// ones it shrinks by go.
///
/// Not the same place for every tree. The free-space and reverse-mapping
/// trees grow from the group's free list, which exists so that they can
/// split while free space is itself being changed; the inode trees take
/// their blocks from free space like any other owner, as
/// `xfs_inobt_alloc_block` does (#423).
pub(crate) trait BlockSource {
    /// A block for the tree.
    fn take(&mut self) -> Result<u32>;
    /// A block the tree no longer needs.
    fn put(&mut self, agblock: u32) -> Result<()>;
}

/// Lay one of a group's trees out again over the blocks it should
/// occupy, and collect an item for every block whose bytes changed.
///
/// The blocks it should occupy are the ones it has, with `source` making
/// up any difference: a tree that grew takes from it, one that shrank
/// puts back. Surplus comes off the end, so the
/// block that was the root is the first to go back -- which block plays
/// which part does not matter, because every block states its own
/// address and its parent points at it by number.
///
/// `before` holds the blocks as they were, so an unchanged block costs
/// nothing; a block that has just come off the free list is not in
/// there and is read, because an item is a difference from what was
/// on disk rather than from nothing.
///
/// # Errors
///
/// Whatever `source` returns when a block is wanted or given back, and
/// whatever [`plan`] and [`build`] return.
#[allow(clippy::too_many_arguments)]
pub(crate) fn relay<T, E, K>(
    sb: &Superblock,
    device: &dyn fs_core::BlockRead,
    ag_start: u64,
    shape: Shape,
    agno: u32,
    records: &[T],
    held: &[u32],
    before: &std::collections::HashMap<u32, Vec<u8>>,
    source: &mut dyn BlockSource,
    encode_record: E,
    write_keys: K,
    items: &mut Vec<crate::buf_write::BufferItem>,
) -> Result<Vec<u32>>
where
    E: Fn(&mut [u8], usize, &T),
    K: Fn(&mut [u8], usize, &[T]),
{
    use crate::alloc_btree::expected_blkno;
    use crate::format::log_items::buf_log_format::buf_type::BLFT_BTREE;

    let levels = plan(shape, sb.blocksize, sb.is_v5(), records.len())?;
    let wanted: usize = levels.iter().sum();

    let mut blocks = held.to_vec();
    while blocks.len() < wanted {
        blocks.push(source.take()?);
    }
    while blocks.len() > wanted {
        let spare = blocks.pop().expect("more blocks than wanted");
        source.put(spare)?;
    }

    let built = build(sb, shape, agno, records, &blocks, encode_record, write_keys)?;

    for block in built {
        let was = match before.get(&block.agblock) {
            Some(raw) => raw.clone(),
            None => {
                let mut raw = vec![0u8; sb.blocksize as usize];
                device.read_at(
                    ag_start + u64::from(block.agblock) * u64::from(sb.blocksize),
                    &mut raw,
                )?;
                raw
            }
        };
        if was == block.bytes {
            continue;
        }
        items.push(crate::group_write::changed_chunks(
            expected_blkno(sb, agno, block.agblock),
            &was,
            block.bytes,
            BLFT_BTREE,
        ));
    }

    Ok(blocks)
}

/// The header every block of a group tree carries, and its checksum.
///
/// The checksum is written here rather than left stale: these blocks are
/// laid out from nothing, so there is no earlier checksum for recovery
/// to recompute from.
fn stamp(
    buf: &mut [u8],
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    agblock: u32,
    level: u16,
    numrecs: u16,
) {
    let magic = if sb.is_v5() {
        shape.magic_v5
    } else {
        shape.magic_v4.unwrap_or(shape.magic_v5)
    };
    buf[offsets::MAGIC..offsets::MAGIC + 4].copy_from_slice(&magic.to_be_bytes());
    buf[offsets::LEVEL..offsets::LEVEL + 2].copy_from_slice(&level.to_be_bytes());
    buf[offsets::NUMRECS..offsets::NUMRECS + 2].copy_from_slice(&numrecs.to_be_bytes());
    // No siblings. A tree laid out again has none to point at until
    // every block has an address, and nothing in this driver reads them
    // -- the walk descends rather than following a leaf chain.
    buf[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    buf[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
    if !sb.is_v5() {
        return;
    }
    let blkno = crate::alloc_btree::expected_blkno(sb, agno, agblock);
    buf[offsets::BLKNO..offsets::BLKNO + 8].copy_from_slice(&blkno.to_be_bytes());
    buf[offsets::UUID..offsets::UUID + 16].copy_from_slice(&sb.meta_uuid);
    buf[offsets::OWNER..offsets::OWNER + 4].copy_from_slice(&agno.to_be_bytes());
    let crc = crc32c_with_zeroed_crc(buf, offsets::CRC);
    buf[offsets::CRC..offsets::CRC + 4].copy_from_slice(&crc.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two header sizes, which are the thing most likely to be got
    /// wrong by analogy with the block-map tree's 72-byte v5 header.
    ///
    /// Moved here with the constants when the four group trees stopped
    /// carrying a copy of the descent each.
    #[test]
    fn the_short_form_headers_are_smaller_than_the_long_form() {
        assert_eq!(V4_HEADER_LEN, 16);
        assert_eq!(V5_HEADER_LEN, 56);
        // Where the v5 header's fields land, as read off a real root.
        assert_eq!(offsets::BLKNO + 8, 24);
        assert_eq!(offsets::UUID + 16, offsets::OWNER);
        assert_eq!(offsets::OWNER + 4, offsets::CRC);
        assert_eq!(offsets::CRC + 4, V5_HEADER_LEN);
    }

    /// The four trees differ in three numbers and nothing else, and
    /// these are the numbers. A key is not always the width of the
    /// record it indexes: a reference-count record is twelve bytes and
    /// its key is the four-byte start block.
    #[test]
    fn each_tree_is_told_from_the_others_by_its_magic_and_its_widths() {
        let bno = crate::alloc_btree::Order::ByBlock.shape();
        assert_eq!(&bno.magic_v5.to_be_bytes(), b"AB3B");
        assert_eq!((bno.record_len, bno.key_len), (8, 8));

        let rmap = crate::rmap::shape();
        assert_eq!(&rmap.magic_v5.to_be_bytes(), b"RMB3");
        assert_eq!((rmap.record_len, rmap.key_len), (24, 20));

        let refcount = crate::refcount::shape();
        assert_eq!(&refcount.magic_v5.to_be_bytes(), b"R3FC");
        assert_eq!((refcount.record_len, refcount.key_len), (12, 4));

        // Both are v5 features, so a v4 filesystem has neither -- and
        // saying so by name beats reading a v4 block as one.
        assert!(rmap.magic_v4.is_none());
        assert!(refcount.magic_v4.is_none());
        assert!(bno.magic_v4.is_some());
    }

    // -----------------------------------------------------------------
    // Walking a tree that is more than one block
    // -----------------------------------------------------------------

    /// A v5 superblock whose groups are NOT a power of two blocks long,
    /// so a block's self-address distinguishes a packed pointer from a
    /// linear block number instead of coinciding with it.
    fn v5_superblock() -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&crate::superblock::XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&4096u32.to_be_bytes()); // blocksize
        b[8..16].copy_from_slice(&4000u64.to_be_bytes()); // dblocks
        b[48..56].copy_from_slice(&100u64.to_be_bytes()); // logstart
        b[56..64].copy_from_slice(&128u64.to_be_bytes()); // rootino
        b[84..88].copy_from_slice(&1000u32.to_be_bytes()); // agblocks
        b[88..92].copy_from_slice(&4u32.to_be_bytes()); // agcount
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
        for (i, slot) in b[32..48].iter_mut().enumerate() {
            *slot = i as u8;
        }
        let crc = crc32c_with_zeroed_crc(&b, 224);
        b[224..228].copy_from_slice(&crc.to_le_bytes());
        Superblock::parse(&b).expect("v5 superblock")
    }

    /// The by-block free-space tree, whose record and key are both eight
    /// bytes -- the simplest of the four to build by hand.
    fn bno() -> Shape {
        crate::alloc_btree::Order::ByBlock.shape()
    }

    /// Stamp the header every group-tree block carries, and checksum it.
    fn stamp(buf: &mut [u8], sb: &Superblock, agno: u32, agblock: u32, level: u16, numrecs: u16) {
        buf[offsets::MAGIC..offsets::MAGIC + 4].copy_from_slice(&bno().magic_v5.to_be_bytes());
        buf[offsets::LEVEL..offsets::LEVEL + 2].copy_from_slice(&level.to_be_bytes());
        buf[offsets::NUMRECS..offsets::NUMRECS + 2].copy_from_slice(&numrecs.to_be_bytes());
        let blkno = crate::alloc_btree::expected_blkno(sb, agno, agblock);
        buf[offsets::BLKNO..offsets::BLKNO + 8].copy_from_slice(&blkno.to_be_bytes());
        buf[offsets::UUID..offsets::UUID + 16].copy_from_slice(&sb.meta_uuid);
        buf[offsets::OWNER..offsets::OWNER + 4].copy_from_slice(&agno.to_be_bytes());
        let crc = crc32c_with_zeroed_crc(buf, offsets::CRC);
        buf[offsets::CRC..offsets::CRC + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// A leaf holding `runs` as (start, length) pairs.
    fn leaf(sb: &Superblock, agno: u32, agblock: u32, runs: &[(u32, u32)]) -> Vec<u8> {
        let mut buf = vec![0u8; sb.blocksize as usize];
        for (i, (start, len)) in runs.iter().enumerate() {
            let at = V5_HEADER_LEN + i * bno().record_len;
            buf[at..at + 4].copy_from_slice(&start.to_be_bytes());
            buf[at + 4..at + 8].copy_from_slice(&len.to_be_bytes());
        }
        stamp(&mut buf, sb, agno, agblock, 0, runs.len() as u16);
        buf
    }

    /// An internal node at `level`, pointing at `children`.
    ///
    /// The pointer array starts after room for the MAXIMUM number of
    /// keys, not after the keys in use -- getting that wrong reads a
    /// pointer out of the middle of the key array and is the reason this
    /// is built here rather than assumed.
    fn node(
        sb: &Superblock,
        agno: u32,
        agblock: u32,
        level: u16,
        children: &[(u32, u32)],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; sb.blocksize as usize];
        let shape = bno();
        let maxrecs = maxrecs(
            sb.blocksize as usize - V5_HEADER_LEN,
            shape.key_len + PTR_LEN,
        );
        let ptrs = V5_HEADER_LEN + maxrecs * shape.key_len;
        for (i, (first_key, child)) in children.iter().enumerate() {
            let key_at = V5_HEADER_LEN + i * shape.key_len;
            buf[key_at..key_at + 4].copy_from_slice(&first_key.to_be_bytes());
            let ptr_at = ptrs + i * PTR_LEN;
            buf[ptr_at..ptr_at + 4].copy_from_slice(&child.to_be_bytes());
        }
        stamp(&mut buf, sb, agno, agblock, level, children.len() as u16);
        buf
    }

    fn decode_run(buf: &[u8], at: usize) -> (u32, u32) {
        (be32(buf, at), be32(buf, at + 4))
    }

    /// The point of the whole module: a tree of a root over two leaves
    /// gives up every record, in the tree's own order.
    ///
    /// Reading the root alone -- which is what each of the four trees
    /// did before -- returns the KEYS of a node as though they were
    /// records, so this is the difference between 6 runs and 2 wrong
    /// ones.
    #[test]
    fn a_two_level_tree_yields_every_record_in_order() {
        let sb = v5_superblock();
        let blocks = std::collections::HashMap::from([
            (1u32, node(&sb, 0, 1, 1, &[(10, 2), (700, 3)])),
            (2u32, leaf(&sb, 0, 2, &[(10, 6), (280, 8), (536, 4)])),
            (3u32, leaf(&sb, 0, 3, &[(700, 12), (900, 2), (950, 5)])),
        ]);

        let out = walk(&sb, bno(), 0, 1, 2, |b| Ok(blocks[&b].clone()), decode_run)
            .expect("a two-level tree walks");

        assert_eq!(
            out,
            vec![(10, 6), (280, 8), (536, 4), (700, 12), (900, 2), (950, 5)],
            "left to right, leaf by leaf"
        );
    }

    /// A single-level tree is the root and nothing else, which is the
    /// shape every one of these trees had to be before.
    #[test]
    fn a_one_level_tree_is_read_from_its_root() {
        let sb = v5_superblock();
        let root = leaf(&sb, 0, 1, &[(10, 6), (280, 8)]);
        let out = walk(&sb, bno(), 0, 1, 1, |_| Ok(root.clone()), decode_run)
            .expect("a one-level tree walks");
        assert_eq!(out, vec![(10, 6), (280, 8)]);
    }

    /// The level a child states has to be the one its parent points to
    /// it as. Without it a cycle back to the root reads as a deeper
    /// tree rather than as the loop it is.
    #[test]
    fn a_child_that_disagrees_about_its_level_is_refused() {
        let sb = v5_superblock();
        let blocks = std::collections::HashMap::from([
            (1u32, node(&sb, 0, 1, 1, &[(10, 2)])),
            // The parent points to this as a leaf; it says it is a node.
            (2u32, node(&sb, 0, 2, 1, &[(10, 3)])),
        ]);
        let err = walk(&sb, bno(), 0, 1, 2, |b| Ok(blocks[&b].clone()), decode_run)
            .expect_err("a child at the wrong level is not read");
        assert!(
            format!("{err}").contains("level"),
            "the message should name the disagreement: {err}"
        );
    }

    /// A block belonging to another group decodes into entirely
    /// plausible records, which is why the owner is checked rather than
    /// trusted.
    #[test]
    fn a_block_owned_by_another_group_is_refused() {
        let sb = v5_superblock();
        let blocks = std::collections::HashMap::from([
            (1u32, node(&sb, 0, 1, 1, &[(10, 2)])),
            (2u32, leaf(&sb, 1, 2, &[(10, 6)])),
        ]);
        let err = walk(&sb, bno(), 0, 1, 2, |b| Ok(blocks[&b].clone()), decode_run)
            .expect_err("a block from another group is not read");
        assert!(matches!(err, Error::BlockIdentityMismatch { .. }), "{err}");
    }

    /// Nine levels, each block pointing at eight children, is a
    /// filesystem no image has and a walk no budget-free descent
    /// survives.
    ///
    /// Every block here passes every identity check -- it genuinely is
    /// the block at its own address, stating a level one below its
    /// parent's -- so nothing but the visit budget stops it. Eight
    /// children per node over nine levels is ~19 million visits, and
    /// the record vector grows per leaf, so unbounded it is memory
    /// exhaustion rather than a hang anyone would see as one.
    #[test]
    fn a_tree_wider_than_the_group_is_stopped() {
        let sb = v5_superblock();
        let mut blocks = std::collections::HashMap::new();
        blocks.insert(1u32, leaf(&sb, 0, 1, &[(10, 6)]));
        for b in 2u32..=9 {
            let children: Vec<(u32, u32)> = (0..8).map(|i| (10 * i, b - 1)).collect();
            blocks.insert(b, node(&sb, 0, b, (b - 1) as u16, &children));
        }

        let err = walk(&sb, bno(), 0, 9, 9, |b| Ok(blocks[&b].clone()), decode_run)
            .expect_err("a walk wider than the group is stopped");
        assert!(
            format!("{err}").contains("more blocks than the group holds"),
            "{err}"
        );
    }

    /// A NODE OF AN INTERVAL TREE HOLDS TWO KEYS PER ENTRY.
    ///
    /// The reverse-mapping tree's node entries carry the lowest key in
    /// the subtree below them and the highest, so a search for an
    /// overlapping range can tell whether it need descend. `xfs_db`
    /// prints them as one row of ten fields --
    /// `[startblock,owner,offset,attrfork,bmbtblock,startblock_hi,...]`
    /// -- which is two twenty-byte keys, not one forty-byte key.
    ///
    /// Reading it as one key puts the pointer array twenty bytes per
    /// entry too early, so the pointers come out of the middle of the
    /// key array. On a real filesystem that read as block zero, and
    /// block zero is the superblock: "rmapbt block 0 has magic XFSB".
    #[test]
    fn a_node_of_an_interval_tree_keeps_its_pointers_after_both_keys() {
        let sb = v5_superblock();
        let shape = crate::rmap::shape();
        assert!(shape.overlapping, "the reverse map is the interval tree");

        let space = sb.blocksize as usize - V5_HEADER_LEN;
        let per_entry = 2 * shape.key_len + PTR_LEN;
        let node_max = maxrecs(space, per_entry);

        // A record per leaf, so what comes back says which leaf was
        // reached rather than only that something was.
        let leaf_at = |agblock: u32, startblock: u32| -> Vec<u8> {
            let mut buf = vec![0u8; sb.blocksize as usize];
            let at = V5_HEADER_LEN;
            crate::rmap::encode(
                &mut buf,
                at,
                &crate::rmap::Rmap {
                    startblock,
                    blockcount: 4,
                    owner: 131,
                    offset: 0,
                },
            );
            buf[offsets::MAGIC..offsets::MAGIC + 4].copy_from_slice(&shape.magic_v5.to_be_bytes());
            buf[offsets::LEVEL..offsets::LEVEL + 2].copy_from_slice(&0u16.to_be_bytes());
            buf[offsets::NUMRECS..offsets::NUMRECS + 2].copy_from_slice(&1u16.to_be_bytes());
            let blkno = crate::alloc_btree::expected_blkno(&sb, 0, agblock);
            buf[offsets::BLKNO..offsets::BLKNO + 8].copy_from_slice(&blkno.to_be_bytes());
            buf[offsets::UUID..offsets::UUID + 16].copy_from_slice(&sb.meta_uuid);
            buf[offsets::OWNER..offsets::OWNER + 4].copy_from_slice(&0u32.to_be_bytes());
            let crc = crc32c_with_zeroed_crc(&buf, offsets::CRC);
            buf[offsets::CRC..offsets::CRC + 4].copy_from_slice(&crc.to_le_bytes());
            buf
        };

        let mut root = vec![0u8; sb.blocksize as usize];
        // Two entries. Each key is written twice -- low then high --
        // exactly as the kernel writes them, and the pointers follow
        // room for `node_max` PAIRS.
        for (i, &(low, high, _child)) in [(10u32, 13u32, 2u32), (100, 103, 3)].iter().enumerate() {
            let key_at = V5_HEADER_LEN + i * 2 * shape.key_len;
            let rec = |startblock| crate::rmap::Rmap {
                startblock,
                blockcount: 4,
                owner: 131,
                offset: 0,
            };
            crate::rmap::encode_key(&mut root, key_at, &rec(low));
            crate::rmap::encode_key(&mut root, key_at + shape.key_len, &rec(high));
        }
        let ptrs = V5_HEADER_LEN + node_max * 2 * shape.key_len;
        root[ptrs..ptrs + 4].copy_from_slice(&2u32.to_be_bytes());
        root[ptrs + 4..ptrs + 8].copy_from_slice(&3u32.to_be_bytes());
        root[offsets::MAGIC..offsets::MAGIC + 4].copy_from_slice(&shape.magic_v5.to_be_bytes());
        root[offsets::LEVEL..offsets::LEVEL + 2].copy_from_slice(&1u16.to_be_bytes());
        root[offsets::NUMRECS..offsets::NUMRECS + 2].copy_from_slice(&2u16.to_be_bytes());
        let blkno = crate::alloc_btree::expected_blkno(&sb, 0, 1);
        root[offsets::BLKNO..offsets::BLKNO + 8].copy_from_slice(&blkno.to_be_bytes());
        root[offsets::UUID..offsets::UUID + 16].copy_from_slice(&sb.meta_uuid);
        root[offsets::OWNER..offsets::OWNER + 4].copy_from_slice(&0u32.to_be_bytes());
        let crc = crc32c_with_zeroed_crc(&root, offsets::CRC);
        root[offsets::CRC..offsets::CRC + 4].copy_from_slice(&crc.to_le_bytes());

        let blocks = std::collections::HashMap::from([
            (1u32, root),
            (2u32, leaf_at(2, 10)),
            (3u32, leaf_at(3, 100)),
        ]);

        let out = walk(
            &sb,
            shape,
            0,
            1,
            2,
            |b| Ok(blocks[&b].clone()),
            crate::rmap::decode,
        )
        .expect("a two-level interval tree walks");

        assert_eq!(
            out.iter().map(|r| r.startblock).collect::<Vec<_>>(),
            vec![10, 100],
            "both leaves were reached, in order"
        );
    }

    // -----------------------------------------------------------------
    // Laying a tree out again
    // -----------------------------------------------------------------

    fn encode_run(buf: &mut [u8], at: usize, run: &(u32, u32)) {
        buf[at..at + 4].copy_from_slice(&run.0.to_be_bytes());
        buf[at + 4..at + 8].copy_from_slice(&run.1.to_be_bytes());
    }

    /// Runs at every third block, so each one is its own record and
    /// none of them merge.
    fn runs(n: usize) -> Vec<(u32, u32)> {
        (0..n).map(|i| (100 + i as u32 * 3, 1)).collect()
    }

    /// How many records a leaf and a node hold at this block size,
    /// which every count below is stated against.
    fn capacities() -> (usize, usize) {
        let space = 4096 - V5_HEADER_LEN;
        (
            maxrecs(space, bno().record_len),
            maxrecs(space, bno().key_len + PTR_LEN),
        )
    }

    /// The counts a plan produces, stated rather than derived, because
    /// getting them from the same arithmetic the code uses would agree
    /// with a mistake.
    #[test]
    fn a_plan_grows_a_level_when_the_records_stop_fitting() {
        let sb = v5_superblock();
        let (leaf, _node) = capacities();
        assert_eq!(leaf, 505, "505 eight-byte records in 4096 - 56 bytes");

        let plan_for = |n| plan(bno(), sb.blocksize, sb.is_v5(), n).expect("a legal plan");

        // No records is still a tree: one empty leaf, which is the root.
        assert_eq!(plan_for(0), vec![1]);
        assert_eq!(plan_for(1), vec![1]);
        assert_eq!(plan_for(leaf), vec![1], "a full root is still one block");
        assert_eq!(
            plan_for(leaf + 1),
            vec![2, 1],
            "one record more than a root holds is two leaves under a root"
        );
        assert_eq!(plan_for(leaf * 2), vec![2, 1]);
        assert_eq!(plan_for(leaf * 2 + 1), vec![3, 1]);
    }

    /// Every block below the root holds at least half of what it could,
    /// which is what `xfs_repair` requires and what filling greedily
    /// would break: 506 records into 505 + 1 leaves the second leaf
    /// with one record in it.
    #[test]
    fn no_block_below_the_root_is_less_than_half_full() {
        let sb = v5_superblock();
        let (leaf, _) = capacities();

        for n in [leaf + 1, leaf + 2, leaf * 2 - 1, leaf * 3 + 7, 5000] {
            let levels = plan(bno(), sb.blocksize, sb.is_v5(), n).expect("a legal plan");
            let counts = share(n, levels[0]);
            let least = *counts.iter().min().expect("at least one leaf");
            assert!(
                least >= leaf / 2,
                "{n} records over {} leaves put {least} in one, under the {} minimum",
                levels[0],
                leaf / 2
            );
            assert_eq!(counts.iter().sum::<usize>(), n, "every record is somewhere");
        }
    }

    /// THE ROUND TRIP. A tree laid out from a list of records gives that
    /// list back when it is walked, at whatever depth the records
    /// needed.
    ///
    /// This is the whole contract in one assertion: the walker is the
    /// reader the rest of the driver uses, so a tree it agrees with is
    /// a tree the driver can read, and the records coming back in order
    /// is what makes the tree a tree rather than a heap.
    #[test]
    fn a_tree_laid_out_again_walks_back_to_the_records_it_was_given() {
        let sb = v5_superblock();

        for n in [0usize, 1, 200, 505, 506, 1200, 3000] {
            let records = runs(n);
            let levels = plan(bno(), sb.blocksize, sb.is_v5(), n).expect("a legal plan");
            let total: usize = levels.iter().sum();
            // Block 1 upwards; the group's own headers are below that.
            let blocks: Vec<u32> = (1..=total as u32).collect();

            let built = build(
                &sb,
                bno(),
                0,
                &records,
                &blocks,
                encode_run,
                // A free-space entry holds one key, and it is the key
                // of the first record beneath it.
                |buf: &mut [u8], at, runs: &[(u32, u32)]| encode_run(buf, at, &runs[0]),
            )
            .expect("a tree lays out");

            assert_eq!(built.len(), total, "{n}: one block per block planned");
            let by_block: std::collections::HashMap<u32, Vec<u8>> =
                built.into_iter().map(|b| (b.agblock, b.bytes)).collect();

            let root = *blocks.last().expect("at least one block");
            let out = walk(
                &sb,
                bno(),
                0,
                root,
                levels.len() as u32,
                |b| Ok(by_block[&b].clone()),
                decode_run,
            )
            .unwrap_or_else(|e| panic!("{n} records: walking what was just built failed: {e}"));

            assert_eq!(out, records, "{n}: the records came back changed");
        }
    }

    /// The number of blocks is the plan's, not the caller's idea of it.
    #[test]
    fn laying_out_over_the_wrong_number_of_blocks_is_refused() {
        let sb = v5_superblock();
        let records = runs(600);
        let err = build(
            &sb,
            bno(),
            0,
            &records,
            &[1, 2],
            encode_run,
            |buf: &mut [u8], at, runs: &[(u32, u32)]| encode_run(buf, at, &runs[0]),
        )
        .expect_err("two blocks cannot hold 600 records");
        assert!(format!("{err}").contains("needs 3 blocks"), "{err}");
    }

    /// A depth no tree has is refused before a block is read, so a
    /// corrupt AGF cannot make the walk allocate its way through nine
    /// levels of nothing.
    #[test]
    fn an_impossible_depth_is_refused_before_anything_is_read() {
        let sb = v5_superblock();
        for levels in [0, u32::from(MAX_LEVELS) + 1] {
            let err = walk(
                &sb,
                bno(),
                0,
                1,
                levels,
                |_| panic!("no block should be read"),
                decode_run,
            )
            .expect_err("an impossible depth is refused");
            assert!(format!("{err}").contains("not a tree"), "{err}");
        }
    }
}

/// Which of a block's first `n` entries `xfs_btree_lookup` stops at for an
/// `XFS_LOOKUP_LE` search of `target`, by its own binary search: the entry
/// whose key equals it, or the last one it saw below it. `None` where every
/// key it compared is above the target.
///
/// Not a scan for the greatest key at or below the target. On a block whose
/// keys are in order the two agree; on one whose keys are not, this picks
/// what Linux picks (#677).
fn search_le(n: usize, target: u64, key: impl Fn(usize) -> u64) -> Option<usize> {
    use std::cmp::Ordering;
    // Linux's own indices: one-based, both bounds inclusive, so that the
    // entries it compares on an unordered block are the ones compared here.
    let (mut low, mut high, mut keyno) = (1usize, n, 0usize);
    let mut diff = Ordering::Greater;
    while low <= high {
        keyno = (low + high) >> 1;
        diff = key(keyno - 1).cmp(&target);
        match diff {
            Ordering::Less => low = keyno + 1,
            Ordering::Greater => high = keyno - 1,
            Ordering::Equal => break,
        }
    }
    if diff == Ordering::Greater {
        keyno = keyno.saturating_sub(1);
    }
    keyno.checked_sub(1)
}

/// The record with the greatest key at or below `target` in one of a
/// group's trees, read as `xfs_btree_lookup` with `XFS_LOOKUP_LE` reads it:
/// one block per level, root to leaf, each checked by [`parse_block`] as the
/// walk checks it. `None` where no record's key is at or below the target.
///
/// `key_at` reads the key that begins at a byte offset, and is used both on
/// a node's keys and on a leaf's records, so it suits a tree whose record
/// begins with its key (the inode trees, the free-space trees by block).
/// A node whose keys are all above the target sends the search down its
/// first child, as Linux does, and the leaf then has nothing at or below.
///
/// # Errors
///
/// As [`walk`], for the blocks on the path only.
#[allow(clippy::too_many_arguments)]
pub fn lookup_le<T, F, K, D>(
    sb: &Superblock,
    shape: Shape,
    agno: u32,
    root: u32,
    levels: u32,
    target: u64,
    mut read_agblock: F,
    key_at: K,
    decode: D,
) -> Result<Option<T>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
    K: Fn(&[u8], usize) -> u64,
    D: FnOnce(&[u8], usize) -> T,
{
    if levels == 0 || levels > u32::from(MAX_LEVELS) {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {} claims {levels} levels, which is not a tree",
            shape.name
        )));
    }
    let (mut agblock, mut level) = (root, (levels - 1) as u16);
    loop {
        let buf = read_agblock(agblock)?;
        let node = parse_block(&buf, sb, shape, agno, agblock, level)?;
        let n = usize::from(node.numrecs);
        if node.level == 0 {
            let end = node.body + n * shape.record_len;
            if end > buf.len() {
                return Err(Error::BadSuperblock(format!(
                    "AG {agno}: {} leaf {agblock} needs {end} bytes for its {n} records \
                     but is only {} long",
                    shape.name,
                    buf.len()
                )));
            }
            let at = |i: usize| node.body + i * shape.record_len;
            return Ok(search_le(n, target, |i| key_at(&buf, at(i))).map(|i| decode(&buf, at(i))));
        }
        if n == 0 {
            return Err(Error::BadSuperblock(format!(
                "AG {agno}: {} node {agblock} has no entries to descend through",
                shape.name
            )));
        }
        let width = shape.keys_per_entry() * shape.key_len;
        let first = node.body + node.maxrecs * width;
        let end = first + n * PTR_LEN;
        if end > buf.len() {
            return Err(Error::BadSuperblock(format!(
                "AG {agno}: {} node {agblock} needs {end} bytes for its pointer array \
                 but is only {} long",
                shape.name,
                buf.len()
            )));
        }
        let i = search_le(n, target, |i| key_at(&buf, node.body + i * width)).unwrap_or(0);
        agblock = be32(&buf, first + i * PTR_LEN);
        level = node.level - 1;
    }
}

/// What a damage-tolerant walk of one of a group's trees reached.
#[derive(Debug)]
pub(crate) struct SalvageWalk<T> {
    /// Records from every leaf reached, in the order visited.
    pub records: Vec<T>,
    /// The tree's blocks that were read and used.
    pub blocks: Vec<u32>,
    /// What was wrong, and where: the group block, the kind, and what was
    /// seen.
    pub problems: Vec<(u32, crate::salvage::DamageKind, String)>,
    /// A pointer led back to a block already visited.
    pub cycle: bool,
}

/// Walk one of a group's trees for salvage, keeping what can be read.
///
/// The checks are [`parse_block`]'s, made one at a time: a block whose
/// magic is wrong, which belongs to another volume or group, records
/// another address, or sits at a level its parent did not expect is
/// reported and not decoded. A block that fails only its checksum is
/// reported and used. A record count larger than the block holds is cut
/// to what it holds, and a record `decode` refuses is reported and
/// skipped. `read_agblock` returns `None` for a block that cannot be read.
