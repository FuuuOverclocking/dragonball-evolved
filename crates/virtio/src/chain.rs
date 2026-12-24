//! Descriptor chains, taken apart.

use primitive::Gpa;
use virtio_queue::desc::split::Descriptor;

/// Most bytes in a chain (Virtio 1.4, 2.7.5.2).
const MAX_CHAIN_LEN: u64 = 1 << 32;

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
    /// Returns `None` if the chain is broken or too long. It ends early where a descriptor does not
    /// exist or where it runs in a circle, which shows in a last descriptor that is not the last.
    pub(crate) fn collect(chain: impl Iterator<Item = Descriptor>) -> Option<Self> {
        let mut buffers = Self {
            readable: Vec::new(),
            writable: Vec::new(),
        };
        let mut complete = false;
        let mut total = 0;
        for descriptor in chain {
            // Cannot overflow, as this ends at the first descriptor that is too much.
            total += u64::from(descriptor.len());
            if total > MAX_CHAIN_LEN {
                return None;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    #[test]
    fn a_chain_has_at_most_4_gib() {
        // All of them at the same address, so that it takes no such amount of memory.
        let chain = |last| {
            [
                Descriptor::new(0, 1 << 31, NEXT, 1),
                Descriptor::new(0, (1 << 31) - 1, NEXT | WRITE, 2),
                Descriptor::new(0, last, WRITE, 0),
            ]
        };
        let buffers = Buffers::collect(chain(1).into_iter()).unwrap();
        assert_eq!(total_len(&buffers.readable), 1 << 31);
        assert_eq!(total_len(&buffers.writable), 1 << 31);
        for last in [2, u32::MAX] {
            assert_eq!(Buffers::collect(chain(last).into_iter()), None);
        }
    }
}
