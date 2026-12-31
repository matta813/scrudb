//! Zero-dependency standalone microbenchmark runner for `scrudb`.
//!
//! Covers placeholder workloads for:
//! - Encoding (LEB128 varint & fixed-width little-endian page/record headers)
//! - Hashing (64-bit FNV-1a & SplitMix64 mixing)
//! - CRC32C (Castagnoli software implementation for 8 KiB pages and WAL headers)
//!
//! Build and run without modifying `Cargo.toml`:
//! ```text
//! rustc --edition=2024 -O benches/microbench.rs -o target/microbench
//! ./target/microbench
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::env;
use std::hint::black_box;
use std::time::{Duration, Instant};

const PAGE_SIZE: usize = 8 * 1024;
const WAL_HEADER_SIZE: usize = 64;
const DEFAULT_WARMUP_ITERS: u64 = 200;
const DEFAULT_MEASURE_ITERS: u64 = 2_000;
const DEFAULT_SAMPLES: usize = 5;

/// Castagnoli CRC32C reflected polynomial.
const CRC32C_POLY: u32 = 0x82F6_3B78;

struct Config {
    filter: Option<String>,
    iters: u64,
    warmup: u64,
    samples: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            filter: None,
            iters: DEFAULT_MEASURE_ITERS,
            warmup: DEFAULT_WARMUP_ITERS,
            samples: DEFAULT_SAMPLES,
        }
    }
}

struct BenchResult {
    name: &'static str,
    bytes_per_iter: usize,
    median: Duration,
    min: Duration,
    max: Duration,
    iters: u64,
}

impl BenchResult {
    fn ns_per_iter(&self) -> f64 {
        self.median.as_nanos() as f64 / self.iters as f64
    }

    fn mib_per_sec(&self) -> Option<f64> {
        if self.bytes_per_iter == 0 {
            return None;
        }
        let total_bytes = (self.bytes_per_iter as f64) * (self.iters as f64);
        let secs = self.median.as_secs_f64();
        if secs <= 0.0 {
            return None;
        }
        Some(total_bytes / (1024.0 * 1024.0) / secs)
    }

    fn print_row(&self) {
        let ns_iter = self.ns_per_iter();
        let throughput = match self.mib_per_sec() {
            Some(mib) => format!("{mib:>9.1} MiB/s"),
            None => format!("{:>15}", "-"),
        };
        let min_ns = self.min.as_nanos() as f64 / self.iters as f64;
        let max_ns = self.max.as_nanos() as f64 / self.iters as f64;
        println!(
            "{:<34} | {:>11.1} ns/op | {:>11.1}..{:<9.1} | {}",
            self.name, ns_iter, min_ns, max_ns, throughput
        );
    }
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "scrudb microbench (zero-dependency)\n\n\
                     USAGE:\n  microbench [OPTIONS]\n\n\
                     OPTIONS:\n  \
                     --filter <substr>   Run only benchmarks whose name contains <substr>\n  \
                     --iters <n>         Iterations per sample (default: {DEFAULT_MEASURE_ITERS})\n  \
                     --warmup <n>        Warmup iterations (default: {DEFAULT_WARMUP_ITERS})\n  \
                     --samples <n>       Number of timed samples (default: {DEFAULT_SAMPLES})\n  \
                     -h, --help          Show this help text"
                );
                return Ok(None);
            }
            "--filter" => {
                let value = args
                    .next()
                    .ok_or_else(|| "Missing value for --filter".to_string())?;
                cfg.filter = Some(value);
            }
            "--iters" => {
                let value = args
                    .next()
                    .ok_or_else(|| "Missing value for --iters".to_string())?;
                cfg.iters = value
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid integer for --iters: {value}"))?
                    .max(1);
            }
            "--warmup" => {
                let value = args
                    .next()
                    .ok_or_else(|| "Missing value for --warmup".to_string())?;
                cfg.warmup = value
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid integer for --warmup: {value}"))?;
            }
            "--samples" => {
                let value = args
                    .next()
                    .ok_or_else(|| "Missing value for --samples".to_string())?;
                cfg.samples = value
                    .parse::<usize>()
                    .map_err(|_| format!("Invalid integer for --samples: {value}"))?
                    .max(1);
            }
            other => {
                return Err(format!("Unknown argument: {other} (try --help)"));
            }
        }
    }

    Ok(Some(cfg))
}

fn should_run(name: &str, filter: &Option<String>) -> bool {
    match filter {
        None => true,
        Some(substr) => name.contains(substr.as_str()),
    }
}

fn run_bench<F>(
    name: &'static str,
    bytes_per_iter: usize,
    cfg: &Config,
    mut f: F,
) -> Option<BenchResult>
where
    F: FnMut(),
{
    if !should_run(name, &cfg.filter) {
        return None;
    }

    for _ in 0..cfg.warmup {
        f();
    }

    let mut samples = Vec::with_capacity(cfg.samples);
    for _ in 0..cfg.samples {
        let start = Instant::now();
        for _ in 0..cfg.iters {
            f();
        }
        samples.push(start.elapsed());
    }

    samples.sort();
    let min = samples[0];
    let max = samples[samples.len() - 1];
    let median = samples[samples.len() / 2];

    Some(BenchResult {
        name,
        bytes_per_iter,
        median,
        min,
        max,
        iters: cfg.iters,
    })
}

/// Generates deterministic pseudo-random test bytes without external crates.
fn make_test_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = splitmix64(state.wrapping_add(1));
        out.push((state & 0xFF) as u8);
    }
    out
}

// ---------------------------------------------------------------------------
// Encoding placeholders
// ---------------------------------------------------------------------------

#[inline]
fn encode_varint_u64(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

#[inline]
fn decode_varint_u64(input: &[u8]) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;

    for (idx, &byte) in input.iter().enumerate() {
        let low = u64::from(byte & 0x7F);
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Some((result, idx + 1));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[inline]
fn encode_u64_le_slice(values: &[u64], out: &mut Vec<u8>) {
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

#[inline]
fn decode_u64_le_slice(input: &[u8]) -> u64 {
    let mut acc = 0u64;
    for &bytes in input.as_chunks::<8>().0 {
        acc = acc.wrapping_add(u64::from_le_bytes(bytes));
    }
    acc
}

// ---------------------------------------------------------------------------
// Hashing placeholders
// ---------------------------------------------------------------------------

#[inline]
fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01B3);
    }
    hash
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

// ---------------------------------------------------------------------------
// CRC32C placeholder (software lookup table)
// ---------------------------------------------------------------------------

fn build_crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ CRC32C_POLY;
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

#[inline]
fn crc32c_software(data: &[u8], table: &[u32; 256]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = (crc >> 8) ^ table[idx];
    }
    !crc
}

fn main() {
    let cfg = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    println!(
        "scrudb microbench | warmup={} | iters={} | samples={}",
        cfg.warmup, cfg.iters, cfg.samples
    );
    println!("{}", "-".repeat(88));
    println!(
        "{:<34} | {:>17} | {:>22} | {:>15}",
        "benchmark", "median", "min..max (ns/op)", "throughput"
    );
    println!("{}", "-".repeat(88));

    let values_256: Vec<u64> = (0..256u64)
        .map(|i| splitmix64(i) & ((1u64 << ((i % 56) + 1)) - 1))
        .collect();
    let mut varint_buf = Vec::with_capacity(values_256.len() * 10);
    for &v in &values_256 {
        encode_varint_u64(v, &mut varint_buf);
    }

    let mut fixed_buf = Vec::with_capacity(values_256.len() * 8);
    encode_u64_le_slice(&values_256, &mut fixed_buf);

    let key_64 = make_test_bytes(64, 0x1234_5678_9ABC_DEF0);
    let page_8k = make_test_bytes(PAGE_SIZE, 0xCAFE_BABE_DEAD_BEEF);
    let wal_header = make_test_bytes(WAL_HEADER_SIZE, 0x0F1E_2D3C_4B5A_6978);
    let crc_table = build_crc32c_table();

    let mut results = Vec::new();

    // Encoding
    let mut scratch = Vec::with_capacity(values_256.len() * 10);
    if let Some(res) = run_bench(
        "encoding/varint_encode_256_u64",
        varint_buf.len(),
        &cfg,
        || {
            scratch.clear();
            for &v in black_box(&values_256) {
                encode_varint_u64(v, &mut scratch);
            }
            black_box(scratch.len());
        },
    ) {
        results.push(res);
    }

    if let Some(res) = run_bench(
        "encoding/varint_decode_256_u64",
        varint_buf.len(),
        &cfg,
        || {
            let mut offset = 0usize;
            let mut sum = 0u64;
            while offset < varint_buf.len() {
                if let Some((val, consumed)) = decode_varint_u64(black_box(&varint_buf[offset..])) {
                    sum = sum.wrapping_add(val);
                    offset += consumed;
                } else {
                    break;
                }
            }
            black_box(sum);
        },
    ) {
        results.push(res);
    }

    if let Some(res) = run_bench(
        "encoding/fixed_u64_le_encode_256",
        fixed_buf.len(),
        &cfg,
        || {
            scratch.clear();
            encode_u64_le_slice(black_box(&values_256), &mut scratch);
            black_box(scratch.len());
        },
    ) {
        results.push(res);
    }

    if let Some(res) = run_bench(
        "encoding/fixed_u64_le_decode_256",
        fixed_buf.len(),
        &cfg,
        || {
            black_box(decode_u64_le_slice(black_box(&fixed_buf)));
        },
    ) {
        results.push(res);
    }

    // Hashing
    if let Some(res) = run_bench("hashing/fnv1a_64b_key", key_64.len(), &cfg, || {
        black_box(fnv1a_64(black_box(&key_64)));
    }) {
        results.push(res);
    }

    if let Some(res) = run_bench("hashing/fnv1a_8k_page", page_8k.len(), &cfg, || {
        black_box(fnv1a_64(black_box(&page_8k)));
    }) {
        results.push(res);
    }

    if let Some(res) = run_bench(
        "hashing/splitmix64_256_txnid",
        values_256.len() * 8,
        &cfg,
        || {
            let mut acc = 0u64;
            for &v in black_box(&values_256) {
                acc ^= splitmix64(v);
            }
            black_box(acc);
        },
    ) {
        results.push(res);
    }

    // CRC32C
    if let Some(res) = run_bench(
        "crc32c/software_64b_wal_header",
        wal_header.len(),
        &cfg,
        || {
            black_box(crc32c_software(black_box(&wal_header), &crc_table));
        },
    ) {
        results.push(res);
    }

    if let Some(res) = run_bench("crc32c/software_8k_page", page_8k.len(), &cfg, || {
        black_box(crc32c_software(black_box(&page_8k), &crc_table));
    }) {
        results.push(res);
    }

    for result in &results {
        result.print_row();
    }

    if results.is_empty() {
        println!("(no benchmarks matched filter)");
    } else {
        println!("{}", "-".repeat(88));
        println!("note: placeholder baseline only; see benches/README.md for Criterion migration.");
    }
}
