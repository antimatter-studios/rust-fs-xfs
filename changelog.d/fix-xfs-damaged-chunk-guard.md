### Fixed

- **No file is created where Linux cannot read it.** v0.14.2 and earlier releases could damage a batch of inodes, and Linux refuses every file in it. A create there, or a new name in a directory there, is now refused, nothing is changed, and the message says what to do: copy the files off with this driver, then reformat the volume and copy them back. With this damage, do not run `xfs_repair`.
