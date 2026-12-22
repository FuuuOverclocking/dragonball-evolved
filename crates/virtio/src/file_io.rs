//! Synchronous I/O between a file and leased guest memory.
//!
//! The functions block for as long as the file takes, so the caller must not be an online QSBR
//! reader.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use memory::{GuestReadLease, GuestWriteLease, RawSegment};

/// Fills the leased memory with what the file has at `offset`. Returns the number of bytes.
pub(crate) fn read_file(file: &File, offset: u64, memory: GuestWriteLease) -> io::Result<usize> {
    let result = transfer(memory.segments(), offset, |iov, offset| {
        // SAFETY: `iov` describes guest memory that the lease keeps mapped and writable. The guest
        // may access it at the same time, as with any device, but no Rust reference points to it.
        unsafe { libc::preadv64(file.as_raw_fd(), iov.as_ptr(), iov.len() as i32, offset) }
    });
    match result {
        Ok(len) => memory.finish(len),
        Err(_) => memory.finish_dirty_all(),
    }
    result
}

/// Writes the leased memory to the file at `offset`.
pub(crate) fn write_file(file: &File, offset: u64, memory: &GuestReadLease) -> io::Result<()> {
    transfer(memory.segments(), offset, |iov, offset| {
        // SAFETY: `iov` describes guest memory that the lease keeps mapped.
        unsafe { libc::pwritev64(file.as_raw_fd(), iov.as_ptr(), iov.len() as i32, offset) }
    })?;
    Ok(())
}

/// Calls `io` until it has transferred all of `segments`, starting at `offset` of the file.
fn transfer(
    segments: &[RawSegment],
    offset: u64,
    io: impl Fn(&[libc::iovec], i64) -> isize,
) -> io::Result<usize> {
    let total = segments.iter().map(|segment| segment.len).sum();
    let mut done = 0;
    while done < total {
        let position = i64::try_from(offset + done as u64)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        match io(&remaining(segments, done), position) {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            len @ 1.. => done += len as usize,
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(total)
}

/// Describes `segments` without their first `skip` bytes, as far as one system call allows.
fn remaining(segments: &[RawSegment], mut skip: usize) -> Vec<libc::iovec> {
    let mut iov = Vec::new();
    for segment in segments {
        let skipped = skip.min(segment.len);
        skip -= skipped;
        if skipped < segment.len {
            iov.push(libc::iovec {
                iov_base: segment.ptr.as_ptr().wrapping_add(skipped).cast(),
                iov_len: segment.len - skipped,
            });
        }
        if iov.len() == libc::UIO_MAXIOV as usize {
            break;
        }
    }
    iov
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ptr::NonNull;

    use memory::RawSegment;

    use super::transfer;

    #[test]
    fn short_transfers_continue_where_they_ended() {
        let mut memory = [0_u8; 100];
        let base = NonNull::new(memory.as_mut_ptr()).unwrap();
        let segment = |start: usize, len| RawSegment {
            ptr: NonNull::new(base.as_ptr().wrapping_add(start)).unwrap(),
            len,
            gpa: 0.into(),
        };
        let segments = [segment(0, 10), segment(50, 10)];
        let calls = RefCell::new(Vec::new());
        let result = transfer(&segments, 1000, |iov, offset| {
            let start = iov[0].iov_base as usize - base.as_ptr() as usize;
            calls.borrow_mut().push((start, iov.len(), offset));
            7
        });
        // The last call claims one byte more than was left, which the total does not include.
        assert_eq!(result.unwrap(), 20);
        assert_eq!(*calls.borrow(), [(0, 2, 1000), (7, 2, 1007), (54, 1, 1014)]);

        let result = transfer(&segments, 0, |_, _| 0);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }
}
