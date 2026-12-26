### Changed

- **A file is no longer created where the kernel would make it realtime**
  (#777). In a directory marked RTINHERIT (`chattr +t`, or
  `mkfs.xfs -d rtinherit=1`) on a volume with a realtime section, the file
  was made on the data device instead, and nobody was told. The driver cannot
  write or remove a realtime file, so the create is now refused with
  `UnsupportedFeature` (ENOTSUP) and changes nothing. Directories, symlinks
  and volumes without a realtime section are unaffected.
