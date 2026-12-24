### Fixed

- **A short-form directory's entry offsets are given out again** (#763,
  #768). They only ever went up. After about 14 renames of a 250-byte
  name they were past what one directory block holds, and the kernel
  refused to read the directory; after about 247, every create and rename
  in it was refused. A new entry now goes in the first free gap once the
  end is reached, and the entries are laid out again when there is none.
  A directory an earlier release left in that state is put right by the
  next create, rename or removal in it.
- **A create that takes a 2 KiB inode's directory past one directory
  block** lays it out in leaf form instead of being refused (#763).
