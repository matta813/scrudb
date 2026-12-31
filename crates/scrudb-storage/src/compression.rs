//! Pluggable pure-Rust lossless compression codecs for storage pages and values.

use scrudb_common::{DbError, Result};

/// Supported lossless compression algorithms.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum CompressionAlgo {
    /// No compression (pass-through).
    None = 0,
    /// PackBits-style Run-Length Encoding (RLE).
    Rle = 1,
}

impl CompressionAlgo {
    /// Converts a raw byte discriminant into a [`CompressionAlgo`].
    pub fn try_from_u8(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Rle),
            other => Err(DbError::invalid_input(format!(
                "unknown compression algorithm tag: {other}"
            ))),
        }
    }
}

/// Compresses `input` using the specified [`CompressionAlgo`].
pub fn compress(algo: CompressionAlgo, input: &[u8]) -> Vec<u8> {
    match algo {
        CompressionAlgo::None => input.to_vec(),
        CompressionAlgo::Rle => rle_encode(input),
    }
}

/// Decompresses `input` using the specified [`CompressionAlgo`].
pub fn decompress(algo: CompressionAlgo, input: &[u8]) -> Result<Vec<u8>> {
    match algo {
        CompressionAlgo::None => Ok(input.to_vec()),
        CompressionAlgo::Rle => rle_decode(input),
    }
}

/// Returns the compression ratio `original_len / compressed_len`.
///
/// Values greater than `1.0` indicate space savings.
pub fn compression_ratio(original_len: usize, compressed_len: usize) -> f64 {
    if compressed_len == 0 {
        if original_len == 0 { 1.0 } else { 0.0 }
    } else {
        original_len as f64 / compressed_len as f64
    }
}

/// PackBits-style RLE encoder.
///
/// Control byte `c`:
/// - `0..=127`: literal run of `c + 1` raw bytes following.
/// - `128..=255`: repeat run of `(c - 128) + 3` copies of the next byte.
fn rle_encode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        // Count consecutive identical bytes starting at `i`.
        let mut run_len = 1;
        while i + run_len < input.len() && run_len < 130 && input[i + run_len] == input[i] {
            run_len += 1;
        }

        if run_len >= 3 {
            let control = 128u8 + (run_len - 3) as u8;
            out.push(control);
            out.push(input[i]);
            i += run_len;
        } else {
            // Collect a literal run until a repeat run of >= 3 or max literal length (128).
            let lit_start = i;
            let mut lit_len = 0;
            while i < input.len() && lit_len < 128 {
                let mut peek = 1;
                while i + peek < input.len() && peek < 3 && input[i + peek] == input[i] {
                    peek += 1;
                }
                if peek >= 3 && lit_len > 0 {
                    break;
                }
                if peek >= 3 {
                    break;
                }
                i += 1;
                lit_len += 1;
            }
            out.push((lit_len - 1) as u8);
            out.extend_from_slice(&input[lit_start..lit_start + lit_len]);
        }
    }

    out
}

/// Decodes data produced by [`rle_encode`].
fn rle_decode(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;

    while i < input.len() {
        let control = input[i];
        i += 1;

        if control < 128 {
            let count = (control as usize) + 1;
            if i + count > input.len() {
                return Err(DbError::data_corrupted(
                    "truncated literal run in RLE stream",
                ));
            }
            out.extend_from_slice(&input[i..i + count]);
            i += count;
        } else {
            let count = (control as usize - 128) + 3;
            if i >= input.len() {
                return Err(DbError::data_corrupted(
                    "truncated repeat run in RLE stream",
                ));
            }
            let byte = input[i];
            i += 1;
            out.resize(out.len() + count, byte);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_none_and_rle() {
        let samples: &[&[u8]] = &[
            b"",
            b"a",
            b"ab",
            b"aaa",
            b"aaaaabbbbccdeeeeeeee",
            b"The quick brown fox jumps over the lazy dog",
        ];

        for &sample in samples {
            let none_enc = compress(CompressionAlgo::None, sample);
            assert_eq!(
                decompress(CompressionAlgo::None, &none_enc).unwrap(),
                sample
            );

            let rle_enc = compress(CompressionAlgo::Rle, sample);
            assert_eq!(decompress(CompressionAlgo::Rle, &rle_enc).unwrap(), sample);
        }
    }

    #[test]
    fn rle_achieves_good_ratio_on_repetitive_data() {
        let data = vec![0u8; 4096];
        let compressed = compress(CompressionAlgo::Rle, &data);
        assert!(compressed.len() < 128);
        assert!(compression_ratio(data.len(), compressed.len()) > 30.0);
        assert_eq!(decompress(CompressionAlgo::Rle, &compressed).unwrap(), data);
    }

    #[test]
    fn rle_handles_long_incompressible_input() {
        let data: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        let compressed = compress(CompressionAlgo::Rle, &data);
        assert_eq!(decompress(CompressionAlgo::Rle, &compressed).unwrap(), data);
    }

    #[test]
    fn rle_rejects_truncated_input() {
        assert!(decompress(CompressionAlgo::Rle, &[0x05, 0x01]).is_err());
        assert!(decompress(CompressionAlgo::Rle, &[0x80]).is_err());
    }
}
