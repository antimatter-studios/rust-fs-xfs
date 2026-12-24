# Changelog

Notable changes to `rust-fs-xfs` (published as `am-fs-xfs` until its last version), newest first. This is a `0.x` crate, so the
**minor** is the compatibility boundary: a minor bump may break API, a patch
never does.

Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.16.0] — 2026-12-26

### Added

- Releases carry the command-line tools for Windows, as `windows-x86_64` and `windows-arm64` zips.

### Changed

- **The C ABI is behind an `ffi` feature, off by default** (#641). `capi`
  and rust-fs-core's `ffi` module beneath it compile only with
  `features = ["ffi"]`, so a Rust crate depending on this one no longer
  links a second copy of core's `fs_core_*` symbols. A consumer of the C
  ABI (the static library and `include/fs_xfs.h`) must now ask for
  `ffi`; `chore staticlib` does. The crate adopts rust-fs-core 0.7.2, and
  `chore check:c-abi-symbols` checks the built archive against both
  headers with `scripts/check-ffi-symbols.sh` (the same scan core's shared
  check runs, until core releases it).

- **A file is no longer created where the kernel would make it realtime**
  (#777). In a directory marked RTINHERIT (`chattr +t`, or
  `mkfs.xfs -d rtinherit=1`) on a volume with a realtime section, the file
  was made on the data device instead, and nobody was told. The driver cannot
  write or remove a realtime file, so the create is now refused with
  `UnsupportedFeature` (ENOTSUP) and changes nothing. Directories, symlinks
  and volumes without a realtime section are unaffected.

### Fixed

- **A link or a rename into another project's directory is refused, as the
  kernel refuses it** (#775). A directory marked PROJINHERIT (`chattr +P`)
  took in an inode of another project, which then sat in the project's tree
  without being charged to it. `Filesystem::link`, `rename` and
  `rename_in_directory` now return the new `Error::CrossesProjects`, the C
  ABI's errno is `EXDEV`, and `ln` and `mv` exit 4. Nothing is written. A
  `match` on `Error` without a wildcard arm needs the new variant.

- **A new inode uses the timestamp and extent-count encoding of its
  volume** (#773). On a volume with `bigtime` or `nrext64`, a file,
  directory or symlink created in a slot no file had used was left in the
  legacy encoding, whose times end in 2038. It now has the `BIGTIME` and
  `NREXT64` flags the kernel's own create gives it, with its times and
  extent counts stored to match. An inode made before this keeps the
  encoding it has, which stays valid.

- **A new inode takes its project, flags and extent-size hints from its
  parent, as the kernel's does** (#767). A create under a directory marked
  PROJINHERIT (`chattr +P`) put the inode in project 0, so it escaped the
  directory's project quota. It is now in the parent's project and charged
  to it, and a create the project's hard limit forbids is refused. Files
  and subdirectories also take the sync, noatime, nodump, nodefrag,
  filestream and DAX flags and the extent-size and CoW extent-size hints.

- **A create refused for its inherited ACL leaves no name behind** (#764).
  A new inode's inherited ACLs are written in the create's own record. They
  used to follow it in records of their own, so on a volume with no block
  left for them `create_file` and `create_directory` returned an error with
  the file already in the directory, without its ACLs, and a retry got
  `AlreadyExists`.

- **A symlink is refused in a directory marked NOSYMLINKS, as the kernel
  refuses it** (#776). `Filesystem::create_symlink` made one in a directory
  marked with `xfs_io -c 'chattr +n'`. It now returns the new
  `Error::SymlinksNotAllowed`, the C ABI's errno is `EPERM`, and
  `ln --symbolic` exits 4. Nothing is written. A `match` on `Error` without
  a wildcard arm needs the new variant.

- **A new inode belongs to uid 0, gid 0 and project 0 whatever slot it
  takes** (#762). A file, directory or symlink created in the slot of a
  removed file kept that file's owner, group and project id, and was
  charged to their quotas.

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

## [0.15.0] — 2026-12-17

### Added

- `chore prove` runs every task the Linux CI jobs run (unit, lint, the script tests, fixtures, tools, the image, full, new-kernel and VM tiers, the staged CLI and semver) one after another, keeps going after a failure, and ends with a verdict naming each task and its log. A script test fails when a Linux CI command has no task in `prove`.

- **A linux-arm64 tarball ships with every release.** Beside darwin-arm64 and
  linux-x86_64, each release attaches `rust-fs-xfs-<version>-linux-arm64.tar.gz`
  with the same checksum and attestation. Its packaged tools answer `--version`
  on an aarch64 host before the tarball is attached.

- `fs.xfs TARGET write --atomic PATH` replaces a file in one step: the bytes on stdin go to a temporary file beside PATH, private to its owner until it has PATH's owner, attributes and ACL, then given PATH's mode and renamed over PATH in one logged record, so a crash leaves the old file or the new one, never a mix and never no file. The new contents may be any length. The new file does not keep PATH's inode flags, project id, creation or access time. It refuses with exit 3 and changes nothing on a v4 volume, for a file with more than one name, an immutable or append-only file, a real-time file, a file whose extents are in a B+tree, a file not owned by root while quota accounting is on, and when the new contents need more than one extent. `write` without `--atomic` still overwrites in place, and the help and README now say that a crash during `write --at` can leave the range half written.

- `fs.xfs TARGET export [--recursive] PATH DEST` copies a file, or a directory tree, out of the image through rust-fs-core's shared transfer: fixed chunks, a local file published only when complete, no replacing without `--replace`, `--verify`, `--preserve=links,times,sparse`, and every item of a tree reported as completed, skipped, refused or failed.

- `fs.xfs import --preserve=times,links` keeps modification and access times, hard links to a file already published, and symbolic links, which are created and never followed. A link or a time the format or the driver cannot hold is refused for that item in the shared report.

- `fs.xfs TARGET import [--recursive] [--replace] [--verify] SOURCE PATH` streams a local file, stdin or a local tree into the image through rust-fs-core's shared import: the bytes go to a staged file beside PATH, the volume is released clean, and the staged file is renamed to PATH only when complete. `--replace` replaces an existing PATH in that one rename, a failed import removes its staged file and leaves PATH as it was, and `--verify` reads the persisted file back before publishing.

- `fs.xfs TARGET ln TARGETPATH PATH` creates hard links, and `ln -s TARGETTEXT PATH` creates symbolic links on v5 volumes, with read-only refusal checks and a clean journal release.

- **`fs.xfs mv SOURCE PATH` gives a name a new one** through the driver's
  journalled `rename`: in place or into another directory, a directory with
  its `..`, and over a name already at PATH as `rename(2)` replaces it, a
  file by a file and an empty directory by a directory. PATH is the new name
  itself, not a directory to move into. It reports
  `{"path": ..., "moved": true}` and releases the volume clean, so
  `get dirty` is `false` afterwards. A missing SOURCE or parent, the root,
  `.` and `..`, a directory moved beneath itself, a file over a directory, a
  directory over anything else or over one with entries are refused for the
  reason the Linux kernel gives, and a v4 volume (exit 3) and a log holding
  records are refused too, all before the image is opened for writing; a
  replacement the driver does not make is refused with its reason (exit 3)
  before anything is written (#520).

- `fs.xfs TARGET truncate PATH SIZE` changes a regular file's byte length, releases blocks past a shorter end and reads zeros after growth, with read-only refusal checks and a clean release.

- `fs.xfs xattr PATH` lists extended attribute names and byte sizes as JSON or text; `xattr PATH NAME` reads a raw value to stdout or `-o FILE`, without writing the image.

- `fs.xfs export --recursive --preserve=xattrs` writes each item's extended attributes to the host, and `fs.xfs import --recursive --preserve=xattrs` stores the host's attributes in the image. An attribute in a namespace XFS cannot hold, or one the host refuses, refuses its item in the shared report and is never dropped; `--preserve=xattrs` without `--recursive`, or with `sparse`, is a usage error.

- `fs.xfs ls --recursive` (`-R`) walks a tree in byte-sorted depth-first order with finite depth and entry bounds, volume-absolute paths, symlink and directory-loop safety, and partial reports on failure.

- `fs.xfs mkdir --parents` (`-p`) creates missing directory chains on one writable mount and releases the volume clean. Existing directories succeed without writing; files, symlinks and invalid names are refused before creating any part of the chain.

- **`fs.xfs rm PATH` and `fs.xfs rmdir PATH` remove a name** through the
  driver's journalled `unlink_file` and `remove_directory`. `rm` takes away
  a name that is not a directory (a symlink, never what it points at), and
  the file goes with its last name; `rmdir` takes away an empty directory.
  Both report `{"path": ..., "removed": true}` and release the volume clean,
  so `get dirty` is `false` afterwards. A missing path, a directory given to
  `rm`, anything but a directory given to `rmdir`, a directory with entries,
  `.`, `..` and the root are refused for the reason the Linux kernel gives,
  and a v4 volume (exit 3) and a log holding records are refused too, all
  before the image is opened for writing (#519).

- `fs_xfs::salvage::inode_chunks` and `free_extents` walk an allocation group's inode and free-space B+trees without a mount, using a block that fails only its checksum and reporting and skipping one that belongs elsewhere, so the records of every intact leaf are kept.
- `fs_xfs::salvage::find_inodes_in_chunks` scans only the inode chunks a tree names, far less to read than a scan of the whole device.

- `fs_xfs::salvage` reads the superblocks, allocation group headers and log of a damaged volume without mounting it: each structure is decoded past a failed checksum or a wrong identity where its bytes allow, every failure is returned as a finding with its kind, severity and byte range, and the volume's geometry is chosen from the copies that agree, scanning for them when the primary is unreadable. Nothing is written.
- `Superblock::parse_lenient`, `Superblock::checksum_matches`, `Superblock::geometry_differences`, `Superblock::ag_offset`, `Agf::decode` and `Agi::decode` expose the pieces those reads are built from.

- `fs_xfs::salvage::find_inodes` scans any byte range for inode records, live, free and damaged, each with its checksum result and its damage, and `read_inode` reads one by number without a mount.
- `fs_xfs::salvage::walk_extents` follows an inode's data fork (inline data, an extent list, or a block-map B+tree) as far as it can be followed: a map block that fails only its checksum is used and reported, one that belongs elsewhere is reported and skipped, and the walk says why it ended. `read_mapped` reads the file through that map.
- `Inode::decode_unverified` decodes an inode core without its checksum, identity and structural checks.

- `fs_xfs::salvage::directory_entries` reads the names a directory holds without a mount, from a short-form directory or every data block its map reaches; a record that does not check out is reported and skipped, the read resuming at the next record boundary, and a block another directory owns is reported and not read.
- `fs_xfs::salvage::rebuild_tree` rebuilds parent claims among scanned inodes from those listings, so files whose directory is destroyed are kept as orphans rather than lost.

- `fs.xfs stat PATH` reports identity, type, permissions, owner, links, size,
  allocated bytes, device numbers, symlink targets and every timestamp to the
  nanosecond. XFS inode metadata is nested under `xfs`, unknown flag bits are
  retained as hex, and v4 creation times are null. Symlinks are reported without
  following them; paths retain their raw byte handling (#517).

- `fs_xfs::layers::XfsVolume` implements rust-fs-core's `VolumeAPI`, `OpenVolume`, `PrimitiveAPI` and `FileAPI`, so a caller reads an XFS volume the way it reads every other rust-fs driver. `open` mounts strictly, replaying a dirty log in memory; `open_for_salvage` opens whatever survives.
- `fs_xfs::layers::XfsSalvage` implements the shared salvage verbs over inode records: find candidates, walk extents, rebuild the tree, report damage, read by extent and materialize. Walks carry file offsets, so a sparse file rebuilds in place through `ExtentWalk::plan()`, and every parent claim carries its directory entry's name.

- `fs.xfs TARGET write --at BYTES PATH` writes stdin into an existing regular file starting at that byte, in place and without truncating it, and reports `{"path", "at", "bytes", "size"}`. Writing past the end, or into a hole or an unwritten extent, is refused with exit 3, and every refusal leaves the image byte-identical.

### Changed

- `fs.xfs write` and `write --at` avoid forcing their temporary stdin copies to disk, reducing disk writes while keeping the image's durability guarantees.

- `fs.xfs ls --recursive` uses rust-fs-core 0.4.3's shared arguments, help, defaults and bound-reached errors. The defaults remain depth 64 and 100000 entries, and a reached bound retains the same partial report, error wording and exit status.

- `fs_xfs::salvage::read_mapped` retries a failed read a sector at a time, so a bad sector or the end of a truncated image loses only the sectors that do not read, not the whole piece of the file.

- `fs_xfs::salvage` speaks rust-fs-core's evidence types (`Extent`, `Damage`, `DamageKind`, `Severity`, `Integrity`, `WalkEnd`).
- rust-fs-core moves to =0.5.1 from crates.io with its `layers` feature, and serde is a dependency, for the candidate detail.

- **A missing path is the `not_found` error kind.** `fs.xfs`'s `ls`, `ls -R`, `stat` and `read` report a path that does not exist with `"kind": "not_found"` beside `error` and `code` in the JSON error, still exit 1, so a script tells it by that field rather than by the message. Built on rust-fs-core 0.4.2, for `CliError::not_found`.

- **`fs.xfs`'s namespace verbs exit 4 when the volume's state refuses them
  (#573).** `rm`, `rmdir`, `mv`, `ln`, `mkdir` and `truncate` return
  `refused`, exit 4, with `"code": 4` in the JSON error, when they meet a
  directory that is not empty, a name already there, a missing target or a
  part of the path that is not a directory. They returned 1 before. Every
  other failure keeps its status, as the CLI contract has it.
- **Built on rust-fs-core 0.3.17**, for `CliError::refused_by_state`.

- **Logging an inode on a volume without inode alignment reads one inode
  B+tree path.** On a volume made with `-i align=0`, or a v4 volume without
  the align bit, finding a logged inode's cluster reads the group's inode
  header and the inode B+tree blocks from root to leaf, as Linux's
  `xfs_imap_lookup` does, instead of both inode trees in full, twice. A
  create and unlink loop on such a volume reads about a fifth less from the
  device.

### Deprecated

- `InodeBuffer::containing(offset, cluster_bytes)` counts from the start of
  the device and is exact only in group 0 or when groups are whole clusters.
  Use `Filesystem::inode_buffer(ino)`, or `InodeBuffer::in_chunk` with the
  chunk's start.

### Fixed

- `chore staticlib` copies the archive from Cargo's resolved target directory, including when configured with `CARGO_TARGET_DIR` or `build.target-dir`.

- Removing or replacing a file no longer lists a new free-inode tree block as free when the same change grows that tree.
- A damaged volume's free space, file maps and names no longer let a change write over, hand out or free the volume's own structures, or write over a file the reverse map shows as the owner.
- A directory is not removed or moved through an entry that is not its own, and a name for the root, a quota file or a realtime file is refused.
- A change whose log record cannot be written is refused before any file data is written.
- `fs.xfs write` of a new file that does not fit, and `fs.xfs mkdir --parents` that stops partway, leave the image byte for byte as it was.

- **A block a group's inode tree gives back is cancelled in that record.** When the free-inode or inode tree shrank, its old block went back to free space with no `XFS_BLF_CANCEL` item, and the mount kept the old tree node for it in memory. A file given that block then read the tree node back instead of its data, on the same mount and after a crash, when recovery (ours or the kernel's) replayed the earlier record over it. Every tree block a shrink frees, to free space or to the group's free list, is now cancelled in the record that frees it, as the kernel's `xfs_btree_free_block` does, unless the same record takes it again.

- **A logged inode names the cluster Linux replays, in every allocation
  group.** An inode log item's cluster buffer was counted from the start of
  the device. Linux counts it from the start of the inode's allocation group,
  so on a volume whose groups are not a whole number of inode clusters long
  (for example 1 KiB blocks with 512-byte inodes and 262,152 blocks a group),
  every change to an inode in group 1 or later named a buffer straddling two
  clusters, and the kernel's log recovery read and wrote the wrong range. The
  buffer is now found as `xfs_imap` finds it: with Linux's cluster size,
  which falls back to 8 KiB when `sb_inoalignmt` cannot hold the scaled one,
  and from the inode B+tree where chunks are not aligned. A change to an
  inode whose cluster would run past the end of its group is refused before
  anything is written (#670, #674).

- **A v4 volume without inode alignment opens its inode B+tree.**
  `inode_btree::Trees::open` held every inode chunk to `sb_inoalignmt`
  even when the superblock's align bit was clear, so a v4 volume with the
  bit clear, a nonzero `sb_inoalignmt` and a chunk off it was refused as
  corrupt. The alignment now applies where Linux's `xfs_has_align` says it
  does: every v5 volume, and a v4 volume with the align bit set (#678).

- `fs.xfs write` and `write --at` spool stdin to a host temporary file and write in bounded chunks, keeping memory use independent of the input length.

- Builds without a lockfile now resolve a compatible rust-fs-core version for the XFS C ABI (#749).

- File reads return a corruption error when extents are out of order or
  overlap across block-map tree leaves.

- `fsck.xfs` help, tool description and generated manual disclose that `-y` and `-p` write repairs, distinguish the modes that write nothing, and list corrected and partially corrected exit statuses 1 and 5.

- **`import --replace` refuses a file with more than one name.** It replaced the file by renaming the new one over PATH, so the file's other names kept the old contents and the names that shared one file silently held two. It now refuses with exit 3, before the image is opened for writing, and the image is unchanged (#672).

- `inode::flags::EXTSIZE` selects the extent-size hint bit (`0x0800`) instead of the immutable bit (`0x0008`), matching the flags written by Linux and reported by xfsprogs (#533).

- The job memory sampler's `start` removes the previous sampler's pid file
  before it starts its own. The wait for the file to appear therefore waited
  for the sampler it had just made; before, a start after another one returned
  at once on the old file, and `report` then stopped the pid that was written
  there — a dead process, or, once the kernel reused the number, one that was
  not the sampler — while the sampler this job had started kept running.
  `chore test:scripts` measured it as "the sampler N outlived the report" ten
  seconds after the report, on a pull request that changed nothing in the
  sampler. The check also reads the process state now: a killed process answers
  `kill -0` until its parent reaps it, and a reused number answers for a
  process that is not the sampler, so `ps` decides and `kill -0` stays the
  fallback for a host with no `ps`.

- **Files are readable on Linux after a clean unmount.** Once a volume needed a new batch of 64 inodes, the driver wrote them in a form Linux refuses, and files in that batch could not be read on Linux. No crash was needed, and nothing reported an error. **Do not run `xfs_repair` on a volume written by an affected release: it deletes the names of those files. Copy the files off with this driver first.** It still reads them. Release 0.14.2 has this fault, and from their code so do 0.8.0 to 0.14.1. The fix does not mend a volume already written.

- Quota updates on volumes with non-power-of-two allocation groups record the correct quota block address for journal replay.

- `fs.xfs rm` and `rmdir` release the volume through the same helper as
  `write` and `mkdir`, so a failed clean unmount reports the same error
  for all four verbs.

- **`fsck.xfs -y` repairs images on Windows.** The repair's exclusive claim locked the whole file, and Windows file locks are enforced for every handle, including the repair's own device handle, so every repair read failed with "another process has locked a portion of the file". On Windows the claim now locks only the last representable byte, outside any image data, as rust-fs-core's transfer lock does. A repair still refuses an image another program has locked.
- **On Windows, a path argument that is not valid Unicode is refused.** `fs.xfs` read such an argument (an unpaired UTF-16 surrogate) as the empty path, so the verb went ahead on that instead of refusing. It is now a usage error (exit 2) that names the argument.

- **`fs.xfs write` and `mkdir` leave the volume clean.** A journalled write,
  a mkdir and a write refused after its file was made release the volume
  through `Filesystem::unmount`, so `get dirty` is false afterwards and the
  next write follows on the same image without Linux mounting it first.

- **No file is created where Linux cannot read it.** v0.14.2 and earlier releases could damage a batch of inodes, and Linux refuses every file in it. A create there, or a new name in a directory there, is now refused, nothing is changed, and the message says what to do: copy the files off with this driver, then reformat the volume and copy them back. With this damage, do not run `xfs_repair`.

## [0.14.2] — 2026-10-17

### Added

- **An exchange moves reflinked blocks and edits block-map trees (#441).**
  `Filesystem::exchange_range` no longer refuses a file with shared extents
  or one whose extents are in a B+tree. Shared blocks keep their reference
  counts, their reverse-map records overlap one per mapping as the kernel
  keeps them, and a file that takes a shared block takes the reflink flag.
  Each file's new extent list is laid out inline or as a B+tree by the
  kernel's rule, so an exchange can turn either form into the other. The
  kernel replays both cases on the Debian 13 guest and `xfs_repair -n` calls
  the volume clean.

- **Volumes with parent pointers are written (#373).** A read-write mount of a
  parent-pointer volume is no longer refused. Creating a file, directory or
  symlink, linking, renaming within or between directories, unlinking and
  removing a directory each add, move or remove the parent pointer their
  change implies, logged in the same transaction as the directory entry. The
  pinned `xfs_repair -n` calls the volume clean after each kind of change.

- **Parent pointers are kept in attribute forks past short form (#488).** On a
  volume with parent pointers, linking, renaming and unlinking one of several
  names of an inode whose attribute fork is a leaf or a node, or whose new
  pointer no longer fits short form, are no longer refused. The fork is
  rebuilt in one free run, with every user attribute it held and each parent
  pointer filed under the kernel's parent-pointer hash. The new blocks, the
  old blocks' release and the directory entry go in one transaction. The
  pinned `xfs_repair -n` and xfs_db's parent listing agree with every name,
  and the Debian 13 kernel replays the changes from the log.

- **Parent pointers are read (#373).** `Filesystem::parent_pointers` returns
  each name an inode has in a directory, with that directory's inode number
  and generation, on a volume with the parent-pointer feature. A rewrite of a
  short-form attribute fork keeps them, they are never listed or set as
  attributes, and a fork holding one past short form is refused by the
  writer rather than rewritten without it. On the parent-pointer volume the
  reference `mkfs.xfs` builds, every inode's parent pointers are exactly the
  directory entries that name it.

- **A value stored in blocks of its own is kept beside parent pointers
  (#501).** On a volume with parent pointers, linking, renaming and
  unlinking one of several names of an inode whose attribute fork holds a
  user, trusted or security value too large for its leaf are no longer
  refused. The value is rebuilt with the fork and, since it is not logged,
  written before the transaction that maps it, into a run that was free
  before that transaction began: never into a block the same change gives
  back, such as a replaced file's data, which stays in use until the
  transaction commits. The pinned `xfs_repair -n` calls the volume clean,
  and the Debian 13 kernel replays the changes from the log and reads the
  value back unchanged.

- **The repair through the C ABI (#477).** `fs_xfs_repair_with_fs_core_device`
  plans a repair of the volume on an `fs_core` device, with every rule
  `fsck.xfs -y` has, and with `apply` set writes it. Each change (its
  offset, length, finding code and rule), each refusal and each unplanned
  finding is passed to a callback, which can stop the listing and cancel
  the repair before anything is written. A report says whether a plan was
  made, how many changes it proposed and wrote, and whether the volume
  checks clean afterwards. A host that reaches its device through callbacks
  or a partition slice can now repair a volume as well as check it.

### Fixed

- **An inode's extent counts are read where its own flag keeps them (#510).**
  On a volume with 64-bit extent counters, an inode without the per-inode
  `NREXT64` flag in `di_flags2`, which includes every inode this driver
  creates, keeps its counts at the narrow offsets, as the kernel and xfs_db
  read and write them. The reader had taken the volume's feature bit instead,
  so such a directory read as having no blocks once it left its inode, and
  such a file's attribute fork past short form read as empty. Attribute
  writes now put the attribute fork's count where the same flag says, too.

- **An entry into a group whose inode btree was not read is walked.**
  When a group's AGF, AGI, inode btree or an inode btree record cannot be
  read, an inode in that group reached from a directory is read on its
  own and, when it is in use, walked like any other: its blocks are
  claimed, its entries are followed and its links are counted. The check
  no longer reports such an entry as pointing at an inode in no chunk, a
  root directory there as unallocated, or the blocks it owns in other
  groups as lost.

- **The last name of an inode with attribute blocks can be removed (#495).**
  `unlink_file` of an inode's last name, and a `rename` that replaces one,
  no longer refuse an inode whose attribute fork has blocks of its own: a
  leaf, a node, remote values, or a B+tree mapping them. Each block goes back
  to free space with its reverse-mapping record in the same transaction that
  frees the inode, its buffer is cancelled, and its owners' quota is
  credited. On a volume with parent pointers this is any file with a handful
  of user attributes or two or three long names. The pinned `xfs_repair -n`
  finds the volume clean after an unmount, and the Debian 13 kernel replays
  the change from the log.

- **A quota inode in a group whose inode btree was not read is checked,
  not reported missing.** When a group's AGF, AGI, inode btree or an
  inode btree record cannot be read, a quota inode in that group is read
  on its own and checked like any other, and left unchecked when it is
  not in use, instead of being reported as not a readable allocated
  inode.

- **Quota usage is not compared when a group's inodes were not all listed.**
  When a group's AGF, AGI, inode btree or an inode btree record cannot be
  read, the inodes it holds are missing from the quota usage the check
  adds up. The check now leaves quota usage unchecked in that case instead
  of reporting records whose counts include those inodes as wrong.

- **A btree that cannot be walked leaves its group unchecked, not lost.**
  When a group's free-space, inode, reverse-mapping, refcount or free
  inode btree, its free list, or a record of its inode btree cannot be
  read, the check no longer reports that group's blocks as `lost`, no
  longer compares the free-space btrees, the AGF or the AGI with records
  it never read, and no longer compares a superblock counter that group
  could not add to. The scan is still reported partial, with
  `btree.unreadable`, `ag.agfl.unreadable` or `inobt.record` for the group.

- **A group whose AGF or AGI cannot be read is unchecked, not lost.** The
  check no longer reports every block of such a group as `lost`, and no
  longer compares the superblock's inode and free-block counters with
  totals that group never added to; the scan is still reported partial,
  with `ag.agf.unreadable` or `ag.agi.unreadable` for the group.

- **`fsck.xfs --dry-run`, `-y` and `-p` on a target that cannot be opened
  print an error naming it (#490).** A path that does not exist used to
  print a report on stdout with a plan refused as `repair.not-exclusive`,
  which says another holder has the target, and nothing on stderr. Every
  mode now answers as a check does: exit `8`, an error naming the target on
  stderr, and no report.

## [0.14.1] — 2026-10-14

### Added

- **Two files exchange ranges of their data (#374).**
  `Filesystem::exchange_range(a, a_offset, b, b_offset, length)` swaps
  whole-block ranges of two regular files by exchanging the blocks that map
  them: extent lists, block counts, reverse-map records and quota move in one
  checkpoint, and no data is copied. A volume with the exchange-range feature
  is now written; one with parent pointers is still refused. The kernel test
  runs on a second guest, Debian 13 (kernel 6.12), through `chore
  test:kernel-new` and its own CI job, because Debian 12's 6.1 cannot mount
  such a volume.

## [0.14.0] — 2026-10-13

### Added

- **The checker through the C ABI.** `fs_xfs_check` checks a mounted
  volume as `fsck.xfs` does, writing nothing: each finding goes to a
  callback with its code, severity, group, block, inode, field and words,
  and `fs_xfs_check_report_t` holds the totals, whether the scan was
  complete, whether the log held unapplied records, and whether the volume
  is clean. A C caller could not reach the checker before.

- **A label set after a logged change is logged (#464).**
  `Filesystem::set_label` and `fs_xfs_set_label` used to refuse once the
  mount had logged anything, since a replay of those records would write
  over a label put on the primary superblock in place. The primary is now
  logged with the new label, and the secondaries are still written in
  place, as the kernel writes them. `tests/label_logged_oracle.rs` has the
  kernel replay the label from the log and `xfs_repair -n` find the volume
  clean.

- **`fsck.xfs -y` repairs redundant directory metadata (#394).** The
  `DirectoryMetadata` rule rebuilds entry types, entry tags, dot and dot-dot
  entries and hash indexes. Their sources are the validated inodes, the directory
  topology and the entries' own data; names and entry inode numbers are never
  changed. A duplicate name, a dangling entry, uncertain topology, or a preview
  that does not check complete and free of directory findings refuses it. A rule
  may now account for findings that stop the check's walk, and a partial scan
  whose every such finding a rule accounts for is planned rather than refused.

- **`fsck.xfs -y` repairs inode allocation and link counts (#393).** The
  `InodeAllocation` rule sets each inode's allocation bit to whether the inode is
  in use. Both inode trees, the free counts that follow, and every link count are
  derived from checksum-valid inodes and a complete directory traversal. An
  orphan, a directory with two parents, an unused slot still claiming blocks, a
  metadata inode, or any other finding refuses it. The rule checks a view of the
  volume with its changes applied before proposing them.

- **`fsck.xfs -y` counts group and superblock counters again (#392).** The
  `Counters` rule derives each AGF, AGI and superblock counter from the trees it
  summarises, exactly as the checker does, and rewrites only those fields and the
  header's checksum. The AGF counters are free blocks, longest extent and btree
  blocks; the AGI counters are inodes, free inodes and inode btree blocks; the
  superblock's are inodes, free inodes and free blocks. A counter beside any
  other damage refuses the plan, because a summary of trees the check did not
  find sound is not a repair.

- **`fsck.xfs -y` and `-p` repair a damaged secondary superblock (#391).** The
  repair plan of #375 is applied: `fs_xfs::repair::apply` reads every range
  again and writes only if it still holds the bytes the plan saw. The volume is
  then checked again. The first rule, `SuperblockCopies`, rewrites one damaged
  copy from the primary, as `xfs_repair` does. A copy naming another filesystem,
  or more than one damaged copy, refuses the plan, and nothing is written. Exit
  status 1 means corrected; it adds to 4 when errors are left.

- **`fs_xfs_attr_t` reports each time's nanoseconds (#465).**
  `atime_nsec`, `mtime_nsec`, `ctime_nsec` and `crtime_nsec`, appended to
  the struct, where a time set with nanoseconds through
  `fs_xfs_set_attributes` read back truncated to the second. The struct
  grows, so a caller rebuilds against the new header; 0.14.0.

- **A symlink can be created (#462).** `Filesystem::create_symlink` and
  the C ABI's `fs_xfs_symlink(fs, target, linkpath)` make one through the
  log, as one create transaction. A target that fits the inode's literal
  area is kept inline; a longer one, up to the 1023 bytes XFS stores, goes
  in one run of blocks behind the v5 `XSLM` header, logged with the
  create. `tests/symlink_create_oracle.rs` has the kernel replay the log
  and read every target back, on 4 KiB and 1 KiB blocks, and
  `xfs_repair -n` find the volume clean.

### Changed

- **`fsck.xfs -y` repairs volumes with a reverse-mapping btree (#442).** The
  planner refused any `rmapbt` volume, which `mkfs.xfs` makes by default,
  so on new volumes it repaired nothing. A rule now says whether it keeps
  the reverse map (`Rule::keeps_reverse_map`). Every rule that ships does:
  superblock copies, counters and directory metadata move no block, and
  inode allocation moves one only through the writer, which records it. A
  plan under `rmapbt` is refused only when a rule asked does not.

- **An inode chunk whose free count disagrees with its free mask is
  `inobt.chunk-count` (#393),** not `inobt.record`. The record's first inode and
  masks still say which inodes it covers, so the check reads them and the scan
  stays complete. An inode the inode btree calls free that is in use is walked
  through, rather than hiding the directory tree beneath it.

- **A secondary superblock that fails its checksum is `sb.copy.unreadable` (#391),**
  not `checksum`, and no longer makes the scan partial: nothing is reached
  through a copy, so only the copy went unchecked. `-y` and `-p` are no longer
  refused with 16; they repair, and only asking for them with `-n` or
  `--dry-run` is.

### Fixed

- **An inode chunk may start wherever the superblock aligns it.** A write
  refused a group whose first inode chunk did not start at a multiple of 64
  inodes, but `mkfs.xfs -i sparse=0` puts it at inode 96, block 12 of a
  four-block alignment, and the kernel and `xfs_repair` take it. A chunk now
  has to start on an inode block aligned to `sb_inoalignmt`.

- **A full volume is ENOSPC, not ENOTSUP (#463).** `Error::NoSpace`,
  mapped to ENOSPC by the C ABI, where an allocation that found no room
  was `UnsupportedFeature` and so ENOTSUP. A data write is `NoSpace` once
  every allocation group has been taken from; an aligned allocation is
  `NoSpace` when the whole volume has fewer free blocks than it wants, and
  stays `UnsupportedFeature` when the space is there but in another group
  or in pieces. A new variant of `Error`, so 0.14.0.

## [0.13.0] — 2026-10-12

### Added

- **The C ABI writes through the log (#460).** A caller holding only the C
  ABI can now do what the library could: `fs_xfs_mount_rw_with_fs_core_device`
  mounts a callback device or partition slice for writing;
  `fs_xfs_create`, `fs_xfs_mkdir`, `fs_xfs_unlink`, `fs_xfs_rmdir`,
  `fs_xfs_link`, `fs_xfs_rename` and `fs_xfs_rename2` (with
  `FS_XFS_RENAME_REPLACE` for `rename(2)`'s replace) change the namespace,
  each refusal by the errno its POSIX call gives; `fs_xfs_flush` writes
  what the handle has logged home; and `fs_xfs_set_label` sets the volume
  label, before the handle has logged anything. `fs_xfs_umount` unmounts a writable
  handle cleanly, so the volume it leaves needs no replay and a writable
  mount takes it again; before, it was dropped with its log still dirty.
  `tests/capi_write_ops_oracle.rs` has `xfs_repair -n`, `xfs_logprint` and
  the kernel read a volume changed through nothing but these calls.

- **Attribute changes through the log (#460).**
  `Filesystem::change_attributes` writes mode, owner, group and times as one
  logged inode core, so it works after a mount has logged anything, where
  `set_attributes` writes in place and is refused from then on.

- **A clean unmount (#439).** `Filesystem::unmount` pushes every logged
  change home, writes the summary counters (`sb_icount`, `sb_ifree`,
  `sb_fdblocks`) from the group headers into the superblock, and logs an
  unmount record, so the log is clean. `xfs_repair -n` grades a volume the
  driver wrote with no kernel replay first, `xfs_logprint` calls its log
  clean, and the kernel mounts it without recovery
  (`tests/clean_unmount_oracle.rs`).

- **A crash at any checkpoint of a mount is graded by the kernel (#365).**
  `tests/checkpoint_boundary_crash_oracle.rs` runs create, mkdir, a first
  write, rename, unlink and truncate on one mount, and stops the device at each
  of its flushes in turn. After every crash the kernel must replay the volume
  to a prefix of the sequence, the interrupted operation whole or absent, and
  `xfs_repair -n` must call it clean.

- **Truncate to any length (#370).** `Filesystem::truncate_to(ino, size)`
  shortens or lengthens a file in one record. Blocks wholly past the new end
  go back to free space, an extent that straddles it keeps only its part in
  the file with its reverse mapping replaced to match, and the reference-count
  tree keeps blocks another file shares. The last block's bytes past the new
  end are zeroed first, so a later grow shows zeros. An extent B+tree left
  small enough becomes an inline list again, its tree freed with the data;
  one that would still need a tree, and a cut inside a block another file
  shares, are refused by name.

- **The checker reads a volume's realtime metadata (#381).** From the data
  device alone: the realtime geometry fields against each other, every
  realtime file's extents against the section, the bitmap against the extents
  files map, the summary against the bitmap, and `sb_frextents` against the
  bitmap's free count. Realtime files' extent-tree blocks, on the data device,
  are now claimed like any other. New findings: `rt.geometry`, `rt.extent`,
  `rt.cross-link`, `rt.bitmap`, `rt.summary` and `counter.sb.frextents`.

- **The checker counts shared blocks against the refcount btree (#379).**
  Every refcount record is compared with the number of file mappings the walk
  finds for its blocks. A record over blocks one mapping or none holds is
  `refcount.stale`, and a count that differs from the walk's is
  `refcount.count`.

- **The checker reads the reverse-mapping btree (#380).** On an `rmapbt`
  volume, every record is compared block by block with the owner the walk
  found: the group headers, the log, the free-space and inode btrees, inode
  chunks, the refcount btree, and each file's data, attribute and extent-tree
  blocks. A block the btree does not record, a record for a block nothing
  owns, a record under the wrong owner, and a repeated record are the new
  findings `rmap.missing`, `rmap.stale`, `rmap.owner` and `rmap.duplicate`.

- **Hard links (#384).** `Filesystem::link(ino, dir, name)` gives a file or
  symlink another name in any directory form and raises its link count, in one
  record. `unlink_file` of a file with another name now takes one link away
  instead of being refused, and a file's last name frees it with its blocks
  and quota rather than asking for a truncate first. An empty directory still
  in block form is freed with its blocks the same way.

- **A rename replaces a name that is already there (#383).** A file replaces a
  file and a directory an empty directory, in the same record as the move. The
  replaced inode loses the link, and one left with none is freed: its slot goes
  back to its chunk, its extents to free space, its quota with them. A file
  over a directory, a directory over a file and a directory over a non-empty
  one are refused as `NotAFile`, `NotADirectory` and `DirectoryNotEmpty`
  before anything is written.

- **A name moves across directories (#382).** `Filesystem::rename(from_dir,
  from, to_dir, to)` removes the name from one directory and adds it to the
  other in one record, each directory changing in whatever form it is in. A
  moved directory names its new parent in `..`, and both parents' link counts
  follow. A directory moved beneath itself, and a target that already exists
  (#383), are refused before anything is written.

- **Directories past one block (#366).** A create, unlink, rename or rmdir in a
  directory that has left its inode reads it whole and lays it out again: in
  one block while its entries and index fit there, and in leaf form beyond,
  with data blocks and a leaf block holding the hash index and each data
  block's longest free region. Blocks are taken from the directory's group as
  it grows and given back as it shrinks, back to block form when it fits one
  again. Unlink and rename in a block-form directory, refused until now, go the
  same way. A directory that needs more than one leaf block moves into node
  form (#367).

- **Node-form directories are changed in place (#367).** A name is added to or
  removed from the blocks it touches: its data block, the free-index block
  that keeps that block's longest free region, and its index leaf. A full leaf
  or node splits, and a root that splits moves down a level. An emptied block
  is unlinked and given back, an under-full one joins its neighbour at the
  kernel's thresholds, and a root left with one child takes its place. A
  directory down to one leaf's worth of names returns to leaf form. A
  directory's extent map that outgrows its inode is written as a block-map
  B+tree, so directories the kernel made, which keep their map that way, can
  be changed too.

- **An empty directory can be removed (#385).** `Filesystem::remove_directory`
  logs the same transaction as an unlink, frees the directory's inode with its
  `.` and `..`, and takes one off the parent's link count for the `..` that
  went with it. A directory that still holds a name is refused with the new
  `Error::DirectoryNotEmpty` (ENOTEMPTY in the C ABI), and a name that is not a
  directory with `Error::NotADirectory`, before anything is written.

- **A write is placed across allocation groups (#388).** A hole the inode's
  own group cannot hold in one free run is given blocks one run at a time,
  from that group while it has any and then from each other group in turn, and
  every group it took from is logged in the one record.

- **A write anywhere in a file (#387).** `Filesystem::write(ino, offset,
  data)` is the journalled write `write_at` cannot make: a hole is given
  blocks from the inode's group, the covered part of an unwritten extent
  becomes written and the rest stays unwritten, and a write past the end grows
  the file. Every byte the write does not reach reads as zero, including the
  old last block's tail. The data goes down first and one record logs the
  group's trees, quota and the inode's whole extent list. A file whose extents
  are in a B+tree, or a write that would need one, is refused by name.

- **In-place overwrites are graded case by case (#386).**
  `tests/overwrite_ranges_oracle.rs` overwrites a kernel-made file of four
  extents exactly one block, at each edge of an extent, across a block boundary
  unaligned at both ends, and five times over one range, and requires the
  kernel to read every byte as written with the extent map and size unchanged,
  `xfs_repair -n` to agree, and a range across a hole to be refused.

- **POSIX ACLs can be set, changed and removed (#390).** `Filesystem::set_acl`
  and `remove_acl` write access and default ACLs, an ACL the mode already says
  is stored as the mode alone, and `chmod` moves the owner, mask and other
  entries with the mode as the kernel does. A file or directory created under
  a default ACL inherits it, narrowed by the mode asked for, where it used to
  be refused (#284).

- **Extended attributes can be written and removed on v5 (#389).** `set_xattr`
  supports insert, create-only and replace-only semantics in the `user.`,
  `trusted.` and `security.` namespaces; `remove_xattr` releases their blocks.
  Journalled fork replacements grow and shrink between shortform, leaf, node
  and remote layouts, preserve the data fork, and accept values through 64 KiB.
  Attribute block checksums, UUIDs, owners and disk addresses are verified.
- **The C ABI exposes extended attributes.** `fs_xfs_setxattr`,
  `fs_xfs_getxattr`, `fs_xfs_listxattr` and `fs_xfs_removexattr` preserve raw
  name and value bytes, support size queries and create/replace flags,
  distinguish missing attributes from missing paths, and reject small buffers
  without partially filling them.

- **Every checker code is checked against `xfs_repair -n` (#364).** One damage
  per code that had none, 28 in all. Each is damage `xfs_repair -n` finds, and
  `fsck.xfs` must report the code and never call the volume clean.
  `docs/fsck-output.md` gains a damage-coverage table. It names each code's
  case, or why it has none (the planner's warnings and a replayed log), and a
  contract test fails a code added without one.
- **`rmap.duplicate` has a damage case (#433).** A copy of the reverse-mapping
  leaf's last record written after it: `xfs_repair -n` finds it, `fsck.xfs`
  reports the duplicate and no missing, stale or wrong-owner record.

- **`docs/features.md`, a features page kept current by every pull request.**
  Each feature's state, the release it shipped in, its tracking issue and the
  test that checks it. The README's status table, which still said a mount
  writes one checkpoint, is a short summary pointing to it.
- **Stable fsck finding codes and versioned JSON reports (#363).** Findings
  carry a code, severity and structured location; reports distinguish complete,
  partial and unstarted scans and count suppressed findings. Human descriptions
  remain available, and a partial scan cannot report clean.
- **Repair planning, separate from repair (#375).** `fs_xfs::repair` plans a
  repair from a read-only mount and the checker's report, and writes nothing:
  each proposed change carries the bytes there now and the bytes it would put
  there, in device order, and findings no rule repairs are listed as left.
  `fsck.xfs --dry-run` prints the plan under the report's `plan` key. A plan is
  refused with `repair.*` findings when the target is not held exclusively, the
  volume uses a feature the checker does not validate (such as `rmapbt`), the
  log needed replay, the scan was incomplete, or a block or directory has two
  owners. No repair rule ships yet: `-y` and `-p` are still refused.
- **User, group and project quota records are checked (#395).** The checker
  validates quota inode references, record identities, v5 checksums and UUIDs,
  limits and grace timers, and compares checked accounting with allocated
  inode usage. Kernel-created v4 and v5 quotas, including sparse project IDs,
  are cross-validated against `xfs_db`, `xfs_quota` and `xfs_repair`. Quota
  findings carry the codes `quota.flags`, `quota.inode`, `quota.unreadable`
  and `quota.usage`.

### Changed

- **`fs_xfs_write_file`, `fs_xfs_truncate` and `fs_xfs_set_attributes` go
  through the log on v5 (#460).** A write fills holes and grows the file, a
  truncate goes to any length and frees what it cuts, and an attribute change
  works after a logged operation; each was ENOTSUP before. A mode change keeps
  an access ACL in step, and the inode-change time is the time now rather than
  the latest time set. Shapes the logged paths refuse, and v4, keep the
  in-place behaviour. `fs_xfs_setxattr` and `fs_xfs_removexattr` take
  `system.posix_acl_access` and `system.posix_acl_default` in the format
  `fs_xfs_getxattr` returns and set or remove the ACL itself.

- **`main` merges through a merge queue, and a change to documentation alone
  skips the VM.** rust-fs-core is pinned at v0.3.8: `AGENTS.md` carries its
  agent-core v5 block (bring a branch up to date before every push; a green pull
  request goes into the queue), `ci.yml` triggers on `merge_group`, and a
  `changes` job gates `fixtures` and the VM jobs on `code-changed.sh`, with
  `ci-ok` accepting their skip only for documentation.
- **The Rust checker reports structured findings.** `Finding` now exposes
  `code` and `location` instead of its separate `ag` and `ino` fields; `Report`
  adds scan status and suppression counts. The version moves to 0.13.0 for this
  Rust API break. The C ABI is unchanged.

### Fixed

- **A scratch volume is copied with its holes left as holes (#454).**
  `scratch::Volume::copy_of` used `std::fs::copy`. Where that cannot share
  extents it writes every zero of a 400 MiB fixture: 28 seconds a copy over
  the guest's 9p share, measured, for hundreds of copies, and the in-guest
  suite reached its 150-minute limit. It now writes only the 64 KiB pieces
  that hold data.
- **A test run that is stopped still shows where it got to (#454).**
  `scripts/ci-test.sh` held the whole of `cargo test`'s output and printed
  it when cargo exited, so a run stopped at its time limit left nothing. It
  streams now, and checks the copy it keeps.

- **A claimed realtime section with no device behind it no longer decides
  memory (#444).** `sb_rblocks` is bounded by the realtime device's size only
  when one is given. Without one, the checker kept a byte and an owner per
  claimed realtime extent, and a whole-file read counted the claimed section
  in its ceiling, so a superblock describing a large realtime section
  consistently asked for gigabytes and aborted. The checker now reads the
  bitmap first, bounds the walk by it, and keeps what files map as ranges;
  `read_file` counts the realtime section only when a realtime device is
  attached.

- **A lookup through a looping directory index stops instead of spinning
  (#443).** The node descent followed a child whatever its level, so a node
  naming itself as a child was followed forever, and the leaf chain followed
  forward pointers with no end, so two leaves naming each other did the
  same. Each step down now has to reach a node one level lower (or a leaf
  under level 1), the chain reads no leaf twice, and either corruption is
  reported as one. A lookup through such a directory, on a read-only mount,
  used to hang the caller.
- **A directory data block that does not parse fails the listing (#438).**
  `read_dir` skipped such a block as free space, so its names vanished from
  the listing while a lookup could still find them: a damaged block-form
  directory listed as empty. XFS keeps no free space mapped in a
  directory's data region, so the block is damage, and the listing now
  says which.

- **Creates past one block of inode tree (#423).** A create that made an inode
  chunk and grew the group's inode tree in one record logged the group's
  free-space header twice. One copy came from the allocator and one from the
  inode trees, and the later undid the earlier's take from the free list. The
  next time the tree grew, it was handed a block it already held, and every
  create after that failed. On 1 KiB blocks that was the 61st chunk. The inode
  trees now take their blocks from free space through the operation's own
  allocator, owned by `OWN_INOBT`, as the kernel's do, and keep `agi_iblocks`
  and `agi_fblocks` where `inobtcount` asks for them.

- **A checkpoint never leaves a gap at the end of the log too small to pad.**
  One that fitted with a single basic block to spare left a gap the next wrap
  could not fill, and the mount stopped with "the gap at the end of the log is
  0 bytes and an empty record needs 52". A checkpoint that would leave less
  than a pad record now wraps first, and the pad covers the larger gap.

- **A link or a move costs as much in a big directory as in a small one
  (#367).** Each listed the whole directory to see whether the name was there,
  reading every data block, so growing a directory to a two-level index took
  quadratic time. Both now find the name through the hash index, as a lookup
  does, and one link reads 39 KiB at 12,000 names where it read 715 KiB.

- **Lookups in node-form directories over small blocks (#367).** A node's child
  pointers and a leaf's sibling pointers count filesystem blocks, not
  directory blocks. With 1 KiB blocks under 4 KiB directory blocks, which
  `mkfs.xfs` makes by default, a lookup followed them to the wrong block.
- **A block-map root in the log (#367).** Recovery copied a logged B+tree root
  into the inode as it was. The log carries it in its in-memory shape, with
  the pointers straight after the keys, and it is now converted as
  `xfs_bmbt_to_bmdr` converts it.

- **A directory data block that does not parse is `dir.unreadable` (#364).**
  The check listed a directory through the reader, which passes over a block
  whose magic is not a data block's. So a directory missing a block read as a
  clean one, its names reported only as unreached inodes. XFS leaves a
  directory's free space unmapped, so every mapped data-region block must parse,
  and one that does not now stops the walk as `dir.unreadable`. `xfs_repair -n`
  agreed in the per-code oracle.

- **A mount writes nothing after a failed log write (#400).** A record whose
  write or flush failed may be on the device whole, in part or not at all, and
  the next record went where it started, over whatever of it had landed. Now a
  failed log append or push stops the mount writing, as the kernel shuts a
  filesystem down on a log I/O error: every later change fails with
  `Error::Io` and the device is not touched. Reads still work, and a fresh
  mount reads the log as a crash would have left it.

- Log records include the filesystem's log-stripe padding in both their
  payload length and space reservation, so 4 KiB-sector directory conversion
  replays completely and leaves a clean log for the independent checker.
- Empty extent-format attribute forks are read as empty, allowing creation
  in directories that reserve attribute-fork space without allocating blocks.
- Advertised unknown legacy feature bits and historical shared superblocks
  refuse mounting; unknown quota flags refuse writable mounts before mutation,
  while recognized quota flags retain supported accounting operations.
- Volumes carrying unsupported log-incompatible features are refused before
  either mount can inspect or replay the log or issue a write.

  refuse mounting.
- A log-incompatible feature refuses a writable mount, and a read mount whose
  log needs replay, before a record is read or written; a read mount of a clean
  log, which holds nothing those bits describe, goes ahead.
- Feature-matrix fixtures retain their row names after creating mixed-case
  directory entries, so the final image evidence is recorded for each recipe.
- The stripe fixture explicitly requests a 64 MiB log, satisfying the pinned
  formatter's minimum without dropping its stripe geometry.
- **Quota block usage and hard limits use Linux's filesystem-block units
  (#396).** Directory growth, writes, and truncation account actual filesystem
  blocks for user, group, and project quotas. A write exactly at a hard limit
  succeeds; an over-limit write is refused before data or metadata changes.
- **A job that stops before its first tier shows one red, not two.** Each
  `Keep the tier logs` upload in CI now waits for the job's first `chore test*`
  step to have run, so a failed `chore lint` is no longer joined by an upload
  that found no log. A tier that ran and wrote no log still fails the upload,
  and `tests/ci_profile.rs` holds every job to that.
- **A transient HTTP 5xx from the chore release download no longer fails a CI
  job.** `scripts/ci-install-chore.sh` retries both downloads up to five times
  on any error; the checksum check still guards what was fetched.

## [0.12.1] — 2026-10-07

A tooling release: the library and its C ABI are unchanged.

### Fixed

- **The tools are released again.** 0.12.0's GitHub release has no tarballs:
  its crate was published by hand, CI's repackaged `.crate` did not match the
  published one, and the release stopped at the attestation check. 0.12.1 is
  published by CI through crates.io trusted publishing, and rust-fs-core
  0.3.7's release workflow packages the darwin-arm64 and linux-x86_64 tarballs
  with their attestations.

### Changed

- **The family's scripts run in place from rust-fs-core, and this repository
  keeps no copy.** `scripts/core.sh` and `scripts/tier.sh` are gone; CI and
  chores run `../rust-fs-core/scripts/NAME.sh` at the pinned version
  (rust-fs-core 0.3.3, #212).
- **A release's notes are its CHANGELOG section**, and a tag the CHANGELOG
  does not describe stops before anything is published (rust-fs-core#209).
- **rust-fs-core 0.3.7.** Cargo, both lockfiles and every workflow that
  clones the rust-fs-core sibling move to it; its release workflow is the one
  that packages the tools.

## [0.12.0] — 2026-10-06

### Changed

- **Published as `rust-fs-xfs`, the repository's name.** The crate was `am-fs-xfs`
  until its last version, which stays on crates.io pointing here. A
  dependent changes one line in `Cargo.toml`; the import (`fs_xfs`) and the C symbols are unchanged.
- **Depends on `rust-fs-core` 0.3.0**, the same library under its new name.

## [0.11.0] — 2026-10-06

**Breaking:** `Error` gains the variant `InvalidGeometry`, so this release is
0.11.0. A `match` over `Error` without a wildcard arm needs one more arm.

### Renamed

- **The last version published as `am-fs-xfs`.** The crate is renamed to
  `rust-fs-xfs`, the repository's name; every later version is published under
  that name only, starting at 0.12.0. The description and the README say where
  the crate went. The import is unchanged: `use fs_xfs::...` keeps working.

### Added

- **`fsck.xfs`, and `fs_xfs::check` under it (#339).** Checks a volume
  without changing it: secondary superblocks, each allocation group's
  headers against its btrees, one owner for every block, allocated inodes,
  the directory tree and link counts, and the superblock's counters. Exit 0
  clean, 4 problems found, 8 could not check, 16 usage (a repair request is
  refused). Agrees with `xfs_repair -n` on twelve clean fixtures and ten
  kinds of damage.
- **`fs.xfs set label` and `Filesystem::set_label` (#341).** The label is
  written into the superblock of every allocation group, each with a fresh
  CRC on a v5 volume, secondaries first and the primary last, as the
  reference tool writes it. A label over 12 bytes, and a volume whose log
  is not clean, are refused with the image untouched.
- **`mkfs.xfs`, and `fs_xfs::mkfs` under it (#338).** A v5 filesystem with
  the standard formatter's default features, laid out exactly as it lays
  one out: on a device of the same size with the same UUID, every
  allocation group's headers and btree roots are byte-identical to its
  output (`tests/mkfs_layout.rs`), and `xfs_repair -n` and the kernel accept
  the result (`tests/cli_mkfs_kernel.rs`). Block sizes of 1, 2 and 4 KiB,
  devices of 300 MiB and up, `-b size=`, `-d agcount=`, `-L`, `-m uuid=`,
  `-f`, `-q`, `-N`; every other option is refused by name.
- **`Error::InvalidGeometry`**, for a format that cannot be made: a device
  too small, a block size or group count out of range, a label too long.
  `EINVAL` through the C ABI.

### Fixed

- **A free checks the reference-count records before it edits the tree on
  their word (#92).** The tree's blocks were verified, but the records
  inside them were used as they stood: an empty record, a shared record
  with fewer than two owners, a staging record with other than one, a
  record on the group's headers or past its end, or two out of order or
  overlapping were all accepted, and the truncate that consulted them
  rewrote the tree in the same transaction. Two records out of order made
  `release` splice one index and then index past the end of the list. Each
  is now refused as `xfs_refcount_check_irec` and the tree's key order
  refuse it, before anything is built.
- **An edit keeps staging records after shared ones.** `merge_adjacent`
  sorted by block and then by the copy-on-write flag, which put a staging
  record among the shared ones; the tree's key carries the flag in its top
  bit, so the kernel keeps every staging record after every shared one.
- **A write checks the group-tree records it consumes, as the kernel does.**
  A free-list entry that is `NULLAGBLOCK`, past the group or on its headers
  is refused by `Agfl::take` instead of becoming a tree block written there.
  The by-length free-space tree's records are compared with the by-block
  tree's, and a group where they differ is refused instead of having both
  trees rewritten from one of them. An inode chunk that does not start on a
  chunk boundary inside its group, past its headers, is refused before a
  create builds a file on it (#314).

### Changed

- **The release tarball is packaged, attested and attached by
  rust-fs-core's release-cli workflow, not by a copy here.** `release.yml`
  calls `antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml`,
  pinned by commit SHA at v0.2.23, in place of its own `package-cli` matrix
  and attest-and-attach job, and `scripts/package-cli.sh` and its shell test
  are gone: the pull-request check runs core's script through
  `scripts/core.sh package-cli`. What the tarball ships is declared in
  `Cargo.toml` under `[package.metadata.package-cli]`; its name and layout
  are unchanged. The tarballs' attestations are now signed by core's
  workflow, so `gh attestation verify --signer-workflow` names
  `antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml` for
  them; the `.crate`'s is unchanged. am-fs-core moves to 0.2.23, the first
  release with the workflow (#326).

- **A test run gives the harness VM and its machine-wide slot back when it
  ends, however it was started.** The oracle and kernel tests boot the VM
  from their own process, and stopping it was left to chore's `after_all`
  reaper, which runs only inside a chore invocation of this repository: a
  run made any other way (`scripts/with-test-temp.sh` by hand, `scripts/tier.sh`) exited
  with the VM idle and the slot held, and every other repository's VM work
  queued behind it until the guest's idle deadline. `scripts/with-test-temp.sh` now runs
  cargo through the harness's `vm.sh session`, which brings the VM down
  and releases the slot when the run ends — passed, failed or killed —
  leaves a VM held with `chore vm:up` alone, and runs cargo as it is in the
  guest and on a host that cannot run the VM. The harness moves to v0.3.0,
  the release that provides it (fs-linux-test-harness#37, #36).
- **An extent outside its allocation group is refused, not used.** A data
  fork's extents were taken as they stood. An XFS block number is packed,
  and its group part rounds up to a power of two, so an extent past its
  group's length addressed the next group's superblock, AGF, AGI and free
  list. `write_at` wrote the file's bytes there, and `truncate_to_zero`
  journalled a free of them. Every extent is now checked as the kernel's
  `xfs_verify_fsbext` checks it: the group exists, the extent starts past
  the group's headers, and it ends inside the group (#92).
- **An inode-chunk record whose counts disagree with its masks is refused.**
  A create chose an inode by the record's free mask and then decremented
  the record's `u8` free count. A count above the mask's was written back
  into both inode trees, and a count of zero beside free bits panicked in
  a debug build and wrapped to 255 in release. Every record is now checked
  as the kernel's `xfs_inobt_check_irec` checks it, and `take` cannot
  decrement through zero. `Trees::open` also no longer replaces a record
  it refuses with an all-zero chunk, which laying the trees out again
  would have written over the real one (#314).
- **A create no longer builds a file on an inode slot it has not
  verified.** The free inode's slot was read straight off the device and
  its magic, version, number and UUID kept, with no check of its checksum,
  its identity or that it was free at all. A stale or misread free bit
  therefore handed out a live file's inode and journalled a new file over
  it. The slot is now checked as the kernel checks it, `di_mode == 0`
  included, and a create refuses one that fails (#92).
- **An inode's version is checked against the filesystem's.** `Inode::parse`
  accepted versions 1, 2 and 3 on any filesystem, and checked the CRC,
  `di_ino` and `di_uuid` only when the record itself claimed version 3. On
  a v5 filesystem one flipped bit (3 to 2) switched those checks off and
  moved the data fork 76 bytes into the v3 core, whose checksum and LSN
  were then decoded as extents for a write to act on. A v5 filesystem's
  inodes must now be version 3, and a v4 filesystem's version 1 or 2, as
  the kernel's `xfs_dinode_good_version` requires (#92).
- **An allocation checks the free-space records it takes from.** The
  by-block tree's blocks were verified, but its records were handed out as
  they stood. A record naming the group's headers gave a new file block 0,
  the primary superblock, and `write_into_empty_file` wrote the file's
  bytes there. A record past the group's end or overlapping its neighbour
  was taken the same way. Every record is now checked when the group is
  opened, as the kernel's `xfs_alloc_check_irec` checks it, and in
  ascending order (#314).

## [0.10.0] — 2026-10-01

### Breaking

- **`Error` gains `RealtimeDeviceAbsent { ino }`.** Reading a realtime
  file's data on a mount that was not given the realtime device returns it,
  where it used to be `UnsupportedFeature`, and the C ABI reports it as
  ENXIO rather than ENOTSUP. `Error` is not `#[non_exhaustive]`, so an
  exhaustive `match` on it needs a new arm (#98).

### Added

- The tools write their own man pages and shell completions (`rust-fs-xfs
  generate man|completions SHARE`): a section-1 page per name and per
  `fs.xfs` subcommand, and zsh, bash and fish completions, which
  `chore cli:install` stages and the release tarball carries under
  `share/`. `clap_complete` and `clap_mangen` (MIT/Apache-2.0) join clap
  behind the `cli` feature (#271).
- `Filesystem::mount_with_realtime(data, realtime)` reads the files on a
  volume's realtime section from its realtime device, byte for byte as the
  kernel reads them; `mount` alone still mounts such a volume and reads
  everything else (#98).
- The C ABI reaches it: `fs_xfs_mount_with_realtime(device_path,
  realtime_path)` and `fs_xfs_mount_with_realtime_callbacks(cfg,
  realtime)`, read-only. A test holds `include/fs_xfs.h` to declare exactly
  the functions the library exports (#291).

### Fixed

- `create_file` and `create_directory` write the kind's type bits into
  `di_mode` when given a mode of permissions only, where `0o644` used to
  make an inode of no type; a mode whose type bits name another kind is
  refused. A new inode's atime, mtime, ctime and crtime are the time of the
  create, where they were the free slot's own, which is 1970 on a fresh
  volume (#276).
- A v5 directory block's CRC, block number, UUID and owner are verified
  when it is read — by a listing, a lookup and a create — so a damaged or
  foreign block is refused as the kernel refuses it. Before, nothing
  checked them, and `add_to_block_form` would rebuild such a block as a
  checksum-valid block of the directory it was adding to (#287).

- `fs_xfs_last_errno` is 0 after a successful call. Every entry point
  resets it on entry, so a clean end of directory reads as errno 0 even
  on a thread where an earlier lookup failed; before, the errno of the
  thread's last failure stayed until the next one, and a caller following
  the header read every later end of directory as a failure. The message
  is kept until the next failure, as the header already promised (#281).
- `create_file`, `create_directory`, `unlink_file` and
  `rename_in_directory` stamp the directory whose entries they change with
  the time of the change, mtime and ctime both, and a rename moves the
  renamed inode's ctime, as the kernel's `xfs_create`, `xfs_remove` and
  `xfs_rename` do. They left them as they were, so a tool deciding from a
  directory's mtime whether to rescan it did not see the change. The
  kernel oracles read the times back after replaying the record (#279).
- **A create in a directory with a default ACL is refused.** The kernel
  gives an inode made there an access ACL from the directory's
  `SGI_ACL_DEFAULT` (and a new directory a copy of it); this driver writes
  no attributes, so `create_file` and `create_directory` now refuse such a
  parent by name, before anything is logged, rather than make an inode
  without the ACL its directory promises. An oracle suite has the kernel
  set the ACLs, shows its own create there inheriting one, and replays the
  creates the driver did make elsewhere under `xfs_repair -n` (#284).

- **A POSIX ACL is listed as root lists it through the kernel.**
  `list_xattrs` and `get_xattr` report `system.posix_acl_access` and
  `system.posix_acl_default` in the VFS's `posix_acl_xattr_header` format,
  translated from the stored `struct xfs_acl` as `fs/xfs/xfs_acl.c` does.
  Before this, a file with an ACL answered `None` to the portable name. The
  stored `trusted.SGI_ACL_FILE` / `trusted.SGI_ACL_DEFAULT` stay listed
  right after it with their stored bytes, as the kernel lists them to root.
  A stored ACL the kernel would refuse (a length that disagrees with its
  count, an undefined tag, more than 25 entries on v4) fails the listing as
  corrupt. The listing is held, byte for byte, to `getfattr -d -m - -e hex`
  run as root in the guest, on v5 and v4 (#285).

## [0.9.0] — 2026-09-30

### Breaking

- **In-image paths cross the C ABI as bytes, not UTF-8 (#269).**
  `fs_xfs_stat`, `_dir_open`, `_read_file`, `_readlink`, `_write_file`,
  `_truncate` and `_set_attributes` read their `const char *` as the bytes
  up to the NUL and compare them byte for byte against the names in the
  image; they no longer decode it. `fs_xfs_dir_next` already reported names
  as raw bytes, so the library handed out names it then refused with "not
  valid UTF-8". A path naming no file is now reported as missing
  (`ENOENT`), not as a bad argument, and the write entry points name the
  same files the read ones do.

  **Source-compatible for every caller passing UTF-8**, because UTF-8 is a
  byte string too. `open_bytes`, `lookup_path_bytes`, `read_path_bytes` and
  `list_path_bytes` carry the resolution and the `&str` forms wrap them, so
  the Rust API is unchanged. `fs_xfs_mount` and `fs_xfs_mount_rw` keep
  their UTF-8 decode: their argument is a path on the host filesystem, not
  an in-image name.

### Added

- Releases carry a build-provenance attestation: the published `.crate` is
  attached to the GitHub release for its tag, checked first against the
  crates.io checksum, and verifiable with `gh attestation verify` (see the
  README, "Verifying a release").
- **`fs.xfs`, a command-line tool over the library**, and `rust-fs-xfs
  doctor`. One multi-call binary named for the repository, behind a new
  `cli` feature so the static library gains no dependency; `fs.xfs` is a
  symlink to it. `get`/`info` report the superblock as JSON (`--text` for
  people), `set label` and `resize` answer `not implemented` with exit
  status 3, every failure is a structured error on stderr, and `--offset`
  reaches a filesystem inside a whole-disk image. Releases attach an
  attested install-prefix tarball per platform (#271).
- A `cli` test tier (`chore cli:install`, `chore test:cli`) tests the tools
  as installed, doctor first, against a new `cli` fixture set: a v5 and a v4
  image made by `mkfs.xfs -L` and filled by the kernel. `get` is held to
  `xfs_db` and `xfs_info` in the oracle tier (#271).
- `fs.xfs ls` and `fs.xfs read`, on v4 and v5: typed JSON entries (name,
  type, size, mode, mtime, inode, a symlink's target) and a file's raw bytes
  on stdout or `-o FILE`. The tier holds every listing and every file's
  SHA-256 to the manifest the kernel wrote, and a copy with an inode that
  fails its CRC or an AGI with a bad magic is refused with a structured
  error and nothing on stdout -- a refusal `xfs_repair -n` in the guest
  agrees with (#271).
- `fs.xfs write` and `fs.xfs mkdir`, within the driver's measured shapes: a
  new file in one extent (v5), an empty file given contents, a same-length
  overwrite in place (v4 and v5), and a directory (v5). Every other shape is
  refused with the driver's own reason and exit status 3, and a write that
  is refused after it had created its file unlinks it again. The kernel in
  the guest replays every write, reads each file back by SHA-256, and
  `xfs_repair -n` accepts the result (#271).

### Changed

- `Filesystem::mount` finds the log's newest record from its cycle numbers,
  as the kernel's `xlog_find_head` does, rather than reading the whole ring,
  and reads it once rather than twice: a clean mount of a volume with a
  64 MiB log read 128 MiB and now reads 80 KiB. A log the search cannot
  settle falls back to the whole-ring scan, with the same answer (#251).

## [0.8.0] — 2026-09-27

### Breaking

- **`fs_xfs_readlink` follows the readlink contract every driver in the
  family now shares.** Success returns the target's length excluding the
  NUL, as `readlink(2)` does, with the target and a NUL written into
  `buf`; a caller still testing `== 0` for success must test `>= 0`. A
  buffer smaller than length + 1 is -1 with `ERANGE`, a message naming the
  size needed, and nothing written — never a truncated target. What
  changed for a caller of 0.7.0: NULL `fs`, `path` or `buf` is now
  `EINVAL` (was `EIO`, or `ENOENT` for `path`); a zero `bufsize` is
  `ERANGE` like any other buffer too small (was `EIO`); and a path that
  is not a symlink is `EINVAL`, as `readlink(2)` has it (was `EISDIR`).
  The data fixtures gain a remote (block-stored) symlink, and
  `tests/capi.rs` checks every fixture's links against the kernel's own
  `readlink` (#259).

### Added

- **The parsers are fuzzed, on two tiers.** Nothing in this crate had a
  fuzz target, and the 2026-09-06 hardening wave — declared sizes used as
  allocation sizes, walks with no visit budget, arithmetic that wrapped
  with `overflow-checks` off — was a list of what a fuzzer finds in
  minutes and a person finds by reading for an afternoon. Both halves
  read one committed corpus of real structure blocks, cut out of an image
  `mkfs.xfs` wrote and rebuildable in two seconds by
  `scripts/make-fuzz-corpus.sh`. `fuzz/` holds thirteen `cargo-fuzz`
  targets covering the superblock, the AG headers and free list, inodes
  in each format, every directory block form, the btree leaves the
  free-space, rmap and refcount trees share, the block-map btree and the
  extent list; they run nightly on a bounded budget and upload whatever
  they find. `tests/fuzz_decoders.rs` is the gate: it replays the corpus
  verbatim and applies deterministic seeded mutations to it, 43,000 cases
  in under half a second on the stable toolchain, so anything the fuzzer
  finds stays fixed once its input is committed. It fails on a hang as
  well as a panic, naming the target, seed and case; it refuses a case
  count below a floor, so a suite that stopped generating work cannot
  pass by doing nothing; and it refuses a `cargo-fuzz` target that has no
  counterpart in the gate, so the two tiers cannot drift (#96).

- **A checkpoint larger than one in-core log buffer is written as several
  records.** One operation's record had to fit a single buffer — 32 KiB on
  an ordinary log — and anything larger was refused, which an ordinary
  operation reaches: truncating a file interleaved with another leaves
  three thousand free runs that do not merge, the group's trees are laid
  out again over dozens of blocks, and every one of them is logged. The
  operations are divided at operation boundaries and written as a sequence
  of records; nothing marks the split, because the transaction id ties them
  together, the first record holds the `START` and the last the `COMMIT`.
  An operation that alone exceeds a record is still refused, and says which
  one it was. The whole checkpoint is placed before any of it is written,
  so a wrap cannot leave recovery to start in the middle of it (#216).

- **A volume with a dirty log mounts, replaying into memory.** A crash, a
  panic or a yanked cable leaves the log holding committed transactions the
  metadata has never been given, and such a volume was refused outright —
  honest, and it meant the ordinary state after a crash was one this driver
  could not open at all, where the kernel simply replays and mounts. A
  read-only mount now reads the records from the tail to the head and
  applies them: buffer items write their logged chunks, inode items their
  core and forks, an icreate item initialises the chunk of inodes the record
  did not carry, and a block that was cancelled takes nothing from before it
  changed hands. The volume itself is **not written to** — the replay is
  held in memory over an untouched device, which is what recovering data
  from a disk one may not touch needs — and `Filesystem::was_replayed` says
  which kind of mount this is. A read-write mount still refuses a dirty log.
  Intent items are counted rather than finished, which leaves space
  accounting unsettled and nothing a directory walk or a file read can see
  (#90).

- **A directory takes entries after it has outgrown the inode.** A
  short-form directory that would not hold one more name was moved into a
  block of its own, and the next entry was then refused: "has outgrown the
  inode, so adding an entry rewrites a directory block rather than the
  inode's own fork". A directory therefore held about two dozen names and no
  more. A create into a directory already in block form now lays that block
  out again with the entry in it, through the same `dir_block::build` the
  conversion uses, and logs the block. A 4 KiB block holds about 124 names
  of 10 characters; past that the create is refused naming leaf form, which
  is not implemented (#215).
- **A mount keeps going, in bounded memory.** Every buffer a record carried
  was held for as long as the mount ran and the log was never reused, so the
  memory grew with the run and the 32,751st operation was refused with
  "only 2 remain before the log wraps". `Filesystem::sync` now writes those
  buffers where they belong, flushes and lets go of them — the push an XFS
  mount makes through the AIL — and it runs when 16 MiB is held, when a
  record will not fit in what is left of the ring, and whenever a caller
  asks. The ring is then started again from its beginning in the next cycle,
  with the blocks left at its end filled by an empty record, because a
  reader walks the cycle number in every block and a gap reads as a corrupt
  header. `log_wraps` and `dirty_bytes` report both. The head is remembered
  between records rather than found by scanning the ring, which was 52 ms an
  operation (#89).
- **A mount writes as many journalled operations as it likes.** A record
  changes nothing on disk, so the second operation of a mount read the state
  the first started from — two creates handed out one inode — and the mount
  refused it rather than write it. Every buffer a record carries now goes
  into an overlay that a writable mount reads through, so each operation is
  built on what its predecessors logged, which is what a replay arrives at.
  What goes in is what recovery writes: buffer images with the checksum
  recovery computes, inode cores with their fork and CRC, and every inode of
  a chunk an `icreate` names. `h_tail_lsn` names the mount's first
  outstanding record rather than the record itself, because a tail past a
  record recovery still needs loses a committed transaction. In-place writes
  are still refused once anything has been logged (#89).
- **Volumes with parent pointers or exchange-range can be read.** Both
  incompat bits are accepted by a read-only mount. `mkfs.xfs -n parent=1`
  sets both, and `-i exchange=1` sets exchange-range alone. Parent pointers
  are attributes in their own namespace, which `list_xattrs` already leaves
  out. `mount_rw` refuses either bit, saying the volume can be read but not
  written, because no write here maintains parent pointers.
  `tests/parent_exchrange_oracle.rs` builds both kinds of volume with a
  pinned xfsprogs 6.13 (`scripts/build-xfsprogs.sh`), which CI builds and
  caches (#99).
- **Extended attributes can be read.** `Filesystem::list_xattrs` and
  `get_xattr` read an inode's attribute fork in every shape: short form
  inline in the inode, a single leaf block, a node B-tree over chained
  leaves, and remote values over several blocks (each block's v5 header
  stripped). Names come back with their `user.`, `trusted.` or `security.`
  prefix; entries still marked incomplete are not returned.

### Changed

- **A lookup goes through the directory's hash index.** `Filesystem::lookup`
  listed the whole directory to find one name, reading every data block of
  it for every path component. Block-, leaf- and node-form directories are
  now searched by name hash (the block's tail index, the leaf block, or the
  node B-tree down to a leaf), and only the data blocks the matching
  records point at are read: one lookup in a 20,000-name directory makes 6
  device reads where the listing made 122. Short-form directories, which
  live in the inode, are scanned as before.
- **BREAKING (C ABI).** `fs_xfs_set_attributes` and `fs_xfs_truncate`
  take a new sentinel for timestamps: `FS_XFS_LEAVE_TIME`
  (`INT64_MIN`), not `FS_XFS_LEAVE` (`-1`). A caller that passed `-1`
  to leave `atime_sec` or `mtime_sec` alone will now SET that timestamp
  to one second before the epoch. There is no version of this fix that
  is not a break: `-1` is a real date, 1969-12-31T23:59:59Z, and making
  it reachable is the point. Every negative timestamp used to mean
  "leave this alone", so no date before 1970 could be set at all — the
  call returned 0 and the field did not move. `mode`, `uid` and `gid`
  keep `FS_XFS_LEAVE`, which is the `chown(2)` convention and correct
  for them.
  Callers should replace `FS_XFS_LEAVE` with `FS_XFS_LEAVE_TIME` in the
  `atime_sec` and `mtime_sec` positions, and in `fs_xfs_truncate`'s
  `mtime_sec`. Dates earlier than 1901-12-13 are accepted by the ABI
  and clamped by the on-disk encoding, which is unchanged.

### Fixed

- **A short-form directory's inode-number width comes from its inode
  numbers.** The width was taken from the header that was parsed, so a
  directory made while the numbers were small stayed four bytes wide
  however large the next one was, and the top half of it was dropped:
  measured, this driver created inode 4294967437 in the third allocation
  group of a volume with terabyte groups and the kernel read the name back
  as inode **141**. An entry naming a different, existing inode, with
  nothing reported. The count is recomputed from what is about to be
  written, as `xfs_dir2_sf_check` computes it — every number past
  `XFS_DIR2_MAX_SHORT_INUM`, the parent included — which makes an addition
  the conversion the kernel calls `xfs_dir2_sf_toino8`, and narrows the
  directory again when the last wide entry goes (#235).

- **A file whose extents live in a B+tree can be truncated.** Once a file has
  more extents than its inode holds, its map moves into a B+tree, and
  freeing such a file was refused: the tree's own blocks belong to the inode
  and would have been left allocated. `truncate_to_zero` now walks the fork
  with `bmbt::walk_with_blocks`, frees the data and the tree's blocks
  together — the latter recorded in the reverse map as `OFF_BMBT_BLOCK`, as
  the kernel records them — and puts the fork back as an empty extent list
  (#222).
- **A new inode chunk starts on the inode alignment.** A create that needed
  a new chunk took its blocks from the first free run long enough, wherever
  that run started. The kernel finds a chunk's inodes by masking their block
  down to `sb_inoalignmt`, so on 1 KiB blocks, where that is 32, a chunk at
  block 91 had its inodes replayed over the file data at block 80. The
  kernel refused the log (`xlog_recover_items_pass2`, error 117), and the
  volume would not mount. Chunks are now taken from an aligned start, by the
  kernel's rule in `xfs_ialloc_cluster_alignment`. On 4 KiB blocks the
  alignment is 8, and the chunk the tests used happened to start on it.
  `tests/inode_chunk_alignment.rs` runs creates on 1 KiB blocks, with the
  kernel replaying every step, until a second chunk is needed.
- **A group's free list is refilled.** Every block a group's B+trees grow
  into comes off its free list (AGFL), and the driver only ever took from
  it. On rmapbt, where a 1 KiB leaf holds 40 records, a few splits emptied
  the list, and from then on every write that needed a tree block was
  refused with `…free list is empty, and refilling it is not implemented`.
  Before a group's trees are laid out again, the list is now topped up out
  of free space to the kernel's `xfs_alloc_min_freelist`: twice the height
  of each free-space tree and of the reverse map. Refill blocks are recorded
  in the reverse map as `OWN_AG`. `tests/agfl_refill.rs` has the driver write
  500 one-block files on rmapbt, with the kernel replaying each; before the
  fix, write 432 was refused (#197).
- **A created file no longer inherits the flags of the file its inode last
  held.** `unlink_file` left `di_flags`, `di_flags2` and the attribute fork
  in the inode it freed, and `create_file` read them back, so a new file
  could come out immutable, append-only, real-time or reflinked. A freed
  inode is now reset the way the kernel's `xfs_ifree` resets it, and a
  created one starts with no flags beyond `BIGTIME` and `NREXT64` (#189).
- **In-place writes are refused once a mount has logged a change.** A
  logged operation writes only its record, so the disk is out of date until
  replay. `write_at`, `set_attributes` and `truncate` read that stale disk:
  a write after `truncate_to_zero` reported success into blocks replay then
  frees, and an attribute change was put back by replay. They now refuse
  after the mount's checkpoint, as a second logged operation already did
  (#186).
- **A rename or create refuses a name no directory entry can hold.**
  `rename_in_directory` checked only the new name's length, and logged
  names containing `/` or NUL, and `.` and `..`. `create_file` let NUL
  through, and a name longer than the one-byte length it is stored in.
  Both now apply the kernel's `xfs_dir2_namecheck` rule, before claiming
  the mount's checkpoint (#192).

## [0.7.0] — 2026-09-06

### Fixed

- Every write path works in a group whose B+trees are more than one
  block deep. There were 27 places that refused one, and a 4 KiB root
  holds 505 free-space records or 252 inode chunks, so any filesystem
  with real fragmentation or more than sixteen thousand inodes hit them.
- The reverse-mapping tree is read as the interval tree it is: a node
  entry carries the lowest key beneath it and the highest, so its
  pointer array starts twice as far into the block. Reading it as one
  key per entry took a pointer out of the middle of the key array, which
  came back as block zero -- the superblock. Only reachable at two
  levels or more.
- One operation allocates once from a group however many times it takes
  from it. A create that needed both a new inode chunk and a directory
  block read the group twice and handed out the same run twice.
- Freeing part of a shared extent splits the reference-count record
  rather than refusing, and records that adjoin and say the same thing
  are merged -- xfs_repair reads three records where one belongs as a
  reference count that is simply wrong.

### Added

- `ag_btree`, the one descent and one layout for a group's four
  short-form trees, and `agfl`, the group's free list.

## [0.6.0] — 2026-09-04

Minor rather than patch: `File` and the three constructors that return
it are new public API, and for a `0.x` crate the minor is the
compatibility boundary. Nothing existing changed — every low-level
`(&Inode, &[u8])` call keeps its signature.

### Added

- **`File`, and `Filesystem::open` / `open_ino` / `root`.** XFS threads
  the raw inode fork through every read, because an inode keeps its
  extents — and when small enough its data or directory entries —
  inside that fork. So the low-level calls take `(&Inode, &[u8])`, and a
  caller had to carry both values and remember they belong together.
  `File` carries them.

  It also removes a read. `lookup_path` walks the tree holding
  `(inode, raw)` at every component and returns **only the inode**, so
  anyone who then read the file fetched the last inode a second time.
  `read_path` and `list_path` did exactly that, in this crate. They
  delegate to `open` now.

  Measured, not asserted — `tests/file_handle_oracle.rs` wraps the
  device in a counter and compares the routes on a real `mkfs.xfs`
  image:

      /small.txt: handle 4 reads / 1548 bytes, low-level 5 reads / 2060 bytes

  `File` is a **snapshot**: nothing invalidates it, so one held across a
  write to the same inode is stale. Safe for open-read-drop within an
  operation; re-open otherwise, which is one inode read.

### Changed

- `lookup_path` is retained and now delegates to `open`, with docs
  saying why `open` is the one to reach for.


## [0.5.2] — 2026-09-04

### Added

- **A superblock can be written back, and is proved against `mkfs.xfs`.** Every
  field is modelled, so one can be built from nothing rather than only edited
  in place.

### Fixed

- **The block-map tree's block addresses are checked**, as the other two trees
  already were. An unchecked address is a read at an arbitrary offset.

### Changed

- Truncate now says which of its two paths journals and which frees the blocks.
  They are different operations with different crash behaviour and the names
  did not distinguish them.

## [0.5.1] — 2026-08-29

### Added

- **Directory writes: make a directory, build a block-form directory byte for
  byte as the kernel builds it, and convert a directory to block form** — the
  last of the measured transaction shapes.
- The build and the tests run through `chore`.

### Fixed

- **The mount's one checkpoint is spent on writes, not on refusals.** A refused
  operation was consuming it, so a later legitimate write had none left.
- The VM lock no longer skips tests quietly — a skipped test that looks like a
  passing one is worse than a failure.
- Test VMs are brought down when a fixture build finishes, teardown confirms
  the machine is actually down rather than assuming it, and a VM leaked by
  `lifecycle: after_all` is reaped.

### Changed

- Pinned toolchain moves to 1.95.0, in lockstep with the rest of the family.
- The CI lint gate can be run locally, and it is the same gate everywhere.

## [0.5.0] — 2026-08-26

### Added

- **The write path, exposed through the C ABI**: overwrite file data in place,
  change an inode's timestamps, permissions and ownership, and shorten a file.
  The inode-update path is shared rather than repeated per operation.

## [0.4.0] — 2026-08-25

### Added

- **B+tree-format data forks** are read, not just extent-format ones.

### Fixed

- **A dirty log is decided by reading the log**, rather than by a heuristic
  that could call a clean filesystem dirty or the reverse.

## [0.3.0] — 2026-08-25

### Added

- `fs_core` mounting, and a C ABI aligned with the sibling drivers so a host
  binds all of them the same way.

### Fixed

- `readlink` refuses a buffer too small for the target instead of truncating
  the path silently.

## [0.1.0] — 2026-08-25

### Added

- Initial release: a clean-room XFS reader — superblock, allocation groups,
  inodes, extents, and all four directory formats.
- **A blocking real-kernel validation gate in CI.** It found three parser bugs
  before the first release, which is the point of having it.
- Inode parsing is cross-validated against the reference XFS debugger.
- The C ABI, with its tests written alongside it.

[0.16.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.14.2...v0.15.0
[0.14.2]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.14.1...v0.14.2
[0.14.1]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.12.1...v0.13.0
[0.12.1]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.12.0...v0.12.1
[0.12.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/antimatter-studios/rust-fs-xfs/compare/v0.1.0...v0.3.0
[0.1.0]: https://github.com/antimatter-studios/rust-fs-xfs/releases/tag/v0.1.0
