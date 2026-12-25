### Fixed

- **A symlink is refused in a directory marked NOSYMLINKS, as the kernel
  refuses it** (#776). `Filesystem::create_symlink` made one in a directory
  marked with `xfs_io -c 'chattr +n'`. It now returns the new
  `Error::SymlinksNotAllowed`, the C ABI's errno is `EPERM`, and
  `ln --symbolic` exits 4. Nothing is written. A `match` on `Error` without
  a wildcard arm needs the new variant.
