### Fixed

- **A new inode uses the timestamp and extent-count encoding of its
  volume** (#773). On a volume with `bigtime` or `nrext64`, a file,
  directory or symlink created in a slot no file had used was left in the
  legacy encoding, whose times end in 2038. It now has the `BIGTIME` and
  `NREXT64` flags the kernel's own create gives it, with its times and
  extent counts stored to match. An inode made before this keeps the
  encoding it has, which stays valid.
