//! Tries out what the threads of the process can do, each time in a process of its own: a filter
//! cannot be removed, and a thread that breaks its rules takes the process down.

use std::os::unix::process::ExitStatusExt;
use std::process::{self, Command, ExitStatus};
use std::{env, fs, ptr};

use logger_backend::{Config, Target};
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
use threads::{Mode, Thread};

/// Set for the process that tries: the index in [`threads::ALL`], and what to do.
const CASE: &str = "DBE_CONFINED_CASE";
/// Set for the process that tries: where it logs.
const LOG: &str = "DBE_CONFINED_LOG";

const PANIC: &str = "panic";
const OPEN: &str = "open";
const EXECUTE: &str = "execute";
const FAIL_TO_CONFINE: &str = "fail-to-confine";

const MAY_OPEN_FILES: [&Thread; 4] = [
    &threads::MAIN,
    &threads::LOGGER,
    &threads::VMM_MAIN,
    &threads::SNAPSHOT,
];
const CREATED_BY_VMM_MAIN: [&Thread; 5] = [
    &threads::VCPU,
    &threads::DISK_WORKER,
    &threads::CONSOLE_WORKER,
    &threads::CONSOLE,
    &threads::SNAPSHOT,
];

/// Does what the parent process asks for, if there is one.
#[test]
fn child() {
    let Ok(case) = env::var(CASE) else { return };
    let (index, action) = case.split_once(' ').unwrap();
    let thread = threads::ALL[index.parse::<usize>().unwrap()];
    let action = action.to_owned();

    threads::init(Mode::Enforce).unwrap();
    let _flush = logger_backend::init(Config {
        target: Some(Target::File(env::var_os(LOG).unwrap().into())),
        ..Default::default()
    })
    .unwrap();
    logger_backend::install_panic_hook();

    if action == FAIL_TO_CONFINE {
        refuse_filters();
    }
    let panics = action == PANIC;
    let run = move || {
        let thread = thread.spawn(move || act(&action)).unwrap();
        assert_eq!(thread.join().is_err(), panics);
    };
    if contains(&CREATED_BY_VMM_MAIN, thread) {
        threads::VMM_MAIN.spawn(run).unwrap().join().unwrap();
    } else {
        run();
    }
}

fn act(action: &str) {
    match action {
        PANIC => panic!("on purpose"),
        OPEN => assert!(fs::File::open("/dev/null").is_ok()),
        // SAFETY: The kernel refuses to run a program without a name.
        EXECUTE => unsafe {
            libc::execve(ptr::null(), ptr::null(), ptr::null());
        },
        other => unreachable!("{other}"),
    }
}

/// Has the kernel run out of memory whenever this thread, or one that it creates, asks for a filter.
fn refuse_filters() {
    let refused = [(libc::SYS_seccomp, vec![])].into();
    let filter = SeccompFilter::new(
        refused,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOMEM as u32),
        env::consts::ARCH.try_into().unwrap(),
    );
    let program: BpfProgram = filter.unwrap().try_into().unwrap();
    seccompiler::apply_filter(&program).unwrap();
}

#[test]
fn a_thread_can_do_little_but_tell_how_it_failed() {
    for (index, thread) in threads::ALL.iter().enumerate() {
        let name = thread.name();
        let (status, log) = try_out(index, PANIC);
        assert!(status.success(), "{name}: {status}\n{log}");
        assert!(log.contains("on purpose"), "{name}: {log}");
        // Only a backtrace has the name of the function.
        assert!(log.contains("confined::act"), "{name}: {log}");

        let (status, log) = try_out(index, OPEN);
        if contains(&MAY_OPEN_FILES, thread) {
            assert!(status.success(), "{name}: {status}\n{log}");
        } else {
            assert_trapped(name, status, &log, libc::SYS_openat);
        }
        let (status, log) = try_out(index, EXECUTE);
        assert_trapped(name, status, &log, libc::SYS_execve);
    }
}

#[test]
fn a_thread_that_cannot_be_confined_ends_the_process_and_says_why() {
    let is_signals = |thread: &&Thread| ptr::eq(*thread, &threads::SIGNALS);
    let index = threads::ALL.iter().position(is_signals).unwrap();
    let (status, log) = try_out(index, FAIL_TO_CONFINE);
    assert_eq!(status.signal(), Some(libc::SIGABRT), "{log}");
    assert!(log.contains("confine the thread: "), "{log}");
    assert!(log.contains(" [signals:"), "{log}");
}

fn contains(threads: &[&Thread], thread: &Thread) -> bool {
    threads.iter().any(|other| ptr::eq(*other, thread))
}

fn try_out(index: usize, action: &str) -> (ExitStatus, String) {
    let log = env::temp_dir().join(format!("dbe-confined-{}-{index}-{action}", process::id()));
    let output = Command::new(env::current_exe().unwrap())
        .args(["child", "--exact"])
        .env(CASE, format!("{index} {action}"))
        .env(LOG, &log)
        .output()
        .unwrap();
    let content = fs::read_to_string(&log).unwrap_or_else(|_| panic!("no log: {output:?}"));
    fs::remove_file(&log).unwrap();
    (output.status, content)
}

fn assert_trapped(name: &str, status: ExitStatus, log: &str, syscall: libc::c_long) {
    assert_eq!(status.signal(), Some(libc::SIGSYS), "{name}: {log}");
    let line = log.lines().last().unwrap_or_default();
    assert!(line.contains(&format!(" [{name}:")), "{log}");
    let crash = format!("crashed on SIGSYS, code=1, syscall={syscall}");
    assert!(line.contains(&crash), "{log}");
}
