//! A writer that is held at one of its own system calls, to be killed there.
//!
//! A kill that waits a drawn time lands only while the work still runs, so it depends on
//! how fast the machine is. Here the kernel stops the writer instead (ptrace): at the
//! start of every call that changes or flushes the image, and again at its end. The
//! writer cannot run on from a stop, so a kill sent there always lands. A write can be
//! cut short at its start, so that the kill at its end leaves it part done on every
//! filesystem: some finish a write whatever signal comes.

use std::cmp::Ordering;
use std::ffi::c_void;
use std::ops::Range;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

extern "C" {
    fn ptrace(request: u32, ...) -> std::ffi::c_long;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

const PTRACE_SYSCALL: u32 = 24;
const PTRACE_GETREGSET: u32 = 0x4204;
const PTRACE_SETREGSET: u32 = 0x4205;
const PTRACE_SEIZE: u32 = 0x4206;
const PTRACE_INTERRUPT: u32 = 0x4207;
const PTRACE_GET_SYSCALL_INFO: u32 = 0x420e;
const PTRACE_O_TRACESYSGOOD: usize = 1;
const PTRACE_O_EXITKILL: usize = 1 << 20;
const WNOHANG: i32 = 1;
/// __WALL: wait for the process whatever made it.
const WALL: i32 = 0x4000_0000;
const SYSCALL_STOP: i32 = 5 | 0x80;

/// The general registers (NT_PRSTATUS), at most this many on either machine.
const NT_PRSTATUS: usize = 1;
const REGISTERS: usize = 34;

#[cfg(target_arch = "x86_64")]
mod nr {
    /// rdx in user_regs_struct: a call's third argument.
    pub const LENGTH: usize = 12;
    pub const WRITE: u64 = 1;
    pub const PWRITE64: u64 = 18;
    pub const FSYNC: u64 = 74;
    pub const FDATASYNC: u64 = 75;
    pub const MMAP: u64 = 9;
    /// Another process or thread, or calls that name no file: never followed here.
    pub const NEVER: &[(u64, &str)] = &[
        (56, "clone"),
        (57, "fork"),
        (58, "vfork"),
        (435, "clone3"),
        (76, "truncate"),
        (162, "sync"),
        (209, "io_submit"),
        (425, "io_uring_setup"),
    ];
    /// Calls that change or flush the file in one argument.
    pub const UNLISTED: &[(u64, usize, &str)] = &[
        (16, 0, "ioctl"),
        (20, 0, "writev"),
        (40, 0, "sendfile"),
        (77, 0, "ftruncate"),
        (275, 2, "splice"),
        (277, 0, "sync_file_range"),
        (285, 0, "fallocate"),
        (296, 0, "pwritev"),
        (306, 0, "syncfs"),
        (326, 2, "copy_file_range"),
        (328, 0, "pwritev2"),
    ];
}
#[cfg(target_arch = "aarch64")]
mod nr {
    /// x2 in user_pt_regs: a call's third argument.
    pub const LENGTH: usize = 2;
    pub const WRITE: u64 = 64;
    pub const PWRITE64: u64 = 68;
    pub const FSYNC: u64 = 82;
    pub const FDATASYNC: u64 = 83;
    pub const MMAP: u64 = 222;
    /// Another process or thread, or calls that name no file: never followed here.
    pub const NEVER: &[(u64, &str)] = &[
        (220, "clone"),
        (435, "clone3"),
        (45, "truncate"),
        (81, "sync"),
        (2, "io_submit"),
        (425, "io_uring_setup"),
    ];
    /// Calls that change or flush the file in one argument.
    pub const UNLISTED: &[(u64, usize, &str)] = &[
        (29, 0, "ioctl"),
        (46, 0, "ftruncate"),
        (47, 0, "fallocate"),
        (66, 0, "writev"),
        (70, 0, "pwritev"),
        (71, 0, "sendfile"),
        (76, 2, "splice"),
        (84, 0, "sync_file_range"),
        (267, 0, "syncfs"),
        (285, 2, "copy_file_range"),
        (287, 0, "pwritev2"),
    ];
}

/// struct iovec.
#[repr(C)]
struct Buffer {
    base: *mut c_void,
    len: usize,
}

/// A call on the image the writer is held at the start of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    /// Where in the image it writes, and how much: nothing for a flush.
    pub at: u64,
    pub len: u64,
}

/// What stopped the writer, or that it ended.
enum Stop {
    Entry(u64, [u64; 6]),
    Exit(u64),
    Other(usize),
    Ended,
}

/// A child whose calls are stopped. It is killed and waited for, however the test ends,
/// and it dies with the thread that holds it.
pub struct HeldWriter {
    child: Child,
    image: PathBuf,
    deadline: Instant,
    ended: Option<ExitStatus>,
}

impl HeldWriter {
    /// Take hold of `child`, which must not have begun to change `image`: it still waits
    /// for the end of its input. Only the thread that calls this can use the result.
    pub fn new(child: Child, image: &Path) -> Self {
        let mut held = HeldWriter {
            child,
            image: std::fs::canonicalize(image).expect("the image's full name"),
            deadline: Instant::now() + Duration::from_secs(600),
            ended: None,
        };
        held.request(
            PTRACE_SEIZE,
            0,
            PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL,
            "take hold of the writer",
        );
        held.request(PTRACE_INTERRUPT, 0, 0, "stop the writer");
        let first = held.next_stop();
        assert!(
            matches!(first, Stop::Other(_)),
            "the writer ended before its input did"
        );
        let tasks = std::fs::read_dir(format!("/proc/{}/task", held.pid()));
        assert_eq!(
            tasks.expect("the writer's threads").count(),
            1,
            "only one thread of the writer is held"
        );
        held.resume(0);
        held
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn request(&self, request: u32, addr: usize, data: usize, what: &str) -> i64 {
        // SAFETY: the requests used here reach nothing in this process but the buffers
        // given with GET_SYSCALL_INFO, GETREGSET and SETREGSET, whose sizes go along.
        let got = unsafe {
            ptrace(
                request,
                self.pid(),
                addr as *mut c_void,
                data as *mut c_void,
            )
        } as i64;
        assert!(got >= 0, "{what}: {}", std::io::Error::last_os_error());
        got
    }

    /// Let it run to its next stop, handing it `signal` if there is one.
    fn resume(&self, signal: usize) {
        self.request(PTRACE_SYSCALL, 0, signal, "let the writer run on");
    }

    fn poll(&mut self) -> Option<Stop> {
        let mut status = 0;
        // SAFETY: `status` outlives the call.
        let got = unsafe { waitpid(self.pid(), &mut status, WNOHANG | WALL) };
        if got == 0 {
            return None;
        }
        assert!(got > 0, "waitpid: {}", std::io::Error::last_os_error());
        if status & 0xff != 0x7f {
            self.ended = Some(ExitStatus::from_raw(status));
            return Some(Stop::Ended);
        }
        let signal = (status >> 8) & 0xff;
        if signal != SYSCALL_STOP {
            // A stop that is not a signal's carries an event number above it.
            let deliver = if status >> 16 == 0 {
                signal as usize
            } else {
                0
            };
            return Some(Stop::Other(deliver));
        }
        // struct ptrace_syscall_info: op, arch, two pointers, then the call and its
        // arguments. The first byte is 1 at the start of a call and 2 at its end.
        let mut info = [0u64; 11];
        let room = std::mem::size_of_val(&info);
        let buffer = info.as_mut_ptr() as usize;
        self.request(PTRACE_GET_SYSCALL_INFO, room, buffer, "ask which call");
        Some(match info[0].to_ne_bytes()[0] {
            1 => Stop::Entry(info[3], info[4..10].try_into().unwrap()),
            _ => Stop::Exit(info[3]),
        })
    }

    fn next_stop(&mut self) -> Stop {
        loop {
            if let Some(stop) = self.poll() {
                return stop;
            }
            assert!(Instant::now() < self.deadline, "the writer does not end");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// The call at its start, when it is one that changes or flushes the image.
    fn on_image(&self, number: u64, args: &[u64; 6]) -> Option<Call> {
        let proc = format!("/proc/{}", self.pid());
        let is_image = |arg: usize| {
            let file = std::fs::read_link(format!("{proc}/fd/{}", args[arg] as u32));
            file.is_ok_and(|file| file == self.image)
        };
        if let Some((_, name)) = nr::NEVER.iter().find(|n| n.0 == number) {
            panic!("the writer called {name}, which is not followed here");
        }
        if let Some((_, _, name)) = nr::UNLISTED.iter().find(|n| n.0 == number && is_image(n.1)) {
            panic!("the writer called {name} on the image, which is not followed here");
        }
        // PROT_WRITE, and not MAP_PRIVATE.
        assert!(
            !(number == nr::MMAP && args[2] & 2 != 0 && args[3] & 2 == 0 && is_image(4)),
            "the writer mapped the image to write to it, which is not followed here"
        );
        let listed = [nr::WRITE, nr::PWRITE64, nr::FSYNC, nr::FDATASYNC];
        if !listed.contains(&number) || !is_image(0) {
            return None;
        }
        let position = || {
            let info = std::fs::read_to_string(format!("{proc}/fdinfo/{}", args[0])).ok()?;
            info.lines()
                .find_map(|l| l.strip_prefix("pos:"))?
                .trim()
                .parse()
                .ok()
        };
        Some(match number {
            nr::WRITE => Call {
                at: position().expect("where the writer stands in the image"),
                len: args[2],
            },
            nr::PWRITE64 => Call {
                at: args[3],
                len: args[2],
            },
            _ => Call { at: 0, len: 0 },
        })
    }

    /// Run on to the start of the next call on the image, and stay there. `None` once
    /// the writer has ended.
    pub fn next_call(&mut self) -> Option<Call> {
        if self.ended.is_some() {
            return None;
        }
        loop {
            match self.next_stop() {
                Stop::Entry(number, args) => {
                    if let Some(call) = self.on_image(number, &args) {
                        return Some(call);
                    }
                    self.resume(0);
                }
                Stop::Exit(_) => self.resume(0),
                Stop::Other(signal) => self.resume(signal),
                Stop::Ended => return None,
            }
        }
    }

    /// Let the call the writer is held at begin.
    pub fn go_on(&self) {
        self.resume(0);
    }

    /// Let the write the writer is held at write its first `len` bytes and no more. The
    /// writer is then held at that write's end, before it can write the rest.
    pub fn cut_short(&mut self, call: Call, len: u64) {
        assert!(0 < len && len < call.len, "{len} of {call:?} is no part");
        let mut registers = [0u64; REGISTERS];
        let mut buffer = Buffer {
            base: registers.as_mut_ptr().cast(),
            len: std::mem::size_of_val(&registers),
        };
        let at = &mut buffer as *mut Buffer as usize;
        self.request(PTRACE_GETREGSET, NT_PRSTATUS, at, "read the registers");
        assert_eq!(registers[nr::LENGTH], call.len, "the length register");
        registers[nr::LENGTH] = len;
        // The kernel set the buffer's length to what it filled, so that much goes back.
        let mut buffer = Buffer {
            base: registers.as_mut_ptr().cast(),
            len: buffer.len,
        };
        let at = &mut buffer as *mut Buffer as usize;
        self.request(PTRACE_SETREGSET, NT_PRSTATUS, at, "set the length");
        self.go_on();
        loop {
            match self.next_stop() {
                Stop::Exit(wrote) => {
                    assert_eq!(wrote, len, "what the shortened write wrote");
                    return;
                }
                Stop::Other(signal) => self.resume(signal),
                Stop::Entry(..) | Stop::Ended => panic!("no end of the shortened write was seen"),
            }
        }
    }

    /// SIGKILL it, and whether that is what ended it.
    pub fn kill(&mut self) -> bool {
        if self.ended.is_none() {
            self.child.kill().expect("SIGKILL the held writer");
            while !matches!(self.next_stop(), Stop::Ended) {}
        }
        self.ended.and_then(|status| status.signal()) == Some(9)
    }

    /// How it ended, once it has.
    pub fn status(&self) -> Option<ExitStatus> {
        self.ended
    }
}

impl Drop for HeldWriter {
    fn drop(&mut self) {
        if self.ended.is_none() {
            let _ = self.child.kill();
            // Killed, it needs a moment, even when the time limit is why this runs.
            let limit = self.deadline.max(Instant::now() + Duration::from_secs(10));
            while Instant::now() < limit {
                let mut status = 0;
                // SAFETY: `status` outlives the call.
                let got = unsafe { waitpid(self.pid(), &mut status, WNOHANG | WALL) };
                if got < 0 || (got > 0 && status & 0xff != 0x7f) {
                    return;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

/// The calls that carry `len` bytes between them: consecutive writes whose offsets
/// tile from one to the next, with no gap and no overlap.
///
/// NOT ONE CALL. The CLI writes as it reads its input, so a 64 MiB write reaches the
/// image as the pipe's worth of 64 KiB writes (#668); a run of them is what the old
/// single call used to be, and a kill inside one of them still tears the data.
pub fn data_run(calls: &[Call], len: u64) -> Option<Range<usize>> {
    for start in 0..calls.len() {
        let mut end = calls[start].at;
        for (n, call) in calls.iter().enumerate().skip(start) {
            if call.at != end {
                break;
            }
            end += call.len;
            match (end - calls[start].at).cmp(&len) {
                Ordering::Equal => return Some(start..n + 1),
                Ordering::Greater => break,
                Ordering::Less => {}
            }
        }
    }
    None
}

/// Where each kill of a loop lands, as a call and how much of it is written: inside the
/// data write `data` names, spread over the bytes of it, for the first half of
/// `attempts`; then at the start of one call before that write and of others spread
/// over those after it. `seed` varies each inside its share.
pub fn kill_points(
    calls: &[Call],
    data: Range<usize>,
    attempts: usize,
    mut seed: u64,
) -> Vec<(usize, u64)> {
    let inside = attempts.div_ceil(2);
    let after = attempts - inside - 1;
    let calls_after = calls.len() - data.end;
    assert!(
        data.start > 0 && data.end <= calls.len() && calls_after >= after,
        "the data write at {data:?} of {} leaves too few calls around it",
        calls.len()
    );
    let mut draw = |share: usize, shares: usize, whole: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let from = whole * share as u64 / shares as u64;
        let to = whole * (share as u64 + 1) / shares as u64;
        from + (seed >> 16) % (to - from)
    };
    let bytes: u64 = calls[data.clone()].iter().map(|call| call.len).sum();
    let mut points = Vec::new();
    for n in 0..inside {
        let mut want = draw(n, inside, bytes).max(1);
        let mut chunk = data.start;
        while chunk < data.end && want > calls[chunk].len {
            want -= calls[chunk].len;
            chunk += 1;
        }
        assert!(
            chunk < data.end && want >= 1,
            "kill {n} at byte {want} past the end of the data write {data:?}"
        );
        points.push((chunk, want));
    }
    points.push((draw(0, 1, data.start as u64) as usize, 0));
    points.extend((0..after).map(|n| {
        let drawn = draw(n, after, calls_after as u64) as usize;
        (data.end + drawn, 0)
    }));
    points
}
