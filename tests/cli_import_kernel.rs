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
//!   A full-size write is killed where the kernel holds it, not at a moment.
//!
//! EVERY GUEST STEP WORKS ON A COPY ON THE GUEST'S OWN DISK, for the
//! reason `cli_write_kernel.rs` gives: a loop mount of a file on the
//! shared folder mixes the guest's page cache with the host's view of it.

use crate::cli_support;
use crate::common;
#[cfg(target_os = "linux")]
use crate::common::held_writer;
use crate::common::kill_window;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use cli_support::*;
#[cfg(target_os = "linux")]
use common::oracle;
use common::{fixture, guest_quote, kernel_run, repair, scratch};
use kill_window::KillWindow;

const SUITE: &str = "cli_import_kernel";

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
        sync; echo 3 > /proc/sys/vm/drop_caches
        work=$(mktemp -d)
        trap 'mountpoint -q "$work/m" && umount "$work/m"; rm -rf "$work"' EXIT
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
    scratch::Volume::copy_of(SUITE, base, &format!("{}-{tag}.img", std::process::id()))
}

fn copy_for_kill_loop(base: &Path, tag: &str) -> scratch::Volume {
    #[cfg(target_os = "linux")]
    {
        let name = format!("{}-{tag}.img", std::process::id());
        // Each attempt still has its own writable image. On filesystems
        // with reflinks, the copies share the fixture's untouched extents.
        let volume = scratch::Volume::empty(SUITE, &name, 0);
        let cloned = std::process::Command::new("cp")
            .args(["--reflink=always", "--"])
            .arg(base)
            .arg(volume.path())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if cloned {
            return volume;
        }
    }
    copy(base, tag)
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
#[cfg(target_os = "linux")]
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

/// Whether a thread of process `pid` waits in an open of `path` for reading alone.
///
/// The read-back opens its target that way, and a pipe makes it wait. `publish` opens it
/// to read and write, which never waits on a pipe, so the two cannot be taken for each
/// other.
#[cfg(target_os = "linux")]
fn waits_to_read(pid: u32, path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    #[cfg(target_arch = "x86_64")]
    const OPENAT: &str = "257";
    #[cfg(not(target_arch = "x86_64"))]
    const OPENAT: &str = "56";
    const O_ACCMODE: u64 = 3;
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    tasks.filter_map(Result::ok).any(|task| {
        // The call's number, then its arguments: the folder, the name, the flags.
        let Ok(call) = std::fs::read_to_string(task.path().join("syscall")) else {
            return false;
        };
        let words: Vec<&str> = call.split_whitespace().collect();
        let number = |at: usize| {
            let word = words.get(at)?.strip_prefix("0x")?;
            u64::from_str_radix(word, 16).ok()
        };
        let (Some(name), Some(flags)) = (number(2), number(3)) else {
            return false;
        };
        let want = path.as_os_str().as_bytes();
        let mut got = vec![0; want.len() + 1];
        words[0] == OPENAT
            && flags & O_ACCMODE == 0
            && std::fs::File::open(task.path().join("mem"))
                .and_then(|mem| mem.read_exact_at(&mut got, name))
                .is_ok()
            && got[..want.len()] == *want
            && got[want.len()] == 0
    })
}

/// A folder that goes with its owner, however the test ends.
#[cfg(target_os = "linux")]
struct Folder(PathBuf);

#[cfg(target_os = "linux")]
impl Folder {
    fn new(name: &str) -> Folder {
        let name = format!("fs-xfs-kill-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).expect("a folder for the test");
        Folder(path)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A process that is killed and waited for, however the test ends.
#[cfg(target_os = "linux")]
struct Running(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Import `new` over `/victim.bin` of `volume`, and kill it between persist and publish.
///
/// THE IMPORT STOPS BY ITSELF THERE. It opens its target by name three times: to stage,
/// to read back for --verify, and to publish. Once it has staged, the name is made a
/// pipe, so the read-back waits for a writer and nothing after the swap can reach the
/// volume. No moment has to be caught.
#[cfg(target_os = "linux")]
fn kill_between_persist_and_publish(volume: &Path, new: Vec<u8>) {
    use std::io::{Read, Write};
    use std::os::unix::process::ExitStatusExt;
    const SIGKILL: i32 = 9;
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    let names = Folder::new(&new.len().to_string());
    let (target, pipe) = (names.0.join("target.img"), names.0.join("pipe"));
    std::os::unix::fs::symlink(volume, &target).expect("name the volume");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.expect("mkfifo").success());
    let child = tool("fs.xfs")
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
    let mut running = Running(child);
    let child = &mut running.0;

    // Staging comes before the first read, and a pipe holds far less than `new`, so the
    // import has staged when all but the last byte is sent. It cannot persist before
    // that byte. Sent by a thread, so that an import that stops reading is noticed.
    let mut stdin = child.stdin.take().expect("the import's input");
    let (sent, all_but_one) = std::sync::mpsc::channel();
    let (go, last_byte) = std::sync::mpsc::channel();
    let sender = std::thread::spawn(move || -> std::io::Result<()> {
        let (last, most) = new.split_last().expect("something to import");
        stdin.write_all(most)?;
        let _ = sent.send(());
        match last_byte.recv() {
            Ok(()) => stdin.write_all(&[*last]),
            Err(_) => Ok(()),
        }
    });
    // Read as it comes: a full pipe would stop the import.
    let mut stderr = child.stderr.take().expect("the import's messages");
    let messages = std::thread::spawn(move || {
        let mut said = Vec::new();
        let read = stderr.read_to_end(&mut said);
        (read, String::from_utf8_lossy(&said).into_owned())
    });
    let mut swapped = false;
    let stopped = loop {
        if child.try_wait().expect("poll the import").is_some() {
            break "it finished before its read-back";
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break "it was still running at the time limit";
        }
        if !swapped && all_but_one.try_recv().is_ok() {
            std::fs::rename(&pipe, &target).expect("make the target's name a pipe");
            go.send(()).expect("let the last byte go");
            swapped = true;
        }
        if swapped && waits_to_read(child.id(), &target) {
            child.kill().expect("kill the waiting import");
            break "";
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(go);
    let status = child.wait().expect("wait for the import");
    let said = messages.join().expect("the thread that reads the messages");
    let input = sender.join().expect("the thread that sends the input");
    assert!(
        stopped.is_empty() && status.signal() == Some(SIGKILL),
        "the import was not killed in its read-back; {stopped} ({status}): {said:?} (input: {input:?})"
    );
}

/// Linux only: elsewhere nothing here tells the read-back's open from another one and
/// leaves it waiting.
#[cfg(target_os = "linux")]
#[test]
fn an_import_killed_between_persist_and_publish_leaves_the_old_file_and_a_clean_volume() {
    let base = copy(&fixture("xfscli-v5.img"), "kill-base");
    let old = pattern(70_000, 31);
    let inputs = Folder::new("inputs");
    let old_path = inputs.0.join("old");
    std::fs::write(&old_path, &old).expect("write the old file");
    ok(tool("fs.xfs").args([
        base.path().to_str().unwrap(),
        "import",
        old_path.to_str().unwrap(),
        "/victim.bin",
    ]));
    // One piece of what the import gathers, and five of them across allocation groups.
    for len in [4 << 20, 160 << 20] {
        let victim = copy(base.path(), &format!("kill-{len}"));
        kill_between_persist_and_publish(victim.path(), pattern(len, 32));
        let image = victim.path().to_str().unwrap();
        // The log as it was left, before fs.xfs or a mount touches the image, and not in
        // this crate's words: "CLEAN" only when it ends in an unmount record.
        let log = oracle("xfs_logprint").args(["-t", image]).output();
        assert!(
            log.stdout.contains("state: <CLEAN>"),
            "{len}: xfs_logprint does not call the log clean:\n{}",
            log.stdout
        );
        assert!(
            persisted_not_published(image, len as u64),
            "{len}: at the read-back the volume must be clean and hold the whole staged file"
        );
        let graded = grade(image, &["/victim.bin"]);
        assert_eq!(
            graded.sum("/victim.bin"),
            sha256_hex(&old),
            "{len}: an import killed between persist and publish changed the old file"
        );
        assert_eq!(
            graded.staged().len(),
            1,
            "{len}: staged names: {:?}",
            graded.root
        );
    }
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
    // Linux kills a buffered write where it is held, with no timed window.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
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
    let mut child = tool("fs.xfs")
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
            let volume = copy_for_kill_loop(base, &format!("{tag}-timed-{run}"));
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
        let victim = copy_for_kill_loop(base, &format!("{tag}-{attempt}"));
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

/// A `fs.xfs write` of `data` from standard input, held at each of its calls on `image`.
///
/// The CLI writes nothing before the end of its input, so it is held before that end is
/// sent and misses no call. Its messages come back through the pipe.
#[cfg(target_os = "linux")]
fn held_write(
    image: &Path,
    args: &[&str],
    data: &[u8],
) -> (held_writer::HeldWriter, std::process::ChildStderr) {
    let mut child = tool("fs.xfs")
        .arg(image)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fs.xfs");
    let mut pipe = child.stdin.take().expect("piped fs.xfs stdin");
    let messages = child.stderr.take().expect("piped fs.xfs stderr");
    feed(&mut child, &mut pipe, data);
    let held = held_writer::HeldWriter::new(child, image);
    drop(pipe);
    (held, messages)
}

/// Whether `image` holds the first `part` bytes of `data` at `at`, and after them what
/// `base` has there: a write that was torn at `part`.
#[cfg(target_os = "linux")]
fn torn_at(image: &Path, base: &Path, at: u64, data: &[u8], part: u64) -> bool {
    use std::os::unix::fs::FileExt;

    let image = std::fs::File::open(image).expect("open the killed image");
    let base = std::fs::File::open(base).expect("open the base image");
    let part = part as usize;
    let (mut got, mut old) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    let mut lost = false;
    for (n, want) in data.chunks(1 << 16).enumerate() {
        let (got, old) = (&mut got[..want.len()], &mut old[..want.len()]);
        let start = n << 16;
        image
            .read_exact_at(got, at + start as u64)
            .expect("read the killed image");
        base.read_exact_at(old, at + start as u64)
            .expect("read the base image");
        let here = part.saturating_sub(start).min(want.len());
        if got[..here] != want[..here] || got[here..] != old[here..] {
            return false;
        }
        lost |= got[here..] != want[here..];
    }
    lost
}

/// SIGKILL `fs.xfs <copy> <args>`, fed `data`, where it is held: after part of its data
/// write and at the start of other writes and flushes. One run that is left alone first
/// says which calls there are.
#[cfg(target_os = "linux")]
fn kill_held_writes(base: &Path, tag: &str, args: &[&str], data: &[u8], attempts: usize) {
    use std::io::Read;

    let mut calls = Vec::new();
    {
        let volume = copy_for_kill_loop(base, &format!("{tag}-whole"));
        let (mut held, mut messages) = held_write(volume.path(), args, data);
        while let Some(call) = held.next_call() {
            calls.push(call);
            held.go_on();
        }
        let mut said = String::new();
        let _ = messages.read_to_string(&mut said);
        assert!(
            held.status().is_some_and(|status| status.success()),
            "{tag} whole run: {said}"
        );
    }
    // The bytes go out as successive writes that tile the whole of it, and the writer
    // was followed through all of them. NOT ONE CALL: the CLI writes as it reads its
    // input, so the pipe's 64 KiB at a time. A kill inside one of those still tears
    // the data at a byte the filesystem has not written yet.
    let run = held_writer::data_run(&calls, data.len() as u64).unwrap_or_else(|| {
        panic!("{tag}: the calls seen hold no write of all the data: {calls:?}")
    });
    // Where the data starts on the image. A kill point is a call of the run and the
    // bytes of that call written, so the tear is that far past the run's start.
    let data_at = calls[run.start].at;
    let seed = u64::from(std::process::id()) ^ 0x581;
    let points = held_writer::kill_points(&calls, run, attempts, seed);
    let mut killed = 0;
    let (mut cut, mut torn) = (0, 0);
    for (attempt, (number, part)) in points.into_iter().enumerate() {
        let victim = copy_for_kill_loop(base, &format!("{tag}-{attempt}"));
        let (mut held, mut messages) = held_write(victim.path(), args, data);
        for (n, expected) in calls.iter().enumerate().take(number + 1) {
            let Some(call) = held.next_call() else {
                break;
            };
            assert_eq!(call, *expected, "{tag} attempt {attempt}: call {n}");
            if n < number {
                held.go_on();
            } else if part > 0 {
                held.cut_short(call, part);
            }
        }
        let was_killed = held.kill();
        killed += usize::from(was_killed);
        let mut said = String::new();
        let _ = messages.read_to_string(&mut said);
        let status = held.status().expect("the writer ended");
        assert!(
            was_killed || status.success(),
            "{tag} attempt {attempt}: fs.xfs exited unexpectedly before the kill: {status}: {said}"
        );
        if part > 0 {
            cut += 1;
            let written = calls[number].at - data_at + part;
            torn += usize::from(torn_at(victim.path(), base, data_at, data, written));
        }
        grade_kill(victim.path(), tag, attempt, &[]);
    }
    eprintln!(
        "{tag}: graded {attempts} images, including {killed} SIGKILLs, {torn} of them \
         with the data write torn"
    );
    // The writer waits for its kill, so a single one that misses is a fault of this test.
    assert_eq!(
        killed,
        attempts,
        "{tag}: only {killed}/{attempts} runs were still going at the kill point ({} calls)",
        calls.len()
    );
    assert!(
        cut > 0 && torn == cut,
        "{tag}: only {torn}/{cut} kills inside the data write left it torn"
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
        let victim = copy_for_kill_loop(base, &format!("{tag}-{attempt}"));
        let mut child = tool("fs.xfs")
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
        },
    );
    let full = pattern(96 << 20, 42);
    kill_after_third_gather(base.path(), &full, &old_sum, FULL_ATTEMPTS);
}

#[test]
fn arbitrary_kills_during_write_leave_a_replayable_volume() {
    const ATTEMPTS: usize = 100;
    const FULL_ATTEMPTS: usize = 6;
    let base = fixture("xfscli-v5.img");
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
    #[cfg(target_os = "linux")]
    kill_held_writes(&base, "full-write", &args, &full, FULL_ATTEMPTS);
    #[cfg(not(target_os = "linux"))]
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
    std::os::unix::fs::symlink("f1", tree.join("rel")).unwrap();
    std::os::unix::fs::symlink("/abs/target", tree.join("abs")).unwrap();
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
        sync; echo 3 > /proc/sys/vm/drop_caches
        work=$(mktemp -d)
        trap 'mountpoint -q "$work/m" && umount "$work/m"; rm -rf "$work"' EXIT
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
