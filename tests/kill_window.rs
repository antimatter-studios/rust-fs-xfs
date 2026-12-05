//! The kill loops' window follows how long the work takes (#628).

#[path = "common/kill_window.rs"]
mod kill_window;

use std::time::Duration;

use kill_window::KillWindow;

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn a_finished_run_pulls_the_window_halfway_to_when_it_was_found_finished() {
    let mut window = KillWindow::new(millis(715));
    window.finished_within(millis(315));
    assert_eq!(window.millis(), 515);
}

#[test]
fn the_window_never_grows_and_never_empties() {
    let mut window = KillWindow::new(millis(100));
    window.finished_within(millis(900));
    assert_eq!(window.millis(), 100);
    for _ in 0..64 {
        window.finished_within(millis(0));
    }
    assert_eq!(window.millis(), 1);
    assert_eq!(window.delay(u64::MAX), millis(0));
}

#[test]
fn most_kill_points_are_inside_the_window_and_the_rest_just_past_it() {
    let window = KillWindow::new(millis(715));
    let mut seed = 0x581_u64;
    let mut past = 0;
    for _ in 0..1000 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let delay = window.delay(seed);
        assert!(delay <= millis(715 + 715 / 4), "{delay:?}");
        if delay >= millis(715) {
            past += 1;
        }
    }
    assert!((40..=90).contains(&past), "{past}/1000 past the window");
}

/// Run 45680871562: the work in the loop took less than half of the 715 ms
/// window, and only 87 of 200 runs were still going at their kill point.
#[test]
fn runs_faster_than_every_timed_run_are_still_killed_more_often_than_not() {
    const ATTEMPTS: usize = 200;
    let work = millis(315);
    for start in 0..100_u64 {
        let mut window = KillWindow::new(millis(715));
        let mut seed = start ^ 0x581;
        let mut killed = 0;
        for _ in 0..ATTEMPTS {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let delay = window.delay(seed);
            if delay < work {
                killed += 1;
            } else {
                window.finished_within(delay);
            }
        }
        assert!(
            killed >= ATTEMPTS * 3 / 4,
            "seed {start}: only {killed}/{ATTEMPTS} runs were still going at the kill point"
        );
    }
}

/// Review of #686: the import loop's file is published about 7 ms before
/// the process exits, at 99.4% of the run. A replay of the loop's own logic
/// (188 attempts, the window taken from the fastest of three timed runs,
/// loop runs up to 15% slower than that) must see the new file, from a kill
/// after publish or a finished run, on some attempts for every seed. The
/// window alone gave none on 40 of 100 seeds and at most 6; the share drawn
/// past it gives at least 3, against the one the loop requires.
#[test]
fn some_kill_points_land_after_publish() {
    const ATTEMPTS: usize = 188;
    const RUN_MS: u64 = 1200;
    let mut counts = Vec::new();
    for start in 0..100_u64 {
        let mut seed = start ^ 0x581;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            seed
        };
        // A run's length: up to 15% over the fastest it can be.
        let mut run = || RUN_MS + (next() >> 33) % (RUN_MS * 15 / 100);
        let timed = (0..3).map(|_| run()).min().unwrap();
        let mut window = KillWindow::new(millis(timed));
        let mut loop_seed = start ^ 0x581;
        let mut new = 0;
        for _ in 0..ATTEMPTS {
            loop_seed = loop_seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let work = run();
            let publish = work * 994 / 1000;
            let delay = window.delay(loop_seed).as_millis() as u64;
            if delay >= publish {
                new += 1;
            }
            if delay >= work {
                window.finished_within(millis(delay));
            }
        }
        counts.push(new);
    }
    let fewest = *counts.iter().min().unwrap();
    assert!(
        fewest >= 3,
        "kill points after publish, per 188, over 100 seeds: fewest {fewest}, \
         most {}, {} seeds with none",
        counts.iter().max().unwrap(),
        counts.iter().filter(|&&n| n == 0).count()
    );
    eprintln!(
        "kill points after publish, per 188: fewest {fewest}, most {}",
        counts.iter().max().unwrap()
    );
}
