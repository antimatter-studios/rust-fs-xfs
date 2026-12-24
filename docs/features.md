# Features

What this driver does today, what it refuses, and what is coming. **Every
pull request that adds, fixes, refuses or removes behaviour adds its row to
[`features.d/`](../features.d/), in the same pull request**, never to this
page (AGENTS.md); a release applies those rows here. The reasoning behind each change
is in [CHANGELOG.md](../CHANGELOG.md); the measured transaction shapes are in
[transaction-shapes.md](transaction-shapes.md).

**Since** is the release a row's current state shipped in, with the issue or
pull request the changelog cites for it. Work merged after the last release
is a row in `features.d/` saying **Unreleased (#N)** until the next release
writes it here with the version. **Tracking** names the issue for anything
not finished.

States:

- **Supported**: works, and is checked against the reference tools or the
  Linux kernel in the harness VM.
- **Experimental**: works in every test, but is new.
- **Partial**: works for part of the case, and the row says which part.
- **Refused**: recognised and refused by name, rather than misread or
  approximated.
- **Not supported**: neither read nor refused by name.
- **Upcoming**: an open issue with a plan.

## Reading

| Feature | State | Since | Tracking | Checked by |
|---|---|---|---|---|
| Superblock: geometry, feature masks, CRC32C, inode-number splitting | Supported | 0.1.0 | | `oracle_vm_fixtures.rs`, `oracle_mkfs.rs` |
| v5 (CRC, self-describing) volumes | Supported | 0.1.0 | | `oracle_vm_fixtures.rs`, `endtoend_oracle.rs` |
| v4 volumes | Supported, read-only | 0.1.0 | | `oracle_vm_fixtures.rs` |
| v5 metadata identity: CRC, UUID, group, block number on every header | Supported | 0.1.0 | | `oracle_vm_fixtures.rs`, `dir_block_identity_oracle.rs` |
| Allocation groups: AGF, AGI, free list | Supported | 0.1.0 | | `oracle_vm_fixtures.rs`, `alloc_btree_oracle.rs` |
| Free-space and inode B+trees | Supported | 0.1.0 | | `alloc_btree_oracle.rs`, `inode_btree_oracle.rs` |
| Inodes: v1, v2, v3 cores, `bigtime`, 64-bit extent counts | Supported | 0.1.0 | | `oracle_vm_fixtures.rs`, `inode_version_oracle.rs` |
| An inode version the filesystem does not use | Refused | 0.11.0 (#92) | | `inode_version_oracle.rs` |
| Directories: short form, block, leaf and node | Supported | 0.1.0 | | `dir_oracle.rs`, `endtoend_oracle.rs` |
| Lookup through the directory's hash index | Supported | 0.8.0; node form over blocks smaller than a directory block 0.13.0 (#424) | | `lookup_by_hash_oracle.rs`, `node_directories_oracle.rs` |
| Extent-format data forks | Supported | 0.1.0 | | `endtoend_oracle.rs` |
| B+tree-format data forks (bmbt), one and two levels | Supported | 0.4.0 | | `bmbt_two_level_oracle.rs`, `endtoend_oracle.rs` |
| Symlinks, inline and remote (`XSLM`) | Supported | 0.1.0; readlink contract 0.8.0 (#259) | | `capi.rs`, `endtoend_oracle.rs` |
| Extended attributes: short form, leaf, node, remote values | Supported | 0.8.0 (#91) | | `xattr_oracle.rs` |
| POSIX ACLs as `system.posix_acl_*`, in the VFS format | Supported | 0.10.0 (#285) | | `acl_oracle.rs`, `posix_acl_view_oracle.rs` |
| Dirty log: replayed into memory, the device untouched | Supported | 0.8.0 (#90) | | `dirty_log_mount.rs`, `log_oracle.rs` |
| Log head found from cycle numbers, not a whole-ring read | Supported | 0.9.0 (#251) | | `read_path_cost.rs` |
| `File` handle (`open`, `open_ino`, `root`) | Supported | 0.6.0 | | `file_handle_oracle.rs` |
| Parent pointers and exchange-range volumes | Supported | 0.8.0 (#99); exchange-range writes 0.14.1 (#459); parent-pointer writes 0.14.2 (#373) | | `parent_exchrange_oracle.rs` |
| Exchange a range of two files' data (`Filesystem::exchange_range`): extents, block counts, reverse-map records and quota swap in one checkpoint, no data copied; reflinked files keep their reference counts and pass the reflink flag on, and a list is laid out inline or as a block-map B+tree as its length needs | Experimental | 0.14.1 (#459); reflinked and B+tree files 0.14.2 (#441) | | `exchange_range.rs`, `exchange_range_kernel.rs`, `rmap.rs` |
| Realtime files, read from the realtime device | Supported | 0.10.0 (#98) | | `realtime_oracle.rs` |
| A realtime file with no realtime device given | Refused (`RealtimeDeviceAbsent`, ENXIO) | 0.10.0 (#98) | | `realtime_oracle.rs` |
| Reverse-mapping and reference-count trees | Supported | 0.7.0 | | `rmap_oracle.rs`, `refcount_oracle.rs` |
| Filesystems shaped by the stress generators | Supported | 0.8.0 | | `stress_oracle.rs` |
| `finobt`, `rmapbt`, `reflink`, `inobtcnt`, `ftype`, sparse inodes, metadata UUID | Supported | 0.1.0; pinned matrix with provenance 0.13.0 (#428) | | `feature_matrix_oracle.rs`, `feature_bit_contract.rs` |
| Legacy shared superblocks and advertised unknown `features2` bits; any `log_incompat` bit on a writable mount or a log that needs replay | Refused at mount, before the log is read | 0.13.0 (#428) | | `feature_bit_contract.rs` |
| An unknown incompatible feature bit, named by its exact error before any device write | Refused | 0.1.0; exact gate errors 0.13.0 (#428) | | `src/superblock.rs` unit tests, `feature_bit_contract.rs` |
| Fuzzed parsers: superblock, group headers, inodes, directories, btrees | Supported | 0.8.0 (#96) | | `fuzz_decoders.rs` |
| Parent pointers read (`Filesystem::parent_pointers`): each name an inode has in a directory, with the directory and its generation, from a short-form, leaf or node attribute fork; kept through every rewrite of the fork, and never listed as an attribute | Supported | 0.14.2 (#373); leaf and node forks 0.14.2 (#500) | | `parent_exchrange_oracle.rs`, `parent_pointer_replay_kernel.rs`, `attr.rs` |
| File reads refuse extents that are out of order or overlap across B+tree leaves | Supported | 0.15.0 (#655) | | `bmbt.rs` tests `read_rejects_reversed_bmbt_leaves`, `read_rejects_overlapping_bmbt_leaves` |
| Inode extent-size hint flag (`inode::flags::EXTSIZE`), distinct from the immutable bit | Supported | 0.15.0 (#537) | | `inode_flags.rs`, `inode_extsize_kernel.rs` |

## Checking

| Feature | State | Since | Tracking | Checked by |
|---|---|---|---|---|
| `fsck.xfs`, check-only: secondary superblocks, group headers against their btrees, block ownership, inodes, directory tree, link counts, counters | Supported | 0.11.0 (#339); a group whose AGF or AGI cannot be read left unchecked rather than lost, 0.14.2 (#494); likewise a group with a btree that cannot be walked, 0.14.2 (#502) | | `cli_fsck_oracle.rs`, `unreadable_group.rs` |
| Findings with stable codes, severity and location, in a JSON report with `schema_version` 1 that tells a complete scan from a partial one or none | Experimental | 0.13.0 (#403) | | `cli_fsck_oracle.rs` |
| The checker through the C ABI: `fs_xfs_check` passes each finding (code, severity, group, block, inode, field, words) to a callback and fills a report of totals that tells a complete scan from a partial one | Experimental | 0.14.0 (#469) | | `capi_write_ops.rs` |
| Every finding code damaged by a case `xfs_repair -n` agrees is damage, or listed with the reason it has none, held by a contract test | Supported | 0.13.0 (#426) | | `cli_fsck_oracle.rs`, `fsck_coverage_contract.rs` |
| Quota records: quota inode references, record identities, v5 checksums and UUIDs, limits and grace timers, and accounting against allocated inode usage | Experimental | 0.13.0 (#402) | | `quota_records_oracle.rs`, `oracle_vm_fixtures.rs` |
| Realtime metadata checked from the data device: geometry, each realtime file's extents, the bitmap against the extents files map, the summary against the bitmap, and `sb_frextents` (`rt.*`, `counter.sb.frextents`) | Experimental | 0.13.0 (#381) | | `realtime_check_oracle.rs` |
| Reverse-mapping btree checked block by block against the owners the walk finds: missing, stale, wrong-owner and duplicate records (`rmap.*`) | Experimental | 0.13.0 (#380) | | `rmap_check_oracle.rs`, `cli_fsck_oracle.rs` |
| Refcount btree checked against the file mappings that share each block: a record over unshared blocks (`refcount.stale`) and a wrong count (`refcount.count`) | Experimental | 0.13.0 (#379) | | `refcount_check_oracle.rs` |
| Repair planning, `fsck.xfs --dry-run` and `fs_xfs::repair`: proposed changes with before and after bytes, writing nothing; refused by `repair.*` finding without exclusive access, under `rmapbt` for a rule that does not keep the reverse map (#442), realtime, quota or `log_incompat`, on a dirty log, an incomplete scan or ambiguous ownership | Experimental: the repairs in the next row are its rules; every other error is listed as left | 0.13.0 (#404) | | `repair_plan.rs`, `cli_repair_plan_oracle.rs` |
| Repair (`-y`, `-p`): a single damaged secondary superblock rewritten from the primary (#391); AGF, AGI and superblock counters counted again from validated trees, refused beside any other damage (#392); inode allocation bits, their free counts and link counts from the inodes and a complete directory traversal (#393); directory entry types, tags, dot entries and hash indexes rebuilt from entries whose names and inodes are kept (#394); after a plan, with every range read back first; a copy naming another filesystem or several damaged copies refuse it, writing nothing | Experimental | 0.14.0 (#427, #429, #430, #431) | | `repair_superblock_copies.rs`, `cli_superblock_repair_oracle.rs`, `repair_counters.rs`, `counter_repair_kernel.rs`, `inode_repair.rs`, `inode_repair_oracle.rs`, `directory_repair.rs`, `cli_directory_repair_kernel.rs` |
| `fsck.xfs` on a target it cannot open, in every mode (`-n`, `--dry-run`, `-y`, `-p`): exit 8 and an error naming the target on stderr, with no report | Supported | 0.14.2 (#493) | | `cli_dispatch.rs` |
| The repair through the C ABI: `fs_xfs_repair_with_fs_core_device` plans a repair over an `fs_core` device and, when asked, applies it, passing each change, refusal and unplanned finding to a callback that can cancel, and checks the volume again; the caller asserts nothing else uses the device | Experimental | 0.14.2 (#477) | | `capi_write_ops.rs` |
| Salvage walks of a group's inode and free-space B+trees (`fs_xfs::salvage::inode_chunks`, `free_extents`, `find_inodes_in_chunks`): a block that fails only its checksum used and reported, one with the wrong magic, owner, address or level reported and skipped, cycles and unreadable blocks reported; inode scans narrowed to the chunks the tree names; nothing written | Experimental | 0.15.0 (#618) | | `salvage_groups.rs`, `salvage_groups_oracle.rs` |
| Salvage reads of a damaged volume (`fs_xfs::salvage`): the primary superblock and every copy, decoded past a failed checksum, needs-repair or an unfinished format, with the geometry chosen by agreement and found by scanning when the primary is gone; each group's AGF, AGI and AGFL checked for magic, checksum, identity and ranges and still decoded; the log's state; every failure a finding with its kind, severity and byte range; nothing written | Experimental | 0.15.0 (#615) | | `salvage_headers.rs`, `salvage_headers_oracle.rs` |
| Salvage inode scan and extent walk (`fs_xfs::salvage::find_inodes`, `walk_extents`, `read_mapped`): inode records found by magic in any byte range, live, free and damaged, decoded past a failed checksum or identity; a data fork followed through inline data, an extent list or a block-map B+tree whose damaged blocks are reported and skipped, or used when only their checksum fails; the file read through the map, unreadable ranges listed; nothing written | Experimental | 0.15.0 (#616) | | `salvage_inodes.rs`, `salvage_inodes_oracle.rs` |
| Salvage directory listings and tree rebuild (`fs_xfs::salvage::directory_entries`, `rebuild_tree`): the names of a short-form, block, leaf or node directory read past records that do not check out and blocks another directory owns; parent claims among scanned inodes, keeping orphans, hard links and conflicting claims; nothing written | Experimental | 0.15.0 (#617) | | `salvage_tree.rs`, `salvage_tree_oracle.rs` |
| Salvage reads of a truncated image: superblock copies and group headers past the end reported unreadable, files read back up to the last readable sector with the rest listed, a map cut short reported | Experimental | 0.15.0 (#619) | | `salvage_truncated.rs` |
| `fsck.xfs` help, tool description and manual disclose repair writes and exit statuses 0, 1, 4, 5, 8 and 16 | Supported | 0.15.0 (#542) | #526 | `cli_docs.rs` |

## Writing

An overwrite of bytes that already exist changes no metadata and is written in
place. Everything else is a journalled record, and every record is replayed by
the Linux kernel and checked by `xfs_repair -n` in the guest. Writing is v5
only.

| Feature | State | Since | Tracking | Checked by |
|---|---|---|---|---|
| Overwrite existing bytes in place: aligned, unaligned, across blocks, at extent edges and repeated, with the size and extent map unchanged | Supported | 0.5.0; cases 0.13.0 (#386) | | `write_oracle.rs`, `overwrite_ranges_oracle.rs` |
| Change timestamps, permissions and ownership | Supported | 0.5.0; pre-1970 times 0.8.0 | | `capi.rs`, `write_oracle.rs` |
| Write into an empty file, allocating | Supported | 0.5.1 (#32) | | `file_write_replay_oracle.rs` |
| Write anywhere in a file (`Filesystem::write`): holes given blocks, unwritten extents converted where covered, the file grown past its end, zeros wherever the write does not reach | Experimental: extent-format files whose extents fit in the inode; a hole is placed across free runs and across allocation groups (#388) | 0.13.0 (#387, #388) | | `write_through_holes.rs`, `write_holes_oracle.rs`, `write_across_groups.rs`, `write_across_groups_oracle.rs` |
| Truncate to zero, including a B+tree data fork | Supported | 0.5.1 (#30); bmbt 0.8.0 (#222) | | `truncate_replay_oracle.rs`, `truncate_btree_fork.rs` |
| Shorten in place, without freeing blocks (`Filesystem::truncate`) | Partial: the blocks stay allocated; the C ABI uses it only where `truncate_to` refuses, before anything is logged | 0.5.0 | | `capi.rs` |
| Truncate to any length (`Filesystem::truncate_to`), shorter or longer, freeing the blocks past the new end, cutting a straddling extent, zeroing the last block's tail; an extent B+tree left small enough returned to an inline list; shared blocks kept, and a cut inside one refused | Experimental: a B+tree that would still need a tree after freeing is refused | 0.13.0 (#370) | | `truncate_to.rs`, `truncate_to_oracle.rs` |
| Create a file | Supported | 0.5.1 (#36); owned by uid 0, gid 0 and project 0 in a slot a removed file used, 0.16.0 (#766) | | `create_replay_oracle.rs`, `create_free_slot_oracle.rs`, `reused_inode_owner.rs` |
| Create in a group whose inode trees outgrow one block: tree blocks from free space, owned by `OWN_INOBT`, with `inobtcount`'s block counts kept | Supported | 0.13.0 (#425) | | `inode_tree_growth.rs`, `inode_tree_growth_oracle.rs` |
| Create in a directory with a default ACL: the new inode inherits it, narrowed by the mode asked for | Supported; the ACLs are in the create's own record, so one with no block to go in refuses the create and leaves no name | 0.16.0 (#770) | | `create_default_acl_oracle.rs`, `acl_write.rs` |
| Unlink a file | Supported | 0.5.1 (#37) | | `unlink_replay_oracle.rs` |
| mkdir, and a directory converted to block form | Supported | 0.5.1 (#38) | | `dir_block_oracle.rs` |
| Entries in a block-form directory | Supported | 0.8.0 (#215) | | `block_form_insert.rs` |
| Create, unlink, rename and rmdir in block- and leaf-form directories: the directory laid out again in block form while one block holds it and in leaf form beyond, blocks taken and given back as it grows and shrinks | Experimental | 0.13.0 (#366) | | `leaf_directories.rs`, `leaf_directories_oracle.rs`, `block_form_insert.rs` |
| Create, unlink, rename and rmdir in node-form directories: edited in place, with leaf and node splits, joins and root collapse, free-index upkeep, transitions to and from leaf form, and a block-map B+tree for a map that outgrows the inode; a link or a move finds its names through the hash index, at a cost that does not grow with the directory | Experimental | 0.13.0 (#424) | | `node_directories.rs`, `node_directories_oracle.rs` |
| Rename within a short-form directory | Supported; the entry offsets stay ones one directory block could have, and are given out again when they run out | 0.5.1 (#25); offsets given out again 0.16.0 (#769) | #763, #768 | `rename_oracle.rs`, `short_form_offsets.rs`, `short_form_offsets_oracle.rs` |
| Move a name across directories (`Filesystem::rename`), a directory taking its `..` and both parents' link counts with it, in any directory form; a move beneath itself refused | Experimental | 0.13.0 (#382) | | `cross_directory_rename.rs`, `cross_directory_rename_oracle.rs` |
| Rename over an existing target: a file over a file, a directory over an empty directory, the replaced inode freed with its blocks when no link is left; a file over a directory (EISDIR), a directory over a file (ENOTDIR) and over a non-empty directory (ENOTEMPTY) refused | Experimental | 0.13.0 (#383) | | `rename_over_target.rs`, `rename_over_target_oracle.rs` |
| Remove an empty directory (`remove_directory`), with the parent's link count; a non-empty one refused (`DirectoryNotEmpty`, ENOTEMPTY) and a non-directory (`NotADirectory`) before anything is written | Experimental | 0.13.0 (#385) | | `remove_directory.rs`, `rmdir_replay_oracle.rs` |
| Hard links: `Filesystem::link` in any directory form; unlink of one of several names; the last name freeing the inode with its blocks and quota | Experimental | 0.13.0 (#384) | | `hardlinks.rs`, `hardlinks_oracle.rs` |
| Freeing an inode whose attribute fork has blocks of its own (leaf, node, remote values or a B+tree map), when `unlink_file` removes its last name or `rename` replaces it: every block back to free space with its reverse-mapping record, its buffer cancelled and its quota credited, in the record that frees the inode | Experimental | 0.14.2 (#495) | | `final_unlink.rs`, `parent_exchrange_oracle.rs`, `parent_pointer_replay_kernel.rs` |
| Extended attribute writes: set, create-only, replace-only and remove in `user.`, `trusted.` and `security.`, across short-form, leaf, node and remote forks, values to 64 KiB, quota charged for attribute blocks; C ABI `fs_xfs_setxattr`/`getxattr`/`listxattr`/`removexattr` | Experimental: the rebuilt attribute fork needs one free run | 0.13.0 (#389) | | `xattr_write_oracle.rs`, `xattr_capi.rs`, `oracle_vm_fixtures.rs` |
| ACL writes: `set_acl`, `remove_acl` and `chmod`, access and default, kept in step with the mode; `set_attributes` refuses a permission change under an access ACL | Experimental | 0.13.0 (#422) | | `acl_write_oracle.rs`, `acl_write.rs` |
| Names no directory entry can hold | Refused | 0.8.0 (#192) | | `entry_names.rs` |
| Many journalled operations in one mount, each built on the ones before, including a crash at any checkpoint or record boundary replaying to a prefix of the sequence | Supported | 0.8.0 (#89); crash points 0.13.0 (#365) | | `many_ops_per_mount.rs`, `random_operations_replay.rs`, `checkpoint_boundary_crash_oracle.rs` |
| Log reuse in bounded memory (`sync`); a checkpoint that would leave a gap no pad record fits wraps first | Supported | 0.8.0 (#89); gap fixed 0.13.0 (#424) | | `log_reuse.rs`, `log_write` unit tests |
| A checkpoint split across several log records | Supported | 0.8.0 (#216) | | `split_checkpoint.rs` |
| Clean unmount (`Filesystem::unmount`): metadata pushed home, the lazy summary counters written to the superblock and an unmount record logged, so `xfs_repair -n` grades the volume and the kernel mounts it with no replay | Supported | 0.13.0 (#453) | | `clean_unmount.rs`, `clean_unmount_oracle.rs` |
| A checkpoint whose flush fails | Supported: the kernel replays to a consistent volume | 0.8.0 | | `torn_checkpoint_oracle.rs` |
| Writing after a failed log write or push | Refused (`Error::Io`, EIO): the mount reads and writes nothing more, as the kernel shuts down | 0.13.0 (#400) | | `log_write_failure.rs`, `torn_checkpoint_oracle.rs` |
| In-place writes after a mount has logged a change | Refused | 0.8.0 (#186) | | `in_place_after_checkpoint.rs` |
| Groups whose B+trees are more than one block deep | Supported | 0.7.0 | | `deeptree_oracle.rs` |
| Free-list refill | Supported | 0.8.0 (#197) | | `agfl_refill.rs` |
| Inode chunks on the inode alignment | Supported | 0.8.0 | | `inode_chunk_alignment.rs` |
| Shared extents: a partial free splits the reference-count record | Supported | 0.7.0 | | `refcount_oracle.rs` |
| Damaged group, inode-chunk, free-space and reference-count records | Refused before anything is built | 0.11.0 (#92, #314) | | `group_record_oracle.rs`, `free_space_record_oracle.rs`, `inode_chunk_record_oracle.rs`, `refcount_record_oracle.rs`, `extent_bounds_oracle.rs` |
| User, group and project quota accounting, with hard limits | Experimental | 0.13.0 (#396, #397); non-power-of-two allocation groups fixed in 0.15.0 (#752); a create in a reused inode charged to root, 0.16.0 (#766) | #751 | `quota_accounting_oracle.rs`, `quota::tests::dquot_log_item_addresses_the_second_allocation_group` |
| Every write against every legal feature combination | Supported | 0.8.0 | | `feature_matrix_oracle.rs` |
| Writing a volume with parent pointers: `create_file`, `create_directory`, `create_symlink`, `link`, `rename`, `rename_in_directory`, `unlink_file` and `remove_directory` add, move or remove each pointer in the same transaction as the directory entry. An attribute fork past short form, or pushed past it by the new pointer, is rebuilt as a leaf or a node in one free run, every pointer under the kernel's parent-pointer hash. A value such a fork stores in blocks of its own is rebuilt with it, written before the transaction into a run that was free before the transaction began, never into blocks the same change gives back (#501). The last name of an inode with attribute blocks frees them all (#495) | Experimental: the rebuilt attribute fork needs one free run | 0.14.2 (#373); leaf and node forks 0.14.2 (#500); last names 0.14.2 (#495); remote values 0.14.2 (#501) | | `parent_exchrange_oracle.rs`, `parent_pointer_replay_kernel.rs`, `feature_bit_contract.rs` |
| Writing a v4 volume | Partial: in-place overwrite only; journalled operations refused | 0.5.0 | | `feature_matrix_oracle.rs` |
| Writing a volume whose log is dirty | Refused | 0.5.0 | | |
| Superblock written back | Supported | 0.5.2 | | `super_write_oracle.rs` |
| Label (`set_label`) on every group's superblock | Supported; logged after a logged change | 0.11.0 (#341); logged 0.14.0 (#464) | | `cli_label_kernel.rs`, `label_logged_oracle.rs` |
| A refused change leaves the volume byte for byte as it was, and no change touches the volume's own structures | Partial: without a reverse map, blocks or an inode shared by two files are not seen | 0.15.0 (#663) | — | `refused_changes`, `cli_refused_changes` |
| CLI `write` and `write --at` avoid synchronizing their anonymous stdin spool | Supported | 0.15.0 (#N) | #687 | `cli_write_create.rs` |
| A tree block a group's tree gives back when it shrinks is cancelled in that record, so a file given it later keeps its data on the mount and through recovery | Supported | 0.15.0 (#667) | #664 | `freed_tree_block_reuse.rs`, `freed_tree_block_reuse_oracle.rs` |
| Inode log items name the inode's cluster as `xfs_imap` finds it, counted from its allocation group, including on volumes whose groups are not a whole number of inode clusters long | Supported | 0.15.0 (#674) | #670 | `inode_log_cluster.rs`, `inode_log_cluster_kernel.rs`, `inode_buffer_oracle.rs` |
| CLI `write` and `write --at` consume stdin in bounded memory, with input read errors leaving the volume untouched | Supported | 0.15.0 (#N) | #651 | `test-write-memory.sh`, CLI spool unit tests |
| Link or rename into a directory that passes on another project (PROJINHERIT): refused with `Error::CrossesProjects` (EXDEV), as the kernel refuses it, with nothing written | Supported | 0.16.0 (#781) | | `project_boundary_kernel.rs` |
| A new inode's timestamp and extent-count encoding: `BIGTIME` and `NREXT64` as the volume's features have them, whatever slot it is made in | Supported | 0.16.0 (#778) | #773 | `create_encoding_flags_kernel.rs` |
| Create in a directory that passes on a project, flags or extent-size hints: the new inode takes what the kernel's own create gives it, and is charged to that project | Supported; a file the parent would make realtime is refused, in the row below | 0.16.0 (#774) | #767, #777 | `create_inherits_project_kernel.rs` |
| Create a symlink in a directory marked NOSYMLINKS (`chattr +n` in `xfs_io`): refused with `Error::SymlinksNotAllowed` (EPERM), as the kernel refuses it, with nothing written | Supported | 0.16.0 (#782) | | `nosymlinks_kernel.rs` |
| Create a file in a directory marked RTINHERIT on a volume with a realtime section, where the kernel's file is realtime | Refused (`UnsupportedFeature`, ENOTSUP) before anything is written; directories and symlinks are made | 0.16.0 (#783) | #777 | `rtinherit_create_kernel.rs` |

## Making a filesystem

| Feature | State | Since | Tracking | Checked by |
|---|---|---|---|---|
| `mkfs.xfs`: v5 with the standard formatter's defaults, byte-identical headers; 1, 2 and 4 KiB blocks, 300 MiB and up | Supported | 0.11.0 (#338) | | `mkfs_layout.rs`, `cli_mkfs_kernel.rs` |
| Any formatter option not listed in the README | Refused by name | 0.11.0 (#338) | | `cli_mkfs_kernel.rs` |
| Resize | Not supported (`not implemented`, exit 3) | 0.9.0 (#271) | | `tests/cli/test-get.sh` |

## Interfaces

| Feature | State | Since | Tracking | Checked by |
|---|---|---|---|---|
| C ABI: mount (path, callbacks, fs_core device, realtime), volume info, stat, directory iterator, read, readlink, write, truncate, set attributes | Supported | 0.3.0; realtime 0.10.0 (#291) | | `capi.rs`, `header_declares_every_entry_point.rs`, `header_sentinels_match_the_abi.rs` |
| C ABI writes through the log: `fs_xfs_mount_rw_with_fs_core_device`, `fs_xfs_create`, `fs_xfs_mkdir`, `fs_xfs_symlink` (#462), `fs_xfs_unlink`, `fs_xfs_rmdir`, `fs_xfs_link`, `fs_xfs_rename`/`rename2` (`FS_XFS_RENAME_REPLACE`), `fs_xfs_flush`, `fs_xfs_set_label` (logged after a logged change, #464); `fs_xfs_write_file` allocating and growing, `fs_xfs_truncate` to any length, `fs_xfs_set_attributes` after a logged operation, POSIX ACLs through `fs_xfs_setxattr`/`removexattr`, and a clean unmount from `fs_xfs_umount` | Experimental: each call as experimental as the operation it reaches; v4 keeps in-place overwrite and shrink only | 0.13.0 (#460) | | `capi_write_ops.rs`, `capi_after_a_logged_change.rs`, `capi_write_ops_oracle.rs` |
| Attribute changes through the log (`Filesystem::change_attributes`): mode, owner, group and times in one record, a mode change under an access ACL through `chmod` | Experimental | 0.13.0 (#460) | | `capi_write_ops.rs`, `capi_write_ops_oracle.rs` |
| Create a symlink (`create_symlink`, `fs_xfs_symlink`): the target inline when it fits the inode, and in one run of blocks behind an `XSLM` header otherwise | Experimental | 0.14.0 (#462) | | `symlink_create_oracle.rs`, `capi_write_ops.rs` |
| In-image paths as bytes, not UTF-8 | Supported | 0.9.0 (#269) | | `capi.rs` |
| `fs.xfs` `ls`, `read`, `get`/`info` (`--features cli`) | Supported | 0.9.0 (#271) | | `cli_get_oracle.rs`, `cli_corrupt_oracle.rs`, `tests/cli/` |
| `fs.xfs` `write`, `mkdir`, `set label` | Supported, within the write shapes above | 0.9.0 (#271); label 0.11.0 (#341); the volume left clean after a journalled write 0.15.0 (#538) | | `cli_write_kernel.rs`, `cli_label_kernel.rs` |
| `rust-fs-xfs doctor`, man pages, shell completions | Supported | 0.9.0 (#271) | | `cli_dispatch.rs`, `cli_docs.rs` |
| The static library archive is staged under `dist/` from Cargo's resolved target directory | Supported | 0.15.0 (#599) | | `tests/scripts/staticlib-target-dir.sh` |
| `fs.xfs write --atomic`: stdin written to a temporary file beside PATH and renamed over it in one logged record, so a crash leaves the old file or the new one; refused with exit 3 on v4, for a file with several names, an immutable, append-only, real-time or B+tree file, an owned file under quota accounting, and contents needing more than one extent (`--features cli`) | Supported | 0.15.0 (#668) | #668 | `cli_write_atomic.rs`, `cli_write_kernel.rs` |
| `fs.xfs export`: a file or, with `--recursive`, a tree copied out through the shared bounded transfer, publishing a local file only when complete and reporting each item and its SHA-256, with `--preserve=links,times,sparse` (`--features cli`) | Supported | 0.15.0 (#577) | #529 | `cli_export_kernel.rs`, `tests/cli/test-export.sh` |
| `fs.xfs import`: a file, stdin or a tree streamed in through the shared bounded import, staged beside the destination and published by one rename, `--replace` in that rename and `--verify` reading the persisted copy back, and `--preserve=times,links` keeping times, hard links and symbolic links (`--features cli`; v5; sparse files refused) | Supported | 0.15.0 (#579) | #530, #531 | `cli_import_kernel.rs`, `tests/cli/test-import.sh`, `tests/cli/test-import-preserve.sh` |
| `fs.xfs ln`: hard links and literal symbolic links with `-s`, read-only refusal checks and clean release; v4 refused (`--features cli`) | Supported | 0.15.0 (#549) | | `cli_ln_kernel.rs`, `tests/cli/test-ln.sh` |
| `fs.xfs mv`: a name given a new one, in place or in another directory, through the journalled rename, replacing what `rename(2)` replaces, released clean; refusals decided read-only for the reasons the kernel gives; v4 refused (`--features cli`) | Supported, within the rename shapes the driver makes | 0.15.0 (#520) | | `cli_mv_kernel.rs`, `tests/cli/test-mv.sh` |
| `fs.xfs truncate`: regular-file lengths, freed blocks, zero-filled growth, read-only refusal checks and clean release; v4 refused (`--features cli`) | Supported | 0.15.0 (#552) | | `cli_truncate_kernel.rs`, `tests/cli/test-truncate.sh` |
| `fs.xfs xattr`: read-only names and byte sizes as JSON or text, byte-exact values to stdout or `-o FILE`, and non-UTF-8 names (`--features cli`) | Supported | 0.15.0 (#553) | #525 | `cli_xattr_kernel.rs`, `tests/cli/test-xattr.sh` |
| `fs.xfs export` and `import` with `--recursive --preserve=xattrs`: extended attributes in the `user.`, `trusted.` and `security.` namespaces and POSIX ACLs (exported as `system.posix_acl_*`) carried through the shared transfer, a name either side cannot hold refused per item (`--features cli`; not with `--preserve=sparse`) | Supported | 0.15.0 (#584) | #532 | `cli_xattr_transfer_kernel.rs`, `tests/cli/test-xattrs.sh` |
| `fs.xfs ls`: shared recursive-listing arguments, help, defaults and bound-reached errors (`--features cli`) | Supported | 0.15.0 (#585) | antimatter-studios/rust-fs-core#406 | `cli_listing.rs` |
| `fs.xfs ls --recursive`: byte-sorted depth-first paths, finite depth and entry bounds, symlink and directory-loop safety, and partial reports (`--features cli`) | Supported | 0.15.0 (#535) | #518 | `cli_ls_recursive_kernel.rs`, `tests/cli/test-ls-recursive.sh` |
| `fs.xfs mkdir --parents` (`-p`): missing directory chains through one writable mount and clean release, existing chains succeeding read-only, and path obstructions refused before any create | Supported, within the driver's directory creation shapes | 0.15.0 (#551) | #522 | `cli_mkdir_kernel.rs`, `tests/cli/test-mkdir.sh` |
| `fs.xfs rm` and `rmdir`: a name or an empty directory removed through the journalled unlink and directory removal, released clean through the helper and failure path shared with `write` and `mkdir`; refusals decided read-only for the reasons the kernel gives; v4 refused (`--features cli`) | Supported, within the removal shapes the driver frees | 0.15.0 (#519); shared unmount path 0.15.0 (#547) | | `cli_rm_kernel.rs`, `tests/cli/test-write.sh`, `tests/scripts/cli-shared-unmount.sh` |
| `fs.xfs stat`: one path's identity, type, mode, owner, links, sizes, device numbers and all four times to the nanosecond; XFS inode metadata and bigtime; null for absent v4 fields (`--features cli`) | Supported | 0.15.0 (#517) | | `cli_stat_kernel.rs`, `tests/cli/test-stat.sh` |
| rust-fs-core's three layers (`fs_xfs::layers`): `XfsVolume` implements `VolumeAPI`, `OpenVolume`, `PrimitiveAPI` and `FileAPI`, and `XfsSalvage` the `SalvageAdapter` salvage verbs, built on `fs_xfs::salvage`; deleted extents and cluster steps named as missing; nothing written | Experimental | 0.15.0 (#624) | | `layers_conformance.rs` |
| `fs.xfs write --at BYTES`: stdin written into an existing file at a byte, in place, refusing a write past the end, a hole or an unwritten extent before the image is opened for writing (`--features cli`) | Supported | 0.15.0 (#576) | #524 | `cli_pwrite_kernel.rs`, `tests/cli/test-write-at.sh` |
| `fs.xfs` reading verbs (`ls`, `ls -R`, `stat`, `read`) report a missing path as the `not_found` error kind, exit 1 (`--features cli`) | Supported | 0.15.0 (#575) | | `tests/cli/test-read.sh`, `tests/cli/test-stat.sh`, `tests/cli/test-ls-recursive.sh` |
| `fs.xfs` namespace verbs (`rm`, `rmdir`, `mv`, `ln`, `mkdir`, `truncate`) refused by the volume's state (a directory that is not empty, a name already there, a missing target, a part of the path that is not a directory): exit 4, `refused`, as the CLI contract has it | Supported | 0.15.0 (#573) | #573 | `tests/cli/test-write.sh`, `test-ln.sh`, `test-mv.sh`, `test-truncate.sh`, `test-mkdir.sh`, `cli_rm_kernel.rs`, `cli_mv_kernel.rs` |
| Builds without a lockfile resolve rust-fs-core 0.5 for the XFS C ABI | Supported | 0.15.0 (#750) | #749 | `tests/scripts/core-dependency-line.sh` |
| C ABI behind the `ffi` feature | Experimental; `capi` and rust-fs-core's `ffi` module beneath it compile only with `features = ["ffi"]`, so a Rust crate depending on this one links no second copy of core's `fs_core_*` symbols; a C consumer asks for `ffi`, and `chore staticlib` builds every function the headers declare | 0.16.0 (#641) | #641 | `tests/ffi_is_opt_in.rs`, `chore check:c-abi-symbols` |
