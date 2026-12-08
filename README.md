<p align="center">
  <img src="assets/banner.svg" alt="pageclock — clock-sweep buffer pool" width="100%">
</p>

# pageclock

**A fixed-frame clock-sweep buffer pool in pure Rust.**

`pageclock` isolates the page-cache frame policy: page identity, pin counts, reference bits, dirty state, writeback, and victim selection. It is dependency-free and `no_std`; storage I/O is supplied by the caller.

A page cache is not an arena allocator. Its unit of residency is a page, and its correctness boundary is the pin: a pinned frame cannot be selected for eviction.

## Frame lifecycle

```text
pin hit  ──► increment pin count + set reference bit
pin miss ──► choose free frame or sweep clock hand
                  │
                  ├─ pinned ───────────────► skip
                  ├─ referenced ──────────► clear bit, give second chance
                  └─ unreferenced ────────► candidate victim
                                                │
                                      dirty? ───┤
                                       yes      no
                                        │        │
                                  flush image    reuse
                                        │
                                reuse only on Ok
```

## Capabilities

- Fixed frame table with `PAGE` and `FRAMES` const generics.
- No allocation after `Pool::new`.
- Pin/unpin tracking; pinned frames are invisible to the clock.
- Second-chance eviction through a reference bit.
- Dirty tracking: `bytes_mut` marks a frame dirty, and eviction passes the exact page image to the caller's flush callback.
- Failed flush preserves the resident page. Failed load does not evict an existing page.
- `flush_frame` writes one selected dirty frame without eviction or pin-count changes; failed writeback preserves dirty state.
- `invalidate` immediately releases a clean, unpinned frame and zeroes its page bytes; pinned or dirty frames are rejected.
- `flush_all` writes all dirty resident frames without eviction or pin-count changes.
- CRC-32 (ISO-HDLC) trailer through `seal` and `verify`. This detects accidental corruption; it is not cryptographic authentication.
- Directory lookup scans frame headers; there is no secondary hash index that can become inconsistent.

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

`PAGE` must be at least 8 bytes so the page can hold a payload and four-byte trailer. `FRAMES` must be at least 1. `Pool::new` panics for invalid const parameters; use `Pool::try_new()` at generic/configuration boundaries to receive `Error::InvalidConfig` instead.

## Operational contract

- The pool is single-threaded. Add external synchronization before sharing it across threads.
- `load` and `flush` callbacks must not re-enter the same pool while it is mutably borrowed.
- The caller owns disk I/O, WAL integration, scheduling, and recovery.
- A forgotten pin prevents that frame from becoming an eviction candidate.

## Verification

```bash
cargo test
```

Tests cover explicit shutdown flushing, partial flush failure, hits, pin counts, full-pool refusal, second chance, exact dirty bytes, failed load/flush, clean eviction, checksum tampering, and a 200-step resident-image churn sequence.

## License

MIT. See [LICENSE](LICENSE).
