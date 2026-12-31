//! Pure-Rust CRC32C (Castagnoli) checksum implementation.

/// Reflected CRC32C (Castagnoli) generator polynomial.
const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Precomputed 256-entry lookup table for byte-at-a-time CRC32C calculation.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ CRC32C_POLY;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes the CRC32C (Castagnoli) checksum of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut hasher = Crc32cHasher::new();
    hasher.update(data);
    hasher.finalize()
}

/// Verifies that the CRC32C checksum of `data` matches `expected`.
pub fn verify_crc32c(data: &[u8], expected: u32) -> bool {
    crc32c(data) == expected
}

/// Incremental CRC32C (Castagnoli) hasher.
#[derive(Clone, Debug)]
pub struct Crc32cHasher {
    state: u32,
}

impl Default for Crc32cHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32cHasher {
    /// Creates a new incremental CRC32C hasher.
    pub const fn new() -> Self {
        Self { state: !0u32 }
    }

    /// Feeds `data` into the hasher.
    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        for &byte in data {
            let idx = ((crc ^ (byte as u32)) & 0xFF) as usize;
            crc = (crc >> 8) ^ CRC32C_TABLE[idx];
        }
        self.state = crc;
    }

    /// Returns the finalized CRC32C checksum without resetting the hasher.
    pub const fn finalize(&self) -> u32 {
        !self.state
    }

    /// Resets the hasher back to its initial state.
    pub const fn reset(&mut self) {
        self.state = !0u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3720_standard_test_vector() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert!(verify_crc32c(b"123456789", 0xe306_9283));
        assert!(!verify_crc32c(b"123456780", 0xe306_9283));
    }

    #[test]
    fn empty_input_checksum_is_zero() {
        assert_eq!(crc32c(b""), 0x0000_0000);
    }

    #[test]
    fn incremental_matches_oneshot() {
        let payload = b"scrudb-wal-frame-payload-0123456789";
        let expected = crc32c(payload);

        let mut hasher = Crc32cHasher::new();
        hasher.update(&payload[..5]);
        hasher.update(&payload[5..17]);
        hasher.update(&payload[17..]);
        assert_eq!(hasher.finalize(), expected);

        hasher.reset();
        hasher.update(b"123456789");
        assert_eq!(hasher.finalize(), 0xe306_9283);
    }
}
