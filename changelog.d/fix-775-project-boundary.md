### Fixed

- **A link or a rename into another project's directory is refused, as the
  kernel refuses it** (#775). A directory marked PROJINHERIT (`chattr +P`)
  took in an inode of another project, which then sat in the project's tree
  without being charged to it. `Filesystem::link`, `rename` and
  `rename_in_directory` now return the new `Error::CrossesProjects`, the C
  ABI's errno is `EXDEV`, and `ln` and `mv` exit 4. Nothing is written. A
  `match` on `Error` without a wildcard arm needs the new variant.
