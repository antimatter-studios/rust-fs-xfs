//! `fs.xfs <target> <verb>`: an errand inside an XFS image or device,
//! without mounting it.
//!
//! The verbs are the shared set. Metadata is JSON (or `--text`); file
//! content is raw bytes. A verb the library cannot do yet still exists and
//! answers `not implemented` with exit status 3, so a script moved between
//! filesystems fails loudly instead of meaning something else.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Read, Seek, Write};
use std::sync::{Arc, Mutex};

use clap::{value_parser, Arg, ArgAction, ArgMatches, Command as Cmd};

use fs_core::cli::listing::{bound_reached, recursive_args, ListBounds};
use fs_core::cli::{transfer, CliError, Format as CliFormat, Json, Outcome, Tool};
use fs_core::{BlockDevice, BlockRead};
use fs_xfs::endian::{be16, be32};
use fs_xfs::format::log_items::log_dinode::offsets;
use fs_xfs::fs::File;
use fs_xfs::inode::{FileType, Format, Inode};
use fs_xfs::Filesystem;

pub const TOOL: Tool = Tool {
    name: "fs.xfs",
    verb: "fs",
    section: 1,
    usage_exit: fs_core::cli::output::EXIT_USAGE,
    about: "List, read, write and inspect an XFS image or device without mounting it",
    command,
    run,
};

/// The canonical keys every `fs.<fs>` answers, in the shared order.
/// Filesystem specifics are nested under `xfs`.
pub const KEYS: &[&str] = &[
    "fs",
    "label",
    "total_bytes",
    "free_bytes",
    "block_size",
    "dirty",
    "xfs",
];

fn command() -> Cmd {
    Cmd::new("fs.xfs")
        .about("List, read, write and inspect an XFS image or device without mounting it")
        .long_about(
            "Work inside an XFS image or device directly: no mount, no kernel driver.\n\n\
             An escape hatch for an errand (get a file out, read the label, check whether \
             the log needs replaying), not a place to do real filesystem work: for that, \
             mount it.\n\n\
             Metadata is JSON on stdout (--text for people); `read` and a named `xattr` \
             write raw bytes and `write` reads them from stdin. A failure is \
             {\"error\": \"...\", \"code\": N} on stderr, N being the exit status: \
             1 failed, 2 wrong command line, 3 not implemented or refused, 4 refused by \
             the volume's state (rm, rmdir, mv, ln, mkdir or truncate meeting a directory \
             that is not empty, a name already there, a missing target or a part of the \
             path that is not a directory).\n\n\
             Writing is partial, and every other shape is refused by name rather than \
             attempted: a new file (v5, one extent), an empty file given contents, a \
             same-length overwrite in place, bytes written into a file at a position \
             (write --at), mkdir, rm, rmdir, ln, mv and truncate (v5). A journalled \
             change is written home and the log closed with an unmount record before \
             the tool exits, so the volume is clean and the next write can follow at \
             once.",
        )
        .arg(
            Arg::new("target")
                .value_name("TARGET")
                .help("The image file or device")
                .value_parser(value_parser!(OsString))
                .required(true),
        )
        .arg(
            Arg::new("offset")
                .long("offset")
                .value_name("BYTES")
                .help(
                    "Where the filesystem starts in TARGET, for a partition in a whole-disk image",
                )
                .value_parser(value_parser!(u64))
                .global(true),
        )
        .args(fs_core::cli::format_args().map(|a| a.global(true)))
        .subcommand_required(true)
        .subcommand(
            Cmd::new("ls")
                .about("List a directory: name, type, size, mode, mtime (and a symlink's target)")
                .args(recursive_args())
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .default_value("/")
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img ls /etc\n  \
                     fs.xfs disk.img ls / | jq -r '.[].name'\n  \
                     fs.xfs disk.img ls --text /\n  \
                     fs.xfs disk.img ls -R --max-depth 8 --limit 1000 /etc\n\n\
                     Recursive entries add volume-absolute path and depth. The starting \
                     directory is omitted; a starting file or symlink has depth 0. A repeated \
                     directory inode is listed with revisited: true and not entered. If another \
                     entry would exceed either bound, or a directory cannot be read, the \
                     collected prefix stays on stdout and an error names the bound or path \
                     on stderr (exit 1). Exact fits succeed; zero allows no entries or depth.",
                ),
        )
        .subcommand(
            Cmd::new("stat")
                .about("Report one path: identity, type, mode, owner, links, sizes and every time")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img stat /etc/hostname\n  \
                     fs.xfs disk.img stat /var/log | jq .nlink\n  \
                     fs.xfs disk.img stat --text /bin/sh\n\n\
                     A symlink is reported, not followed. Times are signed seconds since \
                     the epoch plus nanoseconds; creation time is null on v4 inodes.",
                ),
        )
        .subcommand(
            Cmd::new("xattr")
                .about("List extended attribute names and sizes, or read one value's raw bytes")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .arg(
                    Arg::new("name")
                        .value_name("NAME")
                        .value_parser(value_parser!(OsString))
                        .help("The full attribute name, including its namespace prefix"),
                )
                .arg(
                    Arg::new("output")
                        .short('o')
                        .long("output")
                        .value_name("FILE")
                        .requires("name")
                        .value_parser(value_parser!(OsString))
                        .help("Write the named value here instead of stdout"),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img xattr /etc/hostname\n  \
                     fs.xfs disk.img xattr --text /etc/hostname\n  \
                     fs.xfs disk.img xattr /etc/hostname user.comment\n  \
                     fs.xfs disk.img xattr /bin/tool security.capability -o capability.bin\n\n\
                     Without NAME, list {name, size} objects as JSON, or tab-separated \
                     name and byte size with --text. A non-UTF-8 name is shown lossily \
                     with its exact bytes in name_hex. With NAME, write only the value's \
                     raw bytes, including an empty value, regardless of output format. \
                     A missing name exits 1 before opening FILE. Like read, -o writes \
                     FILE.partial and renames it on success. Inspection is read-only; \
                     no symlink is followed and no attribute is set or removed.",
                ),
        )
        .subcommand(
            Cmd::new("read")
                .about("Write a file's bytes to stdout, or to a file with -o")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .arg(
                    Arg::new("output")
                        .short('o')
                        .long("output")
                        .value_name("FILE")
                        .value_parser(value_parser!(OsString))
                        .help("Write here instead of stdout"),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img read /etc/hostname\n  \
                     fs.xfs disk.img read /var/log/syslog | grep -i error\n  \
                     fs.xfs disk.img read /backup.tar -o backup.tar",
                ),
        )
        .subcommand(
            Cmd::new("import")
                .about("Copy a local file, stdin or a directory tree into the image")
                .args(super::import::args())
                .after_help(
                    "Examples:\n  fs.xfs disk.img import backup.tar /backup.tar\n  \
                     tar c . | fs.xfs disk.img import - /backup.tar --replace\n  \
                     fs.xfs disk.img import --recursive site /srv/site\n\n\
                     SOURCE is a local file, or - for stdin. The bytes are written in \
                     fixed chunks to a staged file beside PATH, the volume is released \
                     clean, and only then is the staged file renamed to PATH, so PATH is \
                     never half written. An existing PATH is refused unless --replace, \
                     which replaces it in the one rename. --replace refuses (exit 3), \
                     before the image is opened for writing, a file with more than one \
                     name: renaming over one would leave the others on the old contents. \
                     A failed import removes the \
                     staged file and leaves PATH as it was. With --recursive every item \
                     is reported as completed, skipped, refused or failed. --preserve=times,links \
                     keeps times, hard links and symbolic links. v5 only; sparse files \
                     are refused.",
                ),
        )
        .subcommand(
            Cmd::new("export")
                .about("Copy a file, or a directory tree with --recursive, out of the image")
                .args(super::export::args())
                .after_help(
                    "Examples:\n  fs.xfs disk.img export /backup.tar backup.tar\n  \
                     fs.xfs disk.img export --recursive --preserve=times,links /home home\n  \
                     fs.xfs disk.img export /backup.tar - | tar t\n\n\
                     A file is copied in fixed chunks to DEST, a local file published only \
                     once it is complete, or to stdout for -. An existing DEST is refused \
                     unless --replace. With --recursive every item of the tree is reported as \
                     completed, skipped, refused or failed, and the exit status is nonzero \
                     unless all completed. The image is opened read-only.",
                ),
        )
        .subcommand(
            Cmd::new("write")
                .about(
                    "Create a file, or overwrite one of the same length, with the bytes on stdin; \
                     with --atomic, replace it in one step; with --at, write them into a file at a byte",
                )
                .arg(
                    Arg::new("atomic")
                        .long("atomic")
                        .action(ArgAction::SetTrue)
                        .help(
                            "Write the new contents under a temporary name beside PATH and \
                             rename it over PATH in one logged record, so a crash leaves the \
                             old file or the new one, never a mix; refuses (exit 3) where it \
                             cannot",
                        ),
                )
                .arg(
                    Arg::new("at")
                        .long("at")
                        .value_name("BYTES")
                        .value_parser(value_parser!(u64))
                        .help(
                            "Write into the existing file starting at this byte, in place, \
                             without truncating it (not --offset, which is where the \
                             filesystem starts in TARGET)",
                        ),
                )
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img write /notes.txt < notes.txt\n  \
                     fs.xfs src.img read /f | fs.xfs dst.img write /f\n  \
                     fs.xfs disk.img write --atomic /config.json < config.json\n  \
                     fs.xfs disk.img write --at 4096 /data.bin < patch.bin\n\n\
                     A new path becomes a file in one extent (v5 only). An empty file is \
                     given its contents. An existing file of exactly the same length is \
                     overwritten in place: its own blocks are written, so a crash part-way \
                     can leave a mix of old and new bytes. Anything else -- appending, shortening, a v4 \
                     volume, a file too large for one free run -- is refused with the \
                     reason (exit 3). An out-of-space volume fails with exit 1.\n\n\
                     Both forms spool stdin to a host temporary file and sync it before opening the image. \
                     A stdin read error, spool write or sync error, or interruption during spooling \
                     leaves the image untouched. \
                     A pipe reports EOF even if its producer exits unsuccessfully. After EOF, \
                     an interrupted in-place overwrite can leave a mixture of old and new bytes. \
                     A new file is created under PATH before its contents are logged. An interruption \
                     between those operations can leave an empty file. The volume may need log replay.\n\n\
                     --atomic writes the new contents, in one extent, to a temporary file \
                     .fs-xfs-write-PID-RANDOM.partial beside PATH, private to its owner \
                     until it has PATH's owner, attributes and ACL, then gives it PATH's \
                     mode and renames it over PATH in one logged record. A crash leaves \
                     PATH holding the old contents or the new ones, never a mix and never \
                     no file; a crash before the rename can leave the temporary file beside \
                     it, which rm removes. Any length may replace any length. The new file \
                     does not keep PATH's inode flags (sync, noatime, nodump, extent size \
                     hints, DAX), project id, creation or access time. It refuses with exit \
                     3, and changes nothing, on a v4 volume, for a file with more than one \
                     name (renaming over one name would leave the others on the old \
                     contents), an immutable or append-only file, a real-time file, a file \
                     whose extents are in a B+tree, a file not owned by root while quota \
                     accounting is on, and when the new contents need more than one extent.\n\n\
                     --at writes stdin into an existing regular file starting at that \
                     byte, and nothing else of it changes: not its size, not its blocks. \
                     Writing past the end or into a hole or an unwritten extent is \
                     refused (exit 3); so are a missing file, a directory and a symlink \
                     (exit 1). Every refusal a read can decide is made before the image \
                     is opened for writing. The report is \
                     {\"path\": ..., \"at\": N, \"bytes\": N, \"size\": N}. \
                     write --at changes the file in place. A crash or power loss part-way \
                     through can leave that range half written: part old bytes, part new. \
                     --atomic does not apply to it.",
                ),
        )
        .subcommand(
            Cmd::new("mkdir")
                .about("Create a directory (v5); --parents creates its missing parents too")
                .arg(
                    Arg::new("parents")
                        .long("parents")
                        .short('p')
                        .action(ArgAction::SetTrue)
                        .help("Create missing directories; an existing directory is success"),
                )
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img mkdir /backup\n  \
                     fs.xfs disk.img mkdir /backup/2026\n  \
                     fs.xfs disk.img mkdir -p /backup/2026/october\n\n\
                     Without --parents, the parent must exist and PATH must be new. \
                     With --parents, the report lists only directories created, as \
                     {\"path\": PATH, \"created\": [PATH, ...]}; an existing chain creates \
                     nothing and needs no writable open. Created paths are absolute. \
                     A file or symlink anywhere on the way, or an invalid name, is \
                     refused before anything is created; symlinks are never followed. \
                     Every missing directory is made on one writable mount. \
                     The change is journalled, then written home with the log closed \
                     behind it, so the volume is left clean for the next write.",
                ),
        )
        .subcommand(
            Cmd::new("rm")
                .about("Remove a name that is not a directory; the file goes with its last name")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img rm /notes.txt\n  \
                     fs.xfs disk.img rm --text /backup/old.tar\n\n\
                     A symlink is removed, never followed, and no symlink on the way to \
                     PATH is followed either. A file with other names keeps its content \
                     under them. A missing path, a directory, a v4 volume and a log \
                     holding records are refused before the image is opened for writing. \
                     The volume is released clean, so the next write need not wait for \
                     Linux. Nothing is removed recursively.",
                ),
        )
        .subcommand(
            Cmd::new("rmdir")
                .about("Remove an empty directory")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img rmdir /backup\n  \
                     fs.xfs disk.img rmdir --text /backup/2026\n\n\
                     A missing path, anything that is not a directory, a directory with \
                     entries, the root, a v4 volume and a log holding records are refused \
                     before the image is opened for writing. The volume is released clean.",
                ),
        )
        .subcommand(
            Cmd::new("ln")
                .about("Add a hard link, or with -s make a symbolic link (v5 only)")
                .arg(
                    Arg::new("symbolic")
                        .short('s')
                        .long("symbolic")
                        .action(ArgAction::SetTrue)
                        .help("Store TARGETTEXT exactly as given, without resolving it"),
                )
                .arg(
                    Arg::new("link-target")
                        .value_name("TARGETPATH|TARGETTEXT")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img ln /data/a /data/also-a\n  \
                     fs.xfs disk.img ln -s ../etc/hosts /hosts\n\n\
                     PATH must be new and its parent must exist. A hard link names the \
                     target inode (a symlink is not followed); directories and the maximum \
                     link count are refused. A symbolic target is literal text, 1 to 1023 \
                     bytes, and need not exist. No parent symlinks are followed. Refusals \
                     are checked read-only, and the journalled edit is released clean.",
                ),
        )
        .subcommand(
            Cmd::new("mv")
                .about("Give a name a new one, in the same directory or another")
                .arg(
                    Arg::new("source")
                        .value_name("SOURCE")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img mv /notes.txt /archive/notes.txt\n  \
                     fs.xfs disk.img mv --text /draft /final\n\n\
                     PATH is the new name itself, not a directory to move into. A name \
                     already at PATH is replaced, as rename(2) replaces it: a file by a \
                     file, an empty directory by a directory. A symlink is moved, never \
                     followed, and no symlink on the way to either path is followed. A \
                     missing SOURCE or parent, a directory moved beneath itself, the root, \
                     `.`, `..`, a v4 volume and a log holding records are refused before \
                     the image is opened for writing; a replacement the driver does not \
                     make is refused with its reason (exit 3) before anything is written. \
                     The volume is released clean.",
                ),
        )
        .subcommand(
            Cmd::new("truncate")
                .about("Set a regular file's length, freeing blocks past a shorter end (v5)")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .required(true)
                        .value_parser(value_parser!(OsString)),
                )
                .arg(
                    Arg::new("size")
                        .value_name("SIZE")
                        .required(true)
                        .value_parser(value_parser!(u64)),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img truncate /log.txt 0\n  \
                     fs.xfs disk.img truncate /sparse.img 1073741824\n\n\
                     SIZE is a byte count. Shrinking frees blocks past the new end; \
                     growing reads back as zeros without allocating blocks. Symlinks \
                     are never followed. A v4 volume, a shared partial last block, \
                     and a cut whose remaining extents still need a B+tree are refused \
                     (exit 3). Every driver refusal is checked in memory before TARGET \
                     is opened for writing. The journalled edit is released clean.",
                ),
        )
        .subcommand(key_command(
            "get",
            "Report the filesystem's properties, or one of them",
        ))
        .subcommand(key_command(
            "info",
            "The same as get: every property, or one of them",
        ))
        .subcommand(
            Cmd::new("set")
                .about("Change a property: the label")
                .arg(Arg::new("key").value_name("KEY").required(true))
                .arg(Arg::new("value").value_name("VALUE").required(true))
                .after_help(
                    "Examples:\n  fs.xfs disk.img set label BACKUP\n\n\
                     The label is written to the superblock of every allocation group; \
                     at most 12 bytes. A volume whose log is not clean is refused.",
                ),
        )
        .subcommand(
            Cmd::new("resize")
                .about("Grow or shrink the filesystem (not implemented)")
                .arg(Arg::new("size").value_name("SIZE").required(true))
                .arg(
                    Arg::new("force")
                        .long("force")
                        .action(ArgAction::SetTrue)
                        .help("Do it without asking"),
                )
                .after_help(
                    "Examples:\n  fs.xfs disk.img resize 20G --force\n\n\
                     Answers `not implemented` (exit 3): the library has no resize.",
                ),
        )
        .after_help(
            "Examples:\n  fs.xfs disk.img ls /\n  \
             fs.xfs disk.img read /etc/fstab > fstab\n  \
             fs.xfs disk.img write /notes.txt < notes.txt\n  \
             fs.xfs disk.img get label --text\n  \
             fs.xfs --offset 1048576 whole-disk.img info",
        )
}

fn key_command(name: &'static str, about: &'static str) -> Cmd {
    Cmd::new(name)
        .about(about)
        .arg(
            Arg::new("key")
                .value_name("KEY")
                .help(format!("One of: {} (or xfs.<field>)", KEYS.join(", "))),
        )
        .after_help(format!(
            "Examples:\n  fs.xfs disk.img {name}\n  \
             fs.xfs disk.img {name} label --text\n  \
             fs.xfs disk.img {name} xfs.uuid"
        ))
}

fn run(matches: &ArgMatches) -> Result<Outcome, CliError> {
    let target = matches
        .get_one::<OsString>("target")
        .expect("clap requires the target");
    let (verb, sub) = matches.subcommand().expect("clap requires a verb");
    let offset = sub
        .get_one::<u64>("offset")
        .or_else(|| matches.get_one::<u64>("offset"))
        .copied()
        .unwrap_or(0);
    match verb {
        "ls" if sub.get_flag("recursive") => {
            let format = CliFormat::of(matches, &std::env::args_os().collect::<Vec<_>>());
            ls_recursive(
                &super::device::mount(target, offset)?,
                path_arg(sub)?,
                sub,
                format,
            )
        }
        "ls" => ls(&super::device::mount(target, offset)?, path_arg(sub)?),
        "stat" => stat(&super::device::mount(target, offset)?, path_arg(sub)?),
        "xattr" => xattr(
            &super::device::mount(target, offset)?,
            target,
            path_arg(sub)?,
            sub.get_one::<OsString>("name").map(os_bytes).transpose()?,
            sub.get_one("output"),
        ),
        "read" => read(
            &super::device::mount(target, offset)?,
            target,
            path_arg(sub)?,
            sub.get_one("output"),
        ),
        "import" => super::import::import(target, offset, sub),
        "export" => super::export::export(&super::device::mount(target, offset)?, target, sub),
        "write" => match (sub.get_one::<u64>("at"), sub.get_flag("atomic")) {
            (Some(_), true) => Err(CliError::usage(
                "--atomic does not apply to --at, which writes in place",
            )),
            (Some(&at), false) => write_at(target, offset, path_arg(sub)?, at),
            (None, true) => write_atomic(target, offset, path_arg(sub)?),
            (None, false) => write(target, offset, path_arg(sub)?),
        },
        "mkdir" if sub.get_flag("parents") => mkdir_parents(target, offset, path_arg(sub)?),
        "mkdir" => mkdir(target, offset, path_arg(sub)?),
        "truncate" => truncate(
            target,
            offset,
            path_arg(sub)?,
            *sub.get_one::<u64>("size").expect("clap requires the size"),
        ),
        "rm" => remove(target, offset, path_arg(sub)?, Removal::Name),
        "rmdir" => remove(target, offset, path_arg(sub)?, Removal::Directory),
        "ln" => ln(
            target,
            offset,
            os_bytes(
                sub.get_one::<OsString>("link-target")
                    .expect("required target"),
            )?,
            path_arg(sub)?,
            sub.get_flag("symbolic"),
        ),
        "mv" => mv(
            target,
            offset,
            os_bytes(
                sub.get_one::<OsString>("source")
                    .expect("clap requires the source"),
            )?,
            path_arg(sub)?,
        ),
        "get" | "info" => get(
            &super::device::mount(target, offset)?,
            sub.get_one::<String>("key").map(String::as_str),
        ),
        "set" => set(target, offset, sub),
        "resize" => Err(CliError::not_implemented(
            "resize: this library cannot resize an XFS filesystem",
        )),
        other => unreachable!("clap knows no verb {other}"),
    }
}

fn path_arg(sub: &ArgMatches) -> Result<&[u8], CliError> {
    let path = sub
        .get_one::<OsString>("path")
        .expect("clap requires or defaults the path");
    os_bytes(path)
}

/// A path as the bytes the filesystem compares, not as text: XFS names are
/// bytes and need not be UTF-8, and a name `ls` printed must resolve when
/// it is handed back.
#[cfg(unix)]
fn os_bytes(s: &OsString) -> Result<&[u8], CliError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(s.as_bytes())
}

/// On Windows an argument is UTF-16, and a name is its UTF-8. One that is
/// not valid Unicode (an unpaired surrogate) names nothing on the volume,
/// so it is refused: it used to become the empty path, and the verb went
/// ahead on that.
#[cfg(not(unix))]
fn os_bytes(s: &OsString) -> Result<&[u8], CliError> {
    s.to_str().map(str::as_bytes).ok_or_else(|| {
        CliError::usage(format!(
            "{} is not valid Unicode, so it cannot name anything on the volume",
            s.to_string_lossy()
        ))
    })
}

/// Refuse, with exit 3, to replace a file that has more than one name.
/// `import --replace` replaces by renaming a new file over one name, so the
/// file's other names would keep the old contents: names that shared one
/// file would silently hold two. `how` is the option that asked for the
/// replacement.
pub(super) fn refuse_more_than_one_name(
    how: &str,
    path: &[u8],
    nlink: u32,
) -> Result<(), CliError> {
    if nlink > 1 {
        return Err(CliError::refused(format!(
            "{how}: {} has {nlink} names; replacing one would leave the others on \
             the old contents; nothing was written",
            show(path),
        )));
    }
    Ok(())
}

pub(super) fn show(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(super) fn xfs_error(what: &[u8], e: fs_xfs::Error) -> CliError {
    CliError::failed(format!("{}: {e}", show(what)))
}

/// A reading verb's open: a path that does not exist is rust-fs-core's
/// `not_found` kind, exit 1, which a script matches whatever the message
/// says; every other error is the driver's.
pub(super) fn read_error(what: &[u8], e: fs_xfs::Error) -> CliError {
    match e {
        fs_xfs::Error::NotFound => CliError::not_found(format!("{}: {e}", show(what))),
        e => xfs_error(what, e),
    }
}

fn type_name(t: Option<FileType>) -> &'static str {
    match t {
        Some(FileType::Regular) => "file",
        Some(FileType::Directory) => "dir",
        Some(FileType::Symlink) => "symlink",
        Some(FileType::CharDevice) => "char",
        Some(FileType::BlockDevice) => "block",
        Some(FileType::Fifo) => "fifo",
        Some(FileType::Socket) => "socket",
        None => "unknown",
    }
}

fn type_char(name: &str) -> char {
    match name {
        "file" => '-',
        "dir" => 'd',
        "symlink" => 'l',
        "char" => 'c',
        "block" => 'b',
        "fifo" => 'p',
        "socket" => 's',
        _ => '?',
    }
}

/// One `ls` entry: the fields every `fs.<fs>` reports, typed the same way
/// everywhere -- name (string), type (string), size (number), mode (octal
/// string), mtime (seconds since the epoch, number), inode (number), and
/// target (string) for a symlink. A name that is not UTF-8 is shown
/// lossily, with its exact bytes in `name_hex`.
fn entry(name: &[u8], inode: &Inode, target: Option<Vec<u8>>) -> Json {
    let kind = type_name(inode.file_type());
    let mut fields = vec![("name", Json::from(show(name)))];
    if std::str::from_utf8(name).is_err() {
        fields.push((
            "name_hex",
            Json::from(name.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        ));
    }
    fields.extend([
        ("type", Json::from(kind)),
        ("size", Json::from(inode.size)),
        ("mode", Json::from(format!("{:04o}", inode.mode & 0o7777))),
        ("mtime", Json::from(inode.mtime.sec)),
        ("inode", Json::from(inode.ino)),
    ]);
    if let Some(target) = target {
        fields.push(("target", Json::from(show(&target))));
    }
    Json::object(fields)
}

fn entry_text(e: &Json) -> String {
    let field = |k: &str| e.get(k).map(Json::to_text).unwrap_or_default();
    let mut line = format!(
        "{}{} {:>12} {}",
        type_char(&field("type")),
        field("mode"),
        field("size"),
        e.get("path")
            .map(Json::to_text)
            .unwrap_or_else(|| field("name"))
    );
    if let Some(target) = e.get("target") {
        line.push_str(&format!(" -> {}", target.to_text()));
    }
    if e.get("revisited") == Some(&Json::Bool(true)) {
        line.push_str(" [revisited]");
    }
    line
}

/// The entry for a file, its symlink target read when it is one. A target
/// that cannot be read is a failure, not an entry without one: `ls` says
/// what is there or says why it cannot.
fn listed(fs: &Filesystem, path: &[u8], name: &[u8], ino: u64) -> Result<Json, CliError> {
    let file = fs.open_ino(ino).map_err(|e| xfs_error(path, e))?;
    let target = if file.is_symlink() {
        Some(file.link_target().map_err(|e| xfs_error(path, e))?)
    } else {
        None
    };
    Ok(entry(name, file.inode(), target))
}

fn ls(fs: &Filesystem, path: &[u8]) -> Result<Outcome, CliError> {
    let file = fs.open_bytes(path).map_err(|e| read_error(path, e))?;
    let entries = if file.is_dir() {
        let mut listed_entries = Vec::new();
        for d in file.entries().map_err(|e| xfs_error(path, e))? {
            if d.name == b"." || d.name == b".." {
                continue;
            }
            let mut full = path.to_vec();
            if !full.ends_with(b"/") {
                full.push(b'/');
            }
            full.extend_from_slice(&d.name);
            listed_entries.push(listed(fs, &full, &d.name, d.ino)?);
        }
        listed_entries.sort_by(|a, b| {
            a.get("name")
                .map(Json::to_text)
                .cmp(&b.get("name").map(Json::to_text))
        });
        listed_entries
    } else {
        let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
        vec![listed(fs, path, name, file.inode().ino)?]
    };
    let text = entries
        .iter()
        .map(entry_text)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Outcome::report(Json::Arr(entries)).with_text(text))
}

/// Names in bit order, with any unrecognised bits retained as hex.
fn inode_flag_names(mut bits: u64, names: &[&str]) -> Json {
    let mut flags = Vec::new();
    for (bit, name) in names.iter().enumerate() {
        let mask = 1 << bit;
        if bits & mask != 0 {
            flags.push(Json::from(*name));
            bits &= !mask;
        }
    }
    if bits != 0 {
        flags.push(Json::from(format!("0x{bits:x}")));
    }
    Json::Arr(flags)
}

/// The shared `stat` keys and ordering match the other filesystem tools.
/// XFS's inode layout is documented in XFS Filesystem Structure, "On-disk
/// Inode"; cli_stat_kernel holds the decoded values to Linux and xfsprogs.
fn stat(fs: &Filesystem, path: &[u8]) -> Result<Outcome, CliError> {
    let file = fs.open_bytes(path).map_err(|e| read_error(path, e))?;
    let inode = file.inode();
    let raw = file.raw();
    let v3 = inode.version == 3;
    let wide_project =
        fs.superblock().features2 & fs_xfs::superblock::features2_flags::PROJID32BIT != 0;
    let projid = u32::from(be16(raw, offsets::PROJID_LO))
        | if wide_project {
            u32::from(be16(raw, offsets::PROJID_HI)) << 16
        } else {
            0
        };
    let allocated = inode
        .nblocks
        .checked_mul(u64::from(fs.superblock().blocksize))
        .ok_or_else(|| CliError::failed("allocated byte count overflows"))?;
    let mut fields = vec![("path", Json::from(show(path)))];
    if std::str::from_utf8(path).is_err() {
        fields.push((
            "path_hex",
            Json::from(path.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        ));
    }
    fields.extend([
        ("inode", Json::from(inode.ino)),
        ("type", Json::from(type_name(inode.file_type()))),
        ("mode", Json::from(format!("{:04o}", inode.mode & 0o7777))),
        ("uid", Json::from(inode.uid)),
        ("gid", Json::from(inode.gid)),
        ("nlink", Json::from(inode.nlink)),
        ("size", Json::from(inode.size)),
        ("allocated_bytes", Json::from(allocated)),
        ("atime", Json::from(inode.atime.sec)),
        ("atime_nsec", Json::from(inode.atime.nsec)),
        ("mtime", Json::from(inode.mtime.sec)),
        ("mtime_nsec", Json::from(inode.mtime.nsec)),
        ("ctime", Json::from(inode.ctime.sec)),
        ("ctime_nsec", Json::from(inode.ctime.nsec)),
        ("btime", Json::from(v3.then_some(inode.crtime.sec))),
        ("btime_nsec", Json::from(v3.then_some(inode.crtime.nsec))),
    ]);
    match inode.file_type() {
        Some(FileType::Symlink) => fields.push((
            "target",
            Json::from(show(&file.link_target().map_err(|e| xfs_error(path, e))?)),
        )),
        Some(FileType::CharDevice | FileType::BlockDevice) => {
            // XFS's on-disk SysV device number: 14 major bits, 18 minor
            // bits. The wide node in cli_stat_kernel distinguishes this
            // from Linux's in-memory dev_t and its other disk encodings.
            let dev = be32(raw, inode.data_fork_offset());
            fields.push(("major", Json::from(dev >> 18)));
            fields.push(("minor", Json::from(dev & 0x3_ffff)));
        }
        _ => {}
    }
    fields.push((
        "xfs",
        Json::object([
            ("version", Json::from(u32::from(inode.version))),
            (
                "flags",
                inode_flag_names(
                    u64::from(inode.flags),
                    &[
                        "REALTIME",
                        "PREALLOC",
                        "NEWRTBM",
                        "IMMUTABLE",
                        "APPEND",
                        "SYNC",
                        "NOATIME",
                        "NODUMP",
                        "RTINHERIT",
                        "PROJINHERIT",
                        "NOSYMLINKS",
                        "EXTSIZE",
                        "EXTSZINHERIT",
                        "NODEFRAG",
                        "FILESTREAM",
                    ],
                ),
            ),
            (
                "flags2",
                Json::from(v3.then(|| {
                    inode_flag_names(
                        inode.flags2,
                        &["DAX", "REFLINK", "COWEXTSIZE", "BIGTIME", "NREXT64"],
                    )
                })),
            ),
            ("generation", Json::from(inode.gen)),
            ("projid", Json::from((inode.version >= 2).then_some(projid))),
            ("extsize", Json::from(be32(raw, offsets::EXTSIZE))),
            ("nextents", Json::from(inode.nextents)),
            ("anextents", Json::from(inode.anextents)),
            ("crtime", Json::from(v3.then_some(inode.crtime.sec))),
            ("crtime_nsec", Json::from(v3.then_some(inode.crtime.nsec))),
            (
                "bigtime",
                Json::from(v3.then_some(inode.flags2 & fs_xfs::inode::flags2::BIGTIME != 0)),
            ),
            (
                "format",
                Json::from(match inode.format {
                    Format::Dev => "dev",
                    Format::Local => "local",
                    Format::Extents => "extents",
                    Format::Btree => "btree",
                    Format::Uuid => "uuid",
                    Format::Rmap => "rmap",
                }),
            ),
        ]),
    ));
    Ok(Outcome::report(Json::object(fields)))
}

fn recursive_entry(
    file: &File<'_>,
    path: &[u8],
    depth: u64,
    revisited: bool,
) -> Result<Json, CliError> {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    let target = if file.is_symlink() {
        Some(file.link_target().map_err(|e| xfs_error(path, e))?)
    } else {
        None
    };
    let Json::Obj(mut fields) = entry(name, file.inode(), target) else {
        unreachable!("an ls entry is an object")
    };
    fields.push(("path".into(), Json::from(show(path))));
    if std::str::from_utf8(path).is_err() {
        fields.push((
            "path_hex".into(),
            Json::from(path.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        ));
    }
    fields.push(("depth".into(), Json::from(depth)));
    if revisited {
        fields.push(("revisited".into(), Json::from(true)));
    }
    Ok(Json::Obj(fields))
}

/// Directory iterators live on a heap stack, so a caller-supplied large
/// depth bound cannot overflow Rust's call stack. The starting inode is
/// visited before descent; every other directory identity is entered once.
fn ls_recursive(
    fs: &Filesystem,
    path: &[u8],
    sub: &ArgMatches,
    format: CliFormat,
) -> Result<Outcome, CliError> {
    let file = fs.open_bytes(path).map_err(|e| read_error(path, e))?;
    let ListBounds { max_depth, limit } = ListBounds::from_matches(sub);
    let mut start = Vec::new();
    for component in path
        .split(|b| *b == b'/')
        .filter(|c| !c.is_empty() && *c != b".")
    {
        start.push(b'/');
        start.extend_from_slice(component);
    }
    if start.is_empty() {
        start.push(b'/');
    }
    let mut entries = Vec::new();
    let walked = (|| {
        if !file.is_dir() {
            if limit == 0 {
                return Err(bound_reached("--limit", limit, &show(&start)));
            }
            entries.push(recursive_entry(&file, &start, 0, false)?);
            return Ok(());
        }
        let children = |file: &File<'_>, at: &[u8]| {
            let mut children = file.entries().map_err(|e| xfs_error(at, e))?;
            children.retain(|d| d.name != b"." && d.name != b"..");
            children.sort_by(|a, b| a.name.cmp(&b.name));
            Ok::<_, CliError>(children.into_iter())
        };
        let mut visited = HashSet::from([file.inode().ino]);
        let first = children(&file, &start)?;
        let mut stack = vec![(start, 0u64, first)];
        while let Some((parent, parent_depth, children_iter)) = stack.last_mut() {
            let Some(child) = children_iter.next() else {
                stack.pop();
                continue;
            };
            let mut full = parent.clone();
            if !full.ends_with(b"/") {
                full.push(b'/');
            }
            full.extend_from_slice(&child.name);
            let depth = *parent_depth + 1;
            if entries.len() as u64 >= limit {
                return Err(bound_reached("--limit", limit, &show(&full)));
            }
            if depth > max_depth {
                return Err(bound_reached("--max-depth", max_depth, &show(&full)));
            }
            let file = fs.open_ino(child.ino).map_err(|e| xfs_error(&full, e))?;
            let revisited = file.is_dir() && !visited.insert(file.inode().ino);
            entries.push(recursive_entry(&file, &full, depth, revisited)?);
            if file.is_dir() && !revisited {
                let next = children(&file, &full)?;
                stack.push((full, depth, next));
            }
        }
        Ok(())
    })();
    let text = entries
        .iter()
        .map(entry_text)
        .collect::<Vec<_>>()
        .join("\n");
    let report = Outcome::report(Json::Arr(entries)).with_text(text);
    match walked {
        Ok(()) => Ok(report),
        Err(error) => {
            // Outcome holds one stream: render the complete partial report
            // here, then let the shared dispatcher render the error.
            let partial = fs_core::cli::output::render(TOOL.name, format, Ok(report));
            let mut out = std::io::stdout().lock();
            out.write_all(partial.stdout.as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| CliError::failed(format!("write: {e}")))?;
            Err(error)
        }
    }
}

/// Stage an output in a new `DEST.partial`, refusing an existing partial
/// instead of truncating or following a symlink, then rename it into place.
/// The destination may not identify the image being read.
fn stage_output(
    target: &OsString,
    output: &OsString,
    write: impl FnOnce(&mut std::fs::File) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let dest = std::path::Path::new(output);
    transfer::refuse_image_alias(std::path::Path::new(target), dest)?;
    let mut partial = dest.as_os_str().to_owned();
    partial.push(".partial");
    let partial = std::path::PathBuf::from(partial);
    let mut staged = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| {
            CliError::failed(if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "{}: already exists, so it is not overwritten; remove it if it is a \
                     leftover, and run again",
                    partial.display()
                )
            } else {
                format!("create {}: {e}", partial.display())
            })
        })?;
    let written = write(&mut staged);
    drop(staged);
    let delivered = written.and_then(|()| {
        std::fs::rename(&partial, dest)
            .map_err(|e| CliError::failed(format!("rename to {}: {e}", dest.display())))
    });
    if delivered.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    delivered
}

/// Inspect attributes on a read-only mount. Read the whole value before
/// opening an output, so a missing attribute or a damaged fork emits no
/// content and leaves an existing destination alone.
fn xattr(
    fs: &Filesystem,
    target: &OsString,
    path: &[u8],
    name: Option<&[u8]>,
    output: Option<&OsString>,
) -> Result<Outcome, CliError> {
    let file = fs.open_bytes(path).map_err(|e| xfs_error(path, e))?;
    if let Some(name) = name {
        let value = fs
            .get_xattr(file.inode(), file.raw(), name)
            .map_err(|e| xfs_error(path, e))?
            .ok_or_else(|| {
                CliError::failed(format!("{}: no such attribute: {}", show(path), show(name)))
            })?;
        if let Some(dest) = output {
            stage_output(target, dest, |staged| {
                staged
                    .write_all(&value)
                    .map_err(|e| CliError::failed(format!("write: {e}")))
            })?;
        } else {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(&value)
                .and_then(|()| stdout.flush())
                .map_err(|e| CliError::failed(format!("write: {e}")))?;
        }
        return Ok(Outcome::done());
    }
    let mut attrs = fs
        .list_xattrs(file.inode(), file.raw())
        .map_err(|e| xfs_error(path, e))?;
    attrs.sort_by(|a, b| a.name.cmp(&b.name));
    let text = attrs
        .iter()
        .map(|a| format!("{}\t{}", show(&a.name), a.value.len()))
        .collect::<Vec<_>>()
        .join("\n");
    let rows = attrs
        .into_iter()
        .map(|a| {
            let mut fields = vec![("name", Json::from(show(&a.name)))];
            if std::str::from_utf8(&a.name).is_err() {
                fields.push((
                    "name_hex",
                    Json::from(
                        a.name
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>(),
                    ),
                ));
            }
            fields.push(("size", Json::from(a.value.len() as u64)));
            Json::object(fields)
        })
        .collect();
    Ok(Outcome::report(Json::Arr(rows)).with_text(text))
}

/// Stream a regular file's bytes. Everything that can be refused up front
/// -- no such path, a directory, a symlink, a block map that fails its
/// checksum -- is refused before a byte is written, because the block map
/// is resolved by the first read. Each later chunk is read before it is
/// written, so a device that fails part-way stops with status 1 and what
/// came before stays on stdout. `-o FILE` writes `FILE.partial` and renames
/// it, so FILE is never left half written.
fn read(
    fs: &Filesystem,
    target: &OsString,
    path: &[u8],
    output: Option<&OsString>,
) -> Result<Outcome, CliError> {
    let file = fs.open_bytes(path).map_err(|e| read_error(path, e))?;
    if file.is_dir() {
        return Err(CliError::failed(format!("{}: is a directory", show(path))));
    }
    if file.is_symlink() {
        let target = file.link_target().map(|t| show(&t)).unwrap_or_default();
        return Err(CliError::failed(format!(
            "{}: is a symlink to {target}; read the target instead",
            show(path)
        )));
    }
    if !file.is_regular_file() {
        return Err(CliError::failed(format!(
            "{}: not a regular file",
            show(path)
        )));
    }
    let size = file.len();
    const CHUNK: usize = 1 << 20;
    let mut buf = vec![0u8; CHUNK.min(usize::try_from(size).unwrap_or(CHUNK)).max(1)];
    // The first chunk is read before anything is opened for writing, so a
    // file whose block map cannot be read leaves no output behind at all.
    let first = if size == 0 {
        0
    } else {
        file.read_at(0, &mut buf).map_err(|e| xfs_error(path, e))?
    };
    let mut copy = |sink: &mut dyn Write| -> Result<(), CliError> {
        let write = |sink: &mut dyn Write, bytes: &[u8]| {
            sink.write_all(bytes)
                .map_err(|e| CliError::failed(format!("write: {e}")))
        };
        write(sink, &buf[..first])?;
        let mut offset = first as u64;
        while offset < size {
            let got = file
                .read_at(offset, &mut buf)
                .map_err(|e| xfs_error(path, e))?;
            if got == 0 {
                return Err(CliError::failed(format!(
                    "{}: short read at byte {offset} of {size}",
                    show(path)
                )));
            }
            write(sink, &buf[..got])?;
            offset += got as u64;
        }
        sink.flush()
            .map_err(|e| CliError::failed(format!("write: {e}")))
    };
    if first == 0 && size != 0 {
        return Err(CliError::failed(format!(
            "{}: short read at byte 0 of {size}",
            show(path)
        )));
    }
    match output {
        None => copy(&mut std::io::stdout().lock())?,
        Some(dest) => {
            stage_output(target, dest, |staged| copy(staged))?;
        }
    }
    Ok(Outcome::done())
}

/// What a new file and a new directory are made with. The library takes
/// the whole `di_mode`, type bits included: a bare `0o644` makes an inode
/// of no type at all, which the kernel and xfs_repair reject.
pub(super) const FILE_MODE: u16 = 0o100_644;
pub(super) const DIR_MODE: u16 = 0o040_755;

/// A driver error from a write verb: a shape the driver refuses is exit 3
/// with the driver's own reason, anything else a failure.
pub(super) fn write_error(what: &[u8], e: fs_xfs::Error) -> CliError {
    match e {
        fs_xfs::Error::UnsupportedFeature(_) | fs_xfs::Error::ReadOnly => {
            CliError::refused(format!("{}: {e}", show(what)))
        }
        other => xfs_error(what, other),
    }
}

/// A namespace verb's refusal by the volume's current state -- a name that
/// is not there, a name already taken, a part of the path that is not a
/// directory, a directory that is not empty, a directory of another
/// project, a symlink where the directory is marked to hold none -- is
/// the CLI contract's exit 4,
/// `refused` (rust-fs-core's `EXIT_REFUSED`). `Err` hands every other error
/// back.
fn state_refusal(what: &[u8], e: fs_xfs::Error) -> Result<CliError, fs_xfs::Error> {
    use fs_xfs::Error;
    match e {
        Error::NotFound
        | Error::AlreadyExists
        | Error::NotADirectory
        | Error::DirectoryNotEmpty
        | Error::SymlinksNotAllowed
        | Error::CrossesProjects => Ok(CliError::refused_by_state(format!("{}: {e}", show(what)))),
        other => Err(other),
    }
}

/// [`xfs_error`] for a namespace verb: its state refusals are exit 4.
pub(super) fn state_error(what: &[u8], e: fs_xfs::Error) -> CliError {
    state_refusal(what, e).unwrap_or_else(|e| xfs_error(what, e))
}

/// [`write_error`] for a namespace verb: its state refusals are exit 4.
pub(super) fn state_write_error(what: &[u8], e: fs_xfs::Error) -> CliError {
    state_refusal(what, e).unwrap_or_else(|e| write_error(what, e))
}

/// Release a volume a journalled verb has changed, clean: `unmount` writes
/// the change home, puts the summary counters right and ends the log with
/// an unmount record (#439), so `get dirty` is false afterwards and the
/// next write need not wait for Linux to replay it.
pub(super) fn release_clean(fs: Filesystem, what: &[u8]) -> Result<(), CliError> {
    fs.unmount().map_err(|e| {
        CliError::failed(format!(
            "{}: changed in the log, but the volume could not be released clean: {e}",
            show(what)
        ))
    })
}

/// `path` split into its parent directory and its last component, which
/// must be a name: not empty, `.` or `..`.
pub(super) fn split_path(path: &[u8]) -> Result<(&[u8], &[u8]), CliError> {
    let trimmed = {
        let mut end = path.len();
        while end > 1 && path[end - 1] == b'/' {
            end -= 1;
        }
        &path[..end]
    };
    let (parent, name) = match trimmed.iter().rposition(|b| *b == b'/') {
        Some(at) => (&trimmed[..at.max(1)], &trimmed[at + 1..]),
        None => (&b"/"[..], trimmed),
    };
    if name.is_empty() || name == b"." || name == b".." {
        return Err(CliError::usage(format!(
            "{}: names no file to create",
            show(path)
        )));
    }
    Ok((parent, name))
}

/// Open a private host spool and require its removal before reading stdin.
fn open_spool() -> Result<std::fs::File, CliError> {
    let (file, path) = tempfile::Builder::new()
        .make(|path| {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Permit removal while the handle remains open. Deny
                // other handles access to the data.
                const FILE_SHARE_DELETE: u32 = 0x4;
                opts.share_mode(FILE_SHARE_DELETE);
            }
            opts.open(path)
        })
        .map_err(|e| CliError::failed(format!("create stdin spool: {e}")))?
        .into_parts();
    path.close()
        .map_err(|e| CliError::failed(format!("remove stdin spool name: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let metadata = file
            .metadata()
            .map_err(|e| CliError::failed(format!("inspect stdin spool: {e}")))?;
        if metadata.nlink() != 0 {
            return Err(CliError::failed("stdin spool still has a directory entry"));
        }
        // Restore owner permissions that a restrictive umask removed.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CliError::failed(format!("set stdin spool permissions: {e}")))?;
    }
    Ok(file)
}

/// Capture stdin to EOF before opening the volume.
fn spool_input(mut input: impl Read) -> Result<(std::fs::File, u64), CliError> {
    let mut spool = open_spool()?;
    let mut buffer = vec![0; 64 * 1024];
    let mut size = 0;
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CliError::failed(format!("read stdin: {e}"))),
        };
        spool
            .write_all(&buffer[..n])
            .map_err(|e| CliError::failed(format!("write stdin spool: {e}")))?;
        size += n as u64;
    }
    // The spool is unlinked and read only by this process. The image write
    // handles durability for the actual destination.
    spool
        .rewind()
        .map_err(|e| CliError::failed(format!("rewind stdin spool: {e}")))?;
    Ok((spool, size))
}

fn overwrite_from_spool(
    fs: &Filesystem,
    file: &File<'_>,
    path: &[u8],
    offset: u64,
    len: u64,
    data: std::fs::File,
    available_space: impl FnOnce(&std::fs::File) -> io::Result<Option<u64>>,
) -> Result<(), CliError> {
    const HOST_SPACE_MARGIN: u64 = 1024 * 1024;
    let available = available_space(&data)
        .map_err(|e| CliError::failed(format!("{}: check host free space: {e}", show(path))))?;
    if let Some(available) = available {
        let needed = len.saturating_add(HOST_SPACE_MARGIN);
        if available < needed {
            return Err(CliError::failed(format!(
                "{}: stdin spool and image share the same host filesystem, which has \
                 {available} bytes available. Overwriting {len} bytes needs {needed} bytes \
                 available, including a 1 MiB margin",
                show(path)
            )));
        }
    }
    fs.write_at_from(file.inode(), file.raw(), offset, len, data)
        .map_err(|e| write_error(path, e))
}

/// Spool the input first, then create and fill a new file, fill an empty
/// inode, or replace a file of the same size in place.
fn write(target: &OsString, offset: u64, path: &[u8]) -> Result<Outcome, CliError> {
    let (parent_path, name) = split_path(path)?;
    let (data, want) = spool_input(io::stdin().lock())?;

    let fs = super::device::mount_rw(target, offset)?;
    let parent = fs
        .open_bytes(parent_path)
        .map_err(|e| xfs_error(parent_path, e))?;
    if !parent.is_dir() {
        return Err(xfs_error(parent_path, fs_xfs::Error::NotADirectory));
    }
    let parent_ino = parent.inode().ino;
    let existing = match parent.open_child(name) {
        Ok(file) => Some(file),
        Err(fs_xfs::Error::NotFound) => None,
        Err(e) => return Err(xfs_error(path, e)),
    };

    let how = match existing {
        None => {
            fs.single_extent_write_blocks(want)
                .map_err(|e| write_error(path, e))?;
            // The whole change, tried where it changes nothing: the create
            // alone can succeed, and then the fill be refused.
            let trial = preview(target, offset, path)?;
            let (ino, _) = trial
                .create_file(parent_ino, name, FILE_MODE)
                .map_err(|e| write_error(path, e))?;
            if want != 0 {
                trial
                    .check_write_into_empty_file(ino, want)
                    .map_err(|e| write_error(path, e))?;
            }
            release_clean(trial, path)?;
            let (ino, _) = fs
                .create_file(parent_ino, name, FILE_MODE)
                .map_err(|e| write_error(path, e))?;
            if want != 0 {
                if let Err(e) = fs.write_into_empty_file_from(ino, want, data) {
                    let refused = write_error(path, e);
                    if let Err(undo) = fs.unlink_file(parent_ino, name) {
                        return Err(CliError::failed(format!(
                            "{} (and removing the file it had created failed too: {undo})",
                            refused.message
                        )));
                    }
                    return Err(match release_clean(fs, path) {
                        Ok(()) => refused,
                        Err(release) => CliError::failed(format!(
                            "{} (and then {})",
                            refused.message, release.message
                        )),
                    });
                }
            }
            "created"
        }
        Some(file) => {
            if file.is_dir() {
                return Err(CliError::failed(format!("{}: is a directory", show(path))));
            }
            if !file.is_regular_file() {
                return Err(xfs_error(path, fs_xfs::Error::NotAFile));
            }
            let size = file.len();
            if want == size {
                if want != 0 {
                    overwrite_from_spool(&fs, &file, path, 0, want, data, |spool| {
                        super::device::available_shared_host_space(target, spool)
                    })?;
                }
                "overwritten"
            } else if size == 0 {
                fs.write_into_empty_file_from(file.inode().ino, want, data)
                    .map_err(|e| write_error(path, e))?;
                "filled"
            } else if want > size {
                // The driver's own refusal is the answer: it names why a
                // longer write is a metadata change it will not make.
                fs.write_at_from(file.inode(), file.raw(), 0, want, data)
                    .map_err(|e| write_error(path, e))?;
                return Err(CliError::failed(format!(
                    "{}: the driver accepted a write past the end of the file, which it \
                     documents as refused",
                    show(path)
                )));
            } else {
                return Err(CliError::not_implemented(format!(
                    "write: {} holds {size} bytes and stdin {want}; replacing a file with \
                     a shorter one means truncating it and allocating again, which this \
                     driver does not do as one operation. A new path, an empty file, or \
                     exactly {size} bytes can be written",
                    show(path)
                )));
            }
        }
    };
    let journalled = how != "overwritten";
    if journalled {
        release_clean(fs, path)?;
    }
    let report = Json::object([
        ("path", Json::from(show(path))),
        ("bytes", Json::from(want)),
        ("result", Json::from(how)),
        ("created", Json::from(how == "created")),
        ("journalled", Json::from(journalled)),
    ]);
    let text = format!("{how} {} ({want} bytes)", show(path));
    Ok(Outcome::report(report).with_text(text))
}

/// What `write --atomic` decided on a read-only mount, before the image is
/// opened for writing: where the new file goes, and what of the file it
/// replaces it keeps.
struct AtomicPlan {
    /// The directory PATH is in.
    dir: u64,
    /// PATH's last component.
    name: Vec<u8>,
    /// The file replaced, if PATH names one.
    replaced: Option<Replaced>,
}

/// What the replacing file takes over from the file it replaces, and what
/// identifies that file when the rename is about to replace it.
struct Replaced {
    ino: u64,
    gen: u32,
    mode: u16,
    uid: u32,
    gid: u32,
    /// Every attribute but the ACL, which goes through `acl`.
    xattrs: Vec<fs_xfs::attr::Xattr>,
    acl: Option<Vec<fs_xfs::acl::AclEntry>>,
}

/// `XFS_DIFLAG_REALTIME`, `XFS_DIFLAG_IMMUTABLE` and `XFS_DIFLAG_APPEND`.
const DIFLAG_REALTIME: u16 = 0x1;
const DIFLAG_IMMUTABLE: u16 = 0x8;
const DIFLAG_APPEND: u16 = 0x10;

/// The `sb_qflags` bits that turn user, group or project accounting on, as
/// the library's attribute change reads them.
const QUOTA_ACCOUNTING: u16 = (1 << 0) | (1 << 3) | (1 << 6);

/// The attribute names an access ACL is seen under: its stored name and
/// the POSIX view of it. The ACL is carried through `set_acl` instead,
/// which `set_xattr` leaves to it.
fn is_acl_name(name: &[u8]) -> bool {
    name == b"trusted.SGI_ACL_FILE"
        || name == b"trusted.SGI_ACL_DEFAULT"
        || name.starts_with(b"system.posix_acl_")
}

/// The refusal for a file with `nlink` names.
fn several_names(path: &[u8], nlink: u32) -> CliError {
    CliError::refused(format!(
        "--atomic: {} has {nlink} names; replacing one would leave the others on the old \
         contents; nothing was written",
        show(path)
    ))
}

/// Every refusal `write --atomic` makes, decided on a read-only mount: a
/// log holding records, a v4 volume, a parent that is not a directory, a
/// PATH that is not a regular file, a file with more than one name, an
/// immutable, append-only or real-time file, one whose extents are in a
/// B+tree (the rename cannot free it), an owned file while quota
/// accounting is on (the owner cannot be given to the new file), and
/// contents that need more than one extent.
fn atomic_plan(
    fs: &Filesystem,
    target: &OsString,
    path: &[u8],
    want: u64,
) -> Result<AtomicPlan, CliError> {
    if fs.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    if !fs.superblock().is_v5() {
        return Err(CliError::refused(
            "--atomic: this is an XFS v4 volume, where this driver cannot create the \
             temporary file; nothing was written",
        ));
    }
    let (parent_path, name) = split_path(path)?;
    let parent = fs
        .open_bytes(parent_path)
        .map_err(|e| xfs_error(parent_path, e))?;
    if !parent.is_dir() {
        return Err(xfs_error(parent_path, fs_xfs::Error::NotADirectory));
    }
    let replaced = match parent.open_child(name) {
        Err(fs_xfs::Error::NotFound) => None,
        Err(e) => return Err(xfs_error(path, e)),
        Ok(file) => {
            if file.is_dir() {
                return Err(CliError::failed(format!("{}: is a directory", show(path))));
            }
            if !file.is_regular_file() {
                return Err(xfs_error(path, fs_xfs::Error::NotAFile));
            }
            let inode = file.inode();
            if inode.nlink > 1 {
                return Err(several_names(path, inode.nlink));
            }
            if inode.flags & (DIFLAG_IMMUTABLE | DIFLAG_APPEND) != 0 {
                return Err(CliError::refused(format!(
                    "--atomic: {} is immutable or append-only, and replacing it would \
                     change it; nothing was written",
                    show(path)
                )));
            }
            if inode.flags & DIFLAG_REALTIME != 0 {
                return Err(CliError::refused(format!(
                    "--atomic: {} keeps its data on the real-time device, which this \
                     driver cannot free through a rename; nothing was written",
                    show(path)
                )));
            }
            if inode.format == Format::Btree {
                return Err(CliError::refused(format!(
                    "--atomic: {} keeps its extents in a B+tree, which this driver cannot \
                     free through a rename yet; nothing was written",
                    show(path)
                )));
            }
            if fs.superblock().qflags & QUOTA_ACCOUNTING != 0 && (inode.uid, inode.gid) != (0, 0) {
                return Err(CliError::refused(format!(
                    "--atomic: quota accounting is on and {} is owned by {}:{}; giving the \
                     new file that owner is not implemented; nothing was written",
                    show(path),
                    inode.uid,
                    inode.gid
                )));
            }
            let xattrs = fs
                .list_xattrs(inode, file.raw())
                .map_err(|e| xfs_error(path, e))?
                .into_iter()
                .filter(|a| !is_acl_name(&a.name))
                .collect();
            let acl = fs
                .acl(inode.ino, fs_xfs::acl::AclKind::Access)
                .map_err(|e| xfs_error(path, e))?;
            Some(Replaced {
                ino: inode.ino,
                gen: inode.gen,
                mode: inode.mode,
                uid: inode.uid,
                gid: inode.gid,
                xattrs,
                acl,
            })
        }
    };
    if fs.single_extent_write_blocks(want).is_err() {
        return Err(CliError::refused(
            "--atomic: the new contents need more than one extent, which this driver \
             cannot create yet; nothing was written",
        ));
    }
    Ok(AtomicPlan {
        dir: parent.inode().ino,
        name: name.to_vec(),
        replaced,
    })
}

/// A temporary name no other run picks: the process id, which repeats
/// across containers, and 64 random bits.
fn stage_name() -> Vec<u8> {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!(".fs-xfs-write-{}-{random:016x}.partial", std::process::id()).into_bytes()
}

/// `write --atomic PATH`: spool stdin, make every refusal on a read-only
/// mount, then [`replace_atomically`].
fn write_atomic(target: &OsString, offset: u64, path: &[u8]) -> Result<Outcome, CliError> {
    split_path(path)?;
    let (data, want) = spool_input(io::stdin().lock())?;
    let plan = atomic_plan(&super::device::mount(target, offset)?, target, path, want)?;
    let replaced = plan.replaced.is_some();
    replace_atomically(
        &mut || super::device::mount_rw(target, offset),
        &plan,
        &stage_name(),
        path,
        want,
        data,
    )?;
    let how = if replaced { "replaced" } else { "created" };
    let report = Json::object([
        ("path", Json::from(show(path))),
        ("bytes", Json::from(want)),
        ("result", Json::from(how)),
        ("created", Json::from(!replaced)),
        ("journalled", Json::from(true)),
        ("atomic", Json::from(true)),
    ]);
    let text = format!("{how} {} ({want} bytes, atomically)", show(path));
    Ok(Outcome::report(report).with_text(text))
}

/// One change to the staged file, made on a mount of its own.
type Step<'a> = Box<dyn Fn(&Filesystem) -> Result<(), fs_xfs::Error> + 'a>;

/// Stage `want` bytes of `data` as a file named `stage` in the plan's
/// directory, give it the replaced file's owner, attributes, ACL and then
/// mode, and rename it over the plan's name in one journalled record
/// ([`super::import::rename_into_place`]).
///
/// Each step is one logged operation on a mount from `open`, released
/// clean before the next, as `import` does: the library makes one change
/// to a clean volume per mount. Until its last step the staged file is
/// private to its owner (`0700` at most, never setuid or setgid), so a
/// crash part-way leaves nothing more open than PATH was. A failure before
/// the rename removes the staged file and leaves PATH as it was.
fn replace_atomically(
    open: &mut dyn FnMut() -> Result<Filesystem, CliError>,
    plan: &AtomicPlan,
    stage: &[u8],
    path: &[u8],
    want: u64,
    data: impl Read,
) -> Result<(), CliError> {
    let first = match &plan.replaced {
        Some(r) => r.mode & 0o700,
        None => FILE_MODE & 0o7777,
    };
    let fs = open()?;
    let ino = match fs.create_file(plan.dir, stage, (FILE_MODE & !0o7777) | first) {
        Ok((ino, _)) => ino,
        Err(fs_xfs::Error::AlreadyExists) => {
            return Err(CliError::failed(format!(
                "{}: the temporary name {} is already taken beside it; nothing was written",
                show(path),
                show(stage)
            )))
        }
        Err(e) => return Err(write_error(path, e)),
    };
    let filled = if want == 0 {
        Ok(())
    } else {
        fs.write_into_empty_file_from(ino, want, data).map(|_| ())
    };
    let filled = filled
        .map_err(|e| write_error(path, e))
        .and_then(|()| release_clean(fs, path));
    if let Err(e) = filled {
        return Err(discard_stage(open, plan, stage, ino, path, e));
    }

    if let Some(replaced) = &plan.replaced {
        let mut steps: Vec<Step<'_>> = vec![Box::new(|fs: &Filesystem| {
            let now = fs.open_ino(ino)?;
            let change = fs_xfs::write::AttrChange {
                uid: (now.inode().uid != replaced.uid).then_some(replaced.uid),
                gid: (now.inode().gid != replaced.gid).then_some(replaced.gid),
                ..Default::default()
            };
            fs.change_attributes(ino, &change).map(|_| ())
        })];
        for xattr in &replaced.xattrs {
            steps.push(Box::new(move |fs: &Filesystem| {
                fs.set_xattr(
                    ino,
                    &xattr.name,
                    &xattr.value,
                    fs_xfs::attr_write::XattrMode::Set,
                )
                .map(|_| ())
            }));
        }
        // PATH's access ACL, or none: not the one a default ACL on the
        // directory gave the new file.
        steps.push(Box::new(move |fs: &Filesystem| {
            let kind = fs_xfs::acl::AclKind::Access;
            match &replaced.acl {
                Some(acl) => fs.set_acl(ino, kind, acl).map(|_| ()),
                None if fs.acl(ino, kind)?.is_some() => fs.remove_acl(ino, kind).map(|_| ()),
                None => Ok(()),
            }
        }));
        // Last, PATH's mode, setuid and setgid included, once the owner is
        // PATH's.
        steps.push(Box::new(move |fs: &Filesystem| {
            let change = fs_xfs::write::AttrChange {
                permissions: Some(replaced.mode & 0o7777),
                ..Default::default()
            };
            fs.change_attributes(ino, &change).map(|_| ())
        }));
        for step in steps {
            let done = open().and_then(|fs| {
                step(&fs).map_err(|e| write_error(path, e))?;
                release_clean(fs, path)
            });
            if let Err(e) = done {
                return Err(discard_stage(open, plan, stage, ino, path, e));
            }
        }
    }

    let fs = match open() {
        Ok(fs) => fs,
        Err(e) => return Err(discard_stage(open, plan, stage, ino, path, e)),
    };
    // PATH may have changed since the plan was made: replace only the file
    // the plan read, still with one name, or no file if it read none.
    if let Err(e) = still_planned(&fs, plan, path) {
        drop(fs);
        return Err(discard_stage(open, plan, stage, ino, path, e));
    }
    if let Err(e) = super::import::rename_into_place(&fs, plan.dir, stage, &plan.name, path) {
        drop(fs);
        return Err(discard_stage(open, plan, stage, ino, path, e));
    }
    release_clean(fs, path)
}

/// Whether PATH is still what the plan read: the same inode in the same
/// life (generation), mode and owner, with one name; or still absent.
fn still_planned(fs: &Filesystem, plan: &AtomicPlan, path: &[u8]) -> Result<(), CliError> {
    let changed = || {
        CliError::failed(format!(
            "{}: changed while the new contents were written; nothing was replaced",
            show(path)
        ))
    };
    let dir = fs.open_ino(plan.dir).map_err(|e| xfs_error(path, e))?;
    match (dir.open_child(&plan.name), &plan.replaced) {
        (Err(fs_xfs::Error::NotFound), None) => Ok(()),
        (Err(fs_xfs::Error::NotFound), Some(_)) | (Ok(_), None) => Err(changed()),
        (Err(e), _) => Err(xfs_error(path, e)),
        (Ok(file), Some(r)) => {
            let now = file.inode();
            if (now.ino, now.gen, now.mode, now.uid, now.gid)
                != (r.ino, r.gen, r.mode, r.uid, r.gid)
            {
                return Err(changed());
            }
            if now.nlink > 1 {
                return Err(several_names(path, now.nlink));
            }
            Ok(())
        }
    }
}

/// Remove the staged file after `error` on a fresh mount, if `stage`
/// still names inode `ino`, release the volume clean, and return `error`
/// with whatever of that failed too.
fn discard_stage(
    open: &mut dyn FnMut() -> Result<Filesystem, CliError>,
    plan: &AtomicPlan,
    stage: &[u8],
    ino: u64,
    path: &[u8],
    error: CliError,
) -> CliError {
    let removed = open().and_then(|fs| {
        let named = fs
            .open_ino(plan.dir)
            .and_then(|d| d.open_child(stage).map(|f| f.inode().ino));
        match named {
            Ok(n) if n == ino => match fs.unlink_file(plan.dir, stage) {
                Ok(_) | Err(fs_xfs::Error::NotFound) => {}
                Err(e) => return Err(CliError::failed(e.to_string())),
            },
            Ok(_) | Err(fs_xfs::Error::NotFound) => return Ok(()),
            Err(e) => return Err(CliError::failed(e.to_string())),
        }
        release_clean(fs, path)
    });
    match removed {
        Ok(()) => error,
        Err(undo) => {
            let mut error = error;
            error.message = format!(
                "{} (and removing the temporary file {} failed too: {})",
                error.message,
                show(stage),
                undo.message
            );
            error
        }
    }
}

/// Write everything on stdin into the existing regular file at `path`,
/// starting at byte `at`, in place: nothing is truncated, grown or
/// allocated.
///
/// Stdin is spooled before the image is opened, so an input read error
/// leaves the image as it was. Everything the write could be
/// refused for that a read can decide is then decided on a read-only
/// mount ([`in_place_range`]), so such a refusal never opens the image for
/// writing. The write itself is the library's `write_at_from`, which checks
/// again and refuses the shapes it does not write in place (a reflinked
/// extent, for one) before it writes anything.
///
/// It changes data, not metadata, so it logs no record: the log is left as
/// clean as the writable mount required it to be, with nothing to release.
/// An empty input writes nothing and never opens the image for writing.
fn write_at(target: &OsString, offset: u64, path: &[u8], at: u64) -> Result<Outcome, CliError> {
    let (data, len) = spool_input(io::stdin().lock())?;
    let (ino, size) = in_place_range(
        &super::device::mount(target, offset)?,
        target,
        path,
        at,
        len,
    )?;
    if len != 0 {
        let fs = super::device::mount_rw(target, offset)?;
        let file = fs.open_ino(ino).map_err(|e| xfs_error(path, e))?;
        overwrite_from_spool(&fs, &file, path, at, len, data, |spool| {
            super::device::available_shared_host_space(target, spool)
        })?;
    }
    let mut fields = named(path);
    fields.extend([
        ("at", Json::from(at)),
        ("bytes", Json::from(len)),
        ("size", Json::from(size)),
    ]);
    Ok(Outcome::report(Json::object(fields)).with_text(format!(
        "wrote {len} bytes into {} at byte {at}",
        show(path)
    )))
}

/// The inode and size of the regular file at `path`, once each refusal a
/// read can decide for writing `len` bytes into it at `at` has been ruled
/// out: a log holding records, a path that does not resolve, a directory,
/// a name ending in `/`, a symlink (never followed), anything else that is
/// not a regular file, and then the shapes an in-place write cannot take,
/// which are exit 3: a range reaching past the end of the file, and a
/// block under it that is a hole or in an unwritten extent, since writing
/// either would change the extent list.
fn in_place_range(
    fs: &Filesystem,
    target: &OsString,
    path: &[u8],
    at: u64,
    len: u64,
) -> Result<(u64, u64), CliError> {
    if fs.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    let file = fs.open_bytes(path).map_err(|e| xfs_error(path, e))?;
    if file.is_dir() {
        return Err(CliError::failed(format!("{}: is a directory", show(path))));
    }
    if last_name(path).2 {
        return Err(xfs_error(path, fs_xfs::Error::NotADirectory));
    }
    if file.is_symlink() {
        let target = file.link_target().map(|t| show(&t)).unwrap_or_default();
        return Err(CliError::failed(format!(
            "{}: is a symlink to {target}; write to the target instead",
            show(path)
        )));
    }
    if !file.is_regular_file() {
        return Err(xfs_error(path, fs_xfs::Error::NotAFile));
    }
    let size = file.len();
    let end = at
        .checked_add(len)
        .filter(|end| *end <= size)
        .ok_or_else(|| {
            CliError::refused(format!(
                "{}: {len} bytes at byte {at} reach past the end of its {size} bytes, and \
                 write --at writes in place: it neither grows a file nor allocates",
                show(path)
            ))
        })?;
    if len > 0 {
        let extents = fs
            .data_extents(file.inode(), file.raw())
            .map_err(|e| write_error(path, e))?;
        let block = u64::from(fs.superblock().blocksize);
        let mut file_block = at / block;
        while file_block <= (end - 1) / block {
            match fs_xfs::extent::lookup(&extents, file_block) {
                None => {
                    return Err(CliError::refused(format!(
                        "{}: file block {file_block} is a hole, and filling it would \
                         allocate blocks, which write --at does not do",
                        show(path)
                    )))
                }
                Some(extent) if extent.is_unwritten() => {
                    return Err(CliError::refused(format!(
                        "{}: file block {file_block} is in an unwritten extent, and \
                         writing it would change the extent list, which write --at \
                         does not do",
                        show(path)
                    )))
                }
                Some(extent) => file_block = extent.startoff + extent.blockcount,
            }
        }
    }
    Ok((file.inode().ino, size))
}

/// Create one directory, mode 0755. Its parent must exist, and nothing
/// may be at the path yet. The volume is then released clean.
fn mkdir(target: &OsString, offset: u64, path: &[u8]) -> Result<Outcome, CliError> {
    let (parent_path, name) = split_path(path)?;
    let fs = super::device::mount_rw(target, offset)?;
    let parent = fs
        .open_bytes(parent_path)
        .map_err(|e| state_error(parent_path, e))?;
    if !parent.is_dir() {
        return Err(state_error(parent_path, fs_xfs::Error::NotADirectory));
    }
    let (ino, _) = fs
        .create_directory(parent.inode().ino, name, DIR_MODE)
        .map_err(|e| state_write_error(path, e))?;
    release_clean(fs, path)?;
    let report = Json::object([("path", Json::from(show(path))), ("inode", Json::from(ino))]);
    Ok(Outcome::report(report).with_text(format!("created {}", show(path))))
}

/// Add a name through the library's journalled link or symlink operation.
/// Resolve and validate on a read-only mount before opening for writing.
fn ln(
    target: &OsString,
    offset: u64,
    source: &[u8],
    path: &[u8],
    symbolic: bool,
) -> Result<Outcome, CliError> {
    let (parent_path, name) = split_path(path)?;
    if path.ends_with(b"/") {
        return Err(state_error(path, fs_xfs::Error::NotADirectory));
    }
    if name.len() > usize::from(u8::MAX) || name.contains(&0) {
        return Err(CliError::refused(
            "ln: the new name must be 1 to 255 bytes with no NUL",
        ));
    }
    let (parent_ino, source_ino) = {
        let fs = super::device::mount(target, offset)?;
        if !fs.superblock().is_v5() {
            return Err(CliError::refused(
                "ln: linking writes v5 metadata; a v4 filesystem is not supported",
            ));
        }
        if fs.was_replayed() {
            return Err(super::device::dirty_log(&target.to_string_lossy()));
        }
        let parent = fs
            .open_bytes(parent_path)
            .map_err(|e| state_write_error(path, e))?;
        if !parent.is_dir() {
            return Err(state_error(parent_path, fs_xfs::Error::NotADirectory));
        }
        match parent.open_child(name) {
            Ok(_) => return Err(state_error(path, fs_xfs::Error::AlreadyExists)),
            Err(fs_xfs::Error::NotFound) => {}
            Err(e) => return Err(state_error(path, e)),
        }
        let ino = if symbolic {
            let max = fs_xfs::format::symlink::XFS_SYMLINK_MAX_TARGET;
            if source.is_empty() || source.len() > max || source.contains(&0) {
                return Err(CliError::refused(format!(
                    "ln: a symlink's target is 1 to {max} bytes with no NUL"
                )));
            }
            None
        } else {
            let file = fs
                .open_bytes(source)
                .map_err(|e| state_write_error(source, e))?;
            let inode = file.inode();
            if source.ends_with(b"/") && !file.is_dir() {
                return Err(state_error(source, fs_xfs::Error::NotADirectory));
            }
            if file.is_dir() {
                return Err(CliError::refused(format!(
                    "{}: a directory cannot be given another hard link",
                    show(source)
                )));
            }
            if inode.nlink == 0 {
                return Err(state_error(source, fs_xfs::Error::NotFound));
            }
            if inode.nlink >= (1 << 31) - 1 {
                return Err(CliError::refused(format!(
                    "{}: inode {} already has {} links, the most it may have",
                    show(source),
                    inode.ino,
                    inode.nlink
                )));
            }
            Some(inode.ino)
        };
        (parent.inode().ino, ino)
    };
    let fs = super::device::mount_rw(target, offset)?;
    let ino = match source_ino {
        Some(ino) => {
            fs.link(ino, parent_ino, name)
                .map_err(|e| state_write_error(path, e))?;
            ino
        }
        None => {
            fs.create_symlink(parent_ino, name, source)
                .map_err(|e| state_write_error(path, e))?
                .0
        }
    };
    release_clean(fs, path)?;
    Ok(Outcome::report(Json::object([
        ("path", Json::from(show(path))),
        ("linked", Json::from(true)),
        ("inode", Json::from(ino)),
    ]))
    .with_text(format!("linked {}", show(path))))
}

/// Plan the entire walk read-only, including components after `..` that
/// return from a missing branch to an existing one. Planned directories
/// exist virtually during this walk, so no path refusal leaves a partial chain.
/// The actual creates share one writable mount and one clean release.
fn mkdir_parents(target: &OsString, offset: u64, path: &[u8]) -> Result<Outcome, CliError> {
    if path.is_empty() {
        return Err(CliError::usage("mkdir --parents: PATH must not be empty"));
    }
    let fs = super::device::mount(target, offset)?;
    let mut planned = HashSet::new();
    let mut missing = Vec::new();
    let mut current = b"/".to_vec();
    for name in path.split(|&b| b == b'/') {
        match name {
            b"" | b"." => continue,
            b".." => {
                let slash = current.iter().rposition(|&b| b == b'/').unwrap_or(0);
                current.truncate(slash.max(1));
                continue;
            }
            _ => {}
        }
        if name.len() > usize::from(u8::MAX) || name.contains(&0) {
            return Err(CliError::refused(format!(
                "{}: not a name a directory entry can hold",
                show(name)
            )));
        }
        if current.len() > 1 {
            current.push(b'/');
        }
        current.extend_from_slice(name);
        if planned.contains(&current) {
            continue;
        }
        match fs.open_bytes(&current) {
            Ok(file) if file.is_dir() => {}
            Ok(_) => return Err(state_error(&current, fs_xfs::Error::NotADirectory)),
            Err(fs_xfs::Error::NotFound) => {
                planned.insert(current.clone());
                missing.push(current.clone());
            }
            Err(e) => return Err(state_write_error(&current, e)),
        }
    }
    if !missing.is_empty() {
        if !fs.superblock().is_v5() {
            return Err(CliError::refused(format!(
                "{}: creating writes v5 metadata; a v4 filesystem is not supported",
                show(path)
            )));
        }
        if fs.was_replayed() {
            return Err(super::device::dirty_log(&target.to_string_lossy()));
        }
        let create = |fs: &Filesystem| {
            for directory in &missing {
                let (parent_path, name) = split_path(directory)?;
                let parent = fs
                    .open_bytes(parent_path)
                    .map_err(|e| state_write_error(parent_path, e))?;
                fs.create_directory(parent.inode().ino, name, DIR_MODE)
                    .map_err(|e| state_write_error(directory, e))?;
            }
            Ok::<_, CliError>(())
        };
        // The whole chain, tried where it changes nothing: each directory is
        // a change of its own, and a later one can be refused.
        let trial = preview_of(fs, path)?;
        create(&trial)?;
        release_clean(trial, path)?;
        let fs = super::device::mount_rw(target, offset)?;
        let created = create(&fs);
        // Even a later allocation or I/O failure must release any earlier
        // creates clean, with both errors reported if release also fails.
        if let Err(error) = created {
            return Err(match release_clean(fs, path) {
                Ok(()) => error,
                Err(release) => {
                    CliError::failed(format!("{} (and then {})", error.message, release.message))
                }
            });
        }
        release_clean(fs, path)?;
    }
    let text = if missing.is_empty() {
        format!("already exists {}", show(path))
    } else {
        missing
            .iter()
            .map(|p| format!("created {}", show(p)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let report = Json::object([
        ("path", Json::from(show(path))),
        (
            "created",
            Json::Arr(missing.iter().map(|p| Json::from(show(p))).collect()),
        ),
    ]);
    Ok(Outcome::report(report).with_text(text))
}

/// A private, writable view of a read-only mount. Running the library's
/// change and clean release here checks its allocation, quota and log
/// limits too, without copying the image or opening it for writing. It
/// holds the sectors the change writes, which is metadata: no file data is
/// written to it.
struct Preview {
    source: Filesystem,
    sectors: Mutex<HashMap<u64, Box<[u8; PREVIEW_SECTOR]>>>,
}

const PREVIEW_SECTOR: usize = 512;

/// Mount the volume on a [`Preview`].
fn preview(target: &OsString, offset: u64, path: &[u8]) -> Result<Filesystem, CliError> {
    let source = super::device::mount(target, offset)?;
    if source.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    preview_of(source, path)
}

fn preview_of(source: Filesystem, path: &[u8]) -> Result<Filesystem, CliError> {
    Filesystem::mount_rw(Arc::new(Preview {
        source,
        sectors: Mutex::new(HashMap::new()),
    }))
    .map_err(|e| state_write_error(path, e))
}

/// `buf.len()` bytes at `offset`, as `(sector, within it, bytes of it)`.
fn sectors_of(offset: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let end = offset + len as u64;
    let mut at = offset;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let within = (at % PREVIEW_SECTOR as u64) as usize;
        let n = ((end - at) as usize).min(PREVIEW_SECTOR - within);
        let sector = at / PREVIEW_SECTOR as u64;
        at += n as u64;
        Some((sector, within, n))
    })
}

impl BlockRead for Preview {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.source.device().read_at(offset, buf)?;
        let sectors = self.sectors.lock().expect("preview poisoned");
        let mut done = 0;
        for (sector, within, n) in sectors_of(offset, buf.len()) {
            if let Some(bytes) = sectors.get(&sector) {
                buf[done..done + n].copy_from_slice(&bytes[within..within + n]);
            }
            done += n;
        }
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.source.device().size_bytes()
    }
}

impl BlockDevice for Preview {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let size = self.size_bytes();
        if offset > size || buf.len() as u64 > size - offset {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len: buf.len() as u64,
                size,
            });
        }
        let mut sectors = self.sectors.lock().expect("preview poisoned");
        let mut done = 0;
        for (sector, within, n) in sectors_of(offset, buf.len()) {
            let bytes = match sectors.entry(sector) {
                Entry::Occupied(held) => held.into_mut(),
                Entry::Vacant(slot) => {
                    let mut bytes = Box::new([0; PREVIEW_SECTOR]);
                    let at = sector * PREVIEW_SECTOR as u64;
                    let have = (size - at).min(PREVIEW_SECTOR as u64) as usize;
                    self.source.device().read_at(at, &mut bytes[..have])?;
                    slot.insert(bytes)
                }
            };
            bytes[within..within + n].copy_from_slice(&buf[done..done + n]);
            done += n;
        }
        Ok(())
    }

    fn is_writable(&self) -> bool {
        true
    }
}

/// Set the length through truncate_to: unlike the older truncate, it
/// frees blocks and supports sparse growth. Refusals precede writable open.
fn truncate(target: &OsString, offset: u64, path: &[u8], size: u64) -> Result<Outcome, CliError> {
    if size > i64::MAX as u64 {
        return Err(CliError::refused(
            "truncate: size exceeds the signed file-length limit",
        ));
    }
    let fs = super::device::mount(target, offset)?;
    if fs.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    let file = fs
        .open_bytes(path)
        .map_err(|e| state_write_error(path, e))?;
    if path.ends_with(b"/") && !file.is_dir() {
        return Err(state_error(path, fs_xfs::Error::NotADirectory));
    }
    let ino = file.inode().ino;
    let preview = preview_of(fs, path)?;
    preview
        .truncate_to(ino, size)
        .map_err(|e| state_write_error(path, e))?;
    release_clean(preview, path)?;

    let fs = super::device::mount_rw(target, offset)?;
    fs.truncate_to(ino, size)
        .map_err(|e| state_write_error(path, e))?;
    release_clean(fs, path)?;
    Ok(Outcome::report(Json::object([
        ("path", Json::from(show(path))),
        ("size", Json::from(size)),
    ]))
    .with_text(format!("{} is {size} bytes", show(path))))
}

/// What a removal takes away: `rm` a name that is not a directory,
/// `rmdir` an empty directory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    Name,
    Directory,
}

/// Remove one name, and release the volume clean.
///
/// Everything the removal could be refused for that a read can decide is
/// decided first, on a read-only mount, so such a refusal never opens the
/// image for writing and leaves it byte-identical. The removal itself is
/// the library's `unlink_file` or `remove_directory`, journalled, which
/// checks again and refuses the shapes it does not free (a B+tree fork,
/// for one) before it writes anything. `unmount` then writes the change
/// home and ends the log with an unmount record, so `get dirty` is false
/// and the next write need not wait for Linux to replay it.
fn remove(
    target: &OsString,
    offset: u64,
    path: &[u8],
    removal: Removal,
) -> Result<Outcome, CliError> {
    let (parent, name) = removable(
        &super::device::mount(target, offset)?,
        target,
        path,
        removal,
    )?;
    let fs = super::device::mount_rw(target, offset)?;
    match removal {
        Removal::Name => fs.unlink_file(parent, name),
        Removal::Directory => fs.remove_directory(parent, name),
    }
    .map_err(|e| state_write_error(path, e))?;
    release_clean(fs, path)?;
    let mut fields = named(path);
    fields.push(("removed", Json::from(true)));
    Ok(Outcome::report(Json::object(fields)).with_text(format!("removed {}", show(path))))
}
/// A report's `path`, with its exact bytes in `path_hex` when it is not
/// UTF-8.
fn named(path: &[u8]) -> Vec<(&'static str, Json)> {
    let mut fields = vec![("path", Json::from(show(path)))];
    if std::str::from_utf8(path).is_err() {
        fields.push((
            "path_hex",
            Json::from(path.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        ));
    }
    fields
}

/// `path` as the directory part, its last name, and whether a `/`
/// followed that name. The root's last name is empty.
fn last_name(path: &[u8]) -> (&[u8], &[u8], bool) {
    let end = path.iter().rposition(|&b| b != b'/').map_or(0, |i| i + 1);
    let trimmed = &path[..end];
    let start = trimmed
        .iter()
        .rposition(|&b| b == b'/')
        .map_or(0, |i| i + 1);
    let (dir, name) = trimmed.split_at(start);
    (dir, name, end < path.len())
}

/// The directory `dir` names, which holds `path`'s last name; its errors
/// name `path`.
fn parent_dir<'f>(fs: &'f Filesystem, path: &[u8], dir: &[u8]) -> Result<File<'f>, CliError> {
    let parent = fs.open_bytes(dir).map_err(|e| state_write_error(path, e))?;
    if !parent.is_dir() {
        return Err(state_error(path, fs_xfs::Error::NotADirectory));
    }
    Ok(parent)
}

/// The inode of the directory holding `path`'s last name, and that name,
/// once each refusal a read can decide has been ruled out: a v4 volume, a
/// log holding records, and then what the kernel gives `unlink(2)` and
/// `rmdir(2)`, for the same reason (`tests/cli_rm_kernel.rs` holds the
/// two to the same answers): a path that does not resolve, a directory
/// given to `rm` or a name ending in `/` that is not one, anything but a
/// directory given to `rmdir`, a directory with entries, `.`, `..` and the
/// root.
///
/// No path component is followed as a symlink, so a symlink is what `rm`
/// removes and what `rmdir` refuses as not a directory.
fn removable<'p>(
    fs: &Filesystem,
    target: &OsString,
    path: &'p [u8],
    removal: Removal,
) -> Result<(u64, &'p [u8]), CliError> {
    if !fs.superblock().is_v5() {
        return Err(CliError::refused(format!(
            "{}: removing writes v5 metadata; a v4 filesystem is not supported",
            show(path)
        )));
    }
    if fs.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    let failed = |why: &str| CliError::failed(format!("{}: {why}", show(path)));
    if path.is_empty() {
        return Err(state_error(path, fs_xfs::Error::NotFound));
    }
    let (dir, name, trailing_slash) = last_name(path);
    if name.is_empty() {
        return Err(match removal {
            Removal::Name => failed("is a directory"),
            Removal::Directory => failed("the root directory cannot be removed"),
        });
    }
    let parent = parent_dir(fs, path, dir)?;
    match (removal, name) {
        (Removal::Name, b"." | b"..") => return Err(failed("is a directory")),
        (Removal::Directory, b".") => {
            return Err(failed("invalid argument: rmdir cannot remove `.`"))
        }
        (Removal::Directory, b"..") => {
            return Err(state_error(path, fs_xfs::Error::DirectoryNotEmpty))
        }
        _ => {}
    }
    let child = parent.open_child(name).map_err(|e| state_error(path, e))?;
    match removal {
        Removal::Name if child.is_dir() => return Err(failed("is a directory")),
        Removal::Name if trailing_slash => {
            return Err(state_error(path, fs_xfs::Error::NotADirectory))
        }
        Removal::Name => {}
        Removal::Directory if !child.is_dir() => {
            return Err(state_error(path, fs_xfs::Error::NotADirectory))
        }
        Removal::Directory => {
            if !child
                .entries()
                .map_err(|e| state_error(path, e))?
                .is_empty()
            {
                return Err(state_error(path, fs_xfs::Error::DirectoryNotEmpty));
            }
        }
    }
    Ok((parent.inode().ino, name))
}

/// The longest name a directory entry holds, in bytes.
const NAME_MAX: usize = 255;

/// What a move hands the library's `rename`: the directory inode and name
/// SOURCE is at, and the directory inode and name PATH gives it.
struct Move<'a> {
    from_dir: u64,
    from: &'a [u8],
    to_dir: u64,
    to: &'a [u8],
}

/// Give SOURCE the name PATH, and release the volume clean.
///
/// As for a removal, everything the move could be refused for that a read
/// can decide is decided first, on a read-only mount, so such a refusal
/// never opens the image for writing and leaves it byte-identical. The
/// move itself is the library's journalled `rename`, which replaces what
/// is at PATH as `rename(2)` does and refuses the shapes it does not
/// change (a replaced file whose extents are in a B+tree, for one) before
/// it writes anything. `unmount` then writes the change home and ends the
/// log with an unmount record, so `get dirty` is false afterwards.
fn mv(target: &OsString, offset: u64, source: &[u8], path: &[u8]) -> Result<Outcome, CliError> {
    let names = movable(&super::device::mount(target, offset)?, target, source, path)?;
    let fs = super::device::mount_rw(target, offset)?;
    fs.rename(names.from_dir, names.from, names.to_dir, names.to)
        .map_err(|e| state_write_error(source, e))?;
    release_clean(fs, path)?;
    let mut fields = named(path);
    fields.push(("moved", Json::from(true)));
    Ok(Outcome::report(Json::object(fields)).with_text(format!(
        "moved {} to {}",
        show(source),
        show(path)
    )))
}

/// The [`Move`] SOURCE to PATH is, once each refusal a read can decide
/// has been ruled out: a v4 volume, a log holding records, and then what
/// the kernel gives `rename(2)`, for the same reason and in the order it
/// finds them (`tests/cli_mv_kernel.rs` holds the two to the same
/// answers): a parent that does not resolve, the root, `.` or `..` at
/// either end, a SOURCE that is not there, a new name too long for an
/// entry, a name ending in `/` on something that is not a directory, a
/// directory moved beneath itself, a file over a directory, a directory
/// over anything else, and a directory over one with entries.
///
/// No path component is followed as a symlink, so a symlink is what moves
/// and what is replaced. SOURCE and PATH naming the same inode is left to
/// the library, which changes nothing, as `rename(2)` does.
fn movable<'a>(
    fs: &Filesystem,
    target: &OsString,
    source: &'a [u8],
    path: &'a [u8],
) -> Result<Move<'a>, CliError> {
    if !fs.superblock().is_v5() {
        return Err(CliError::refused(format!(
            "{}: renaming writes v5 metadata; a v4 filesystem is not supported",
            show(source)
        )));
    }
    if fs.was_replayed() {
        return Err(super::device::dirty_log(&target.to_string_lossy()));
    }
    for given in [source, path] {
        if given.is_empty() {
            return Err(state_error(given, fs_xfs::Error::NotFound));
        }
    }
    let (from_dir, from, from_slash) = last_name(source);
    let (to_dir, to, to_slash) = last_name(path);
    let from_parent = parent_dir(fs, source, from_dir)?;
    let to_parent = parent_dir(fs, path, to_dir)?;
    for (given, name) in [(source, from), (path, to)] {
        if matches!(name, b"" | b"." | b"..") {
            return Err(CliError::failed(format!(
                "{}: the root, `.` and `..` cannot be moved or replaced",
                show(given)
            )));
        }
    }
    let moved = from_parent
        .open_child(from)
        .map_err(|e| state_error(source, e))?;
    if to.len() > NAME_MAX {
        return Err(CliError::failed(format!(
            "{}: file name too long: a name is at most {NAME_MAX} bytes",
            show(path)
        )));
    }
    if !moved.is_dir() && (from_slash || to_slash) {
        let given = if from_slash { source } else { path };
        return Err(state_error(given, fs_xfs::Error::NotADirectory));
    }
    if moved.is_dir()
        && on_the_way(fs, to_dir, moved.inode().ino).map_err(|e| state_error(path, e))?
    {
        return Err(CliError::failed(format!(
            "{}: invalid argument: a directory cannot be moved beneath itself, to {}",
            show(source),
            show(path)
        )));
    }
    match to_parent.open_child(to) {
        Ok(existing) if existing.inode().ino == moved.inode().ino => {}
        Ok(existing) => match (moved.is_dir(), existing.is_dir()) {
            (false, true) => {
                return Err(CliError::failed(format!("{}: is a directory", show(path))))
            }
            (true, false) => return Err(state_error(path, fs_xfs::Error::NotADirectory)),
            (true, true) => {
                if !existing
                    .entries()
                    .map_err(|e| state_error(path, e))?
                    .is_empty()
                {
                    return Err(state_error(path, fs_xfs::Error::DirectoryNotEmpty));
                }
            }
            (false, false) => {}
        },
        Err(fs_xfs::Error::NotFound) => {}
        Err(e) => return Err(state_error(path, e)),
    }
    Ok(Move {
        from_dir: from_parent.inode().ino,
        from,
        to_dir: to_parent.inode().ino,
        to,
    })
}

/// Whether inode `ino` is the directory `dir` names or one on the way to
/// it from the root. `dir` has resolved already, through no symlink and no
/// `..`, so its components are exactly that way.
fn on_the_way(fs: &Filesystem, dir: &[u8], ino: u64) -> Result<bool, fs_xfs::Error> {
    let mut at = fs.root()?.inode().ino;
    for component in dir
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty() && *c != b".")
    {
        if at == ino {
            return Ok(true);
        }
        at = fs.open_ino(at)?.open_child(component)?.inode().ino;
    }
    Ok(at == ino)
}

/// The UUID in its standard 8-4-4-4-12 form.
fn uuid_text(u: &[u8; 16]) -> String {
    let hex: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The envelope: the shared keys first, XFS's own under `xfs`.
///
/// `dirty` is true when the volume's log held records nothing had applied,
/// which this mount replayed into memory to read through: what the rest of
/// the report describes is then the filesystem the kernel would recover,
/// not the structures on disk.
pub fn envelope(fs: &Filesystem) -> Json {
    let sb = fs.superblock();
    let block_size = u64::from(sb.blocksize);
    Json::object([
        ("fs", Json::from("xfs")),
        (
            "label",
            if sb.fname.is_empty() {
                Json::Null
            } else {
                Json::from(sb.fname.as_str())
            },
        ),
        ("total_bytes", Json::from(sb.dblocks * block_size)),
        ("free_bytes", Json::from(sb.fdblocks * block_size)),
        ("block_size", Json::from(block_size)),
        ("dirty", Json::from(fs.was_replayed())),
        (
            "xfs",
            Json::object([
                ("version", Json::from(sb.version())),
                ("uuid", Json::from(uuid_text(&sb.uuid))),
                ("ag_count", Json::from(sb.agcount)),
                ("ag_blocks", Json::from(sb.agblocks)),
                ("total_blocks", Json::from(sb.dblocks)),
                ("free_blocks", Json::from(sb.fdblocks)),
                ("inode_count", Json::from(sb.icount)),
                ("free_inodes", Json::from(sb.ifree)),
                ("sector_size", Json::from(sb.sectsize)),
                ("inode_size", Json::from(sb.inodesize)),
                ("root_inode", Json::from(sb.rootino)),
                ("log_blocks", Json::from(sb.logblocks)),
                ("versionnum", Json::from(sb.versionnum)),
                ("features2", Json::from(sb.features2)),
                ("features_compat", Json::from(sb.features_compat)),
                ("features_ro_compat", Json::from(sb.features_ro_compat)),
                ("features_incompat", Json::from(sb.features_incompat)),
                (
                    "features_log_incompat",
                    Json::from(sb.features_log_incompat),
                ),
            ]),
        ),
    ])
}

fn get(fs: &Filesystem, key: Option<&str>) -> Result<Outcome, CliError> {
    let all = envelope(fs);
    let Some(key) = key else {
        return Ok(Outcome::report(all));
    };
    let mut value = Some(&all);
    for part in key.split('.') {
        value = value.and_then(|v| v.get(part));
    }
    let Some(value) = value else {
        return Err(CliError::usage(format!(
            "no key {key:?}; the keys are {} (and xfs.<field>)",
            KEYS.join(", ")
        )));
    };
    let text = value.to_text();
    Ok(Outcome::report(Json::object([(key, value.clone())])).with_text(text))
}

fn set(target: &OsString, offset: u64, sub: &ArgMatches) -> Result<Outcome, CliError> {
    let key = sub.get_one::<String>("key").expect("clap requires the key");
    match key.as_str() {
        "label" => {
            let value = sub
                .get_one::<String>("value")
                .expect("clap requires the value");
            if value.len() > fs_xfs::superblock::offsets::FNAME_LEN {
                return Err(CliError::failed(format!(
                    "set label: {} bytes, and an XFS label holds at most {}",
                    value.len(),
                    fs_xfs::superblock::offsets::FNAME_LEN
                )));
            }
            let fs = super::device::mount_rw(target, offset)?;
            fs.set_label(value).map_err(|e| write_error(b"label", e))?;
            Ok(
                Outcome::report(Json::object([("label", Json::from(value.as_str()))]))
                    .with_text(format!("label set to {value:?}")),
            )
        }
        k if KEYS.contains(&k) || k.starts_with("xfs.") => {
            Err(CliError::refused(format!("{k} is read-only")))
        }
        other => Err(CliError::usage(format!(
            "no key {other:?}; the settable key is label"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn stdin_spool_is_owner_only_and_unlinked() {
        use std::os::unix::fs::MetadataExt;

        let (spool, _) = spool_input(&b"payload"[..]).unwrap();
        let metadata = spool.metadata().unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 0);
    }

    struct ReadFn<F>(F);

    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for ReadFn<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (self.0)(buf)
        }
    }

    #[test]
    fn stdin_spool_handles_short_reads_and_an_empty_stream() {
        let expected = vec![0x5a; 200_001];
        let mut input = expected.as_slice();
        let short_reads = ReadFn(|buf: &mut [u8]| {
            assert!(buf.len() <= 64 * 1024);
            let n = buf.len().min(73);
            input.read(&mut buf[..n])
        });
        let (mut spool, len) = spool_input(short_reads).unwrap();
        assert_eq!(len, expected.len() as u64);
        let mut actual = Vec::new();
        spool.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, expected);

        let (mut spool, len) = spool_input(io::empty()).unwrap();
        assert_eq!(len, 0);
        assert_eq!(spool.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn stdin_spool_reports_a_read_failure_after_a_prefix() {
        let mut calls = 0;
        let input = ReadFn(|buf: &mut [u8]| {
            calls += 1;
            match calls {
                1 => {
                    buf[..3].copy_from_slice(b"old");
                    Ok(3)
                }
                2 => Err(io::ErrorKind::Interrupted.into()),
                _ => Err(io::Error::other("broken source")),
            }
        });
        let err = spool_input(input).unwrap_err();
        assert_eq!(calls, 3);
        assert!(err.message.contains("read stdin: broken source"));
    }

    fn image_for_overwrite() -> (tempfile::NamedTempFile, Filesystem) {
        use fs_core::FileDevice;

        let image = tempfile::NamedTempFile::new().unwrap();
        image
            .as_file()
            .set_len(fs_xfs::mkfs::MIN_DEVICE_BYTES)
            .unwrap();
        let device = Arc::new(FileDevice::open_rw(image.path()).unwrap());
        fs_xfs::mkfs::format(device.as_ref(), &fs_xfs::mkfs::Options::default()).unwrap();
        let fs = Filesystem::mount_rw(device.clone()).unwrap();
        let (ino, _) = fs
            .create_file(fs.superblock().rootino, b"file", FILE_MODE)
            .unwrap();
        fs.write_into_empty_file(ino, &vec![0x11; 64 * 1024 + 1])
            .unwrap();
        release_clean(fs, b"test volume").unwrap();
        (image, Filesystem::mount_rw(device).unwrap())
    }

    #[test]
    fn an_overwrite_without_host_space_leaves_the_old_bytes() {
        let (_image, fs) = image_for_overwrite();
        let file = fs.open("/file").unwrap();
        let before = file.read_all().unwrap();
        let (spool, len) = spool_input(io::repeat(0x22).take(file.len())).unwrap();
        let result = overwrite_from_spool(&fs, &file, b"/file", 0, len, spool, |_| Ok(Some(len)));
        assert!(
            file.read_all().unwrap() == before,
            "the image was written before the space check"
        );
        let error = result.unwrap_err();
        assert!(error.message.contains("same host filesystem"));
    }

    #[test]
    fn a_source_error_after_progress_reports_a_partial_overwrite() {
        let (_image, fs) = image_for_overwrite();
        let file = fs.open("/file").unwrap();
        let broken = ReadFn(|_: &mut [u8]| Err(io::Error::other("unreadable spool")));
        let source = io::repeat(0x22).take(64 * 1024).chain(broken);
        let error = fs
            .write_at_from(file.inode(), file.raw(), 0, file.len(), source)
            .unwrap_err();
        let actual = file.read_all().unwrap();
        assert!(actual[..64 * 1024].iter().all(|&b| b == 0x22));
        assert_eq!(actual[64 * 1024], 0x11);
        assert!(error
            .to_string()
            .contains("partial overwrite: wrote 65536 of 65537 bytes"));
        assert!(error.to_string().contains("unreadable spool"));
    }

    /// A device in memory that accepts its first `limit` writes and then
    /// refuses every write and flush, as a machine that lost power after
    /// the Nth write would have left the disk.
    struct Cut {
        chunks: Mutex<std::collections::BTreeMap<u64, Vec<u8>>>,
        limit: u64,
        writes: std::sync::atomic::AtomicU64,
    }

    const CHUNK: u64 = 4096;

    impl Cut {
        fn new(chunks: std::collections::BTreeMap<u64, Vec<u8>>, limit: u64) -> Arc<Cut> {
            Arc::new(Cut {
                chunks: Mutex::new(chunks),
                limit,
                writes: Default::default(),
            })
        }

        fn chunks(&self) -> std::collections::BTreeMap<u64, Vec<u8>> {
            self.chunks.lock().unwrap().clone()
        }

        fn cut(&self) -> bool {
            self.writes.load(std::sync::atomic::Ordering::SeqCst) >= self.limit
        }
    }

    impl BlockRead for Cut {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            let chunks = self.chunks.lock().unwrap();
            for (i, byte) in buf.iter_mut().enumerate() {
                let at = offset + i as u64;
                *byte = chunks
                    .get(&(at / CHUNK))
                    .map_or(0, |c| c[(at % CHUNK) as usize]);
            }
            Ok(())
        }
        fn size_bytes(&self) -> u64 {
            fs_xfs::mkfs::MIN_DEVICE_BYTES
        }
    }

    impl BlockDevice for Cut {
        fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
            if self.cut() {
                return Err(fs_core::Error::Io(io::Error::other("power cut")));
            }
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut chunks = self.chunks.lock().unwrap();
            for (i, &byte) in buf.iter().enumerate() {
                let at = offset + i as u64;
                chunks
                    .entry(at / CHUNK)
                    .or_insert_with(|| vec![0; CHUNK as usize])[(at % CHUNK) as usize] = byte;
            }
            Ok(())
        }
        fn flush(&self) -> fs_core::Result<()> {
            if self.cut() {
                return Err(fs_core::Error::Io(io::Error::other("power cut")));
            }
            Ok(())
        }
        fn is_writable(&self) -> bool {
            true
        }
    }

    const OLD_MODE: u16 = 0o104_750;

    /// A clean volume holding `/file` with `old` as its contents, mode
    /// 04750 (setuid), owner 1000:100 and the attribute `user.colour`.
    fn volume_with_file(old: &[u8]) -> std::collections::BTreeMap<u64, Vec<u8>> {
        let dev = Cut::new(Default::default(), u64::MAX);
        fs_xfs::mkfs::format(dev.as_ref(), &fs_xfs::mkfs::Options::default()).unwrap();
        let fs = Filesystem::mount_rw(dev.clone()).unwrap();
        let (ino, _) = fs
            .create_file(fs.superblock().rootino, b"file", OLD_MODE)
            .unwrap();
        fs.write_into_empty_file(ino, old).unwrap();
        release_clean(fs, b"test volume").unwrap();
        let fs = Filesystem::mount_rw(dev.clone()).unwrap();
        let change = fs_xfs::write::AttrChange {
            uid: Some(1000),
            gid: Some(100),
            ..Default::default()
        };
        fs.set_attributes(fs.open_ino(ino).unwrap().inode(), &change)
            .unwrap();
        release_clean(fs, b"test volume").unwrap();
        let fs = Filesystem::mount_rw(dev.clone()).unwrap();
        fs.set_xattr(
            ino,
            b"user.colour",
            b"teal",
            fs_xfs::attr_write::XattrMode::Set,
        )
        .unwrap();
        release_clean(fs, b"test volume").unwrap();
        dev.chunks()
    }

    /// Run `write --atomic /file` against `dev`, as the command does after
    /// spooling stdin.
    fn atomic_write(dev: &Arc<Cut>, new: &[u8]) -> Result<(), CliError> {
        let target = OsString::from("cut.img");
        let plan = {
            let fs = Filesystem::mount(dev.clone()).unwrap();
            atomic_plan(&fs, &target, b"/file", new.len() as u64)?
        };
        replace_atomically(
            &mut || {
                Filesystem::mount_rw(dev.clone())
                    .map_err(|e| CliError::failed(format!("mount: {e}")))
            },
            &plan,
            b".fs-xfs-write-1.partial",
            b"/file",
            new.len() as u64,
            new,
        )
    }

    /// What a crashed image holds, read the way this driver reads one:
    /// the log replayed into memory. Panics unless the checker finds the
    /// replayed volume consistent.
    fn after_crash(
        chunks: std::collections::BTreeMap<u64, Vec<u8>>,
        n: u64,
    ) -> (Vec<u8>, Inode, Vec<Vec<u8>>, Option<Inode>) {
        let fs = Filesystem::mount(Cut::new(chunks, u64::MAX))
            .unwrap_or_else(|e| panic!("cut after write {n}: the image does not mount: {e}"));
        let report = fs_xfs::check::check(&fs);
        assert!(
            report.is_clean(),
            "cut after write {n}: the replayed volume is inconsistent: {:?}",
            report.findings
        );
        let file = fs
            .open("/file")
            .unwrap_or_else(|e| panic!("cut after write {n}: /file is gone: {e}"));
        let names = fs.root().unwrap().entries().unwrap();
        let names = names.into_iter().map(|e| e.name).collect();
        let stage = fs
            .open("/.fs-xfs-write-1.partial")
            .ok()
            .map(|f| f.inode().clone());
        (file.read_all().unwrap(), file.inode().clone(), names, stage)
    }

    #[test]
    fn an_atomic_write_cut_at_any_write_leaves_the_old_file_or_the_new_one() {
        let old = vec![0x11; 64 * 1024 + 1];
        let new: Vec<u8> = (0..100_003u32).map(|i| (i % 251) as u8).collect();
        let base = volume_with_file(&old);

        let whole = Cut::new(base.clone(), u64::MAX);
        atomic_write(&whole, &new).unwrap();
        let total = whole.writes.load(std::sync::atomic::Ordering::SeqCst);
        assert!(total > 4, "the write made only {total} writes");
        let (bytes, inode, names, _) = after_crash(whole.chunks(), total);
        assert_eq!((inode.mode, inode.uid, inode.gid), (OLD_MODE, 1000, 100));
        assert!(
            bytes == new,
            "the uncut write did not leave the new contents"
        );
        assert_eq!(
            names,
            [b"file".to_vec()],
            "the temporary name was left behind"
        );

        let (mut olds, mut news) = (0, 0);
        for n in 0..total {
            let dev = Cut::new(base.clone(), n);
            let result = atomic_write(&dev, &new);
            assert!(
                result.is_err(),
                "cut after write {n}: the write reported success"
            );
            let (bytes, got, names, stage) = after_crash(dev.chunks(), n);
            if let Some(stage) = stage {
                // The temporary file is private to its owner until it has
                // its final owner, and only then takes PATH's mode.
                let finished = (stage.mode, stage.uid, stage.gid) == (OLD_MODE, 1000, 100);
                assert!(
                    finished || stage.mode & 0o6077 == 0,
                    "cut after write {n}: the temporary file is {:o} owned by {}:{}",
                    stage.mode,
                    stage.uid,
                    stage.gid
                );
            }
            if bytes == old {
                olds += 1;
            } else if bytes == new {
                news += 1;
                assert_eq!(
                    (got.mode, got.uid, got.gid),
                    (inode.mode, inode.uid, inode.gid),
                    "cut after write {n}"
                );
            } else {
                panic!("cut after write {n}: /file holds neither the old contents nor the new");
            }
            for name in names {
                assert!(
                    [&b"."[..], b"..", b"file", b".fs-xfs-write-1.partial"]
                        .contains(&name.as_slice()),
                    "cut after write {n}: an unexpected name {}",
                    show(&name)
                );
            }
        }
        assert!(
            olds > 0 && news > 0,
            "{olds} cuts kept the old file, {news} the new"
        );
    }

    #[test]
    fn an_atomic_write_keeps_the_mode_owner_and_attributes_of_the_file_it_replaces() {
        let base = volume_with_file(&[0x11; 10]);
        let dev = Cut::new(base, u64::MAX);
        let before = Filesystem::mount(dev.clone())
            .unwrap()
            .open("/file")
            .unwrap()
            .inode()
            .ino;
        atomic_write(&dev, b"a longer replacement").unwrap();
        let fs = Filesystem::mount(dev.clone()).unwrap();
        assert!(!fs.was_replayed(), "the write left the log holding records");
        let file = fs.open("/file").unwrap();
        assert_eq!(file.read_all().unwrap(), b"a longer replacement");
        let inode = file.inode();
        assert_ne!(
            inode.ino, before,
            "the file was not replaced through a rename"
        );
        assert_eq!((inode.mode, inode.uid, inode.gid), (OLD_MODE, 1000, 100));
        assert_eq!(
            fs.get_xattr(inode, file.raw(), b"user.colour").unwrap(),
            Some(b"teal".to_vec())
        );
    }

    /// `dev` holds exactly what `before` held.
    #[track_caller]
    fn unchanged(dev: &Cut, before: &std::collections::BTreeMap<u64, Vec<u8>>, what: &str) {
        assert!(dev.chunks() == *before, "{what} changed the image");
    }

    /// Change `/file` on `base` with `edit` on a writable mount, released clean.
    fn edited(
        base: std::collections::BTreeMap<u64, Vec<u8>>,
        edit: impl FnOnce(&Filesystem, u64),
    ) -> std::collections::BTreeMap<u64, Vec<u8>> {
        let dev = Cut::new(base, u64::MAX);
        let fs = Filesystem::mount_rw(dev.clone()).unwrap();
        let ino = fs.open("/file").unwrap().inode().ino;
        edit(&fs, ino);
        release_clean(fs, b"test volume").unwrap();
        dev.chunks()
    }

    #[track_caller]
    fn refused_unchanged(base: std::collections::BTreeMap<u64, Vec<u8>>, reason: &str) {
        let dev = Cut::new(base.clone(), u64::MAX);
        let error = atomic_write(&dev, b"new contents").expect_err("refused");
        assert_eq!(error.code, CliError::refused("").code, "{}", error.message);
        assert!(error.message.contains(reason), "{}", error.message);
        unchanged(&dev, &base, reason);
    }

    /// The library writes no B+tree fork, so the inode is only marked as
    /// one: the plan refuses on the format before reading the fork.
    #[test]
    fn an_atomic_write_refuses_a_file_whose_extents_are_in_a_btree() {
        let base = edited(volume_with_file(&[0x11; 10]), |fs, ino| {
            let mut core = fs.open_ino(ino).unwrap().raw().to_vec();
            core[offsets::FORMAT] = 3; // XFS_DINODE_FMT_BTREE
            fs.log_inode_core(ino, &core).unwrap();
        });
        let fs = Filesystem::mount(Cut::new(base.clone(), u64::MAX)).unwrap();
        assert_eq!(fs.open("/file").unwrap().inode().format, Format::Btree);
        drop(fs);
        refused_unchanged(base, "B+tree");
    }

    #[test]
    fn an_atomic_write_refuses_an_owned_file_while_quota_accounting_is_on() {
        let mut base = volume_with_file(&[0x11; 10]);
        let sector = base.get_mut(&0).unwrap();
        let at = fs_xfs::superblock::offsets::QFLAGS;
        sector[at..at + 2].copy_from_slice(&1u16.to_be_bytes());
        fs_xfs::super_write::stamp_crc(&mut sector[..512]);
        refused_unchanged(base, "quota");
    }

    #[test]
    fn an_atomic_write_refuses_an_immutable_or_append_only_file() {
        for flag in [0x8u16, 0x10] {
            let base = edited(volume_with_file(&[0x11; 10]), |fs, ino| {
                let mut core = fs.open_ino(ino).unwrap().raw().to_vec();
                let at = offsets::FLAGS;
                let flags = u16::from_be_bytes([core[at], core[at + 1]]) | flag;
                core[at..at + 2].copy_from_slice(&flags.to_be_bytes());
                fs.log_inode_core(ino, &core).unwrap();
            });
            refused_unchanged(base, "immutable or append-only");
        }
    }

    #[test]
    fn an_atomic_write_does_not_take_the_parent_default_acl() {
        use fs_xfs::acl::{AclEntry, AclKind};
        use fs_xfs::format::acl::tag;
        let base = edited(volume_with_file(&[0x11; 10]), |fs, _| {
            let e = |tag, id, perm| AclEntry { tag, id, perm };
            let root = fs.superblock().rootino;
            let entries = [
                e(tag::USER_OBJ, 0, 7),
                e(tag::USER, 1000, 4),
                e(tag::GROUP_OBJ, 0, 0),
                e(tag::MASK, 0, 4),
                e(tag::OTHER, 0, 0),
            ];
            fs.set_acl(root, AclKind::Default, &entries).unwrap();
        });
        let dev = Cut::new(base, u64::MAX);
        atomic_write(&dev, b"replacement").unwrap();
        let fs = Filesystem::mount(dev).unwrap();
        let file = fs.open("/file").unwrap();
        assert_eq!(fs.acl(file.inode().ino, AclKind::Access).unwrap(), None);
        assert_eq!(file.inode().mode, OLD_MODE);
    }

    #[test]
    fn a_leftover_temporary_name_is_named_and_left_alone() {
        let base = edited(volume_with_file(&[0x11; 10]), |fs, _| {
            fs.create_file(
                fs.superblock().rootino,
                b".fs-xfs-write-1.partial",
                FILE_MODE,
            )
            .unwrap();
        });
        let dev = Cut::new(base, u64::MAX);
        let leftover = Filesystem::mount(dev.clone())
            .unwrap()
            .open("/.fs-xfs-write-1.partial")
            .unwrap()
            .inode()
            .ino;
        let error = atomic_write(&dev, b"new").expect_err("refused");
        assert!(
            error.message.contains(".fs-xfs-write-1.partial"),
            "{}",
            error.message
        );
        let fs = Filesystem::mount(dev).unwrap();
        assert_eq!(
            fs.open("/.fs-xfs-write-1.partial").unwrap().inode().ino,
            leftover
        );
        assert_eq!(fs.open("/file").unwrap().read_all().unwrap(), [0x11; 10]);
    }

    #[test]
    fn a_second_name_made_before_the_rename_stops_it() {
        let base = volume_with_file(&[0x11; 10]);
        let dev = Cut::new(base, u64::MAX);
        let target = OsString::from("cut.img");
        let plan = atomic_plan(
            &Filesystem::mount(dev.clone()).unwrap(),
            &target,
            b"/file",
            3,
        )
        .unwrap();
        let mut linked = false;
        let mut open = || {
            let fs = Filesystem::mount_rw(dev.clone()).unwrap();
            let staged = fs.open("/.fs-xfs-write-1.partial").ok();
            if !linked && staged.is_some_and(|f| f.inode().mode == OLD_MODE) {
                linked = true;
                let ino = fs.open("/file").unwrap().inode().ino;
                fs.link(ino, fs.superblock().rootino, b"other").unwrap();
                release_clean(fs, b"test").unwrap();
                return Ok(Filesystem::mount_rw(dev.clone()).unwrap());
            }
            Ok(fs)
        };
        let error = replace_atomically(
            &mut open,
            &plan,
            b".fs-xfs-write-1.partial",
            b"/file",
            3,
            &b"new"[..],
        )
        .expect_err("refused");
        assert!(linked, "the final mode was never applied");
        assert!(error.message.contains("2 names"), "{}", error.message);
        let fs = Filesystem::mount(dev).unwrap();
        assert_eq!(fs.open("/file").unwrap().read_all().unwrap(), [0x11; 10]);
        assert!(
            fs.open("/.fs-xfs-write-1.partial").is_err(),
            "the temporary file was left"
        );
    }

    #[test]
    fn an_atomic_write_refuses_contents_that_need_two_extents_before_writing() {
        let base = volume_with_file(&[0x11; 10]);
        let dev = Cut::new(base, 0);
        let fs = Filesystem::mount(dev.clone()).unwrap();
        // One extent holds at most 2^21 - 1 blocks.
        let too_big = (1u64 << 21) * u64::from(fs.superblock().blocksize);
        let error = atomic_plan(&fs, &OsString::from("x.img"), b"/file", too_big)
            .err()
            .expect("refused");
        assert_eq!(error.code, CliError::refused("").code);
        assert!(
            error.message.contains("need more than one extent"),
            "{}",
            error.message
        );
    }

    #[test]
    fn unknown_inode_flag_bits_are_kept_as_hex() {
        assert_eq!(inode_flag_names(0, &["KNOWN"]), Json::Arr(vec![]));
        assert_eq!(
            inode_flag_names(0x8000_0000_0000_0001, &["KNOWN"]),
            Json::Arr(vec![Json::from("KNOWN"), Json::from("0x8000000000000000")])
        );
    }

    #[test]
    fn a_path_splits_into_its_parent_and_its_name() {
        let split = |p: &str| {
            split_path(p.as_bytes())
                .map(|(a, b)| (show(a), show(b)))
                .map_err(|e| e.code)
        };
        assert_eq!(split("/f"), Ok(("/".into(), "f".into())));
        assert_eq!(split("/d/e/f"), Ok(("/d/e".into(), "f".into())));
        assert_eq!(split("/d/e/"), Ok(("/d".into(), "e".into())));
        assert_eq!(split("f"), Ok(("/".into(), "f".into())));
        for bad in ["/", "", "/d/..", "/d/."] {
            assert_eq!(split(bad), Err(2), "{bad:?}");
        }
    }

    #[test]
    fn a_uuid_is_written_in_its_standard_groups() {
        let u = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77,
        ];
        assert_eq!(uuid_text(&u), "01234567-89ab-cdef-0011-223344556677");
    }
}
