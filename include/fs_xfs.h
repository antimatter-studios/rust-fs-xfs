/*
 * fs_xfs.h — C ABI for the pure-Rust XFS driver.
 *
 * Link against libfs_xfs.a. Every function is thread-safe with respect
 * to distinct handles; a single handle must not be used concurrently
 * from two threads.
 *
 * Error convention: functions returning int return 0 on success and -1
 * on failure. Functions returning a pointer return NULL on failure. In
 * either case fs_xfs_last_error() gives a human-readable message for the
 * calling thread and fs_xfs_last_errno() a POSIX errno suitable for
 * returning to a filesystem client. Every call resets the errno to 0 on
 * entry, so after a successful call it is 0 however an earlier call on
 * the thread ended; the message is kept until the next failure.
 *
 * It refuses rather than guesses. A realtime file's data, for example,
 * is on a second device, so through a mount that was not given it
 * (every one but fs_xfs_mount_with_realtime*) reading it fails with
 * ENXIO rather than returning partial data. Silently wrong file
 * contents cannot be detected by a caller.
 */

#ifndef FS_XFS_H
#define FS_XFS_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Opaque mounted-filesystem handle. */
struct FsCoreDevice;

typedef struct fs_xfs_fs fs_xfs_fs_t;

/* Opaque directory iterator. */
typedef struct fs_xfs_dir_iter fs_xfs_dir_iter_t;

/* File types, matching the values used by the sibling drivers. */
typedef enum {
    FS_XFS_FT_UNKNOWN = 0,
    FS_XFS_FT_REGULAR = 1,
    FS_XFS_FT_DIRECTORY = 2,
    FS_XFS_FT_CHARDEV = 3,
    FS_XFS_FT_BLOCKDEV = 4,
    FS_XFS_FT_FIFO = 5,
    FS_XFS_FT_SOCKET = 6,
    FS_XFS_FT_SYMLINK = 7
} fs_xfs_file_type_t;

/* Attributes of one filesystem object. */
typedef struct {
    uint64_t inode;
    uint16_t mode;        /* permission bits and type, as on disk */
    uint32_t uid;
    uint32_t gid;
    uint64_t size;
    int64_t  atime;       /* unix epoch seconds; may be negative */
    int64_t  mtime;
    int64_t  ctime;
    int64_t  crtime;      /* creation time; 0 on v4 filesystems */
    uint32_t link_count;
    uint32_t file_type;   /* fs_xfs_file_type_t */
    uint32_t atime_nsec;  /* the nanoseconds of each time above */
    uint32_t mtime_nsec;
    uint32_t ctime_nsec;
    uint32_t crtime_nsec;
} fs_xfs_attr_t;

/* One directory entry. */
typedef struct {
    uint64_t inode;
    uint8_t  file_type;   /* fs_xfs_file_type_t */
    uint8_t  name_len;
    char     name[256];   /* NUL-terminated */
} fs_xfs_dirent_t;

/* Volume-wide information. */
typedef struct {
    uint32_t block_size;
    uint32_t sector_size;
    uint32_t inode_size;
    uint64_t total_blocks;
    uint64_t free_blocks;
    uint64_t inode_count;
    uint64_t free_inodes;
    uint32_t ag_count;
    uint16_t version;          /* 4 or 5 */
    char     volume_name[13];  /* NUL-terminated, <= 12 bytes on disk */
    uint8_t  uuid[16];
    uint32_t feature_compat;
    uint32_t feature_ro_compat;
    uint32_t feature_incompat;
} fs_xfs_volume_info_t;

/*
 * Read callback for mounting over a caller-supplied device.
 *
 * Must fill exactly `length` bytes at `offset` and return 0, or return
 * non-zero on failure. A short read is a failure, not a partial success.
 */
typedef int (*fs_xfs_read_fn)(void *context, void *buf,
                              uint64_t offset, uint64_t length);

typedef struct {
    fs_xfs_read_fn read;
    void          *context;
    uint64_t       size_bytes;  /* total device or partition size */
    uint32_t       block_size;  /* physical block size; informational */
} fs_xfs_blockdev_cfg_t;

/* ---- diagnostics ---- */

/*
 * Message describing the most recent failure on the calling thread.
 * Valid until the next failing call on that thread. Never NULL.
 */
const char *fs_xfs_last_error(void);

/*
 * POSIX errno for the most recent call on the calling thread: 0 when it
 * succeeded, what went wrong when it failed. Not sticky, unlike errno(3).
 */
int fs_xfs_last_errno(void);

/* ---- mounting ---- */

/* Mount the image or device at `path`. NULL on failure. */
fs_xfs_fs_t *fs_xfs_mount(const char *device_path);

/* Mount over a caller-supplied reader. NULL on failure. */
fs_xfs_fs_t *fs_xfs_mount_with_callbacks(const fs_xfs_blockdev_cfg_t *cfg);

/*
 * Mount over an existing fs_core device handle. This is how a caller
 * mounts a PARTITION rather than a whole disk: wrap the block device
 * as an FsCoreDevice, slice the partition out, and pass the slice.
 */
fs_xfs_fs_t *fs_xfs_mount_with_fs_core_device(struct FsCoreDevice *handle);

/*
 * Mount a volume with a realtime section: the image or device at
 * `device_path`, and its realtime device at `realtime_path`. A realtime
 * file's data is read from the second; through fs_xfs_mount it fails
 * with ENXIO. Read-only. NULL on failure, including a NULL
 * `realtime_path`, a volume with no realtime section, and a realtime
 * device smaller than the section the superblock describes (EIO).
 */
fs_xfs_fs_t *fs_xfs_mount_with_realtime(const char *device_path,
                                        const char *realtime_path);

/* fs_xfs_mount_with_realtime over two caller-supplied readers. */
fs_xfs_fs_t *fs_xfs_mount_with_realtime_callbacks(
    const fs_xfs_blockdev_cfg_t *cfg,
    const fs_xfs_blockdev_cfg_t *realtime);

/* Release a handle. Safe to call with NULL. */
void fs_xfs_umount(fs_xfs_fs_t *fs);

/* Fill `out` with volume information. 0 on success, -1 on failure. */
int fs_xfs_get_volume_info(fs_xfs_fs_t *fs, fs_xfs_volume_info_t *out);

/* ---- checking ---- */

/* One finding of fs_xfs_check. The strings are NUL-terminated, owned by
 * the library and valid only for the call that receives them. */
typedef struct {
    const char *code;     /* as fsck.xfs names it: "checksum", ... */
    const char *severity; /* "error" (damage) or "warning" (not damage) */
    int64_t ag;           /* allocation group, or -1 */
    int64_t agbno;        /* block within that group, or -1 */
    int64_t ino;          /* inode, or -1 */
    const char *field;    /* on-disk field or structure, or NULL */
    const char *what;     /* what is wrong, in words */
} fs_xfs_check_finding_t;

/* What fs_xfs_check found, in sum. */
typedef struct {
    uint64_t findings;    /* listed, each passed to the callback */
    uint64_t errors;      /* of those, errors rather than warnings */
    uint64_t suppressed;  /* found and not listed, past the per-kind limit */
    uint64_t inodes;      /* allocated inodes walked */
    uint64_t directories; /* directories walked */
    uint64_t free_blocks; /* free blocks counted across every group */
    uint8_t  complete;    /* 1 when every structure reached was read */
    uint8_t  dirty;       /* 1 when the log held records not yet applied */
    uint8_t  clean;       /* 1 when complete and no error was found */
} fs_xfs_check_report_t;

/* Called once per finding; return 0 to go on, anything else to stop the
 * listing (the report is still filled in). */
typedef int (*fs_xfs_check_finding_fn)(void *context,
                                       const fs_xfs_check_finding_t *finding);

/* Check the mounted volume as fsck.xfs does, writing nothing. Each finding
 * goes to `on_finding` (may be NULL); `out` gets the totals. 0 when the
 * check ran, whatever it found; -1 when it could not run. */
int fs_xfs_check(fs_xfs_fs_t *fs, fs_xfs_check_finding_fn on_finding,
                 void *context, fs_xfs_check_report_t *out);

/* ---- repairing ---- */

/* One item of fs_xfs_repair_with_fs_core_device: a change the repair
 * proposes, a reason it refuses, or an error finding it leaves. The strings
 * are NUL-terminated, owned by the library and valid only for the call that
 * receives them. */
typedef struct {
    const char *kind;   /* "change", "refusal" or "unplanned" */
    const char *code;   /* the finding code, as fsck.xfs names it */
    const char *rule;   /* for a change, the rule that proposed it; else NULL */
    int64_t offset;     /* for a change, the device byte offset; else -1 */
    uint64_t length;    /* for a change, the bytes it writes; else 0 */
    const char *what;   /* why, in words */
} fs_xfs_repair_item_t;

/* What fs_xfs_repair_with_fs_core_device planned and did. */
typedef struct {
    uint8_t  ready;     /* 1 when a plan was made; 0 when the repair refused */
    uint64_t changes;   /* changes the plan proposes */
    uint64_t refusals;  /* reasons it refused */
    uint64_t unplanned; /* error findings no rule repairs */
    uint64_t written;   /* changes written: 0 for a dry run or a cancel */
    uint8_t  clean;     /* 1 when the volume now checks complete and clean */
} fs_xfs_repair_report_t;

/* Called once per item; return 0 to go on, anything else to stop the
 * listing and cancel an apply before anything is written. */
typedef int (*fs_xfs_repair_item_fn)(void *context,
                                     const fs_xfs_repair_item_t *item);

/* Repair the volume on an fs_core device as fsck.xfs -y does, or with
 * `apply` 0 plan it and write nothing. The caller asserts nothing else uses
 * the device meanwhile, and reopens any mount of it afterwards. 0 when the
 * repair ran to its end (planned, refused or cancelled); -1 when it could
 * not run (EROFS for `apply` on a read-only device). */
int fs_xfs_repair_with_fs_core_device(struct FsCoreDevice *handle, int apply,
                                      fs_xfs_repair_item_fn on_item,
                                      void *context,
                                      fs_xfs_repair_report_t *out);

/* ---- lookup and metadata ---- */

/*
 * Attributes of `path`. Symbolic links are NOT followed; the attributes
 * describe the link itself.
 */
int fs_xfs_stat(fs_xfs_fs_t *fs, const char *path, fs_xfs_attr_t *out);

/* Attributes of an inode by number. */
int fs_xfs_stat_ino(fs_xfs_fs_t *fs, uint64_t inode, fs_xfs_attr_t *out);

/* ---- directories ---- */

/* Open a directory for iteration. NULL on failure. */
fs_xfs_dir_iter_t *fs_xfs_dir_open(fs_xfs_fs_t *fs, const char *path);

/*
 * Next entry, or NULL at end of directory (and on failure — check
 * fs_xfs_last_errno to tell them apart; it is 0 at a clean end).
 *
 * The returned pointer is owned by the iterator and stays valid only
 * until the next call on it, matching the sibling drivers.
 */
const fs_xfs_dirent_t *fs_xfs_dir_next(fs_xfs_dir_iter_t *iter);

/* Release an iterator. Safe to call with NULL. */
void fs_xfs_dir_close(fs_xfs_dir_iter_t *iter);

/* ---- file contents ---- */

/*
 * Read up to `length` bytes of `path` starting at `offset`. Returns the
 * number of bytes read, 0 at end of file, or -1 on failure.
 *
 * Holes and unwritten extents read as zeros. An unwritten extent has
 * blocks allocated that were never written; returning their contents
 * would disclose whatever previously occupied them.
 */
int64_t fs_xfs_read_file(fs_xfs_fs_t *fs, const char *path,
                         void *buf, uint64_t offset, uint64_t length);

/*
 * Target of the symbolic link at `path`. The contract is shared by every
 * driver in this family:
 *
 *   Success: returns the target's length in bytes, EXCLUDING the NUL
 *   terminator, as readlink(2) does, and writes the target followed by a
 *   NUL into `buf`. Test for success with `>= 0`, not `== 0`.
 *
 *   Buffer too small (bufsize < length + 1, including bufsize == 0):
 *   returns -1, fs_xfs_last_errno() is ERANGE, fs_xfs_last_error() names
 *   the size needed, and NOTHING is written into `buf`. Never a silent
 *   truncation -- deliberately unlike readlink(2), because a truncated
 *   target is a path to somewhere else and a caller following it could
 *   not tell. A target is at most 1024 bytes, so a 1025-byte buffer
 *   always suffices.
 *
 *   NULL `fs`, `path` or `buf`: returns -1 with EINVAL.
 *
 *   Any other failure returns -1 with errno set: ENOENT when nothing is
 *   at `path`, EINVAL when it is not a symbolic link (as readlink(2)),
 *   EIO when the volume is damaged.
 */
int fs_xfs_readlink(fs_xfs_fs_t *fs, const char *path,
                    char *buf, size_t bufsize);

/* ---- writing ---- */

/*
 * Every function below needs a handle from fs_xfs_mount_rw or
 * fs_xfs_mount_rw_with_fs_core_device. One from a read-only mount refuses
 * with EROFS, so a volume cannot be written to by accident: the decision
 * is made once, when it is opened.
 *
 * Writing is v5 only, and goes through the log: each operation is one
 * record (two where noted), which a mount after a crash replays whole or
 * not at all. On v4 only bytes that already exist can be rewritten and a
 * file shortened, in place. A shape the driver does not write is refused
 * with ENOTSUP before anything is written, rather than approximated.
 *
 * Release a writable handle with fs_xfs_umount: it writes everything home
 * and ends the log with an unmount record. A handle that is never
 * released leaves a log that needs replay, and a writable mount refuses
 * such a volume.
 */

/*
 * Mount for reading and writing. Returns NULL if the device cannot be
 * written (EROFS), if the volume's log holds unapplied records, or for
 * any reason fs_xfs_mount would.
 */
fs_xfs_fs_t *fs_xfs_mount_rw(const char *device_path);

/*
 * fs_xfs_mount_rw over an existing fs_core device: how a caller mounts a
 * device it reaches through callbacks or a partition slice for writing.
 * The handle keeps its own reference to the device, so `handle` may be
 * closed once this returns. NULL on failure, as fs_xfs_mount_rw.
 */
fs_xfs_fs_t *fs_xfs_mount_rw_with_fs_core_device(struct FsCoreDevice *handle);

/* Whether this handle can write. Ask rather than discover. */
int fs_xfs_is_writable(fs_xfs_fs_t *fs);

/*
 * Write everything this handle has logged to its home on the device, so
 * the log holds nothing the disk does not. Returns 0 or -1. The handle
 * stays mounted; fs_xfs_umount does this and more.
 */
int fs_xfs_flush(fs_xfs_fs_t *fs);

/*
 * Write `length` bytes into a file at `offset`. Returns the number
 * written, or -1. The whole range is written or none of it is.
 *
 * A hole is given blocks, an unwritten extent becomes written where the
 * range covers it, and a range ending past the end of the file grows it;
 * what the range does not reach reads as zeros. The modification and
 * inode-change times become the time now. A file whose extents are in a
 * B+tree, and any file on v4, can only have bytes it already holds
 * rewritten, in place, before the mount has logged anything; anything
 * else there is ENOTSUP. A directory is EISDIR.
 */
int64_t fs_xfs_write_file(fs_xfs_fs_t *fs, const char *path,
                          const void *buf, uint64_t offset, uint64_t length);

/*
 * Set a file's size to `new_size`, shorter or longer. Returns 0 or -1.
 *
 * Blocks wholly past the new end are freed, the last block's bytes past
 * it are zeroed, and a longer size reads as zeros. An extent B+tree that
 * would still need a tree, and any file on v4, can only be shortened, in
 * place and keeping its blocks, before the mount has logged anything;
 * anything else there is ENOTSUP. A directory is EISDIR.
 *
 * `mtime_sec` sets the modification and inode-change times, in a second
 * record; pass FS_XFS_LEAVE_TIME for the time now when the size changes
 * and nothing when it does not. A NEGATIVE mtime_sec is a date before
 * 1970 and is applied -- it used to mean "leave alone", which made those
 * dates unreachable through this ABI.
 */
int fs_xfs_truncate(fs_xfs_fs_t *fs, const char *path, uint64_t new_size,
                    int64_t mtime_sec, uint32_t mtime_nsec);

/*
 * Create an empty regular file, or directory, at `path` with permission
 * bits `mode` (0644, 0755). Returns the new inode number, or 0 on
 * failure -- 0 is never an XFS inode. A mode carrying the matching type
 * bits is accepted, another type's is ENOTSUP. The new inode is owned by
 * uid 0 and gid 0; fs_xfs_set_attributes changes that. A parent with a
 * default ACL passes it on, narrowed by `mode`. A new directory has two
 * links and its parent gains one.
 *
 * EEXIST when the name is taken or `path` is the root, ENOENT when the
 * parent is missing, ENOTDIR when it is not a directory, ENAMETOOLONG for
 * a name over 255 bytes, ENOTSUP for a file (not a directory) where the
 * parent makes new files realtime.
 */
uint64_t fs_xfs_create(fs_xfs_fs_t *fs, const char *path, uint16_t mode);
uint64_t fs_xfs_mkdir(fs_xfs_fs_t *fs, const char *path, uint16_t mode);

/*
 * Create a symbolic link at `linkpath` whose target is `target`: POSIX
 * symlink(target, linkpath). The target is kept inline when it fits the
 * inode and in a block of its own otherwise. Returns the new link's inode
 * number, or 0 on failure. The link's mode is 0777 and its owner uid 0,
 * gid 0.
 *
 * ENOENT for an empty target, ENAMETOOLONG for one over 1023 bytes, EPERM
 * in a directory marked NOSYMLINKS; otherwise as fs_xfs_create.
 */
uint64_t fs_xfs_symlink(fs_xfs_fs_t *fs, const char *target,
                        const char *linkpath);

/*
 * Remove the name `path` of a file or symlink; the inode and its blocks
 * are freed with its last name. Returns 0 or -1. EISDIR for a directory
 * (fs_xfs_rmdir removes one), ENOENT when nothing is there, EINVAL for
 * the root, "." or "..".
 */
int fs_xfs_unlink(fs_xfs_fs_t *fs, const char *path);

/*
 * Remove the empty directory `path`; its parent loses a link. Returns 0
 * or -1. ENOTEMPTY when it holds a name, ENOTDIR when it is not a
 * directory, ENOENT when nothing is there, EINVAL for the root, "." or
 * "..".
 */
int fs_xfs_rmdir(fs_xfs_fs_t *fs, const char *path);

/*
 * Give the file or symlink at `src` a second name, `dst`; its link count
 * goes up by one. Returns 0 or -1. EPERM when `src` is a directory,
 * EEXIST when `dst` is taken, ENOENT when `src` or `dst`'s parent is
 * missing, EXDEV when `dst`'s directory passes on a project (PROJINHERIT)
 * that `src` is not in.
 */
int fs_xfs_link(fs_xfs_fs_t *fs, const char *src, const char *dst);

/* fs_xfs_rename2's flag: replace a `dst` that is there, as rename(2). */
#define FS_XFS_RENAME_REPLACE 0x01

/*
 * Move `src` to `dst`, within a directory or across directories, in one
 * record; a directory takes its ".." with it and both parents' link
 * counts follow. `flags` is 0 or FS_XFS_RENAME_REPLACE. Without the flag
 * a taken `dst` is EEXIST; with it, `dst` is replaced as rename(2) does
 * -- a file by a file, a directory by an empty directory -- and the
 * replaced inode freed with its last name. Two names for one inode is
 * success with nothing changed. fs_xfs_rename is fs_xfs_rename2 with no
 * flags.
 *
 * Returns 0 or -1. EINVAL for an unknown flag, a directory moved beneath
 * itself, and the root, "." or ".."; EISDIR for a file over a directory;
 * ENOTDIR for a directory over a file; ENOTEMPTY for a directory over one
 * that is not empty; ENOENT when `src` is missing; EXDEV when `dst`'s
 * directory passes on a project (PROJINHERIT) that `src` is not in, even
 * within one directory.
 */
int fs_xfs_rename(fs_xfs_fs_t *fs, const char *src, const char *dst);
int fs_xfs_rename2(fs_xfs_fs_t *fs, const char *src, const char *dst,
                   int flags);

/*
 * Set the volume label in every group's superblock. Returns 0 or -1.
 * Written in place before the handle logs any change, and logged after.
 * ENAMETOOLONG for a label over 12 bytes, EINVAL for one that is not
 * UTF-8. fs_xfs_get_volume_info reports the old label until the volume
 * is mounted again.
 */
int fs_xfs_set_label(fs_xfs_fs_t *fs, const char *label);

/*
 * Pass for a mode, uid or gid that should not change. None of the three
 * is ever legitimately negative -- chown(2) uses this same convention.
 *
 * NOT FOR TIMESTAMPS: see FS_XFS_LEAVE_TIME.
 */
#define FS_XFS_LEAVE ((int64_t)-1)

/*
 * Pass for a timestamp that should not change.
 *
 * Timestamps need their own sentinel because a negative second count is
 * a real date: the legacy on-disk format spans 1901 to 2038 and bigtime
 * widens it further. While -1 meant "leave alone", every date before
 * 1970 was unreachable -- the call returned 0 and the timestamp did not
 * move. INT64_MIN is outside the domain rather than inside it.
 */
#define FS_XFS_LEAVE_TIME ((int64_t)INT64_MIN)

/*
 * Change timestamps, permissions or ownership. mode, uid and gid are
 * either a value to set or FS_XFS_LEAVE; atime_sec and mtime_sec are
 * either a value or FS_XFS_LEAVE_TIME. Fields left alone keep whatever
 * they hold, including anything changed by something else in the
 * meantime.
 *
 * `mode` takes permission bits only. A value carrying file-type bits is
 * refused with ENOTSUP rather than masked: turning a file into a
 * directory is not an attribute change.
 *
 * On v5 the change is logged, so it works after the mount has logged
 * anything; a mode change keeps an access ACL in step with it, in a
 * record of its own, and the inode-change time becomes the time now. On
 * v4 it is written in place. Changing the owner while quota accounting
 * is on is ENOTSUP.
 *
 * Returns 0 or -1.
 */
int fs_xfs_set_attributes(fs_xfs_fs_t *fs, const char *path,
                          int64_t mode, int64_t uid, int64_t gid,
                          int64_t atime_sec, uint32_t atime_nsec,
                          int64_t mtime_sec, uint32_t mtime_nsec);

/* Attribute flags are library constants, independent of host OS flags. */
#define FS_XFS_XATTR_CREATE 1
#define FS_XFS_XATTR_REPLACE 2

/*
 * Journalled v5 xattr writes in user., trusted. and security. namespaces.
 * Names include the namespace, at most 255 bytes; values at most 65536.
 * flags: 0 inserts or replaces, CREATE requires absence, REPLACE presence.
 * NULL value is valid with size 0. system.posix_acl_access and
 * system.posix_acl_default take an ACL in the VFS's format -- the one
 * fs_xfs_getxattr returns -- and set or remove the ACL itself, an access
 * ACL with the mode it implies; a value not in that format is EINVAL.
 * The stored trusted.SGI_ACL_* attributes are read-only.
 * These calls resolve the inode itself without following a final symlink.
 * Returns 0 or -1. Missing path: ENOENT; missing attribute: ENODATA on
 * Linux, ENOATTR on Darwin; existing CREATE: EEXIST.
 */
int fs_xfs_setxattr(fs_xfs_fs_t *fs, const char *path, const char *name,
                   const void *value, size_t size, int flags);
int fs_xfs_removexattr(fs_xfs_fs_t *fs, const char *path, const char *name);

/*
 * Return the value size or the size of NUL-separated names, or -1.
 * size 0 queries the required byte count (buffer may be NULL).
 * A small buffer returns ERANGE without modifying it; a nonzero size
 * requires a non-NULL buffer. Names include namespace prefixes.
 */
int64_t fs_xfs_getxattr(const fs_xfs_fs_t *fs, const char *path,
                       const char *name, void *value, size_t size);
int64_t fs_xfs_listxattr(const fs_xfs_fs_t *fs, const char *path,
                        void *names, size_t size);

#ifdef __cplusplus
}
#endif

#endif /* FS_XFS_H */
