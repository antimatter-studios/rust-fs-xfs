### Fixed

- **A new inode belongs to uid 0, gid 0 and project 0 whatever slot it
  takes** (#762). A file, directory or symlink created in the slot of a
  removed file kept that file's owner, group and project id, and was
  charged to their quotas.
