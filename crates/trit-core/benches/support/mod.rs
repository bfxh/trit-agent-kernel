//! `trit-core` 搜索基准共用的计时与输出。

use std::time::{Duration, Instant};

/// 先跑 `warmup` 轮丢弃结果，再取 `rounds` 轮的最短耗时。
pub fn measure(warmup: usize, rounds: usize, mut f: impl FnMut() -> usize) -> (Duration, usize) {
    for _ in 0..warmup {
        std::hint::black_box(f());
    }
    let mut best = Duration::MAX;
    let mut checksum = 0usize;
    for _ in 0..rounds {
        let started = Instant::now();
        checksum = std::hint::black_box(f());
        best = best.min(started.elapsed());
    }
    (best, checksum)
}

pub fn report(case: &str, bytes: usize, elapsed: Duration, hits: usize) {
    let us = elapsed.as_micros().max(1);
    let mib_per_s = bytes as f64 / (1024.0 * 1024.0) / (us as f64 / 1_000_000.0);
    println!(
        "{{\"case\":\"{case}\",\"bytes\":{bytes},\"us\":{us},\"mib_per_s\":{mib_per_s:.2},\"hits\":{hits}}}"
    );
}
