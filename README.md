# pageclock

[![CI](https://github.com/vantacorehq/pageclock/actions/workflows/ci.yml/badge.svg)](https://github.com/vantacorehq/pageclock/actions/workflows/ci.yml) ![Rust](https://img.shields.io/badge/Rust-2021-DEA584?logo=rust&logoColor=white) ![License: MIT](https://img.shields.io/badge/License-MIT-8A7BDA)

<p align="center">
  <img src="docs/architecture.svg" alt="Buffer-pool frame lifecycle" width="100%">
</p>
A fixed-frame clock-sweep buffer pool in pure Rust.

`pageclock` implements the page-cache frame policy independently of storage I/O. It tracks page identity, pin counts, reference bits, dirty state, writeback, and victim selection. The crate is dependency-free and `no_std`; callers provide the load and flush operations.

## Frame lifecycle

```text
pin hit  -> increment pin count; set reference bit
pin miss -> choose a free frame or sweep the clock hand
              pinned       -> skip
              referenced   -> clear bit; give second chance
              unreferenced -> select candidate
                                 |
                            dirty frame?
                              /     \
                            yes      no
                             |        |
                         flush image  reuse
                             |
                       reuse only on success
```

## Guarantees

- Fixed frame table configured with `PAGE` and `FRAMES` const generics.
- No allocation after `Pool::new`.
- Pinned frames cannot be evicted.
- Second-chance eviction through a reference bit.
- Dirty eviction passes the exact page image to the caller's flush callback.
- Failed flush preserves the resident page; failed load does not evict an existing page.
- `flush_frame` and `flush_all` write dirty frames without changing pin counts or evicting them.
- `invalidate` releases only clean, unpinned frames and zeroes their page bytes.
- CRC-32 (ISO-HDLC) trailer support through `seal` and `verify`.
- One-shot and incremental CRC-32 APIs (`crc32` and `Crc32`) for checksumming streamed page chunks.

CRC-32 detects accidental corruption; it is not cryptographic authentication. Directory lookup scans frame headers rather than maintaining a secondary hash index.

## Usage

```rust
use pageclock::Pool;

fn main() -> Result<(), pageclock::Error> {
    let mut pool: Pool<4096, 64> = Pool::new();

    let frame = pool.pin(
        7,
        |dst| {
            dst.fill(0);
            Ok(())
        },
        |_page_id, _image| Ok(()),
    )?;

    pool.bytes_mut(frame)?[0] = 0xAB;
    pool.seal(frame)?;
    pool.verify(frame)?;
    pool.unpin(frame)?;
    pool.flush_all(|_page_id, _image| Ok(()))?;
    Ok(())
}
```

`PAGE` must be at least 8 bytes and `FRAMES` at least 1. `Pool::new()` panics for invalid const parameters; use `Pool::try_new()` at configuration boundaries to receive `Error::InvalidConfig`.

## Operating contract

- The pool is single-threaded. Add external synchronization before sharing it across threads.
- Load and flush callbacks must not re-enter the same pool while it is mutably borrowed.
- Storage I/O, WAL integration, scheduling, and recovery belong to the caller.
- A forgotten pin prevents that frame from becoming an eviction candidate.

## Verification

```bash
cargo test
cargo bench --bench pool
```

Tests cover explicit shutdown flushing, partial flush failure, hits, pin counts, full-pool refusal, second chance, exact dirty bytes, failed load/flush, clean eviction, checksum tampering, and resident-image churn. The benchmark measures resident hits and clock-sweep churn over 51 rounds, reporting nearest-rank p50/p99 per-operation latency and p50 throughput (p99 is the maximum of the 51 measured rounds, so treat it as a smoke estimate rather than an SLO percentile). CI archives the release measurements from Ubuntu; callbacks are deterministic in-memory fixtures, not filesystem I/O.

## License

MIT. See [LICENSE](LICENSE).
