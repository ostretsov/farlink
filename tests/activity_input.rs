//! Whose input counts as someone using the computer (`activity::counts_as_use`).
//! Its own test program: the "Farlink just injected input" mark is one per
//! process, so nothing else may run beside it.

use farlink::activity::{INJECTED_QUIET, injected_recently};
use farlink::desktop::{Desktop, TestPattern};
use farlink::proto::{InputEvent, SessionMsg};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Moves the pointer through a screen session and says whether the activity
/// meter was told to look away.
fn meter_looked_away(counts_as_use: bool) -> bool {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let screen = std::thread::spawn(move || {
        let open = || -> anyhow::Result<Box<dyn Desktop>> { Ok(Box::new(TestPattern::dual())) };
        farlink::host::run_screen_for(&open, false, counts_as_use, cmd_rx, out_tx, s2)
    });
    // Pictures are drained so the screen thread never waits on them.
    let drain = std::thread::spawn(move || while out_rx.blocking_recv().is_some() {});
    for i in 0..5 {
        let event = InputEvent::MouseMove { mon: 0, x: 0.1 * i as f32, y: 0.5 };
        cmd_tx.send(SessionMsg::Input { event }).unwrap();
    }
    let until = Instant::now() + Duration::from_millis(500);
    let mut seen = false;
    while Instant::now() < until && !seen {
        seen = injected_recently();
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, Ordering::Relaxed);
    drop(cmd_tx);
    screen.join().unwrap();
    drain.join().unwrap();
    seen
}

#[test]
fn a_persons_input_counts_and_an_administrators_does_not() {
    assert!(!injected_recently());
    // A person (or a temporary link): the meter keeps looking, their mouse counts.
    assert!(!meter_looked_away(true), "a person's input must count as use");
    // An administrator: the meter looks away while they work.
    assert!(meter_looked_away(false), "an administrator's input must not count");
    std::thread::sleep(INJECTED_QUIET + Duration::from_millis(100));
    assert!(!injected_recently());
}
