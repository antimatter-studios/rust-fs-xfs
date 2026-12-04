//! The span of time a kill loop draws its kill points in (#628).
//!
//! A SIGKILL tests something only while the process is still running, so the
//! span has to follow how long the work takes in the loop itself. Runs timed
//! before the loop can all be slower than the runs in it.

use std::time::Duration;

pub struct KillWindow {
    millis: u64,
}

impl KillWindow {
    /// `timed` is how long the work took when timed before the loop.
    pub fn new(timed: Duration) -> Self {
        KillWindow {
            millis: (timed.as_millis() as u64).max(1),
        }
    }

    pub fn millis(&self) -> u64 {
        self.millis
    }

    /// The kill point `seed` draws: a delay from the spawn. Fifteen in sixteen
    /// fall inside the window. The rest fall in the quarter just past it,
    /// where the work has published its result or finished: the window only
    /// shrinks, and a step at the very end of the work (an import publishes
    /// its file about 7 ms before exit) is otherwise almost never reached.
    pub fn delay(&self, seed: u64) -> Duration {
        let draw = seed >> 16;
        if seed >> 60 == 0 {
            Duration::from_millis(self.millis + draw % (self.millis / 4 + 1))
        } else {
            Duration::from_millis(draw % self.millis)
        }
    }

    /// A run was already finished `elapsed` after its spawn, so the work now
    /// takes less than that. The window moves halfway to it, never outward:
    /// one unusually quick run does not draw every later kill into the start
    /// of the work, and repeated ones converge on how long it takes.
    pub fn finished_within(&mut self, elapsed: Duration) {
        let elapsed = (elapsed.as_millis() as u64).min(self.millis);
        self.millis = ((self.millis + elapsed) / 2).max(1);
    }
}
