### Fixed

- **A new inode takes its project, flags and extent-size hints from its
  parent, as the kernel's does** (#767). A create under a directory marked
  PROJINHERIT (`chattr +P`) put the inode in project 0, so it escaped the
  directory's project quota. It is now in the parent's project and charged
  to it, and a create the project's hard limit forbids is refused. Files
  and subdirectories also take the sync, noatime, nodump, nodefrag,
  filestream and DAX flags and the extent-size and CoW extent-size hints.
