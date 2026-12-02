//! `fs.xfs import`, judged by THE KERNEL and by xfsprogs.
//!
//! The host imports into copies of the kernel-made v5 CLI image; the harness
//! guest then mounts each copy with Linux, which replays whatever log is
//! left, digests the files with `sha256sum` and unmounts, and `xfs_repair
//! -n` grades the volume. The digests the kernel reports are compared with
//! the SHA-256 of the local source files, computed here, not by the tool.
//!
//! - a 64 MiB file and a one-byte file read back by the kernel with the
//!   source's SHA-256, and the volume is clean;
//! - a tree imported with `--recursive` reads back file by file;
//! - an import that runs out of space on a nearly full image, replacing a
//!   file, leaves the old file byte-identical when the kernel reads it, no
//!   staged name behind, and the volume clean;
//! - an import killed (SIGKILL) at several moments, replacing a file, leaves
//!   under that name either the old file or the whole new one, never part
//!   of one, and the volume clean once the kernel has replayed its log. A
//!   staged name left by the kill is allowed, and is reported.
//! - repeated SIGKILLs during a large replacement, at seeded moments
//!   inside the time an uninterrupted one takes, leave every image
//!   replayable and unmountable, with no partial file and clean
//!   allocation counters; and the same holds for `fs.xfs write` (#581).
//!
//! EVERY GUEST STEP WORKS ON A COPY IN THE GUEST, for the reason
//! `cli_write_kernel.rs` gives: a loop mount of a file on the shared folder
//! mixes the guest's page cache with the host's view of it. The copy is in
//! the guest's memory, not on its disk (see [`GUEST_WORK_IN_MEMORY`]).

use crate::cli_support;
use crate::common;
use crate::common::kill_window;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use cli_support::*;
use common::{fixture, guest_quote, kernel_run, repair, scratch};
use kill_window::KillWindow;

const SUITE: &str = "cli_import_kernel";

/// The guest's working directory for one grade: a tmpfs, and no `sync`.
///
/// NOT THE GUEST'S DISK. The kill loops grade 306 images, and each copy of
/// one, up to 96 MiB of data, went to the guest's disk-backed `/tmp`: one
/// more write of every byte on the runner's disk, about 15 GB a run, for a
/// copy deleted seconds later. Nothing here is about durability: the
/// kernel replays and reads the copy, and `xfs_repair -n` reads it, all
/// from memory. The tmpfs's limit is a ceiling, not a reservation: it holds
/// the copy's data, which is sparse, and the guest has 2 GiB.
///
/// NO `sync`. This suite never writes to the shared folder from the guest,
/// so the guest has nothing dirty there to flush, and a `sync` in the guest
/// reached the host's whole filesystem through the shared folder on every
/// grade. Dropping the caches still makes the copy read the bytes the host
/// just wrote.
const GUEST_WORK_IN_MEMORY: &str = r#"echo 3 > /proc/sys/vm/drop_caches
        work=$(mktemp -d)
        mount -t tmpfs -o size=640m,mode=0700 fs-xfs-grade "$work"
        trap 'mountpoint -q "$work/m" && umount "$work/m"; umount "$work"; rmdir "$work"' EXIT"#;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x4;
#[cfg(not(target_os = "macos"))]
const O_NONBLOCK: i32 = 0o4000;

/// What the kernel made of `image`: the SHA-256 it reads for each of
/// `files`, and the names in the root, after it has replayed the log.
struct Graded {
    digests: Vec<(String, String)>,
    root: Vec<String>,
}

fn grade(image: &str, files: &[&str]) -> Graded {
    let sums: String = files
        .iter()
        .map(|f| {
            format!("echo \"SHA $(sha256sum \"$work/m{f}\" 2>/dev/null | cut -d' ' -f1) {f}\"\n")
        })
        .collect();
    let out = kernel_run(&format!(
        r#"
        {in_memory}
        cp --sparse=always {image} "$work/image"
        mkdir "$work/m"
        if mount -o loop,nouuid "$work/image" "$work/m"; then
            echo MOUNT_OK
            {sums}
            for n in $(ls -A "$work/m"); do echo "ROOT $n"; done
            umount "$work/m" || (echo UMOUNT_FAILED; dmesg | tail -15)
        else
            echo MOUNT_REFUSED
        fi
        {repair}
        echo DONE
        "#,
        in_memory = GUEST_WORK_IN_MEMORY,
        image = guest_quote(image),
        repair = repair::script("\"$work/image\""),
    ));
    assert!(
        out.contains("MOUNT_OK"),
        "the kernel would not mount the volume:\n{out}"
    );
    assert!(!out.contains("UMOUNT_FAILED"), "{out}");
    repair::assert_agreed(
        &out,
        "the volume fs.xfs import left, after the kernel's replay",
    );
    Graded {
        digests: out
            .lines()
            .filter_map(|l| l.strip_prefix("SHA "))
            .filter_map(|l| l.split_once(' '))
            .map(|(sum, path)| (path.to_string(), sum.to_string()))
            .collect(),
        root: out
            .lines()
            .filter_map(|l| l.strip_prefix("ROOT "))
            .map(String::from)
            .collect(),
    }
}

impl Graded {
    fn sum(&self, path: &str) -> &str {
        &self
            .digests
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("the kernel digested no {path}"))
            .1
    }

    fn staged(&self) -> Vec<&String> {
        self.root
            .iter()
            .filter(|n| n.starts_with(".fs-xfs-import-"))
            .collect()
    }
}

fn copy(base: &Path, tag: &str) -> scratch::Volume {
    scratch::Volume::replay_copy(SUITE, base, &format!("{}-{tag}.img", std::process::id()))
}

/// `fs.xfs`, for a run that will be SIGKILLed or that times one, with its
/// flushes answered by `tests/cli_support/no_flush.c` and not performed.
///
/// NOT ABOUT DURABILITY. A SIGKILL leaves the page cache, and the guest
/// reads the image through it, so what the kernel replays is the same with
/// or without the flushes. With them, each of the 306 imports and writes
/// forced its change to the runner's disk, about sixteen flushes an
/// import, for a copy deleted seconds later: most of the 13 GB a run these
/// loops wrote on the host. The CLI still makes every flush call at the
/// same points; only the call does nothing. The timing runs use this too,
/// so the kill window matches the runs it times.
fn unsynced_tool() -> std::process::Command {
    let mut cmd = tool("fs.xfs");
    cmd.env("LD_PRELOAD", no_flush_library());
    cmd
}

/// `tests/cli_support/no_flush.c`, built once per test process with `cc`,
/// the C compiler cargo links with, into this suite's scratch directory.
/// The guest suite builds it in the guest, which has gcc (vm-setup.sh).
/// Its path is handed to `LD_PRELOAD` as is: nothing is searched for.
fn no_flush_library() -> &'static Path {
    static LIBRARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    LIBRARY.get_or_init(|| {
        let source = common::repo().join("tests/cli_support/no_flush.c");
        // One name, replaced by a rename, so runs neither collect copies
        // nor load one another's half-written library.
        let library = scratch::dir(SUITE).join("no_flush.so");
        let built = scratch::dir(SUITE).join(format!("{}-no_flush.so", std::process::id()));
        let out = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(&built)
            .arg(&source)
            .output()
            .expect("run cc to build tests/cli_support/no_flush.c");
        assert!(
            out.status.success() && built.is_file(),
            "cc could not build {}: {}",
            source.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::rename(&built, &library).expect("put no_flush.so in place");
        library
    })
}

fn source(name: &str, bytes: &[u8]) -> PathBuf {
    let path = scratch::dir(SUITE).join(format!("{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).expect("write a source file");
    path
}

#[test]
fn an_import_reads_back_through_the_kernel_with_the_digest_sent() {
    let volume = copy(&fixture("xfscli-v5.img"), "sizes");
    let image = volume.path().to_str().unwrap();

    let big = pattern(64 << 20, 11);
    let big_path = source("big", &big);
    let out = ok(tool("fs.xfs").args([
        image,
        "import",
        "--verify",
        big_path.to_str().unwrap(),
        "/big.bin",
    ]));
    assert_eq!(json_field(&stdout(&out), "sha256"), sha256_hex(&big));
    assert_eq!(json_field(&stdout(&out), "verified"), "true");
    let one_path = source("one", b"z");
    ok(tool("fs.xfs").args([image, "import", one_path.to_str().unwrap(), "/one.bin"]));

    let tree = scratch::dir(SUITE).join(format!("{}-tree", std::process::id()));
    let _ = std::fs::remove_dir_all(&tree);
    std::fs::create_dir_all(tree.join("a/b")).unwrap();
    let leaf = pattern(300_000, 12);
    std::fs::write(tree.join("a/b/leaf.bin"), &leaf).unwrap();
    std::fs::write(tree.join("top.txt"), b"top\n").unwrap();
    let out = ok(tool("fs.xfs").args([
        image,
        "import",
        "--recursive",
        tree.to_str().unwrap(),
        "/tree",
    ]));
    assert_eq!(json_field(&stdout(&out), "failed"), "0", "{}", stdout(&out));

    let graded = grade(
        image,
        &[
            "/big.bin",
            "/one.bin",
            "/tree/a/b/leaf.bin",
            "/tree/top.txt",
        ],
    );
    assert_eq!(graded.sum("/big.bin"), sha256_hex(&big), "64 MiB file");
    assert_eq!(graded.sum("/one.bin"), sha256_hex(b"z"), "one byte file");
    assert_eq!(graded.sum("/tree/a/b/leaf.bin"), sha256_hex(&leaf));
    assert_eq!(graded.sum("/tree/top.txt"), sha256_hex(b"top\n"));
    assert!(
        graded.staged().is_empty(),
        "staged names left: {:?}",
        graded.root
    );
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn an_import_that_runs_out_of_space_leaves_the_old_file_and_a_clean_volume() {
    let volume = copy(&fixture("xfscli-v5.img"), "full");
    let image = volume.path().to_str().unwrap();
    let old = pattern(50_000, 21);
    let old_path = source("old", &old);
    ok(tool("fs.xfs").args([image, "import", old_path.to_str().unwrap(), "/old.bin"]));

    // 400 MiB of zeros, as a hole: more than the 320 MiB volume holds.
    let huge = scratch::dir(SUITE).join(format!("{}-huge", std::process::id()));
    std::fs::File::create(&huge)
        .and_then(|f| f.set_len(400 << 20))
        .expect("make the oversized source");
    let out = tool("fs.xfs")
        .args([
            image,
            "import",
            "--replace",
            huge.to_str().unwrap(),
            "/old.bin",
        ])
        .output()
        .expect("run fs.xfs import");
    let _ = std::fs::remove_file(&huge);
    assert!(
        !out.status.success(),
        "an import larger than the volume succeeded: {}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("no space"),
        "the failure does not say the volume is full: {}",
        stderr(&out)
    );

    let graded = grade(image, &["/old.bin"]);
    assert_eq!(
        graded.sum("/old.bin"),
        sha256_hex(&old),
        "the old file changed when its replacement ran out of space"
    );
    assert!(
        graded.staged().is_empty(),
        "staged names left: {:?}",
        graded.root
    );
}

/// Whether `image` holds a staged file of exactly `len` bytes and a clean
/// log: the moment after `persist` (the volume released clean) and before
/// `publish` (the rename). Read through a fresh read-only open, which never
/// changes the image.
fn persisted_not_published(image: &str, len: u64) -> bool {
    let listing = tool("fs.xfs").args([image, "ls", "/"]).output();
    let dirty = tool("fs.xfs")
        .args([image, "get", "dirty", "--text"])
        .output();
    let (Ok(listing), Ok(dirty)) = (listing, dirty) else {
        return false;
    };
    let listing = stdout(&listing);
    String::from_utf8_lossy(&dirty.stdout).trim() == "false"
        && listing.contains(".fs-xfs-import-")
        && listing.contains(&format!("\"size\": {len},"))
}

#[test]
fn an_import_killed_between_persist_and_publish_leaves_the_old_file_and_a_clean_volume() {
    let base = copy(&fixture("xfscli-v5.img"), "kill-base");
    let old = pattern(70_000, 31);
    let old_path = source("kill-old", &old);
    ok(tool("fs.xfs").args([
        base.path().to_str().unwrap(),
        "import",
        old_path.to_str().unwrap(),
        "/victim.bin",
    ]));
    let new = pattern(4 << 20, 32);
    let victim = copy(base.path(), "kill");
    let image = victim.path().to_str().unwrap();

    // THE IMPORT STOPS BY ITSELF BETWEEN PERSIST AND PUBLISH. It opens its target by
    // name three times: to stage, to read back for --verify, and to publish. Once it has
    // staged, the name is made a pipe, so the read-back waits for a writer and nothing
    // after the swap can reach the volume. No moment has to be caught.
    let names = std::env::temp_dir().join(format!("fs-xfs-kill-{}", std::process::id()));
    std::fs::create_dir(&names).expect("a folder for the target's name");
    let (target, pipe) = (names.join("target.img"), names.join("pipe"));
    std::os::unix::fs::symlink(victim.path(), &target).expect("name the volume");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.expect("mkfifo").success());
    let mut child = tool("fs.xfs")
        .args([
            target.to_str().unwrap(),
            "import",
            "--replace",
            "--verify",
            "-",
            "/victim.bin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fs.xfs import");
    // Staging comes before the first read, and a pipe holds far less than this, so the
    // import has staged when the write returns. It cannot persist before the last byte.
    let mut stdin = child.stdin.take().expect("the import's input");
    let (last, most) = new.split_last().unwrap();
    stdin.write_all(most).expect("send all but one byte");
    std::fs::rename(&pipe, &target).expect("make the target's name a pipe");
    stdin.write_all(&[*last]).expect("send the last byte");
    drop(stdin);

    // Opening the pipe to write succeeds only when the import waits to read it.
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    let reached = loop {
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(&target);
        if writer.is_ok() {
            let _ = child.kill();
            break "the read-back";
        }
        if let Some(status) = child.try_wait().expect("poll the import") {
            panic!("the import finished ({status}) before its read-back");
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break "the time limit, still running";
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = child
        .wait_with_output()
        .expect("wait for the killed import");
    std::fs::remove_dir_all(&names).expect("remove the target's name");
    assert_eq!(reached, "the read-back", "{}", stderr(&out));
    assert!(
        persisted_not_published(image, new.len() as u64),
        "at the read-back the volume must be clean and hold the whole staged file: {}",
        stderr(&out)
    );

    let graded = grade(image, &["/victim.bin"]);
    assert_eq!(
        graded.sum("/victim.bin"),
        sha256_hex(&old),
        "an import killed between persist and publish changed the old file"
    );
    assert_eq!(graded.staged().len(), 1, "staged names: {:?}", graded.root);
}

/// Send the next part of stdin while keeping control of when EOF arrives.
fn feed(child: &mut std::process::Child, pipe: &mut std::process::ChildStdin, data: &[u8]) {
    use std::io::Write;

    if let Err(error) = pipe.write_all(data) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("feeding fs.xfs: {error}");
    }
}

#[derive(Clone, Copy)]
enum Input<'a> {
    None,
    File(&'a Path),
    Buffered(&'a [u8]),
}

/// Measure regular commands from spawn and buffered writes from EOF. For
/// the buffered case the CLI only starts changing the image after EOF.
fn start_candidate(
    image: &Path,
    args: &[&str],
    input: Input<'_>,
) -> (std::process::Child, std::time::Instant) {
    let stdin = match input {
        Input::None => Stdio::null(),
        Input::File(source) => {
            Stdio::from(std::fs::File::open(source).expect("open the write source"))
        }
        Input::Buffered(_) => Stdio::piped(),
    };
    let started = std::time::Instant::now();
    let mut child = unsynced_tool()
        .arg(image)
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fs.xfs");
    if let Input::Buffered(data) = input {
        let mut pipe = child.stdin.take().expect("piped fs.xfs stdin");
        feed(&mut child, &mut pipe, data);
        let eof = std::time::Instant::now();
        drop(pipe);
        (child, eof)
    } else {
        (child, started)
    }
}

/// The fastest of three intact runs sets the kill window. The first can
/// read its source cold and overstate the time available on later attempts.
fn uninterrupted(base: &Path, tag: &str, args: &[&str], input: Input<'_>) -> Duration {
    (0..3)
        .map(|run| {
            let volume = copy(base, &format!("{tag}-timed-{run}"));
            let (child, started) = start_candidate(volume.path(), args, input);
            let out = child.wait_with_output().expect("wait for fs.xfs");
            assert!(out.status.success(), "{tag} timing run: {}", stderr(&out));
            started.elapsed()
        })
        .min()
        .expect("three timed runs")
}

/// Keep the unreplayed image if the independent kernel or repair check fails.
fn grade_kill(victim: &Path, tag: &str, attempt: usize, digests: &[&str]) -> Graded {
    match std::panic::catch_unwind(|| grade(victim.to_str().unwrap(), digests)) {
        Ok(graded) => graded,
        Err(panic) => {
            let evidence = scratch::dir(SUITE)
                .join(format!("{}-{tag}-{attempt}-failed.img", std::process::id()));
            scratch::sparse_copy(victim, &evidence)
                .expect("keep the image that failed kernel replay");
            eprintln!(
                "{tag} attempt {attempt}: kept failed image at {}",
                evidence.display()
            );
            std::panic::resume_unwind(panic);
        }
    }
}

/// SIGKILL `fs.xfs <copy> <args>` at `attempts` seeded moments, have the
/// kernel replay, unmount and `xfs_repair -n` each copy,
/// and hand each graded copy to `check`. A copy that fails is kept, with
/// the guest's output in the panic.
fn kill_loop(
    base: &Path,
    tag: &str,
    args: &[&str],
    input: Input<'_>,
    attempts: usize,
    digests: &[&str],
    check: impl Fn(usize, &Graded),
) {
    let mut window = KillWindow::new(uninterrupted(base, tag, args, input));
    let timed_ms = window.millis();
    let mut seed = u64::from(std::process::id()) ^ 0x581;
    let mut killed = 0;
    for attempt in 0..attempts {
        let victim = copy(base, &format!("{tag}-{attempt}"));
        let (mut child, started) = start_candidate(victim.path(), args, input);
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        std::thread::sleep(window.delay(seed));
        let (status, was_killed) = match child.try_wait().expect("poll fs.xfs") {
            Some(status) => {
                window.finished_within(started.elapsed());
                (status, false)
            }
            None => {
                child.kill().expect("SIGKILL the in-flight fs.xfs");
                killed += 1;
                (child.wait().expect("wait for the killed fs.xfs"), true)
            }
        };
        assert!(
            was_killed || status.success(),
            "{tag} attempt {attempt}: fs.xfs exited unexpectedly before the kill: {status}"
        );
        // The kernel replays the image after each kill, unmounts it, and
        // xfs_repair -n checks every superblock and allocation counter.
        let graded = grade_kill(victim.path(), tag, attempt, digests);
        check(attempt, &graded);
    }
    eprintln!("{tag}: graded {attempts} images, including {killed} SIGKILLs");
    assert!(
        killed >= attempts / 2,
        "{tag}: only {killed}/{attempts} runs were still going at the kill point \
         (window {timed_ms} ms when timed, {} ms at the end)",
        window.millis()
    );
}

fn wait_for_staged_size(
    child: &mut std::process::Child,
    image: &Path,
    staged: &str,
    size: u64,
) -> bool {
    use fs_core::FileDevice;
    use fs_xfs::Filesystem;
    use std::sync::Arc;

    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    loop {
        let visible = FileDevice::open(image)
            .map(Arc::new)
            .ok()
            .and_then(|dev| Filesystem::mount(dev).ok())
            .is_some_and(|fs| fs.open(staged).is_ok_and(|file| file.len() == size));
        if visible {
            return true;
        }
        if child.try_wait().expect("poll full-size import").is_some()
            || std::time::Instant::now() >= deadline
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Send each 32 MiB gather separately so a pipe read cannot carry bytes
/// from the next gather across the threshold. Withhold EOF, and kill after
/// the third gather is journalled and before persist can release the volume.
fn kill_after_third_gather(base: &Path, data: &[u8], old_sum: &str, attempts: usize) {
    let tag = "full-import-gather";
    let new_sum = sha256_hex(data);
    for attempt in 0..attempts {
        let victim = copy(base, &format!("{tag}-{attempt}"));
        let mut child = unsynced_tool()
            .arg(victim.path())
            .args(["import", "--replace", "--verify", "-", "/victim.bin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn full-size fs.xfs import");
        let staged = format!("/.fs-xfs-import-{}-1.partial", child.id());
        let mut pipe = child.stdin.take().expect("piped full-size import stdin");
        let mut chunks = data.chunks_exact(32 << 20);
        assert!(chunks.remainder().is_empty());
        assert_eq!(chunks.len(), 3);
        let mut seen = 0;
        for chunk in &mut chunks {
            feed(&mut child, &mut pipe, chunk);
            let size = (seen + chunk.len()) as u64;
            if !wait_for_staged_size(&mut child, victim.path(), &staged, size) {
                break;
            }
            seen += chunk.len();
        }
        let killed = child.kill();
        let out = child.wait_with_output().expect("wait for full-size import");
        drop(pipe);
        assert_eq!(
            seen,
            data.len(),
            "{tag} attempt {attempt}: staged bytes before timeout or exit: {}",
            stderr(&out)
        );
        killed.expect("kill the import while EOF is withheld");
        assert!(
            out.status.code().is_none(),
            "{tag} attempt {attempt}: {}",
            out.status
        );
        let graded = grade_kill(victim.path(), tag, attempt, &["/victim.bin", &staged]);
        assert_eq!(
            graded.sum("/victim.bin"),
            old_sum,
            "{tag} attempt {attempt}"
        );
        assert_eq!(graded.sum(&staged), new_sum, "{tag} attempt {attempt}");
    }
}

#[test]
fn arbitrary_kills_during_import_leave_a_replayable_volume() {
    const ATTEMPTS: usize = 200;
    const FULL_ATTEMPTS: usize = 12;
    let base = copy(&fixture("xfscli-v5.img"), "arbitrary-kill-base");
    let old = pattern(70_000, 41);
    let old_path = source("arbitrary-kill-old", &old);
    ok(tool("fs.xfs").args([
        base.path().to_str().unwrap(),
        "import",
        old_path.to_str().unwrap(),
        "/victim.bin",
    ]));
    // Import gathers 32 MiB at a time. Two full gathers and a 17 MiB
    // tail still give three journalled writes before clean release,
    // verification and publish. The fixture's groups hold 80 MiB each,
    // so the allocation still spans groups.
    let (new_path, new_sum) = {
        let new = pattern(81 << 20, 42);
        (source("arbitrary-kill-new", &new), sha256_hex(&new))
    };
    let old_sum = sha256_hex(&old);
    let old_seen = std::cell::Cell::new(0usize);
    let new_seen = std::cell::Cell::new(0usize);
    let args = [
        "import",
        "--replace",
        "--verify",
        new_path.to_str().unwrap(),
        "/victim.bin",
    ];
    kill_loop(
        base.path(),
        "arbitrary-kill",
        &args,
        Input::None,
        ATTEMPTS - FULL_ATTEMPTS,
        &["/victim.bin"],
        |attempt, graded| {
            let actual = graded.sum("/victim.bin");
            assert!(
                actual == old_sum || actual == new_sum,
                "attempt {attempt}: the kernel read a partial replacement, digest {actual}"
            );
            if actual == old_sum {
                old_seen.set(old_seen.get() + 1);
            } else {
                new_seen.set(new_seen.get() + 1);
            }
        },
    );
    // BOTH SIDES OF PUBLISH, SEEN. Accepting either digest proves nothing
    // if every kill landed on one side of it; without flushes the steps
    // around commit and publish are shorter, so this says how the kills
    // fell and requires at least one of each.
    eprintln!(
        "arbitrary-kill: the kernel read the old file {} times and the new one {} times",
        old_seen.get(),
        new_seen.get()
    );
    assert!(
        old_seen.get() > 0 && new_seen.get() > 0,
        "arbitrary-kill: no attempt left the {} file",
        if old_seen.get() == 0 { "old" } else { "new" }
    );
    let full = pattern(96 << 20, 42);
    kill_after_third_gather(base.path(), &full, &old_sum, FULL_ATTEMPTS);
}

#[test]
fn arbitrary_kills_during_write_leave_a_replayable_volume() {
    const ATTEMPTS: usize = 100;
    const FULL_ATTEMPTS: usize = 6;
    let fixture = fixture("xfscli-v5.img");
    let local_base = scratch::guest_replay_root().map(|_| copy(&fixture, "arbitrary-write-base"));
    let base = local_base
        .as_ref()
        .map_or(fixture, |image| image.path().to_path_buf());
    // The CLI reads all of stdin before writing the file in one operation.
    // 16 MiB still exercises that same data write and journal checkpoint.
    let data_path = source("arbitrary-write", &pattern(16 << 20, 43));
    // `fs.xfs write` is not atomic: a kill may leave no file, an empty one
    // or one partly written. What is checked is the volume, not the file.
    let args = ["write", "/written.bin"];
    kill_loop(
        &base,
        "arbitrary-write",
        &args,
        Input::File(&data_path),
        ATTEMPTS - FULL_ATTEMPTS,
        &[],
        |_, _| {},
    );
    let full = pattern(64 << 20, 43);
    kill_loop(
        &base,
        "full-write",
        &args,
        Input::Buffered(&full),
        FULL_ATTEMPTS,
        &[],
        |_, _| {},
    );
}

#[test]
fn import_preserving_links_and_times_is_what_the_kernel_reads() {
    let volume = copy(&fixture("xfscli-v5.img"), "links");
    let image = volume.path().to_str().unwrap();
    let tree = scratch::dir(SUITE).join(format!("{}-links", std::process::id()));
    let _ = std::fs::remove_dir_all(&tree);
    std::fs::create_dir_all(tree.join("d")).unwrap();
    std::fs::write(tree.join("f1"), b"data\n").unwrap();
    std::fs::hard_link(tree.join("f1"), tree.join("d/f2")).unwrap();
    std::fs::hard_link(tree.join("f1"), tree.join("f3")).unwrap();
    symlink("f1", &tree.join("rel"));
    symlink("/abs/target", &tree.join("abs"));
    for path in ["f1", "d"] {
        // touch -t reads local time; UTC pins the expected epoch on every host.
        ok(std::process::Command::new("touch").env("TZ", "UTC").args([
            "-t",
            "202001020304.05",
            tree.join(path).to_str().unwrap(),
        ]));
    }
    let out = ok(tool("fs.xfs").args([
        image,
        "import",
        "--recursive",
        "--preserve=times,links",
        tree.to_str().unwrap(),
        "/t",
    ]));
    assert_eq!(json_field(&stdout(&out), "failed"), "0", "{}", stdout(&out));
    assert_eq!(
        json_field(&stdout(&out), "refused"),
        "0",
        "{}",
        stdout(&out)
    );

    let out = kernel_run(&format!(
        r#"
        {in_memory}
        cp --sparse=always {image} "$work/image"
        mkdir "$work/m"
        mount -o loop,nouuid "$work/image" "$work/m" && echo MOUNT_OK
        for f in t/f1 t/d/f2 t/f3; do echo "LINKS $(stat -c '%h' "$work/m/$f") $(stat -c '%i' "$work/m/$f")"; done
        echo "REL $(readlink "$work/m/t/rel")"
        echo "ABS $(readlink "$work/m/t/abs")"
        for f in t/f1 t/d; do echo "TIMES $(stat -c '%Y %X' "$work/m/$f")"; done
        umount "$work/m" || echo UMOUNT_FAILED
        {repair}
        echo DONE
        "#,
        in_memory = GUEST_WORK_IN_MEMORY,
        image = guest_quote(image),
        repair = repair::script("\"$work/image\""),
    ));
    assert!(
        out.contains("MOUNT_OK"),
        "the kernel would not mount it:\n{out}"
    );
    assert!(!out.contains("UMOUNT_FAILED"), "{out}");
    repair::assert_agreed(&out, "the volume import --preserve=times,links left");
    let links: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("LINKS "))
        .collect();
    assert_eq!(links.len(), 3, "{out}");
    let inode = |l: &str| l.split(' ').nth(1).unwrap().to_string();
    assert!(
        links.iter().all(|l| l.starts_with("3 "))
            && links.iter().all(|l| inode(l) == inode(links[0])),
        "the three names are not one inode of link count 3: {links:?}"
    );
    assert!(out.lines().any(|l| l == "REL f1"), "{out}");
    assert!(out.lines().any(|l| l == "ABS /abs/target"), "{out}");
    let times: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("TIMES "))
        .collect();
    assert_eq!(times, ["1577934245 1577934245"; 2], "{out}");
    let _ = std::fs::remove_dir_all(&tree);
}

/// A symbolic link on the host. Windows needs a privilege (or developer
/// mode) for one, and this suite runs where the Linux guest does.
fn symlink(target: &str, link: &std::path::Path) {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(target, link);
    made.unwrap_or_else(|e| panic!("symlink {} -> {target}: {e}", link.display()));
}
