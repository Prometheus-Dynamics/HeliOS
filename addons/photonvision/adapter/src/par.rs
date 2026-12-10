//! Row stripes across threads, as OpenCV's `parallel_for_` splits a frame: an image function
//! hands each thread a run of output rows. Up to 4 threads (the boards' cores), none for a small
//! image, where starting threads costs more than they save.

/// Calls `f(first_row, rows)` on stripes of `out` (`row_bytes` per row) in parallel.
pub fn stripes<F>(out: &mut [u8], row_bytes: usize, f: F)
where
    F: Fn(usize, &mut [u8]) + Sync,
{
    let rows = out.len().checked_div(row_bytes).unwrap_or(0);
    // PV_ADAPTER_THREADS caps the threads (1: none), for measuring against a single-threaded OpenCV.
    let cap = std::env::var("PV_ADAPTER_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4usize).max(1);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(cap);
    // Below ~64k output bytes a stripe a thread is not worth a thread start.
    let n = threads.min(out.len() / 65536).max(1).min(rows.max(1));
    if n <= 1 {
        f(0, out);
        return;
    }
    let per = rows.div_ceil(n);
    std::thread::scope(|scope| {
        let mut rest = out;
        let mut first = 0;
        while !rest.is_empty() {
            let take = (per * row_bytes).min(rest.len());
            let (stripe, tail) = rest.split_at_mut(take);
            rest = tail;
            let f = &f;
            let at = first;
            scope.spawn(move || f(at, stripe));
            first += per;
        }
    });
}
