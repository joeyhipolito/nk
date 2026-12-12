//! Tests of the harness itself: the fake `nika` and the way a test drives the loop. A harness
//! that can mislead a test, or hold it up for ever, makes every other test worth less.

use super::scene::Scene;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn a_call_that_is_only_half_written_is_not_read() {
    let scene = Scene::new();
    // One whole call, then the start of a `send` whose end has not been written yet.
    scene.set("calls.log", "tasks\x1fENV=x\x1esend\x1fchan_1\x1f");
    assert_eq!(scene.calls().len(), 1, "{:?}", scene.calls());
    assert!(scene.sends().is_empty(), "no message can be read from half a call");
}

#[test]
fn calls_made_at_the_same_time_are_each_written_whole() {
    let scene = Scene::new();
    let nika = scene.root().join("crew");
    let writers = 6;
    let each = 30;
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            // Watches while the others write: every call it can see has all its words.
            while !stop.load(Ordering::SeqCst) {
                for call in scene.calls() {
                    assert_eq!(call.args.len(), 3, "a call read before it was whole: {call:?}");
                }
            }
        });
        let handles: Vec<_> = (0..writers)
            .map(|w| {
                let nika = nika.clone();
                scope.spawn(move || {
                    for n in 0..each {
                        let status = std::process::Command::new(&nika)
                            .args(["send", "chan_1", &format!("a message from writer {w}, number {n}, with some length to it")])
                            .stdout(std::process::Stdio::null())
                            .status()
                            .unwrap();
                        assert!(status.success());
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        reader.join().unwrap();
    });
    assert_eq!(scene.calls().len(), writers * each);
}

#[test]
fn the_loop_is_stopped_when_the_check_that_drives_it_panics() {
    let scene = Scene::new();
    let config = scene.config();
    // If the loop were left running, the scope inside `drive` would wait for it for ever and
    // this test would never come back.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scene.drive(&config, |_, _| panic!("the check of the test went wrong"));
    }));
    assert!(outcome.is_err(), "the panic of the check comes out of `drive`");
}
