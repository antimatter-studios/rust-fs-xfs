### Fixed

- **A logged inode names the cluster Linux replays, in every allocation
  group.** An inode log item's cluster buffer was counted from the start of
  the device. Linux counts it from the start of the inode's allocation group,
  so on a volume whose groups are not a whole number of inode clusters long
  (for example 1 KiB blocks with 512-byte inodes and 262,152 blocks a group),
  every change to an inode in group 1 or later named a buffer straddling two
  clusters, and the kernel's log recovery read and wrote the wrong range. The
  buffer is now found as `xfs_imap` finds it: with Linux's cluster size,
  which falls back to 8 KiB when `sb_inoalignmt` cannot hold the scaled one,
  and from the inode B+tree where chunks are not aligned. A change to an
  inode whose cluster would run past the end of its group is refused before
  anything is written (#670, #674).

### Deprecated

- `InodeBuffer::containing(offset, cluster_bytes)` counts from the start of
  the device and is exact only in group 0 or when groups are whole clusters.
  Use `Filesystem::inode_buffer(ino)`, or `InodeBuffer::in_chunk` with the
  chunk's start.
