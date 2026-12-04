### Fixed

- **A logged inode names the cluster Linux replays, in every allocation
  group.** An inode log item's cluster buffer was counted from the start of
  the device. Linux counts it from the start of the inode's allocation group,
  so on a volume whose groups are not a whole number of inode clusters long
  (for example 1 KiB blocks with 512-byte inodes and 262,152 blocks a group),
  every change to an inode in group 1 or later named a buffer straddling two
  clusters, and the kernel's log recovery read and wrote the wrong range. The
  buffer is now counted as `xfs_imap` counts it (#670, #674).
