//! End-to-end lifecycle tests that run the `dragonball-evolved` binary against `/dev/kvm`.

#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, ptr};

use rustix::process::{Pid, Signal};
use rustix::termios::{self, LocalModes};
use serde_json::{Value, json};

mod root_disk;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Command line that keeps a guest without a root disk running after its mount panic.
const IDLE_CMDLINE: &str = "console=ttyS0 panic=0";

/// Command line that keeps kernel messages out of what the program on the root disk prints.
const QUIET_CMDLINE: &str = "console=ttyS0 root=/dev/vda rw reboot=k panic=1 quiet";

/// Reports that the calling test cannot run here, or fails it if `DBE_NO_SKIP` is set, as
/// `make check` does.
fn skip(reason: &str) {
    assert!(std::env::var_os("DBE_NO_SKIP").is_none(), "{reason}");
    eprintln!("skipping: {reason}");
}

fn kvm_available() -> bool {
    let available = Path::new("/dev/kvm").exists();
    if !available {
        skip("/dev/kvm is not available");
    }
    available
}

fn guest_kernel() -> Option<PathBuf> {
    let path = match std::env::var_os("DBE_GUEST_KERNEL") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/target/vmlinux")),
    };
    if !kvm_available() {
        return None;
    }
    if !path.is_file() {
        skip(&format!("no guest kernel at {}", path.display()));
        return None;
    }
    Some(path)
}

/// A VMM process whose stdout, where a console of the guest goes, is collected.
struct Vmm {
    child: Child,
    console: Arc<Mutex<Vec<u8>>>,
    dir: PathBuf,
}

impl Vmm {
    /// Writes `config` into a fresh directory named after the test and starts the VMM with it.
    /// Its stderr goes to a file there, which [`Self::log`] reads.
    fn spawn(test: &str, config: impl FnOnce(&Path) -> String) -> Self {
        let mut vmm = Self::spawn_unread(test, config);
        vmm.collect_stdout();
        vmm
    }

    fn collect_stdout(&mut self) {
        let mut stdout = self.child.stdout.take().unwrap();
        let sink = self.console.clone();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
    }

    /// Like [`Self::spawn`], but leaves reading `child.stdout` to the caller.
    fn spawn_unread(test: &str, config: impl FnOnce(&Path) -> String) -> Self {
        Self::spawn_with_stderr(test, config, |dir| {
            fs::File::create(dir.join("stderr.txt")).unwrap().into()
        })
    }

    /// Like [`Self::spawn_unread`], but `stderr` picks the stderr, given the directory.
    fn spawn_with_stderr(
        test: &str,
        config: impl FnOnce(&Path) -> String,
        stderr: impl FnOnce(&Path) -> Stdio,
    ) -> Self {
        Self::spawn_with_stdio(test, config, Stdio::null(), stderr)
    }

    fn spawn_with_stdio(
        test: &str,
        config: impl FnOnce(&Path) -> String,
        stdin: Stdio,
        stderr: impl FnOnce(&Path) -> Stdio,
    ) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("vm.toml");
        fs::write(&config_path, config(&dir)).unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_dragonball-evolved"))
            .arg("--config")
            .arg(&config_path)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(stderr(&dir))
            .spawn()
            .unwrap();

        Self {
            child,
            console: Arc::default(),
            dir,
        }
    }

    fn console(&self) -> String {
        String::from_utf8_lossy(&self.console.lock().unwrap()).into_owned()
    }

    /// Returns what is in the RAM of the guest.
    fn guest_memory(&self) -> Vec<u8> {
        let fds = fs::read_dir(format!("/proc/{}/fd", self.child.id())).unwrap();
        let memory = fds
            .map(|fd| fd.unwrap().path())
            .find(|fd| {
                let target = fs::read_link(fd).unwrap_or_default();
                target.to_string_lossy().starts_with("/memfd:")
            })
            .expect("guest RAM is in a memfd");
        fs::read(memory).unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("stderr.txt")).unwrap_or_default()
    }

    fn wait_until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nconsole:\n{}\nlog:\n{}",
                self.console(),
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_console(&self, needle: &str) {
        self.wait_until(needle, || self.console().contains(needle));
    }

    fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(self.child.id().try_into().unwrap()).unwrap();
        rustix::process::kill_process(pid, signal).unwrap();
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "VMM did not exit\nlog:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Vmm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A thread of the VMM that stands still until this is dropped.
///
/// A vCPU held this way cannot park, which keeps a pause from completing. Only the thread that
/// created this can release it again, and it must do so before it waits for the VMM to exit.
struct HeldThread(libc::pid_t);

impl HeldThread {
    /// Stops the thread called `name`. Returns `None` if this environment does not permit it.
    ///
    /// A thread that stops while it wakes `vmm-main` keeps everybody else from doing so, because
    /// tokio takes the first wake-up for all of them. So this lets it go on until the VMM answers.
    fn hold(vmm: &Vmm, name: &str) -> Option<Self> {
        let sock = vmm.dir.join("api.sock");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let held = Self::hold_anywhere(vmm, name)?;
            if try_api(&sock, Duration::from_secs(1), "GET", "/v1/", None).is_ok() {
                return Some(held);
            }
            drop(held);
            assert!(Instant::now() < deadline, "log:\n{}", vmm.log());
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn hold_anywhere(vmm: &Vmm, name: &str) -> Option<Self> {
        let tasks = fs::read_dir(format!("/proc/{}/task", vmm.child.id())).unwrap();
        let task = tasks
            .map(|task| task.unwrap().path())
            .find(|task| fs::read_to_string(task.join("comm")).unwrap().trim_end() == name)
            .unwrap_or_else(|| panic!("the VMM has no thread {name}"));
        let tid = task.file_name().unwrap().to_str().unwrap().parse().unwrap();

        if let Err(error) = ptrace(libc::PTRACE_SEIZE, tid) {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            skip("not permitted to ptrace the VMM");
            return None;
        }
        let held = Self(tid);
        ptrace(libc::PTRACE_INTERRUPT, tid).unwrap();
        let mut status = 0;
        // SAFETY: `status` is valid for writes. `__WALL` is needed to wait for a mere thread.
        let waited = unsafe { libc::waitpid(tid, &mut status, libc::__WALL) };
        assert_eq!(waited, tid, "{}", io::Error::last_os_error());
        // Not stopped by a signal, which releasing the thread would swallow.
        assert_eq!(status >> 16, libc::PTRACE_EVENT_STOP, "status {status:#x}");
        Some(held)
    }
}

impl Drop for HeldThread {
    fn drop(&mut self) {
        let _ = ptrace(libc::PTRACE_DETACH, self.0);
    }
}

/// Issues a ptrace request that takes no arguments.
fn ptrace(request: libc::c_uint, tid: libc::pid_t) -> io::Result<()> {
    // SAFETY: Without arguments, the kernel accesses no memory of this process.
    match unsafe { libc::ptrace(request, tid, 0, 0) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Sends one HTTP request over the API socket and returns the status code and JSON body.
fn api(sock: &Path, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    try_api(sock, TIMEOUT, method, path, body).unwrap()
}

/// Like [`api`], but fails if nothing comes back within `timeout`.
fn try_api(
    sock: &Path,
    timeout: Duration,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> io::Result<(u16, Value)> {
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(timeout))?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

fn state(sock: &Path) -> Value {
    let (status, info) = api(sock, "GET", "/v1/", None);
    assert_eq!(status, 200, "{info}");
    info["state"].clone()
}

/// Starts a VM with two vCPUs and returns it with its API socket, once its kernel runs.
fn spawn_guest(test: &str, kernel: &Path) -> (Vmm, PathBuf) {
    let vmm = Vmm::spawn(test, |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [machine]\ncpus = 2\nconsole = \"serial,stdio\"\n\n\
             [machine.boot]\nkernel = \"{}\"\ncmdline = \"{IDLE_CMDLINE}\"\n",
            dir.join("api.sock").display(),
            kernel.display()
        )
    });
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());
    vmm.wait_for_console("Linux version");
    (vmm, sock)
}

/// Requests a pause that cannot complete because a vCPU is held, and waits until the VM is pausing.
/// The thread returns the answer.
fn begin_pause(vmm: &Vmm, sock: &Path) -> JoinHandle<(u16, Value)> {
    let client = {
        let sock = sock.to_owned();
        thread::spawn(move || api(&sock, "POST", "/v1/pause-vm", None))
    };
    vmm.wait_until("the VM to be pausing", || state(sock) == "pausing");
    client
}

#[test]
fn api_starts_and_powers_off_a_vm() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let mut vmm = Vmm::spawn("api_starts_and_powers_off_a_vm", |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n",
            dir.join("api.sock").display()
        )
    });
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());

    assert_eq!(state(&sock), "configuring");
    let (status, error) = api(&sock, "POST", "/v1/start-vm", None);
    assert_eq!((status, &error["kind"]), (409, &json!("invalid_state")));

    // Edits are only recorded; the draft is checked when the VM starts, and a failed start
    // leaves it editable.
    let serial = json!({ "endpoint": { "type": "stdio" } });
    assert_eq!(api(&sock, "PUT", "/v1/serial", Some(serial)).0, 200);
    let boot = json!({ "kernel": kernel, "cmdline": IDLE_CMDLINE });
    assert_eq!(api(&sock, "PUT", "/v1/boot", Some(boot)).0, 200);
    assert_eq!(api(&sock, "PUT", "/v1/cpus", Some(json!(255))).0, 200);
    let (status, error) = api(&sock, "POST", "/v1/start-vm", None);
    assert_eq!((status, &error["kind"]), (400, &json!("invalid_argument")));
    assert_eq!(state(&sock), "configuring");

    assert_eq!(api(&sock, "PUT", "/v1/cpus", Some(json!(2))).0, 200);
    assert_eq!(api(&sock, "POST", "/v1/start-vm", None).0, 200);
    vmm.wait_for_console("smp: Brought up 1 node, 2 CPUs");
    assert_eq!(state(&sock), "running");

    let (status, error) = api(&sock, "PUT", "/v1/cpus", Some(json!(1)));
    assert_eq!((status, &error["kind"]), (409, &json!("invalid_state")));
    assert_eq!(api(&sock, "POST", "/v1/power-off-vm", None).0, 200);

    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert!(vmm.log().contains("PowerOffVm"), "log:\n{}", vmm.log());
    assert!(!sock.exists());
}

/// A VM that has never run is paused like any other. That it can be saved makes for a VM that is
/// ready to boot.
#[test]
fn a_built_vm_boots_once_it_is_resumed_here_or_elsewhere() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    const BOOTED: &str = "smp: Brought up 1 node, 2 CPUs";
    let test = "a_built_vm_boots_once_it_is_resumed_here_or_elsewhere";
    let vmm = Vmm::spawn(test, |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [machine]\ncpus = 2\nconsole = \"serial,stdio\"\n",
            dir.join("api.sock").display()
        )
    });
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());
    let boot = json!({ "kernel": kernel, "cmdline": IDLE_CMDLINE });
    assert_eq!(api(&sock, "PUT", "/v1/boot", Some(boot)).0, 200);

    let (status, error) = api(&sock, "POST", "/v1/build-vm", None);
    assert_eq!(status, 200, "{error}");
    assert_eq!(state(&sock), "paused");
    for operation in ["/v1/build-vm", "/v1/start-vm"] {
        let (status, error) = api(&sock, "POST", operation, None);
        assert_eq!((status, &error["kind"]), (409, &json!("invalid_state")));
    }
    let snapshot = vmm.dir.join("snapshot");
    assert_eq!(save(&sock, &snapshot).0, 200);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(vmm.console(), "");

    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    vmm.wait_for_console(BOOTED);
    let restored = spawn_restored(&format!("{test}-restored"), &snapshot, "resume = true");
    restored.wait_for_console(BOOTED);
}

#[test]
fn linux_enumerates_the_pci_bus() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (vmm, _) = spawn_guest("linux_enumerates_the_pci_bus", &kernel);
    vmm.wait_for_console("PNP0C02:00: Reserved [mem 0xe0000000-0xe00fffff]");
    vmm.wait_for_console("pci 0000:00:00.0: [1b36:0008]");
}

/// Starts a VM whose root disk is made by [`root_disk::create`].
fn spawn_with_root_disk(test: &str, kernel: &Path, from_host: &[u8], files: &[&str]) -> Vmm {
    Vmm::spawn(test, |dir| {
        let image = root_disk::create(dir, from_host, files);
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [machine]\ncpus = 2\nconsole = \"serial,stdio\"\n\n\
             [machine.boot]\nkernel = \"{}\"\ncmdline = \"{QUIET_CMDLINE}\"\n\n\
             [[machine.disks]]\nid = \"root\"\npath = \"{}\"\n",
            dir.join("api.sock").display(),
            kernel.display(),
            image.display()
        )
    })
}

#[test]
fn a_guest_reads_and_writes_its_root_disk() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "a_guest_reads_and_writes_its_root_disk";
    let content = root_disk::pattern(3 << 20);
    let mut vmm = spawn_with_root_disk(test, &kernel, &content, &[]);
    let done = format!("init: read {0}, wrote {0}, fsync 0", content.len());
    vmm.wait_for_console(&done);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());

    let image = vmm.dir.join("root.ext4");
    let copied = root_disk::run(
        Command::new("debugfs")
            .args(["-R", "cat /from-guest"])
            .arg(&image),
    );
    assert!(copied == content, "the guest wrote something else");
}

/// Packs the files in `root` into an archive that Linux takes as its initial root file system.
fn initramfs(root: &Path) -> Vec<u8> {
    fn add(archive: &mut Vec<u8>, name: &str, mode: u32, content: &[u8]) {
        let pad = |archive: &mut Vec<u8>| archive.resize(archive.len().next_multiple_of(4), 0);
        // The fields of the "newc" format of cpio.
        let (len, name_len) = (content.len() as u32, name.len() as u32 + 1);
        let fields = [0, mode, 0, 0, 1, 0, len, 0, 0, 0, 0, name_len, 0];
        archive.extend(b"070701");
        archive.extend(fields.map(|field| format!("{field:08x}")).concat().bytes());
        archive.extend(name.bytes().chain([0]));
        pad(archive);
        archive.extend(content);
        pad(archive);
    }
    fn add_dir(archive: &mut Vec<u8>, root: &Path, dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            if path.is_dir() {
                add(archive, name, 0o040_755, &[]);
                add_dir(archive, root, &path);
            } else {
                add(archive, name, 0o100_755, &fs::read(&path).unwrap());
            }
        }
    }
    let mut archive = Vec::new();
    add_dir(&mut archive, root, root);
    add(&mut archive, "TRAILER!!!", 0, &[]);
    archive
}

/// Starts a VM without a disk, whose initial ramdisk has what [`root_disk::create_tree`] creates.
fn spawn_with_initrd(
    test: &str,
    kernel: &Path,
    memory_mib: u32,
    from_host: &[u8],
    files: &[&str],
) -> Vmm {
    Vmm::spawn(test, |dir| {
        let initrd = dir.join("initrd");
        let root = root_disk::create_tree(dir, from_host, files);
        fs::write(&initrd, initramfs(&root)).unwrap();
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [machine]\ncpus = 2\nmemory_mib = {memory_mib}\nconsole = \"serial,stdio\"\n\n\
             [machine.boot]\nkernel = \"{}\"\ninitrd = \"{}\"\n\
             cmdline = \"console=ttyS0 rdinit=/sbin/init reboot=k panic=1 quiet\"\n",
            dir.join("api.sock").display(),
            kernel.display(),
            initrd.display()
        )
    })
}

/// The memory of the guest is in two parts, and the ramdisk belongs in the first.
#[test]
fn a_guest_runs_from_an_initial_ramdisk() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let content = root_disk::pattern(3 << 20);
    let test = "a_guest_runs_from_an_initial_ramdisk";
    let mut vmm = spawn_with_initrd(test, &kernel, 4096, &content, &[]);
    vmm.wait_for_console(&format!("init: read {0}, wrote {0}", content.len()));
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
}

#[test]
fn the_power_button_has_a_guest_power_off() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "the_power_button_has_a_guest_power_off";
    let vmm = spawn_with_initrd(test, &kernel, 256, &[], &["button"]);
    vmm.wait_for_console("init: waiting for the power button");
    let sock = vmm.dir.join("api.sock");
    let press = |sock: &Path| api(sock, "POST", "/v1/press-power-button", None);

    // Whether it goes on or is restored, the guest does not hear of what it was not there for.
    let snapshot = pause_and_save(&vmm);
    let (status, error) = press(&sock);
    assert_eq!((status, &error["kind"]), (409, &json!("invalid_state")));
    let test = "the_power_button_has_a_guest_power_off_restored";
    let restored = spawn_restored(test, &snapshot, "resume = true");
    restored.wait_until("the restored VM to run", || {
        restored.log().contains("-> Running")
    });
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);

    for mut vmm in [vmm, restored] {
        thread::sleep(Duration::from_millis(100));
        assert!(!vmm.console().contains("init: powering off"));
        assert_eq!(press(&vmm.dir.join("api.sock")).0, 200);
        let status = vmm.wait();
        assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
        assert!(vmm.log().contains("Poweroff"), "log:\n{}", vmm.log());
        assert!(vmm.console().contains("init: powering off"));
    }
}

#[test]
fn a_busy_disk_stands_still_while_the_vm_is_paused() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "a_busy_disk_stands_still_while_the_vm_is_paused";
    let mut vmm = spawn_with_root_disk(test, &kernel, &root_disk::pattern(1 << 20), &["spin"]);
    vmm.wait_for_console("init: writing until stopped");
    let sock = vmm.dir.join("api.sock");
    let disk = || fs::read(vmm.dir.join("root.ext4")).unwrap();
    for _ in 0..3 {
        assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
        let before = (vmm.guest_memory(), disk());
        thread::sleep(Duration::from_millis(100));
        assert!(before.0 == vmm.guest_memory(), "guest memory changed");
        assert!(before.1 == disk(), "the disk changed");

        assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
        vmm.wait_until("the guest to go on", || before.0 != vmm.guest_memory());
    }

    // The worker of a parked disk exits as well.
    assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
    assert_eq!(api(&sock, "POST", "/v1/power-off-vm", None).0, 200);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
}

/// The guest reads its clocks all the time, so how far they get from one time to the next shows how
/// much of a pause it can see.
#[test]
fn a_pause_takes_no_time_for_the_guest() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    const PAUSE: Duration = Duration::from_secs(1);
    let test = "a_pause_takes_no_time_for_the_guest";
    let mut vmm = spawn_with_root_disk(test, &kernel, b"", &["clocks"]);
    vmm.wait_for_console("init: watching the clocks");
    let sock = vmm.dir.join("api.sock");
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(200));
        assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
        thread::sleep(PAUSE);
        assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
        // The next pause may begin before every vCPU has noticed that the last one is over.
        for _ in 0..20 {
            assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
            assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
        }
    }
    let status = vmm.wait();
    let console = vmm.console();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert_clocks_missed(&console, PAUSE);
}

/// Checks what a guest that watched its clocks says about a time that it must not have seen.
fn assert_clocks_missed(console: &str, time: Duration) {
    println!("{console}");
    for clock in ["monotonic", "boottime", "realtime", "tsc"] {
        let step = console
            .split_once(&format!("init: largest step of {clock}: "))
            .and_then(|(_, rest)| rest.split_once(" ms"))
            .unwrap_or_else(|| panic!("no step of {clock}:\n{console}"));
        let step: u64 = step.0.parse().unwrap();
        assert!(step < time.as_millis() as u64 / 2, "{clock}:\n{console}");
    }
    assert!(
        console.contains("clocks went backwards 0 times, clock source tsc"),
        "{console}"
    );
}

#[test]
fn a_disk_works_through_many_pauses() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "a_disk_works_through_many_pauses";
    let mut vmm = spawn_with_root_disk(test, &kernel, b"", &["verify"]);
    vmm.wait_for_console("init: verifying");
    let sock = vmm.dir.join("api.sock");
    let start = Instant::now();
    let mut pauses = 0;
    while !vmm.console().contains("init: verified") {
        assert!(start.elapsed() < TIMEOUT, "console:\n{}", vmm.console());
        assert!(!vmm.console().contains("wrong"), "{}", vmm.console());
        if pauses % 2 == 0 {
            assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
        } else {
            // The VM may be anywhere on its way when this is called off.
            let pause = thread::spawn({
                let sock = sock.clone();
                move || api(&sock, "POST", "/v1/pause-vm", None)
            });
            assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
            let (status, answer) = pause.join().unwrap();
            assert!(status == 200 || answer["kind"] == "aborted", "{answer}");
        }
        assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
        pauses += 1;
        // Let the guest get somewhere, for a different time each time.
        thread::sleep(Duration::from_micros(pauses % 7 * 700));
    }
    println!("{pauses} pauses in {:?}", start.elapsed());
    assert!(pauses > 20, "only {pauses} pauses");
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
}

/// Starts a VMM that restores the VM in `snapshot`. `more` goes into its `[restore]` section.
fn spawn_restored(test: &str, snapshot: &Path, more: &str) -> Vmm {
    Vmm::spawn(test, |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [restore]\ndir = \"{}\"\n{more}\n",
            dir.join("api.sock").display(),
            snapshot.display()
        )
    })
}

/// Pauses the VM and saves it to a directory next to its files, which this returns.
fn pause_and_save(vmm: &Vmm) -> PathBuf {
    let sock = vmm.dir.join("api.sock");
    let snapshot = vmm.dir.join("snapshot");
    assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
    let (status, error) = save(&sock, &snapshot);
    assert_eq!(status, 200, "{error}");
    assert_eq!(state(&sock), "paused");
    snapshot
}

fn save(sock: &Path, dir: &Path) -> (u16, Value) {
    api(
        sock,
        "POST",
        "/v1/save-snapshot",
        Some(json!({ "dir": dir })),
    )
}

/// The guest is in the middle of writing to its disk and reading back, over and over, when its VMM
/// is gone.
#[test]
fn a_saved_vm_goes_on_in_another_process() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "a_saved_vm_goes_on_in_another_process";
    let mut vmm = spawn_with_root_disk(test, &kernel, b"", &["verify"]);
    vmm.wait_for_console("init: verifying");
    for round in 0..3 {
        thread::sleep(Duration::from_millis(50));
        // A restored VM may still be about to start.
        let sock = vmm.dir.join("api.sock");
        vmm.wait_until("the API socket", || sock.exists());
        let snapshot = pause_and_save(&vmm);
        let console = vmm.console();
        assert!(!console.contains("init: verified"), "too late:\n{console}");
        // Its files are still needed.
        vmm.signal(Signal::KILL);
        vmm.wait();
        vmm = spawn_restored(&format!("{test}-{round}"), &snapshot, "resume = true");
    }
    vmm.wait_for_console("init: verified");
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert!(!vmm.console().contains("wrong"), "{}", vmm.console());
    assert!(vmm.log().contains("Importing -> Running"), "{}", vmm.log());
}

#[test]
fn a_saved_vm_does_not_notice_how_long_it_was_gone() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    const GONE: Duration = Duration::from_secs(1);
    let test = "a_saved_vm_does_not_notice_how_long_it_was_gone";
    let mut saved = spawn_with_root_disk(test, &kernel, b"", &["clocks"]);
    saved.wait_for_console("init: watching the clocks");
    thread::sleep(Duration::from_millis(200));
    let snapshot = pause_and_save(&saved);
    saved.signal(Signal::KILL);
    saved.wait();
    thread::sleep(GONE);

    let mut vmm = spawn_restored(&format!("{test}-restored"), &snapshot, "");
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());
    assert_eq!(state(&sock), "paused");
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert_clocks_missed(&vmm.console(), GONE);
}

/// Restores a VM without letting it run, and saves it again: nothing may have changed.
#[test]
fn a_restored_vm_is_the_one_that_was_saved() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let test = "a_restored_vm_is_the_one_that_was_saved";
    let mut saved = spawn_with_root_disk(test, &kernel, &root_disk::pattern(1 << 20), &["spin"]);
    saved.wait_for_console("init: writing until stopped");
    let first = pause_and_save(&saved);
    let sock = saved.dir.join("api.sock");
    let (status, error) = save(&sock, &first);
    assert_eq!((status, &error["kind"]), (400, &json!("invalid_argument")));
    // Saving once more yields the same, too. The path may take a detour.
    let again = first.join("../again/");
    assert_eq!(save(&sock, &again).0, 200);
    let copy = saved.dir.join("copy.ext4");
    fs::copy(saved.dir.join("root.ext4"), &copy).unwrap();
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    thread::sleep(Duration::from_millis(100));
    saved.signal(Signal::KILL);
    saved.wait();

    // The disk has changed since.
    let mut refused = spawn_restored(&format!("{test}-refused"), &first, "");
    assert_eq!(refused.wait().code(), Some(1), "{}", refused.log());
    let reason = "disk \"root\" is not as the VM left it";
    assert!(refused.log().contains(reason), "{}", refused.log());

    let disk = format!(
        "[[restore.disks]]\nid = \"root\"\npath = \"{}\"\n",
        copy.display()
    );
    let vmm = spawn_restored(&format!("{test}-restored"), &first, &disk);
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());
    let second = vmm.dir.join("snapshot");
    let (status, error) = save(&sock, &second);
    assert_eq!(status, 200, "{error}");

    let read = |dir: &Path| {
        let state = fs::read(dir.join("state.json")).unwrap();
        println!("{} bytes of state", state.len());
        let mut state: Value = serde_json::from_slice(&state).unwrap();
        // What is meant to differ.
        state["disks"] = Value::Null;
        state["machine"]["spec"]["disks"][0]["path"] = Value::Null;
        for vcpu in state["machine"]["vcpus"].as_array_mut().unwrap() {
            let sregs = &mut vcpu["sregs"];
            *sregs = json!(without_unused_types(sregs.as_str().unwrap()));
        }
        (state, fs::read(dir.join("memory")).unwrap())
    };
    let expected = read(&first);
    for other in [again, second] {
        let (state, memory) = read(&other);
        assert_same(&state, &expected.0, "state");
        assert!(memory == expected.1, "the memory of {other:?} differs");
    }

    // It is not just alike, it works.
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    let before = vmm.guest_memory();
    vmm.wait_until("the guest to go on", || before != vmm.guest_memory());
}

/// Clears the types of the segments that the guest does not use in a `kvm_sregs` in hexadecimal
/// digits. Nobody can see them, and KVM changes them when they are written back.
fn without_unused_types(sregs: &str) -> String {
    const SEGMENTS: usize = 8;
    /// `struct kvm_segment` in digits, and where in it the type and `unusable` are.
    const SIZE: usize = 2 * 24;
    const TYPE: usize = 2 * 14;
    const UNUSABLE: usize = 2 * 22;
    let mut sregs = sregs.to_owned();
    for start in (0..SEGMENTS).map(|segment| segment * SIZE) {
        if &sregs[start + UNUSABLE..start + UNUSABLE + 2] == "01" {
            sregs.replace_range(start + TYPE..start + TYPE + 2, "00");
        }
    }
    sregs
}

/// Like `assert_eq`, but says where in a large document the difference is.
fn assert_same(actual: &Value, expected: &Value, path: &str) {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            assert!(actual.keys().eq(expected.keys()), "keys of {path}");
            for (key, value) in actual {
                assert_same(value, &expected[key], &format!("{path}.{key}"));
            }
        }
        (Value::Array(actual), Value::Array(expected)) => {
            assert_eq!(actual.len(), expected.len(), "length of {path}");
            for (i, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert_same(actual, expected, &format!("{path}[{i}]"));
            }
        }
        _ => assert_eq!(actual, expected, "{path}"),
    }
}

#[test]
fn a_broken_snapshot_is_refused() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (saved, sock) = spawn_guest("a_broken_snapshot_is_refused", &kernel);
    let (status, error) = save(&sock, &saved.dir.join("running"));
    assert_eq!((status, &error["kind"]), (409, &json!("invalid_state")));
    let snapshot = pause_and_save(&saved);
    let (status, error) = save(&sock, Path::new("/nonexistent/snapshot"));
    assert_eq!((status, &error["kind"]), (500, &json!("internal")));
    assert_eq!(state(&sock), "paused");
    let state_file = snapshot.join("state.json");
    let good = fs::read(&state_file).unwrap();

    let vmm = Vmm::spawn("a_broken_snapshot_is_refused-restored", |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n",
            dir.join("api.sock").display()
        )
    });
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());
    let restore = |state: &[u8]| {
        fs::write(&state_file, state).unwrap();
        let body = json!({ "dir": snapshot });
        api(&sock, "POST", "/v1/restore-vm", Some(body))
    };
    let refuse = |state: &[u8], reason: &str| {
        let (status, error) = restore(state);
        assert_eq!(status, 400, "{reason}: {error}");
        let message = error["error"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
        // Nothing is left of it.
        assert_eq!(self::state(&sock), "configuring");
    };
    let change = |change: &dyn Fn(&mut Value)| {
        let mut state: Value = serde_json::from_slice(&good).unwrap();
        change(&mut state);
        serde_json::to_vec(&state).unwrap()
    };

    refuse(&good[..good.len() / 2], "decode the state");
    let state = change(&|state| state["version"] = json!(0));
    refuse(&state, "version 0");
    let state = change(&|state| state["machine"]["vcpus"] = json!([]));
    refuse(&state, "0 vCPUs");
    let state = change(&|state| {
        // The highest leaf there is.
        let cpuid = &mut state["machine"]["cpuid"][0];
        *cpuid = json!("00".repeat(cpuid.as_str().unwrap().len() / 2));
    });
    refuse(&state, "another CPU");
    let state = change(&|state| state["machine"]["devices"]["serial"] = Value::Null);
    refuse(&state, "other devices");
    let state = change(&|state| {
        // RAM comes first. Move it to the end of the address space.
        let range = &mut state["machine"]["memory"]["gpa_ledger"][0][0];
        let len = range["last"].as_u64().unwrap();
        *range = json!({ "start": u64::MAX - len, "last": u64::MAX });
    });
    refuse(&state, "the memory of the snapshot is not that of a VM");

    let memory = fs::OpenOptions::new()
        .write(true)
        .open(snapshot.join("memory"))
        .unwrap();
    let len = memory.metadata().unwrap().len();
    memory.set_len(len - 4096).unwrap();
    refuse(&good, "the memory file has");
    memory.set_len(len).unwrap();
    fs::remove_file(&state_file).unwrap();
    let (status, error) = api(
        &sock,
        "POST",
        "/v1/restore-vm",
        Some(json!({ "dir": snapshot })),
    );
    assert_eq!(status, 400, "{error}");

    // After all that, the VMM takes a good one.
    let (status, error) = restore(&good);
    assert_eq!(status, 200, "{error}");
    assert_eq!(self::state(&sock), "paused");
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    vmm.wait_for_console("Kernel panic");
}

#[test]
fn sigterm_stops_a_running_vm() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let mut vmm = Vmm::spawn("sigterm_stops_a_running_vm", |_| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\nlogger.target = \"stderr\"\n\n\
             [machine]\nconsole = \"serial,stdio\"\n\n\
             [machine.boot]\nkernel = \"{}\"\ncmdline = \"{IDLE_CMDLINE}\"\n",
            kernel.display()
        )
    });
    vmm.wait_for_console("Linux version");
    vmm.signal(Signal::TERM);

    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert!(vmm.log().contains("Signal(Term)"), "log:\n{}", vmm.log());
    let sender = format!("Received SIGTERM from pid {}", std::process::id());
    assert!(vmm.log().contains(&sender), "log:\n{}", vmm.log());
    assert!(
        vmm.log().contains("vmm-main handled Com1 "),
        "{}",
        vmm.log()
    );
}

#[test]
fn a_paused_guest_stands_still_until_it_is_resumed() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (mut vmm, sock) = spawn_guest("a_paused_guest_stands_still_until_it_is_resumed", &kernel);
    assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
    assert_eq!(state(&sock), "paused");
    // What the guest printed before may still be on its way here.
    thread::sleep(Duration::from_millis(100));
    let console = vmm.console();
    assert!(
        !console.contains("Kernel panic"),
        "the guest had nothing left to print before it was paused"
    );
    thread::sleep(Duration::from_millis(500));
    assert_eq!(vmm.console(), console);

    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    assert_eq!(state(&sock), "running");
    // The guest needs both vCPUs to get there.
    vmm.wait_for_console("smp: Brought up 1 node, 2 CPUs");
    vmm.wait_for_console("Kernel panic");

    // Parked vCPUs exit as well.
    assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
    vmm.signal(Signal::TERM);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert!(vmm.log().contains("Paused -> Stopping"), "{}", vmm.log());
}

#[test]
fn resuming_calls_off_a_pause_in_progress() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (vmm, sock) = spawn_guest("resuming_calls_off_a_pause_in_progress", &kernel);
    let Some(held) = HeldThread::hold(&vmm, "vcpu-0") else {
        return;
    };
    let pause = begin_pause(&vmm, &sock);
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    let (status, error) = pause.join().unwrap();
    assert_eq!((status, &error["kind"]), (409, &json!("aborted")));
    assert_eq!(state(&sock), "running");

    // The held vCPU never saw that pause, and the next one waits for it anew.
    let pause = begin_pause(&vmm, &sock);
    drop(held);
    assert_eq!(pause.join().unwrap().0, 200);
    assert_eq!(state(&sock), "paused");
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    vmm.wait_for_console("Kernel panic");
}

#[test]
fn a_pausing_vm_refuses_to_power_off() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (mut vmm, sock) = spawn_guest("a_pausing_vm_refuses_to_power_off", &kernel);
    let Some(held) = HeldThread::hold(&vmm, "vcpu-0") else {
        return;
    };
    let pause = begin_pause(&vmm, &sock);
    let (status, error) = api(&sock, "POST", "/v1/power-off-vm", None);
    assert_eq!((status, &error["kind"]), (409, &json!("busy")));
    assert_eq!(state(&sock), "pausing");

    drop(held);
    assert_eq!(pause.join().unwrap().0, 200);
    assert_eq!(api(&sock, "POST", "/v1/power-off-vm", None).0, 200);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
}

#[test]
fn sigterm_preempts_a_pause_in_progress() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (mut vmm, sock) = spawn_guest("sigterm_preempts_a_pause_in_progress", &kernel);
    let Some(held) = HeldThread::hold(&vmm, "vcpu-0") else {
        return;
    };
    let pause = begin_pause(&vmm, &sock);
    vmm.signal(Signal::TERM);
    // Answered although a vCPU is still held.
    let (status, error) = pause.join().unwrap();
    assert_eq!((status, &error["kind"]), (503, &json!("shutting_down")));

    drop(held);
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
}

/// A guest whose console nobody reads must not take the control plane down with it.
#[test]
fn an_unread_serial_port_does_not_block_shutdown() {
    let test = "an_unread_serial_port_does_not_block_shutdown";
    shut_down_with_unread_console(test, "serial,stdio", IDLE_CMDLINE);
}

/// Linux prints all it has so far as soon as it finds the console.
#[test]
fn an_unread_virtio_console_does_not_block_shutdown() {
    let test = "an_unread_virtio_console_does_not_block_shutdown";
    shut_down_with_unread_console(test, "virtio,stdio", "console=hvc0 panic=0");
}

fn shut_down_with_unread_console(test: &str, console: &str, cmdline: &str) {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let mut vmm = Vmm::spawn_unread(test, |_| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\nlogger.target = \"stderr\"\n\n\
             [machine]\nconsole = \"{console}\"\n\n\
             [machine.boot]\nkernel = \"{}\"\ncmdline = \"{cmdline}\"\n",
            kernel.display()
        )
    });
    let stdout = vmm.child.stdout.take().unwrap();
    let capacity = rustix::pipe::fcntl_setpipe_size(&stdout, 4096).unwrap();
    // A write that does not fit blocks, so the pipe need not fill up to the last byte. Early boot
    // prints far more than its capacity without a pause.
    vmm.wait_until("the console pipe to fill up", || {
        rustix::io::ioctl_fionread(&stdout).unwrap() > capacity as u64 / 2
    });
    thread::sleep(Duration::from_millis(500));
    vmm.signal(Signal::TERM);

    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    assert!(vmm.log().contains("Signal(Term)"), "log:\n{}", vmm.log());
}

/// Opens a new terminal. Returns its two ends: the one a terminal emulator has, and the other.
fn open_terminal() -> (fs::File, fs::File) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: Both descriptors are valid for writes, and the other arguments may be null.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    // SAFETY: `openpty` has just opened them for its caller.
    unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) }
}

#[test]
fn a_virtio_console_connects_the_guest_to_a_terminal() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let (mut keyboard, terminal) = open_terminal();
    let config = |dir: &Path| {
        let image = root_disk::create(dir, b"", &["echo"]);
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nlogger.target = \"stderr\"\n\n\
             [machine.boot]\nkernel = \"{}\"\n\
             cmdline = \"console=hvc0 root=/dev/vda rw reboot=k panic=1\"\n\n\
             [machine.serial]\nendpoint = {{ type = \"file\", path = \"{}\" }}\n\n\
             [[machine.virtio_consoles]]\nid = \"main\"\nendpoint = {{ type = \"stdio\" }}\n\n\
             [[machine.virtio_consoles]]\nid = \"other\"\nendpoint = {{ type = \"null\" }}\n\n\
             [[machine.disks]]\nid = \"root\"\npath = \"{}\"\n",
            dir.join("api.sock").display(),
            kernel.display(),
            dir.join("serial.log").display(),
            image.display()
        )
    };
    let mut vmm = Vmm::spawn_with_stdio(
        "a_virtio_console_connects_the_guest_to_a_terminal",
        config,
        terminal.try_clone().unwrap().into(),
        |dir| fs::File::create(dir.join("stderr.txt")).unwrap().into(),
    );
    vmm.collect_stdout();
    vmm.wait_for_console("init: listening");
    // Ctrl-U is for the terminal of the guest, not for that of the host.
    keyboard.write_all(b"wrong\x15hello\n").unwrap();
    vmm.wait_for_console("init: heard hello");
    assert!(!vmm.console().contains("heard wrong"), "{}", vmm.console());
    let modes = termios::tcgetattr(&terminal).unwrap().local_modes;
    assert!(!modes.intersects(LocalModes::ICANON | LocalModes::ISIG));

    // What is typed meanwhile waits for the guest.
    let sock = vmm.dir.join("api.sock");
    assert_eq!(api(&sock, "POST", "/v1/pause-vm", None).0, 200);
    keyboard.write_all(b"again\n").unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(!vmm.console().contains("again"), "{}", vmm.console());
    assert_eq!(api(&sock, "POST", "/v1/resume-vm", None).0, 200);
    vmm.wait_for_console("init: heard again");

    keyboard.write_all(b"exit\n").unwrap();
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "log:\n{}", vmm.log());
    let modes = termios::tcgetattr(&terminal).unwrap().local_modes;
    assert!(modes.contains(LocalModes::ICANON | LocalModes::ISIG));
    // Linux resets the console before its very last message, so this is the end.
    vmm.wait_for_console("init: read 0, wrote 0, fsync 0");
    assert!(vmm.dir.join("serial.log").exists());
}

#[test]
fn a_vm_that_fails_to_start_exits_with_an_error() {
    if !kvm_available() {
        return;
    }
    let mut vmm = Vmm::spawn("a_vm_that_fails_to_start_exits_with_an_error", |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\nlogger.target = \"stderr\"\n\n\
             [machine]\nconsole = \"serial,stdio\"\n\n\
             [machine.boot]\nkernel = \"{}\"\n",
            dir.join("missing-vmlinux").display()
        )
    });
    let status = vmm.wait();
    assert_eq!(status.code(), Some(1), "log:\n{}", vmm.log());
    assert!(
        vmm.log().contains("open kernel image"),
        "log:\n{}",
        vmm.log()
    );
}

/// Returns how many seccomp filters each thread of the VMM has installed or inherited in it.
fn filters(vmm: &Vmm) -> BTreeMap<String, u32> {
    let count = |status: &str| -> u32 {
        let count = status
            .lines()
            .find_map(|line| line.strip_prefix("Seccomp_filters:"));
        count.unwrap().trim().parse().unwrap()
    };
    // Those of this process, which the VMM has too.
    let inherited = count(&fs::read_to_string("/proc/self/status").unwrap());
    let tasks = fs::read_dir(format!("/proc/{}/task", vmm.child.id())).unwrap();
    tasks
        .map(|task| {
            let status = fs::read_to_string(task.unwrap().path().join("status")).unwrap();
            let name = status.lines().next().unwrap().strip_prefix("Name:\t");
            (name.unwrap().to_owned(), count(&status) - inherited)
        })
        // Belongs to KVM and never leaves the kernel.
        .filter(|(name, _)| name != "kvm-nx-lpage-re")
        .collect()
}

#[test]
fn every_thread_is_confined_unless_told_otherwise() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    // `vmm-main` hands its filter down.
    let expected = [
        ("api-server", 1),
        ("console", 2),
        ("console-02.0", 2),
        // The main thread.
        ("dragonball-evol", 1),
        ("disk-01.0", 2),
        ("logger", 1),
        ("signals", 1),
        ("vcpu-0", 2),
        ("vmm-main", 1),
    ];
    let expected = expected.map(|(name, count)| (name.to_owned(), count));
    for mode in ["enforce", "log", "off"] {
        let test = format!("every_thread_is_confined_{mode}");
        let vmm = Vmm::spawn(&test, |dir| {
            let disk = dir.join("disk.img");
            fs::write(&disk, [0; 4096]).unwrap();
            format!(
                "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\nseccomp = \"{mode}\"\n\n\
                 [machine]\nconsole = \"virtio,stdio\"\n\n\
                 [machine.boot]\nkernel = \"{}\"\ncmdline = \"console=hvc0 panic=0\"\n\n\
                 [[machine.disks]]\nid = \"disk\"\npath = \"{}\"\n",
                dir.join("api.sock").display(),
                kernel.display(),
                disk.display()
            )
        });
        vmm.wait_for_console("Unable to mount root fs");
        let is_off = mode == "off";
        let expected = expected
            .clone()
            .map(|(name, count)| (name, if is_off { 0 } else { count }));
        // The main thread waits for the VMM on another one, which inherits its filter.
        let expected: BTreeMap<_, _> = expected
            .into_iter()
            .chain([("tokio-rt-worker".to_owned(), u32::from(!is_off))])
            .collect();
        // The main thread confines itself last.
        let deadline = Instant::now() + Duration::from_secs(5);
        while filters(&vmm) != expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(filters(&vmm), expected, "{mode}");
    }
}

#[test]
fn a_log_nobody_reads_blocks_nothing() {
    if !kvm_available() {
        return;
    }
    // Full from the start, so the first record already blocks the `logger` thread.
    let (_reader, mut pipe) = io::pipe().unwrap();
    let capacity = rustix::pipe::fcntl_setpipe_size(&pipe, 4096).unwrap();
    pipe.write_all(&vec![b'\n'; capacity]).unwrap();

    let mut vmm = Vmm::spawn_with_stderr(
        "a_log_nobody_reads_blocks_nothing",
        |dir| {
            format!(
                "[dragonball]\nkvm_dev = \"/dev/kvm\"\napi_sock = \"{}\"\n\
                 logger.target = \"stderr\"\n",
                dir.join("api.sock").display()
            )
        },
        |_| pipe.into(),
    );
    let sock = vmm.dir.join("api.sock");
    vmm.wait_until("the API socket", || sock.exists());

    // Every failed start logs one record; make them overflow the queue of 8192.
    let boot = json!({ "kernel": "/missing-vmlinux" });
    assert_eq!(api(&sock, "PUT", "/v1/boot", Some(boot)).0, 200);
    assert_eq!(api(&sock, "PUT", "/v1/cpus", Some(json!(255))).0, 200);
    for _ in 0..8200 {
        assert_eq!(api(&sock, "POST", "/v1/start-vm", None).0, 400);
    }

    let update = json!({ "format": "json" });
    let (status, error) = api(&sock, "PATCH", "/v1/logger", Some(update));
    assert_eq!(status, 200, "{error}");
    assert_eq!(state(&sock), "configuring");

    vmm.signal(Signal::TERM);
    assert_eq!(vmm.wait().code(), Some(0));
}
