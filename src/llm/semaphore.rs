use std::sync::OnceLock;

use tokio::sync::Semaphore;

pub const DEFAULT_MAX_CONCURRENCY: usize = 3;

static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

pub fn max_concurrency() -> usize {
    std::env::var("AGENT_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENCY)
}

pub fn get_semaphore() -> &'static Semaphore {
    SEMAPHORE.get_or_init(|| Semaphore::new(max_concurrency()))
}
