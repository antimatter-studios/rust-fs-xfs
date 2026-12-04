### Fixed

- **A v4 volume without inode alignment opens its inode B+tree.**
  `inode_btree::Trees::open` held every inode chunk to `sb_inoalignmt`
  even when the superblock's align bit was clear, so a v4 volume with the
  bit clear, a nonzero `sb_inoalignmt` and a chunk off it was refused as
  corrupt. The alignment now applies where Linux's `xfs_has_align` says it
  does: every v5 volume, and a v4 volume with the align bit set (#678).
