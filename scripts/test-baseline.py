#!/usr/bin/env python3
"""Build a local PVH guest and exercise baseline VMM acceptance over UDS REST.

--self-test tests the harness and host-safe guest probe, NOT a booted guest.
--build-guest SOURCE --build-only creates assets without running a VMM.
Lifecycle snapshot routes below are provisional until integration lands.
"""

import argparse
import http.client
import io
import json
import os
from pathlib import Path
import select
import shlex
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest


RECORD_SIZE = 4096
RECORD_OFFSET = 4096
DISK_SIZE = 64 * 1024 * 1024
RAM_SIZE = 1024 * 1024
MASK64 = (1 << 64) - 1
KERNEL_CMDLINE = "console=hvc0 rdinit=/init panic=-1"
GUEST_SOURCE = Path(__file__).resolve().with_name("guest-init.c")
KERNEL_OPTIONS = (
    "64BIT SMP PRINTK BUG ELF_CORE BINFMT_ELF BLOCK BLK_DEV BLK_DEV_INITRD "
    "RD_GZIP DEVTMPFS DEVTMPFS_MOUNT PROC_FS SYSFS TMPFS SHMEM FUTEX "
    "POSIX_TIMERS MULTIUSER TTY VT UNIX98_PTYS SERIAL_8250 SERIAL_8250_CONSOLE "
    "SERIAL_EARLYCON HYPERVISOR_GUEST PARAVIRT KVM_GUEST XEN XEN_PVH PVH "
    "ACPI PCI PCI_MMCONFIG PCI_MSI PCI_DIRECT VIRTIO_MENU VIRTIO_PCI "
    "VIRTIO_BLK VIRTIO_CONSOLE ACPI_BUTTON ACPI_PROCESSOR PM KALLSYMS SLUB"
).split()
KERNEL_DISABLED = (
    "XEN_PV XEN_PVHVM_GUEST XEN_DOM0 MODULES LOCALVERSION_AUTO RANDOMIZE_BASE "
    "RELOCATABLE DEBUG_INFO SLUB_TINY"
).split()
REQUIRED_OPTIONS = (
    "64BIT X86_64 SMP XEN XEN_PVH PVH ACPI PCI PCI_MMCONFIG PCI_MSI "
    "VIRTIO_PCI VIRTIO_BLK VIRTIO_CONSOLE BLK_DEV_INITRD BINFMT_ELF "
    "DEVTMPFS PROC_FS SYSFS TTY PRINTK"
).split()
# Only these route names/payloads should need adapting to the integrated API.
PAUSE = "/v1/pause-vm"
RESUME = "/v1/resume-vm"
SAVE = "/v1/save-snapshot"
RESTORE = "/v1/restore-snapshot"


class Failure(RuntimeError):
    pass


class Deadline(Failure):
    pass


def require(condition, message):
    if not condition:
        raise Failure(message)


def fnv64(data):
    value = 14695981039346656037
    for byte in data:
        value = ((value ^ byte) * 1099511628211) & MASK64
    return f"{value:016x}"


def disk_record(value):
    require(0 <= value <= MASK64, "record value must fit u64")
    data = bytearray((value + i * 29) & 255 for i in range(RECORD_SIZE))
    header = f"DBEV1 value={value}\n".encode("ascii")
    data[:len(header)] = header
    return bytes(data)


def ram_hash(seed):
    return fnv64(((seed + i * 17) ^ (i >> 8)) & 255 for i in range(RAM_SIZE))


def elf_segments(path):
    data = Path(path).read_bytes()
    require(len(data) >= 64 and data[:6] == b"\x7fELF\x02\x01",
            f"not a little-endian ELF64 image: {path}")
    kind, machine = struct.unpack_from("<HH", data, 16)
    require(kind == 2 and machine == 62, f"expected x86-64 ET_EXEC: {path}")
    phoff = struct.unpack_from("<Q", data, 32)[0]
    entsize, count = struct.unpack_from("<HH", data, 54)
    require(entsize >= 56 and phoff + count * entsize <= len(data), "invalid ELF headers")
    result = []
    for i in range(count):
        entry = struct.unpack_from("<IIQQQQQQ", data, phoff + i * entsize)
        require(entry[2] + entry[5] <= len(data), "ELF segment extends past image")
        result.append((entry[0], data[entry[2]:entry[2] + entry[5]]))
    return result


def check_pvh_kernel(path):
    for kind, data in elf_segments(path):
        if kind != 4:  # PT_NOTE
            continue
        offset = 0
        while offset + 12 <= len(data):
            namesize, descsize, note_type = struct.unpack_from("<III", data, offset)
            offset += 12
            end_name = offset + namesize
            desc_offset = (end_name + 3) & ~3
            end_desc = desc_offset + descsize
            require(end_desc <= len(data), "truncated ELF note")
            if data[offset:end_name].rstrip(b"\0") == b"Xen" and note_type == 18:
                require(descsize >= 4 and int.from_bytes(data[desc_offset:end_desc], "little") != 0,
                        "PVH physical entry is empty")
                return
            offset = (end_desc + 3) & ~3
    raise Failure(f"missing Xen PHYS32_ENTRY note in {path}")


def cpio_entry(name, mode, payload=b"", inode=1, major=0, minor=0):
    encoded = name.encode("ascii") + b"\0"
    fields = (inode, mode, 0, 0, 2 if stat.S_ISDIR(mode) else 1, 0, len(payload),
              0, 0, major, minor, len(encoded), 0)
    header = b"070701" + b"".join(f"{value:08x}".encode("ascii") for value in fields)
    record = header + encoded
    record += b"\0" * (-len(record) % 4)
    record += payload
    return record + b"\0" * (-len(payload) % 4)


def initramfs_bytes(init):
    entries = [(".", stat.S_IFDIR | 0o755, b"", 0, 0),
               ("dev", stat.S_IFDIR | 0o755, b"", 0, 0),
               ("proc", stat.S_IFDIR | 0o755, b"", 0, 0),
               ("sys", stat.S_IFDIR | 0o755, b"", 0, 0),
               ("tmp", stat.S_IFDIR | 0o1777, b"", 0, 0),
               ("dev/console", stat.S_IFCHR | 0o600, b"", 5, 1),
               ("init", stat.S_IFREG | 0o755, init, 0, 0)]
    data = b"".join(cpio_entry(name, mode, payload, i, major, minor)
                    for i, (name, mode, payload, major, minor) in enumerate(entries, 1))
    data += cpio_entry("TRAILER!!!", 0, inode=0)
    return data + b"\0" * (-len(data) % 512)


def compile_guest(output):
    command = ["gcc", "-std=c11", "-O2", "-static", "-Wall", "-Wextra", "-Werror",
               "-o", str(output), str(GUEST_SOURCE)]
    print("+ " + shlex.join(command), flush=True)
    subprocess.run(command, check=True)
    require(all(kind != 3 for kind, _ in elf_segments(output)), "guest init must be static")
    subprocess.run([str(output), "--self-test"], check=True)


def build_guest(source, output, jobs):
    source = source.resolve(strict=True)
    output = output.resolve()
    require((source / "Makefile").is_file() and (source / "scripts/config").is_file(),
            "--build-guest requires a local Linux source tree")
    require(not output.is_relative_to(source) and not source.is_relative_to(output),
            "guest output must be separate from the read-only Linux source tree")
    require(output.parent.is_dir(), f"output parent does not exist: {output.parent}")
    output.mkdir(exist_ok=True)
    kernel_output = output / "linux-build"
    kernel_output.mkdir(exist_ok=True)
    config = kernel_output / ".config"
    make = ["make", "-C", str(source), f"O={kernel_output}", "ARCH=x86_64", "LOCALVERSION=",
            f"KCONFIG_CONFIG={config}", "KBUILD_BUILD_VERSION=1", "KBUILD_BUILD_USER=baseline",
            "KBUILD_BUILD_HOST=validation", "KBUILD_BUILD_TIMESTAMP=Thu Jan 1 00:00:00 UTC 1970"]
    log_path = output / "kernel-build.log"
    with log_path.open("wb") as log:
        def run(command):
            print("+ " + shlex.join(command), flush=True)
            result = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT)
            require(result.returncode == 0, f"kernel build failed; inspect {log_path}")
        run(make + ["tinyconfig"])
        options = [str(source / "scripts/config"), "--file", str(config)]
        for name in KERNEL_OPTIONS:
            options += ["-e", name]
        for name in KERNEL_DISABLED:
            options += ["-d", name]
        options += ["--set-val", "NR_CPUS", "4", "--set-str", "LOCALVERSION", "-baseline"]
        run(options)
        run(make + ["olddefconfig"])
        text = config.read_text()
        for name in REQUIRED_OPTIONS:
            require(f"CONFIG_{name}=y\n" in text, f"required CONFIG_{name} not built in")
        require("CONFIG_NR_CPUS=4\n" in text, "kernel must support at least two CPUs")
        run(make + [f"-j{jobs}", "vmlinux"])
    kernel = kernel_output / "vmlinux"
    check_pvh_kernel(kernel)
    init = output / "guest-init"
    compile_guest(init)
    initrd = output / "initramfs.cpio"
    initrd.write_bytes(initramfs_bytes(init.read_bytes()))
    print(f"ASSETS kernel={kernel} initrd={initrd} config={config}", flush=True)
    return kernel, initrd


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path, timeout):
        super().__init__("localhost", timeout=timeout)
        self.path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


class Api:
    def __init__(self, path, timeout=5):
        self.path = path
        self.timeout = timeout

    def request(self, method, route, value=None, expected=(200, 204), raw=None):
        body = raw if raw is not None else b"" if value is None else json.dumps(value).encode()
        connection = UnixHTTP(self.path, self.timeout)
        try:
            connection.request(method, route, body, {"Content-Type": "application/json"})
            response = connection.getresponse()
            data = response.read()
            require(response.status in expected,
                    f"{method} {route}: HTTP {response.status}, expected {expected}: {data[:2048]!r}")
            return json.loads(data) if data else None
        finally:
            connection.close()

    def disconnected_clients(self):
        requests = [b"GET /v1/ HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
                    b"PUT /v1/cpus HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\n{"]
        for request in requests:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                client.settimeout(self.timeout)
                client.connect(str(self.path))
                client.sendall(request)
                # Closing both complete and truncated requests tests cancellation isolation.


class Console:
    def __init__(self, read_fd, write_fd, transcript, alive=lambda: None):
        self.read_fd = read_fd
        self.write_fd = write_fd
        self.transcript = transcript
        self.alive = alive
        self.buffer = bytearray()

    def send(self, line, timeout=5):
        data = memoryview((line + "\n").encode("ascii"))
        deadline = time.monotonic() + timeout
        while data:
            self.alive()
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([], [self.write_fd], [], remaining)[1]:
                raise Deadline("console input timed out")
            count = os.write(self.write_fd, data)
            require(count > 0, "console input disconnected")
            data = data[count:]

    def expect(self, event, timeout=30):
        deadline = time.monotonic() + timeout
        while True:
            while b"\n" in self.buffer:
                raw, _, self.buffer = self.buffer.partition(b"\n")
                line = raw.decode("utf-8", errors="replace").strip("\r")
                if not line.startswith("DBEV "):
                    continue
                parts = line.split()
                observed = parts[1] if len(parts) > 1 else ""
                if observed == "PCI" and event == "READY":
                    continue
                require(observed == event, f"expected guest {event}, received {line!r}")
                fields = {}
                for part in parts[2:]:
                    if "=" in part:
                        name, value = part.split("=", 1)
                        require(name not in fields, f"duplicate guest field: {name}")
                        fields[name] = value
                    else:
                        fields.setdefault("result", part)
                print("[guest] " + line, flush=True)
                return fields
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.read_fd], [], [], remaining)[0]:
                self.alive()
                raise Deadline(f"waiting for guest {event} timed out")
            # Drain a final POWEROFF marker even if the VMM has already exited.
            data = os.read(self.read_fd, 65536)
            require(data, f"console disconnected while waiting for {event}")
            self.transcript.write(data)
            self.transcript.flush()
            self.buffer.extend(data)
            require(len(self.buffer) <= 1024 * 1024, "console line exceeds one MiB")

    def command(self, line, event=None, timeout=30):
        self.send(line)
        return self.expect(event or line.split()[0], timeout)


class Vmm:
    def __init__(self, binary, directory, label, console_mode, timeout):
        self.label = label
        self.timeout = timeout
        self.console_mode = console_mode
        self.api_path = directory / f"api-{label}.sock"
        self.console_path = directory / "console.sock"
        self.log = (directory / f"vmm-{label}.log").open("wb")
        self.transcript = (directory / f"console-{label}.log").open("wb")
        self.socket = None
        self.console = None
        environment = {key: value for key, value in os.environ.items()
                       if not key.startswith("DRAGONBALL_")}
        command = [str(binary), "--api-sock", str(self.api_path)]
        print("+ " + shlex.join(command), flush=True)
        try:
            output = subprocess.PIPE if console_mode == "stdio" else self.log
            self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=output,
                                            stderr=self.log, env=environment)
        except BaseException:
            self.log.close()
            self.transcript.close()
            raise
        self.api = Api(self.api_path)
        if console_mode == "stdio":
            self.console = Console(self.process.stdout.fileno(), self.process.stdin.fileno(),
                                   self.transcript, self.assert_alive)

    def assert_alive(self):
        code = self.process.poll()
        require(code is None, f"VMM {self.label} exited early with code {code}")

    def wait_api(self):
        deadline = time.monotonic() + self.timeout
        while True:
            self.assert_alive()
            if self.api_path.exists():
                try:
                    self.api.request("GET", "/v1/")
                    return
                except (FileNotFoundError, ConnectionRefusedError):
                    pass
            if time.monotonic() >= deadline:
                raise Deadline(f"API socket did not become ready: {self.api_path}")
            # A bounded startup readiness wait, not a retry of failed API operations.
            select.select([], [], [], 0.02)

    def attach_console(self):
        if self.console is not None:
            return self.console
        deadline = time.monotonic() + self.timeout
        while True:
            self.assert_alive()
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.settimeout(1)
            try:
                client.connect(str(self.console_path))
            except (FileNotFoundError, ConnectionRefusedError):
                client.close()
                if time.monotonic() >= deadline:
                    raise Deadline(f"console not listening after Build/Restore: {self.console_path}")
                select.select([], [], [], 0.02)
                continue
            client.setblocking(True)
            self.socket = client
            self.console = Console(client.fileno(), client.fileno(), self.transcript, self.assert_alive)
            return self.console

    def exited(self):
        try:
            code = self.process.wait(timeout=self.timeout)
        except subprocess.TimeoutExpired as error:
            raise Deadline(f"VMM {self.label} did not exit") from error
        require(code == 0, f"VMM {self.label} exited with code {code}")

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        if self.socket is not None:
            self.socket.close()
        self.process.stdin.close()
        if self.process.stdout is not None:
            self.process.stdout.close()
        self.log.close()
        self.transcript.close()
        for path in (self.api_path, self.console_path):
            if path.exists() and stat.S_ISSOCK(path.lstat().st_mode):
                path.unlink()


def configure(vmm, kernel, initrd, disk, read_only):
    vmm.wait_api()
    vmm.api.request("PUT", "/v1/cpus", 2)
    vmm.api.request("PUT", "/v1/memory-mib", 256)
    target = "stdio" if vmm.console_mode == "stdio" else f"unix={vmm.console_path}"
    vmm.api.request("PUT", "/v1/console", target)
    vmm.api.request("PUT", "/v1/boot", {"kernel": str(kernel), "initrd": str(initrd),
                                        "cmdline": KERNEL_CMDLINE})
    vmm.api.request("POST", "/v1/disks", {"id": "baseline", "path": str(disk),
                                          "read_only": read_only, "root": False})
    vmm.api.request("POST", "/v1/build-vm")
    console = vmm.attach_console()
    vmm.api.request("POST", "/v1/start-vm")
    fields = console.expect("READY", vmm.timeout)
    expected = {"cpus": "2", "acpi": "4", "ecam": "1", "pci": "virtio-pci", "disk": "vda",
                "bytes": str(DISK_SIZE), "ro": str(int(read_only))}
    require(fields == expected, f"guest discovery mismatch: {fields}")
    return console


def create_disk(path, value):
    with path.open("xb") as file:
        file.truncate(DISK_SIZE)
        file.seek(RECORD_OFFSET)
        file.write(disk_record(value))
        file.flush()
        os.fsync(file.fileno())


def check_host_disk(path, value):
    with path.open("rb") as file:
        file.seek(RECORD_OFFSET)
        data = file.read(RECORD_SIZE)
    require(data == disk_record(value), f"host backing disk mismatch for value {value}")


def check_read(console, value):
    fields = console.command("READ")
    require(fields == {"value": str(value), "hash": fnv64(disk_record(value))},
            f"guest disk read mismatch: {fields}")


def check_write(console, value, writes):
    fields = console.command(f"WRITE {value}")
    require(fields == {"value": str(value), "hash": fnv64(disk_record(value)), "writes": str(writes)},
            f"guest disk write mismatch: {fields}")
    require(console.command("FLUSH") == {"result": "OK"}, "guest disk flush failed")


def check_counter(console, value, writes):
    fields = console.command("COUNTER")
    require(fields == {"value": str(value), "writes": str(writes)},
            f"guest RAM counters discontinuous: {fields}")


def check_error_isolation(vmm, console):
    vmm.api.request("GET", "/v1/no-such-route", expected=(404,))
    vmm.api.request("POST", "/v1/", expected=(405,))
    vmm.api.request("PUT", "/v1/cpus", raw=b"{", expected=(400,))
    vmm.api.request("PUT", "/v1/cpus", "not-a-number", expected=(400,))
    vmm.api.disconnected_clients()
    for _ in range(16):
        console.command("PING", "PONG")
    vmm.api.request("GET", "/v1/")
    vmm.assert_alive()


def baseline(args, directory):
    disk = directory / "disk.raw"
    snapshot = directory / "snapshot"
    create_disk(disk, 5)
    first = Vmm(args.binary, directory, "original", args.console_mode, args.timeout)
    try:
        console = configure(first, args.kernel, args.initrd, disk, False)
        console.command("PING", "PONG")
        check_read(console, 5)
        check_write(console, 41, 1)
        check_write(console, 42, 2)
        check_read(console, 42)
        check_host_disk(disk, 42)
        check_counter(console, 1, 2)
        check_counter(console, 2, 2)
        seed = 305419896
        expected_ram = {"seed": str(seed), "hash": ram_hash(seed)}
        require(console.command(f"SETRAM {seed}", "RAM") == expected_ram, "RAM setup mismatch")
        check_error_isolation(first, console)
        first.api.request("POST", PAUSE)
        console.send("PING")
        try:
            console.expect("PONG", 0.25)
        except Deadline:
            pass
        else:
            raise Failure("guest continued to execute while paused")
        first.api.request("POST", RESUME)
        console.expect("PONG", args.timeout)
        check_counter(console, 3, 2)
        first.api.request("POST", PAUSE)
        first.api.request("POST", SAVE, {"path": str(snapshot)})
        require(snapshot.exists(), "SaveSnapshot did not create its artifact")
        if args.check_duplicate_snapshot:
            first.api.request("POST", SAVE, {"path": str(snapshot)}, expected=(400,))
        first.api.request("POST", "/v1/shutdown-vmm")
        first.exited()
    finally:
        first.close()
    check_host_disk(disk, 42)
    restored = Vmm(args.binary, directory, "restored", args.console_mode, args.timeout)
    try:
        restored.wait_api()
        # No configure/build/start here: only the snapshot may reconstruct the VM.
        restored.api.request("POST", RESTORE, {"path": str(snapshot)})
        console = restored.attach_console()
        restored.api.request("POST", RESUME)
        console.command("PING", "PONG")
        require(console.command("RAM") == expected_ram, "restored RAM sentinel mismatch")
        check_counter(console, 4, 2)
        check_read(console, 42)
        check_write(console, 43, 3)
        check_read(console, 43)
        check_counter(console, 5, 3)
        check_host_disk(disk, 43)
        check_error_isolation(restored, console)
        console.command("POWEROFF")
        restored.exited()
    finally:
        restored.close()
    check_host_disk(disk, 43)


def readonly_case(args, directory):
    disk = directory / "readonly.raw"
    create_disk(disk, 71)
    vmm = Vmm(args.binary, directory, "readonly", args.console_mode, args.timeout)
    try:
        console = configure(vmm, args.kernel, args.initrd, disk, True)
        check_read(console, 71)
        fields = console.command("WRITE 72", "WRITE_ERR")
        require(fields.get("ro") == "1" and int(fields.get("errno", "0")) in (1, 5, 9, 13, 30),
                f"unexpected read-only error: {fields}")
        check_read(console, 71)
        check_counter(console, 1, 0)
        check_error_isolation(vmm, console)
        check_host_disk(disk, 71)
        console.command("POWEROFF")
        vmm.exited()
    finally:
        vmm.close()
    check_host_disk(disk, 71)


class HarnessTests(unittest.TestCase):
    def test_record_and_ram_hashes(self):
        self.assertEqual(fnv64(disk_record(42)), "8d7b34c4ae5ad9e2")
        self.assertEqual(ram_hash(123), "0f0ef319f9f92325")
        self.assertNotEqual(disk_record(42), disk_record(43))
        with self.assertRaises(Failure):
            disk_record(-1)

    def test_initramfs_is_deterministic_and_root_owned(self):
        archive = initramfs_bytes(b"probe")
        self.assertEqual(archive, initramfs_bytes(b"probe"))
        self.assertEqual(len(archive) % 512, 0)
        offset = 0
        entries = {}
        while archive[offset:offset + 6] == b"070701":
            fields = [int(archive[offset + 6 + i * 8:offset + 14 + i * 8], 16) for i in range(13)]
            name_start = offset + 110
            name = archive[name_start:name_start + fields[11] - 1].decode("ascii")
            payload_start = (name_start + fields[11] + 3) & ~3
            payload = archive[payload_start:payload_start + fields[6]]
            self.assertEqual(fields[2:4], [0, 0])
            self.assertEqual(fields[5], 0)
            entries[name] = (fields, payload)
            offset = (payload_start + fields[6] + 3) & ~3
            if name == "TRAILER!!!":
                break
        self.assertEqual(entries["init"][0][1], stat.S_IFREG | 0o755)
        self.assertEqual(entries["init"][1], b"probe")
        self.assertEqual(entries["dev/console"][0][9:11], [5, 1])
        self.assertIn("TRAILER!!!", entries)

    def test_console_real_byte_stream_and_timeout(self):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        transcript = io.BytesIO()
        console = Console(left.fileno(), left.fileno(), transcript)
        right.sendall(b"[0.1] printk\nDBEV PO")
        right.sendall(b"NG\r\n")
        self.assertEqual(console.expect("PONG", 1), {})
        console.send("PING")
        self.assertEqual(right.recv(1024), b"PING\n")
        with self.assertRaises(Deadline):
            console.expect("PONG", 0.01)
        right.sendall(b"DBEV FATAL vda errno=5\n")
        with self.assertRaises(Failure):
            console.expect("READY", 1)
        self.assertIn(b"DBEV PONG", transcript.getvalue())

    def test_final_poweroff_marker_is_drained_after_exit(self):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        def exited():
            raise Failure("process has exited")
        console = Console(left.fileno(), left.fileno(), io.BytesIO(), exited)
        right.sendall(b"DBEV POWEROFF\n")
        right.shutdown(socket.SHUT_WR)
        self.assertEqual(console.expect("POWEROFF", 1), {})

    def test_subprocess_early_exit_has_bounded_cleanup(self):
        with tempfile.TemporaryDirectory(prefix="dbev-process-") as temporary:
            vmm = Vmm(Path("/usr/bin/false"), Path(temporary), "test", "stdio", 1)
            try:
                with self.assertRaises(Failure):
                    vmm.wait_api()
            finally:
                vmm.close()
            self.assertEqual(vmm.process.returncode, 1)

    def test_reboot_is_not_snapshot_success(self):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        console = Console(left.fileno(), left.fileno(), io.BytesIO())
        right.sendall(b"DBEV READY cpus=2\n")
        with self.assertRaises(Failure):
            console.expect("PONG", 1)

    def test_unix_rest_request_and_error_status(self):
        with tempfile.TemporaryDirectory(prefix="dbev-http-") as temporary:
            path = Path(temporary) / "api.sock"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
                listener.bind(str(path))
                listener.listen(1)
                listener.settimeout(5)
                observed = []
                errors = []
                def serve():
                    try:
                        for status in (200, 400):
                            with listener.accept()[0] as client:
                                client.settimeout(5)
                                data = bytearray()
                                while b"\r\n\r\n" not in data:
                                    chunk = client.recv(4096)
                                    if not chunk:
                                        raise Failure("test client closed early")
                                    data.extend(chunk)
                                header, body = data.split(b"\r\n\r\n", 1)
                                length = int(next(line.split(b":", 1)[1] for line in header.split(b"\r\n")
                                                  if line.lower().startswith(b"content-length:")))
                                while len(body) < length:
                                    body += client.recv(4096)
                                observed.append((header.split(b"\r\n")[0], json.loads(body)))
                                client.sendall(f"HTTP/1.1 {status} Test\r\nContent-Length: 4\r\n\r\nnull".encode())
                    except BaseException as error:
                        errors.append(error)
                worker = threading.Thread(target=serve, daemon=True)
                worker.start()
                api = Api(path, 2)
                api.request("PUT", "/v1/cpus", 2)
                with self.assertRaises(Failure):
                    api.request("POST", SAVE, {"path": "/tmp/snapshot"})
                worker.join(5)
                self.assertFalse(worker.is_alive())
                self.assertEqual(errors, [])
                self.assertEqual(observed, [(b"PUT /v1/cpus HTTP/1.1", 2),
                                            (b"POST /v1/save-snapshot HTTP/1.1", {"path": "/tmp/snapshot"})])

    def test_static_guest_host_safe_self_test(self):
        with tempfile.TemporaryDirectory(prefix="dbev-init-test-") as temporary:
            output = Path(temporary) / "init"
            compile_guest(output)
            result = subprocess.run([str(output)], capture_output=True, check=False)
            self.assertEqual(result.returncode, 1)
            self.assertIn(b"must run as PID 1", result.stderr)
            with self.assertRaises(Failure):
                check_pvh_kernel(output)


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, help="VMM executable (required for acceptance)")
    parser.add_argument("--kernel", type=Path, help="PVH ELF64 vmlinux")
    parser.add_argument("--initrd", type=Path, help="initramfs containing the guest probe as /init")
    parser.add_argument("--build-guest", type=Path, metavar="LINUX_SOURCE", help="build from read-only local sources")
    parser.add_argument("--guest-output", type=Path, help="persistent isolated guest asset directory")
    parser.add_argument("--build-only", action="store_true", help="build assets, do not launch a VMM")
    parser.add_argument("--self-test", action="store_true", help="test harness only; does not validate a Linux boot")
    parser.add_argument("--jobs", type=int, default=min(32, os.cpu_count() or 1))
    parser.add_argument("--work-dir", type=Path, default=Path("/tmp"), help="existing parent for retained run artifacts")
    parser.add_argument("--timeout", type=float, default=60, help="boot/exit deadline in seconds")
    parser.add_argument("--console-mode", choices=("stdio", "unix"), default="stdio",
                        help="unix requires the console listener to exist after Build/Restore")
    parser.add_argument("--check-read-only", action="store_true", help="also boot a read-only disk case")
    parser.add_argument("--check-duplicate-snapshot", action="store_true", help="require same snapshot path to be rejected")
    args = parser.parse_args()
    if args.jobs < 1 or args.timeout <= 0:
        parser.error("--jobs and --timeout must be positive")
    if args.build_only and not args.build_guest:
        parser.error("--build-only requires --build-guest")
    if not args.self_test and not args.build_only and not args.binary:
        parser.error("--binary is required for acceptance")
    return args


def main():
    args = parse_args()
    if args.self_test:
        result = unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(HarnessTests))
        print("HARNESS SELF-TEST ONLY: no KVM guest boot was attempted", flush=True)
        return 0 if result.wasSuccessful() else 1
    if args.build_guest:
        output = args.guest_output or Path(tempfile.mkdtemp(prefix="dbev-guest-"))
        kernel, initrd = build_guest(args.build_guest, output, args.jobs)
        args.kernel = args.kernel or kernel
        args.initrd = args.initrd or initrd
    if args.build_only:
        print("BUILD ONLY: assets built; VMM guest acceptance was not run", flush=True)
        return 0
    require(args.kernel and args.initrd, "--kernel and --initrd are required unless --build-guest is used")
    args.binary = args.binary.resolve(strict=True)
    args.kernel = args.kernel.resolve(strict=True)
    args.initrd = args.initrd.resolve(strict=True)
    require(os.access(args.binary, os.X_OK), "VMM binary is not executable")
    check_pvh_kernel(args.kernel)
    require(args.initrd.is_file() and args.initrd.stat().st_size > 0, "initrd is missing or empty")
    require(args.work_dir.is_dir(), "--work-dir parent must exist")
    kvm = os.open("/dev/kvm", os.O_RDWR | os.O_CLOEXEC)
    os.close(kvm)
    directory = Path(tempfile.mkdtemp(prefix="dbev-baseline-", dir=args.work_dir.resolve()))
    require(len(os.fsencode(directory / "api-original.sock")) < 108, "run directory exceeds UDS path limit")
    print(f"ARTIFACTS {directory}", flush=True)
    baseline(args, directory)
    if args.check_read_only:
        readonly_case(args, directory)
    print("PASS: real guest boot, console, disk, pause, cross-process snapshot/restore and poweroff", flush=True)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (Failure, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        sys.exit(1)
