use pageclock::Pool;
use std::time::{Duration, Instant};

const OPS: usize = 10_000;
const ROUNDS: usize = 51;

fn percentile(samples: &mut [Duration], p: usize) -> Duration {
    samples.sort_unstable();
    samples[((samples.len() - 1) * p).div_ceil(100)]
}

fn measure<F: FnMut()>(mut run: F) -> (Duration, Duration) {
    let mut samples = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let started = Instant::now();
        run();
        samples.push(started.elapsed());
    }
    let mut sorted = samples.clone();
    (percentile(&mut sorted, 50), percentile(&mut sorted, 99))
}

fn report(name: &str, p50: Duration, p99: Duration) {
    let seconds = p50.as_secs_f64();
    println!(
        "{name}: throughput_p50={:.0} ops/s latency_p50={:.2} ns/op latency_p99={:.2} ns/op",
        OPS as f64 / seconds,
        seconds * 1_000_000_000.0 / OPS as f64,
        p99.as_secs_f64() * 1_000_000_000.0 / OPS as f64,
    );
}

fn run_benchmarks() {
    let (hit_p50, hit_p99) = measure(|| {
        let mut pool: Pool<4096, 256> = Pool::new();
        let frame = pool
            .pin(
                7,
                |bytes| {
                    bytes.fill(7);
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.unpin(frame).unwrap();
        for _ in 0..OPS {
            let frame = pool.pin(7, |_| Ok(()), |_, _| Ok(())).unwrap();
            std::hint::black_box(pool.bytes(frame).unwrap()[0]);
            pool.unpin(frame).unwrap();
        }
    });
    let (churn_p50, churn_p99) = measure(|| {
        let mut pool: Pool<4096, 256> = Pool::new();
        for operation in 0..OPS {
            let id = (operation % 512) as u64;
            let frame = pool
                .pin(
                    id,
                    |bytes| {
                        bytes.fill(id as u8);
                        Ok(())
                    },
                    |_, bytes| {
                        std::hint::black_box(bytes[0]);
                        Ok(())
                    },
                )
                .unwrap();
            std::hint::black_box(pool.bytes(frame).unwrap()[0]);
            pool.unpin(frame).unwrap();
        }
    });
    println!("pageclock benchmark: rounds={ROUNDS} operations_per_round={OPS} page_bytes=4096 frames=256");
    report("resident-hit", hit_p50, hit_p99);
    report("clock-churn", churn_p50, churn_p99);
    println!("scope=in-memory frame policy; callbacks are deterministic no-I/O fixtures");
}

fn main() {
    // A 256-frame pool contains slightly over 1 MiB of page storage. Windows
    // gives the process main thread a comparatively small default stack, so
    // run this stack-resident benchmark fixture on an explicitly sized thread.
    std::thread::Builder::new()
        .name("pageclock-benchmark".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_benchmarks)
        .expect("starting benchmark thread")
        .join()
        .expect("benchmark thread panicked");
}
