//! A writer is held at its own calls on an image, and a kill there always lands.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;

use crate::common::held_writer::{data_run, kill_points, Call, HeldWriter};

const BLOCK: usize = 1 << 20;
const BLOCKS: usize = 4;

struct Image(PathBuf);

impl Image {
    fn new(tag: &str) -> Image {
        let name = format!("fs-xfs-held-{}-{tag}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, vec![0; BLOCK * BLOCKS]).expect("make an image");
        Image(path)
    }
    fn written(&self) -> usize {
        let image = std::fs::File::open(&self.0).expect("open the image");
        let bytes = std::io::BufReader::new(image).bytes();
        bytes
            .map(|b| b.expect("read the image"))
            .filter(|b| *b == 7)
            .count()
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `dd` writes the image block by block and flushes it: four writes and one flush. It is
/// held before it has its first whole block.
fn writer(image: &Path) -> (HeldWriter, JoinHandle<()>) {
    let mut child = Command::new("dd")
        .arg(format!("of={}", image.display()))
        .args(["bs=1M", "iflag=fullblock", "conv=notrunc,fdatasync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("run dd");
    let mut input = child.stdin.take().expect("dd's input");
    let first = vec![7; BLOCK - 1];
    input.write_all(&first).expect("send most of one block");
    let held = HeldWriter::new(child, image);
    let sender = std::thread::spawn(move || {
        // A killed writer stops reading.
        let _ = input.write_all(&vec![7; BLOCK * BLOCKS - first.len()]);
    });
    (held, sender)
}

#[test]
fn a_writer_left_alone_makes_every_call_and_is_not_counted_as_killed() {
    let image = Image::new("alone");
    let (mut held, sender) = writer(&image.0);
    let mut calls = Vec::new();
    while let Some(call) = held.next_call() {
        calls.push((call.at, call.len));
        held.go_on();
    }
    sender.join().unwrap();
    let block = BLOCK as u64;
    assert_eq!(
        calls,
        [
            (0, block),
            (block, block),
            (2 * block, block),
            (3 * block, block),
            (0, 0)
        ]
    );
    assert!(held.status().expect("it ended").success());
    assert!(!held.kill(), "a writer that finished was counted as killed");
    assert_eq!(image.written(), BLOCK * BLOCKS);
}

#[test]
fn a_kill_at_the_start_of_a_call_lands_before_that_call_however_long_it_waits() {
    for at in 0..=BLOCKS {
        let image = Image::new(&format!("start-{at}"));
        let (mut held, sender) = writer(&image.0);
        for _ in 0..at {
            held.next_call().expect("an earlier call");
            held.go_on();
        }
        held.next_call().expect("the call to be killed at");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(held.kill());
        sender.join().unwrap();
        assert_eq!(image.written(), at * BLOCK, "killed at call {at}");
    }
}

#[test]
fn a_kill_inside_a_write_leaves_exactly_the_part_asked_for() {
    for part in [1, 4096, 500_000, BLOCK as u64 - 1] {
        let image = Image::new(&format!("inside-{part}"));
        let (mut held, sender) = writer(&image.0);
        let call = held.next_call().expect("the first write");
        held.cut_short(call, part);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(held.kill());
        sender.join().unwrap();
        assert_eq!(image.written() as u64, part);
    }
}

/// Hold a shell that waits for a line of input, send it, and follow it to its end.
fn follow(image: &Path, script: &str) {
    let mut child = Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(image)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("run sh");
    let mut input = child.stdin.take().expect("the shell's input");
    let mut held = HeldWriter::new(child, image);
    input.write_all(b"go\n").expect("send a line");
    while held.next_call().is_some() {
        held.go_on();
    }
}

#[test]
#[should_panic(expected = "the writer called ftruncate on the image")]
fn a_writing_call_that_is_not_followed_is_an_error() {
    let image = Image::new("truncated");
    follow(&image.0, "read line; exec dd of=\"$1\" bs=1 count=0 seek=9");
}

#[test]
#[should_panic(expected = "which is not followed here")]
fn a_writer_that_starts_another_process_is_an_error() {
    let image = Image::new("forked");
    follow(&image.0, "read line; (echo a; echo b) > \"$1\"; :");
}

#[test]
fn data_run_is_the_whole_data_or_nothing() {
    // The CLI writes as it reads, so the data is a run of pipe-sized writes.
    let mut calls: Vec<Call> = (0..4).map(|_| Call { at: 9, len: 512 }).collect();
    calls.extend((0..8).map(|n| Call {
        at: 2 + (n << 20),
        len: 1 << 20,
    }));
    calls.extend((0..4).map(|_| Call { at: 0, len: 0 }));
    assert_eq!(data_run(&calls, 8 << 20), Some(4..12));
    assert_eq!(
        data_run(&calls, (8 << 20) + 1),
        None,
        "one byte too many found a run"
    );
    assert_eq!(
        data_run(&calls, 64 << 20),
        None,
        "a run longer than the data is not the data"
    );

    // A gap in the middle is not a run, however the lengths add up.
    let gapped = [
        Call {
            at: 0,
            len: 1 << 20,
        },
        Call {
            at: 2 << 20,
            len: 1 << 20,
        },
        Call { at: 0, len: 0 },
    ];
    assert_eq!(data_run(&gapped, 2 << 20), None, "a gap was read as a run");

    // An overlap is not a run either.
    let overlapping = [
        Call {
            at: 0,
            len: 1 << 20,
        },
        Call {
            at: 512 << 10,
            len: 1 << 20,
        },
        Call { at: 0, len: 0 },
    ];
    assert_eq!(
        data_run(&overlapping, 2 << 20),
        None,
        "an overlap was read as a run"
    );
}

#[test]
fn kill_points_cover_the_data_write_and_the_calls_around_it() {
    // Eight writes of 8 MiB between other calls: what 64 MiB of input looks like
    // once the CLI writes as it reads, rather than in one call.
    let calls: Vec<Call> = (0..48)
        .map(|n| Call {
            at: if (2..10).contains(&n) { 0 } else { 1 << 30 },
            len: if (2..10).contains(&n) { 8 << 20 } else { 512 },
        })
        .collect();
    let data = 2..10;
    let bytes: u64 = 64 << 20;
    for seed in 0..100 {
        let points = kill_points(&calls, data.clone(), 6, seed);
        assert_eq!(points.len(), 6);
        // Three kills inside the data write, each in its third of the bytes.
        for (third, (call, mark)) in points[..3].iter().enumerate() {
            assert!((2..10).contains(call), "{points:?}");
            assert!(*mark >= 1 && *mark <= calls[*call].len, "{points:?}");
            let before: u64 = calls[2..*call].iter().map(|call| call.len).sum();
            let at = before + mark;
            assert!(
                (third as u64) * bytes / 3 <= at && at <= (third as u64 + 1) * bytes / 3,
                "kill {third} at byte {at} is outside its third: {points:?}"
            );
        }
        let others: Vec<usize> = points[3..].iter().map(|point| point.0).collect();
        assert!(others[0] < 2, "before the write: {others:?}");
        assert!(
            10 <= others[1] && others[1] < others[2] && others[2] < 48,
            "after the write: {others:?}"
        );
    }
}
