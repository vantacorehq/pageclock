//! IEEE CRC-32 (ISO-HDLC), the checksum used on page trailers.
//!
//! Polynomial `0xEDB88320`, init `0xFFFFFFFF`, xorout `0xFFFFFFFF`.
//! The table is built in a `const fn`, so there is no codegen crate and no
//! lazy init.

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 == 1 {
                crc = 0xEDB8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const TABLE: [u32; 256] = make_table();

/// Incremental IEEE CRC-32 state for streaming page and file checksums.
#[derive(Clone, Copy, Debug)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    /// Start a new checksum.
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Add another chunk without resetting the running checksum.
    pub fn update(&mut self, data: &[u8]) {
        for &byte in data {
            let index = ((self.state ^ u32::from(byte)) & 0xFF) as usize;
            self.state = TABLE[index] ^ (self.state >> 8);
        }
    }

    /// Return the finalized checksum. The state remains reusable for more input.
    pub const fn finalize(&self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

/// Checksum of `data`. Known answer: `crc32(b"123456789") == 0xCBF4_3926`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finalize()
}

#[cfg(test)]
mod tests {
    use super::{crc32, Crc32};

    #[test]
    fn iso_hdlc_known_answer() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn empty_input_is_zero() {
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn incremental_updates_match_one_shot_for_every_split() {
        let data = b"pageclock incremental checksum across arbitrary chunk boundaries";
        let expected = crc32(data);
        for split in 0..=data.len() {
            let mut crc = Crc32::new();
            crc.update(&data[..split]);
            crc.update(&data[split..]);
            assert_eq!(crc.finalize(), expected, "split at {split}");
        }
    }

    #[test]
    fn empty_updates_do_not_change_the_running_checksum() {
        let mut crc = Crc32::new();
        crc.update(b"prefix");
        let before = crc.finalize();
        crc.update(&[]);
        assert_eq!(crc.finalize(), before);
        crc.update(b"-suffix");
        assert_eq!(crc.finalize(), crc32(b"prefix-suffix"));
    }

    #[test]
    fn bit_flip_changes_the_sum() {
        assert_ne!(crc32(&[0x00]), crc32(&[0x01]));
    }
}
