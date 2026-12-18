//! End-to-end lifecycle tests that run the `dragonball-evolved` binary against `/dev/kvm`.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rustix::process::{Pid, Signal};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Command line that keeps a guest without a root disk running after its mount panic.
const IDLE_CMDLINE: &str = "console=ttyS0 panic=0";

fn kvm_available() -> bool {
    let available = Path::new("/dev/kvm").exists();
    if !available {
        eprintln!("skipping: /dev/kvm is not available");
    }
    available
}

fn guest_kernel() -> Option<PathBuf> {
    let path = match std::env::var_os("DBE_GUEST_KERNEL") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/target/vmlinux")),
    };
    let found = kvm_available() && path.is_file();
    if !found {
        eprintln!("skipping: no guest kernel at {}", path.display());
    }
    found.then_some(path)
}

/// A VMM process whose serial console is collected from its stdout.
struct Vmm {
    child: Child,
    console: Arc<Mutex<Vec<u8>>>,
    dir: PathBuf,
}

impl Vmm {
    /// Writes `config` into a fresh directory named after the test and starts the VMM with it.
    fn spawn(test: &str, config: impl FnOnce(&Path) -> String) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("vm.toml");
        fs::write(&config_path, config(&dir)).unwrap();

        let mut child = Command::new(env!("CARGO_BIN_EXE_dragonball-evolved"))
            .arg("--config")
            .arg(&config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(dir.join("stderr.txt")).unwrap())
            .spawn()
            .unwrap();

        let console = Arc::new(Mutex::new(Vec::new()));
        let mut stdout = child.stdout.take().unwrap();
        let sink = console.clone();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self {
            child,
            console,
            dir,
        }
    }

    fn console(&self) -> String {
        String::from_utf8_lossy(&self.console.lock().unwrap()).into_owned()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("stderr.txt")).unwrap_or_default()
    }

    fn wait_until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nlog:\n{}",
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

/// Sends one HTTP request over the API socket and returns the status code and JSON body.
fn api(sock: &Path, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let mut stream = UnixStream::connect(sock).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn state(sock: &Path) -> Value {
    let (status, info) = api(sock, "GET", "/v1/", None);
    assert_eq!(status, 200, "{info}");
    info["state"].clone()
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

#[test]
fn sigterm_stops_a_running_vm() {
    let Some(kernel) = guest_kernel() else {
        return;
    };
    let mut vmm = Vmm::spawn("sigterm_stops_a_running_vm", |_| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\nlogger.target = \"stderr\"\n\n\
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
}

#[test]
fn a_vm_that_fails_to_start_exits_with_an_error() {
    if !kvm_available() {
        return;
    }
    let mut vmm = Vmm::spawn("a_vm_that_fails_to_start_exits_with_an_error", |dir| {
        format!(
            "[dragonball]\nkvm_dev = \"/dev/kvm\"\nlogger.target = \"stderr\"\n\n\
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
