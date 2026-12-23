//! Copies the memory of a guest from file to file, without the parts that nobody has written.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use rustix::fs;
use rustix::io::Errno;

use crate::task::{CancelFlag, Cancelled};

/// Bytes copied before looking whether to go on, which takes a few milliseconds.
const CHUNK: u64 = 16 << 20;

#[derive(Debug, thiserror::Error)]
pub(super) enum CopyError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Cancelled(#[from] Cancelled),
}

/// Copies the first `len` bytes of `from` to the same place in `to`, which must read as zeros so
/// far. Moves the offsets of both files.
pub(super) fn copy_sparse(
    from: &File,
    to: &File,
    len: u64,
    cancel: &CancelFlag,
) -> Result<(), CopyError> {
    let mut end = 0;
    loop {
        let start = match fs::seek(from, fs::SeekFrom::Data(end)) {
            Ok(start) if start < len => start,
            // Only holes are left.
            Ok(_) | Err(Errno::NXIO) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        end = fs::seek(from, fs::SeekFrom::Hole(start))
            .map_err(io::Error::from)?
            .min(len);
        copy_range(from, to, start, end, cancel)?;
    }
}

fn copy_range(
    mut from: &File,
    mut to: &File,
    start: u64,
    end: u64,
    cancel: &CancelFlag,
) -> Result<(), CopyError> {
    from.seek(SeekFrom::Start(start))?;
    to.seek(SeekFrom::Start(start))?;
    let mut left = end - start;
    while left > 0 {
        cancel.check()?;
        let chunk = left.min(CHUNK);
        // The kernel copies this by itself.
        if io::copy(&mut from.take(chunk), &mut to)? != chunk {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        left -= chunk;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{FileExt, MetadataExt};

    use memory::SealedMemfd;

    use super::*;

    #[test]
    fn a_copy_has_the_same_content_and_the_same_holes() {
        let len = 3 * CHUNK;
        let from = SealedMemfd::create(c"from", len).unwrap();
        let from = File::from(from.fd().try_clone_to_owned().unwrap());
        // Across the end of a chunk, on its own, and at the very end.
        let across = vec![7; CHUNK as usize + 4096];
        for (offset, data) in [
            (4096, across.as_slice()),
            (2 * CHUNK, &[8; 10]),
            (len - 1, &[9]),
        ] {
            from.write_all_at(data, offset).unwrap();
        }

        let copy = || {
            let to = SealedMemfd::create(c"to", len).unwrap();
            File::from(to.fd().try_clone_to_owned().unwrap())
        };
        let to = copy();
        copy_sparse(&from, &to, len, &CancelFlag::default()).unwrap();
        let read = |file: &File| {
            let mut bytes = vec![0; len as usize];
            file.read_exact_at(&mut bytes, 0).unwrap();
            bytes
        };
        assert!(read(&from) == read(&to));
        assert_eq!(
            to.metadata().unwrap().blocks(),
            from.metadata().unwrap().blocks()
        );

        // Nothing past `len` is copied.
        let to = copy();
        copy_sparse(&from, &to, 4096, &CancelFlag::default()).unwrap();
        assert_eq!(to.metadata().unwrap().blocks(), 0);
    }
}
