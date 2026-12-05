### Changed

- **Logging an inode on a volume without inode alignment reads one inode
  B+tree path.** On a volume made with `-i align=0`, or a v4 volume without
  the align bit, finding a logged inode's cluster reads the group's inode
  header and the inode B+tree blocks from root to leaf, as Linux's
  `xfs_imap_lookup` does, instead of both inode trees in full, twice. A
  create and unlink loop on such a volume reads about a fifth less from the
  device.
