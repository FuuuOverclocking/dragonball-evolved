//! A log target that nobody reads: the `logger` thread is stuck in a write, and everyone else has
//! to carry on.
//!
//! `init` installs a process-global logger exactly once and the target is this process's stderr,
//! so this is one test in a binary of its own.

#![allow(clippy::disallowed_methods)]

use std::io::{self, Read as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, mem, process, thread};

use logger::info_unlimited;
use logger_backend::{Config, FlushGuard, Format, Target};

/// More records than the queue, the pipe and the `logger` thread hold together.
const FLOOD: usize = 10_000;
/// How many records the queue holds.
const QUEUE_DEPTH: usize = 8192;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `f` on a thread of its own, so that a call that never returns fails the test rather than
/// hanging it. Returns how long the call took.
fn timed(what: &str, f: impl FnOnce() + Send + 'static) -> Duration {
    let (done_tx, done) = mpsc::channel();
    let start = Instant::now();
    thread::spawn(move || {
        f();
        let _ = done_tx.send(());
    });
    done.recv_timeout(TIMEOUT)
        .unwrap_or_else(|_| panic!("{what} is stuck behind the stalled target"));
    start.elapsed()
}

fn update(config: Config) {
    logger_backend::update(config).expect("update the logger");
}

#[test]
fn a_stalled_target_blocks_neither_update_nor_flush() {
    let path: PathBuf = env::temp_dir().join(format!("logger-stalled-{}.log", process::id()));
    let _ = fs::remove_file(&path);

    let (mut reader, pipe) = io::pipe().unwrap();
    rustix::pipe::fcntl_setpipe_size(&pipe, 4096).unwrap();
    let stderr = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stderr(), 0).unwrap();
    rustix::stdio::dup2_stderr(&pipe).unwrap();
    drop(pipe);

    // A guard held here would flush while a failed assertion unwinds, and hide it if that blocks.
    mem::forget(logger_backend::init(Config::default()).expect("init the logger"));
    for i in 0..FLOOD {
        info_unlimited!("record {i}");
    }

    // Each update only sets some fields, so the outcome depends on all of them, in order.
    let target = path.clone();
    let elapsed = timed("update", move || {
        update(Config {
            format: Some(Format::Json),
            show_tid: Some(false),
            ..Default::default()
        });
        update(Config {
            show_tid: Some(true),
            ..Default::default()
        });
        update(Config {
            target: Some(Target::File(target)),
            ..Default::default()
        });
    });
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");

    let elapsed = timed("flush", logger_backend::flush);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    let elapsed = timed("dropping a guard", || drop(FlushGuard));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    // Somebody reads the target again.
    let stalled = thread::spawn(move || {
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap();
        output
    });
    let deadline = Instant::now() + TIMEOUT;
    let mut updated = String::new();
    while !updated.contains("after the stall") {
        assert!(Instant::now() < deadline, "the updates were lost");
        info_unlimited!("after the stall");
        logger_backend::flush();
        updated = fs::read_to_string(&path).unwrap();
    }
    for line in updated.lines() {
        assert!(line.starts_with(r#"{"ts":"#), "{line}");
        assert!(line.contains(r#","tid":"#), "{line}");
    }

    // What the queue had room for before the updates is all there, written the old way.
    rustix::stdio::dup2_stderr(&stderr).unwrap();
    let stalled = stalled.join().unwrap();
    let written = stalled.lines().count();
    assert!((QUEUE_DEPTH..FLOOD).contains(&written), "{written}");
    for (i, line) in stalled.lines().enumerate() {
        assert!(line.contains(&format!("] record {i}, target=")), "{line}");
    }

    let _ = fs::remove_file(&path);
}
