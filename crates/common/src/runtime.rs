//! Bounded Tokio runtime builder. Cloud containers frequently expose the
//! host's full core count (32-64 vCPUs) even under a 0.5-1 vCPU cgroup quota;
//! capping worker and blocking threads keeps thread stacks and allocator
//! arenas proportional to a small container's memory budget.

use std::io;

pub fn build_tokio_runtime() -> io::Result<tokio::runtime::Runtime> {
    let default_workers =
        std::thread::available_parallelism().map_or(2, |count| count.get().clamp(2, 4));
    let worker_threads = parse_usize_env("TOKIO_WORKER_THREADS", default_workers, 1, 32);
    let blocking_threads = parse_usize_env("TOKIO_MAX_BLOCKING_THREADS", 16, 2, 128);

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(blocking_threads)
        .enable_all()
        .build()
}

fn parse_usize_env(key: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(default, |val| val.clamp(min, max))
}
