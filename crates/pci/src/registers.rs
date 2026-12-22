/// Bytes that the guest reads, and of which it may change some bits.
///
/// Every byte has a mask of its writable bits, so accesses of any width and alignment have a
/// defined result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registers {
    bytes: Vec<u8>,
    writable: Vec<u8>,
}

impl Registers {
    /// Creates `len` bytes that read as zero and ignore writes.
    pub(crate) fn new(len: usize) -> Self {
        Self {
            bytes: vec![0; len],
            writable: vec![0; len],
        }
    }

    /// Defines the register at `offset`: its value, and the bits the guest may change.
    ///
    /// # Panics
    ///
    /// If the register does not fit. Only the VMM defines registers, and at fixed places.
    pub(crate) fn define<const N: usize>(
        &mut self,
        offset: usize,
        value: [u8; N],
        writable: [u8; N],
    ) {
        self.bytes[offset..offset + N].copy_from_slice(&value);
        self.writable[offset..offset + N].copy_from_slice(&writable);
    }

    /// Returns the value of the register at `offset`.
    ///
    /// # Panics
    ///
    /// If the register does not fit, like [`Self::define`].
    pub(crate) fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
        self.bytes[offset..offset + N]
            .try_into()
            .expect("the slice has N bytes")
    }

    /// Reads `data.len()` bytes at `offset` for the guest. Bytes past the end read as all ones.
    pub(crate) fn read(&self, offset: usize, data: &mut [u8]) {
        let bytes = self.bytes.iter().skip(offset).copied();
        for (byte, value) in data.iter_mut().zip(bytes.chain([0xff].into_iter().cycle())) {
            *byte = value;
        }
    }

    /// Writes `data` at `offset` for the guest. Bytes past the end are ignored.
    pub(crate) fn write(&mut self, offset: usize, data: &[u8]) {
        let bytes = self.bytes.iter_mut().zip(&self.writable).skip(offset);
        for ((byte, &writable), &value) in bytes.zip(data) {
            *byte = merge(*byte, value, writable);
        }
    }
}

/// Returns `old` with the bits in `writable` taken from `new`.
const fn merge(old: u8, new: u8, writable: u8) -> u8 {
    (old & !writable) | (new & writable)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::Registers;

    proptest! {
        #[test]
        fn a_guest_write_changes_writable_bits_in_its_range_only(
            before in prop::collection::vec(any::<(u8, u8)>(), 0..32),
            offset in 0..40_usize,
            data in prop::collection::vec(any::<u8>(), 0..=8),
        ) {
            let (bytes, writable) = before.into_iter().unzip();
            let before = Registers { bytes, writable };
            let mut after = before.clone();
            after.write(offset, &data);

            prop_assert_eq!(&after.writable, &before.writable);
            for (i, (&old, &writable)) in before.bytes.iter().zip(&before.writable).enumerate() {
                let new = i.checked_sub(offset).and_then(|i| data.get(i)).unwrap_or(&old);
                prop_assert_eq!(after.bytes[i], (old & !writable) | (new & writable));
            }

            let mut read = vec![0; data.len()];
            after.read(offset, &mut read);
            for (i, byte) in read.into_iter().enumerate() {
                prop_assert_eq!(byte, after.bytes.get(offset + i).copied().unwrap_or(0xff));
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::merge;

    #[kani::proof]
    fn merge_takes_each_bit_from_the_right_side() {
        let (old, new, writable): (u8, u8, u8) = kani::any();
        let merged = merge(old, new, writable);
        assert_eq!(merged & writable, new & writable);
        assert_eq!(merged & !writable, old & !writable);
        assert_eq!(merge(merged, new, writable), merged);
    }
}
