//! Descriptor chains, taken apart.

use primitive::Gpa;
use virtio_queue::desc::split::Descriptor;

/// Buffers the driver made available together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chain {
    /// What the driver knows the chain by.
    pub head: u16,
    pub buffers: Buffers,
}

/// The non-empty buffers of a descriptor chain, by who may write to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Buffers {
    pub readable: Vec<(Gpa, usize)>,
    pub writable: Vec<(Gpa, usize)>,
}

impl Buffers {
    /// Returns `None` if the chain is broken. It ends early where a descriptor does not exist or
    /// where it runs in a circle, which shows in a last descriptor that is not the last.
    pub(crate) fn collect(chain: impl Iterator<Item = Descriptor>) -> Option<Self> {
        let mut buffers = Self {
            readable: Vec::new(),
            writable: Vec::new(),
        };
        let mut complete = false;
        for descriptor in chain {
            complete = !descriptor.has_next();
            let writable = descriptor.is_write_only();
            if !writable && !buffers.writable.is_empty() {
                return None;
            }
            let side = if writable {
                &mut buffers.writable
            } else {
                &mut buffers.readable
            };
            if descriptor.len() > 0 {
                side.push((descriptor.addr().0.into(), descriptor.len() as usize));
            }
        }
        complete.then_some(buffers)
    }
}

pub(crate) fn total_len(buffers: &[(Gpa, usize)]) -> usize {
    // Buffers that were written down may have any length.
    let lens = buffers.iter().map(|&(_, len)| len);
    lens.fold(0, usize::saturating_add)
}

/// Splits `buffers` after `at` bytes. Returns `None` if they are shorter, or leave the address
/// space.
#[expect(clippy::type_complexity, reason = "two lists of buffers")]
pub(crate) fn split_at(
    buffers: Vec<(Gpa, usize)>,
    at: usize,
) -> Option<(Vec<(Gpa, usize)>, Vec<(Gpa, usize)>)> {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut left = at;
    for (addr, len) in buffers {
        let taken = left.min(len);
        left -= taken;
        if taken > 0 {
            before.push((addr, taken));
        }
        if taken < len {
            after.push((addr.checked_add(taken as u64)?, len - taken));
        }
    }
    (left == 0).then_some((before, after))
}
