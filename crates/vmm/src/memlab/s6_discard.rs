//! Scenario S6 (partial): discard semantics on a mapped sealed `memfd`.
//!
//! Probes `fallocate(PUNCH_HOLE | KEEP_SIZE)`, `madvise(MADV_REMOVE)`, and
//! `madvise(MADV_DONTNEED)` while the page is mapped via `MAP_SHARED` into both the host
//! reservation and a live KVM memslot.
//!
//! Note on `s6_page_reference_survives_punch_hole`: `vmsplice` takes a kernel page reference via
//! `iov_iter_get_pages2` to approximate DMA pinning semantics without requiring VFIO hardware.
//! True `FOLL_PIN | FOLL_LONGTERM` pinning (io_uring registered buffers, VFIO) is deferred.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;

use primitive::{Gpa, GpaRange, MemslotId, VcpuId};
use rustix::mm;
use rustix::mm::Advice;

use crate::memlab::backing::PAGE_SIZE;
use crate::memlab::guest::{InitialSlot, Lab};
use crate::memlab::interp::Interp;
use crate::memlab::{guest, interp};

const MIB: usize = 0x10_0000;
const ENTRY: Gpa = Gpa::new(0x1000);
const DATA_GPA: u64 = 0x20_0000;
const DATA_FILE_OFFSET: u64 = 0x20_0000;
const PAGE_X: Gpa = Gpa::new(DATA_GPA);
const PAGE_Y: Gpa = Gpa::new(DATA_GPA + PAGE_SIZE as u64);

const VAL_X: u32 = 0x1111_1111;
const VAL_Y: u32 = 0x2222_2222;
const VAL_REFILL: u32 = 0x3333_3333;

fn setup_s6(name: &str) -> (Lab, NonNull<u8>, Interp, u64) {
    let (lab, ptrs) = Lab::new(
        name,
        (4 * MIB) as u64,
        4 * MIB,
        &[
            InitialSlot {
                slot: MemslotId::new(0),
                gpa: GpaRange::from_start_len(0.into(), MIB as u64).unwrap(),
                res_offset: 0,
                file_offset: 0,
            },
            InitialSlot {
                slot: MemslotId::new(1),
                gpa: GpaRange::from_start_len(DATA_GPA.into(), (2 * MIB) as u64).unwrap(),
                res_offset: usize::try_from(DATA_GPA).unwrap(),
                file_offset: DATA_FILE_OFFSET,
            },
        ],
        |_| {},
    );

    let code = interp::program(ENTRY);
    // SAFETY: `ptrs[0]` maps `[0, 1 MiB)` and no vCPU is running yet.
    unsafe { guest::write_bytes(ptrs[0], usize::try_from(ENTRY.raw()).unwrap(), &code) };

    let mut interp = Interp::new(lab.create_vcpu(VcpuId::new(0), ENTRY));
    interp.write(PAGE_X, VAL_X);
    interp.write(PAGE_Y, VAL_Y);
    let before = lab.memfd().allocated_bytes();
    (lab, ptrs[1], interp, before)
}

#[test]
fn s6_punch_hole_on_mapped_memfd_reads_zero() {
    let (lab, data_ptr, mut interp, before) = setup_s6("memlab-s6-punch");

    lab.memfd().punch_hole(DATA_FILE_OFFSET, PAGE_SIZE as u64);
    let after = lab.memfd().allocated_bytes();
    eprintln!("[S6 punch_hole] allocated_bytes before={before} after={after}");

    assert!(
        before
            .checked_sub(after)
            .is_some_and(|freed| freed >= PAGE_SIZE as u64),
        "expected punch_hole to release at least {PAGE_SIZE} bytes (before={before}, after={after})"
    );
    assert_eq!(lab.memfd().pread_u32(DATA_FILE_OFFSET), 0);
    assert_eq!(interp.read(PAGE_X), 0);
    assert_eq!(interp.read(PAGE_Y), VAL_Y);
    // SAFETY: `data_ptr` maps `[0, 2 MiB)` and the vCPU is paused in userspace.
    assert_eq!(unsafe { guest::read_u32(data_ptr, 0) }, 0);

    // Refilling the punched page must work normally afterwards.
    interp.write(PAGE_X, VAL_REFILL);
    assert_eq!(lab.memfd().pread_u32(DATA_FILE_OFFSET), VAL_REFILL);
    assert_eq!(interp.mmio_exits(), 0);
}

#[test]
fn s6_madv_remove_matches_punch_hole() {
    let (lab, data_ptr, mut interp, before) = setup_s6("memlab-s6-madv-remove");

    // SAFETY: `data_ptr` points to a page-aligned `MAP_SHARED` `memfd` mapping of at least
    // `PAGE_SIZE` bytes; the vCPU is paused in userspace.
    unsafe { mm::madvise(data_ptr.as_ptr().cast(), PAGE_SIZE, Advice::LinuxRemove) }.unwrap();
    let after = lab.memfd().allocated_bytes();
    eprintln!("[S6 madv_remove] allocated_bytes before={before} after={after}");

    assert!(
        before
            .checked_sub(after)
            .is_some_and(|freed| freed >= PAGE_SIZE as u64),
        "expected MADV_REMOVE to release at least {PAGE_SIZE} bytes (before={before}, after={after})"
    );
    assert_eq!(lab.memfd().pread_u32(DATA_FILE_OFFSET), 0);
    assert_eq!(interp.read(PAGE_X), 0);
    assert_eq!(interp.read(PAGE_Y), VAL_Y);
    // SAFETY: `data_ptr` maps `[0, 2 MiB)` and the vCPU is paused in userspace.
    assert_eq!(unsafe { guest::read_u32(data_ptr, 0) }, 0);
    assert_eq!(interp.mmio_exits(), 0);
}

#[test]
fn s6_madv_dontneed_on_shared_memfd_keeps_contents() {
    let (lab, data_ptr, mut interp, before) = setup_s6("memlab-s6-madv-dontneed");

    // SAFETY: `data_ptr` points to a page-aligned `MAP_SHARED` `memfd` mapping of at least
    // `PAGE_SIZE` bytes; the vCPU is paused in userspace.
    unsafe { mm::madvise(data_ptr.as_ptr().cast(), PAGE_SIZE, Advice::LinuxDontNeed) }.unwrap();
    let after = lab.memfd().allocated_bytes();
    eprintln!("[S6 madv_dontneed] allocated_bytes before={before} after={after}");

    assert_eq!(after, before);
    assert_eq!(interp.read(PAGE_X), VAL_X);
    assert_eq!(lab.memfd().pread_u32(DATA_FILE_OFFSET), VAL_X);
    assert_eq!(interp.mmio_exits(), 0);
}

#[test]
fn s6_page_reference_survives_punch_hole() {
    let (lab, data_ptr, mut interp, before) = setup_s6("memlab-s6-vmsplice");

    let mut raw_fds = [-1_i32; 2];
    // SAFETY: `raw_fds` is a valid 2-element output array for `pipe2`.
    assert_eq!(
        unsafe { libc::pipe2(raw_fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0,
        "pipe2 failed"
    );
    // SAFETY: `pipe2` succeeded and returned two newly opened owned file descriptors.
    let pipe_r = unsafe { OwnedFd::from_raw_fd(raw_fds[0]) };
    // SAFETY: `pipe2` succeeded and returned two newly opened owned file descriptors.
    let pipe_w = unsafe { OwnedFd::from_raw_fd(raw_fds[1]) };

    let iov = libc::iovec {
        iov_base: data_ptr.as_ptr().cast(),
        iov_len: PAGE_SIZE,
    };
    // SAFETY: `pipe_w` is the write end of a valid pipe and `iov` describes one mapped readable
    // page in `data_ptr`.
    let spliced = unsafe { libc::vmsplice(pipe_w.as_raw_fd(), &raw const iov, 1, 0) };
    assert_eq!(
        spliced,
        isize::try_from(PAGE_SIZE).unwrap(),
        "vmsplice did not reference full page"
    );

    lab.memfd().punch_hole(DATA_FILE_OFFSET, PAGE_SIZE as u64);
    let after = lab.memfd().allocated_bytes();
    eprintln!("[S6 vmsplice+punch_hole] allocated_bytes before={before} after={after}");

    assert_eq!(lab.memfd().pread_u32(DATA_FILE_OFFSET), 0);
    assert_eq!(interp.read(PAGE_X), 0);

    let mut buf = vec![0_u8; PAGE_SIZE];
    let mut read_total = 0;
    while read_total < PAGE_SIZE {
        // SAFETY: `pipe_r` is a valid readable fd and `buf[read_total..]` is writable.
        let n = unsafe {
            libc::read(
                pipe_r.as_raw_fd(),
                buf[read_total..].as_mut_ptr().cast(),
                PAGE_SIZE - read_total,
            )
        };
        assert!(n > 0, "pipe read failed or hit unexpected EOF (ret={n})");
        read_total += usize::try_from(n).unwrap();
    }
    let old_word = u32::from_le_bytes(buf[..4].try_into().unwrap());
    assert_eq!(
        old_word, VAL_X,
        "expected pipe page reference to retain old page contents {VAL_X:#x}, got {old_word:#x}"
    );
    assert_eq!(interp.mmio_exits(), 0);
}
