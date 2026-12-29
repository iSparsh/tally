use std::sync::LazyLock;

use rayon::prelude::*;

pub(crate) const MAX_WORKERS: usize = 16;

static POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, MAX_WORKERS);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("tally-query-{i}"))
        .build()
        .ok()
});

pub(crate) fn install<R: Send, F: FnOnce() -> R + Send>(f: F) -> R {
    match POOL.as_ref() {
        Some(pool) => pool.install(f),
        None => f(),
    }
}

pub(crate) fn run_slice<T, R, F>(items: &[T], f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync + Send,
{
    if items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    install(|| items.par_iter().map(f).collect())
}
