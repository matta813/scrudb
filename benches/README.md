# Benchmarks (`benches/`)

Dieses Verzeichnis enthält den **abhängigkeitsfreien Mikrobenchmark-Harness** von `scrudb` für frühe Baseline-Messungen ohne zusätzliche Crates in `Cargo.toml`.

## Inhalt

- [`microbench.rs`](./microbench.rs) — eigenständiger Rust-Runner auf Basis von `std::time::Instant` mit Platzhalter-Benchmarks für:
  - **Encoding:** Varint- (LEB128) und Fixed-Width-Little-Endian-Serialisierung/Deserialisierung
  - **Hashing:** 64-Bit-FNV-1a- und SplitMix64-Mixing über repräsentative Schlüssel-/Blockgrößen
  - **CRC32C:** Software-CRC32C (Castagnoli) über 8 KiB Pages und kleine WAL-Records

## Ausführen (ohne `Cargo.toml`-Änderung)

Kompilieren im Release-Modus und direkt ausführen:

```bash
rustc --edition=2024 -O benches/microbench.rs -o target/microbench
./target/microbench
```

Optionales Filtern oder Anpassen der Iterationszahl:

```bash
./target/microbench --help
./target/microbench --filter crc32c --iters 2000
```

Syntax- & Lint-Check mit `rustc` (ohne Binary zu behalten):

```bash
rustc --edition=2024 -O -D warnings --emit=metadata benches/microbench.rs -o target/microbench.rmeta
```

## Migration zu Criterion (sobald Abhängigkeiten in `Cargo.toml` erlaubt sind)

Sobald externe Dev-Dependencies in `Cargo.toml` freigegeben sind:

1. In `Cargo.toml` (oder dem jeweiligen Crate, z. B. `crates/scrudb-storage/Cargo.toml`) ergänzen:

   ```toml
   [dev-dependencies]
   criterion = { version = "0.5", features = ["html_reports"] }

   [[bench]]
   name = "microbench"
   harness = false
   ```

2. Die reinen Benchmark-Funktionen aus `benches/microbench.rs` unverändert in Criterion-Gruppen überführen:

   ```rust
   use criterion::{Criterion, Throughput, black_box, criterion_group, criterion_main};

   fn bench_crc32c(c: &mut Criterion) {
       let page = vec![0xA5u8; 8192];
       let mut group = c.benchmark_group("crc32c");
       group.throughput(Throughput::Bytes(page.len() as u64));
       group.bench_function("page_8k_software", |b| {
           b.iter(|| black_box(crc32c_software(black_box(&page))));
       });
       group.finish();
   }

   criterion_group!(benches, bench_crc32c);
   criterion_main!(benches);
   ```

3. Mit `cargo bench` ausführen und HTML-Reports sowie Baseline-Vergleiche nutzen (`cargo bench -- --save-baseline main`).

4. Sobald die produktiven Implementierungen in `scrudb-common` / `scrudb-storage` vorliegen, die Platzhalter-Funktionen schrittweise durch Aufrufe der echten Crate-APIs ersetzen.

Weitere Details zur Methodik und zum Baseline-Workflow stehen in [docs/benchmarks.md](../docs/benchmarks.md).
