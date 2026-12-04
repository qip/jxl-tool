//! The write queue. Workers only encode; everything to write (converted files, originals kept or
//! written for failures inside archives, archive entries copied as they are) goes to one queue,
//! and a single writer thread writes it one item after another, in the order it came, in
//! batches: outputs wait in the read-ahead memory until they reach the write batch, the
//! encoders have nothing left to do while no read batch is running, or a job is stopped. Then the
//! writer writes all of them in one go, holding each output disk while it writes there, so no
//! read of that disk runs in between.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

use super::{Inner, JobRt, run};

pub(crate) struct WriteItem {
    pub rt: Arc<JobRt>,
    /// Memory held by what is written (freed once written).
    pub bytes: u64,
    pub written: run::Written,
    /// Writes and records the result.
    pub work: Box<dyn FnOnce(&Arc<Inner>) + Send>,
}

#[derive(Default)]
pub(crate) struct Writes {
    q: Mutex<Queue>,
    cv: Condvar,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<WriteItem>,
    bytes: u64,
    /// The writer thread is running.
    running: bool,
    shutdown: bool,
}

/// Queue a write. Its job must already count it ([`run::writes_pending`]); the writer ends it
/// ([`run::finish_task`]).
pub(crate) fn queue(inner: &Arc<Inner>, item: WriteItem) {
    let w = &inner.writes;
    let mut q = w.q.lock();
    q.bytes += item.bytes;
    q.items.push_back(item);
    if !q.running {
        q.running = true;
        let inner = inner.clone();
        std::thread::Builder::new().name("jxl-writer".into()).spawn(move || writer_main(inner)).expect("spawn writer");
    }
    w.cv.notify_all();
}

/// Write what is queued now, and wait (up to `max`) until it is written.
pub(crate) fn shutdown(inner: &Inner, max: Duration) {
    let w = &inner.writes;
    let mut q = w.q.lock();
    q.shutdown = true;
    w.cv.notify_all();
    let until = Instant::now() + max;
    while q.running {
        if w.cv.wait_until(&mut q, until).timed_out() {
            break;
        }
    }
}

/// The write batch in bytes: the setting, at most half the read-ahead memory (outputs share it
/// with the files waiting to be encoded).
fn batch_bytes(inner: &Inner) -> u64 {
    let mb = inner.settings.read().perf.write_batch_mb;
    (mb * 1_048_576).min(inner.mem.limit() / 2)
}

/// Nothing more to encode for now and no read batch running: write what there is.
fn quiet(inner: &Inner) -> bool {
    let st = inner.state.lock();
    let on = st.running && !st.paused;
    let active = || st.jobs.iter().filter(|j| j.rt.is_some() && !j.paused);
    let pickable = on && active().any(|j| !j.tasks.is_empty());
    let reading = on && inner.mem.is_filling() && active().any(|j| !j.producer_done);
    st.stats.encoding == 0 && !pickable && !reading
}

fn writer_main(inner: Arc<Inner>) {
    let w = &inner.writes;
    loop {
        let batch = {
            let mut q = w.q.lock();
            loop {
                if q.items.is_empty() {
                    if q.shutdown {
                        q.running = false;
                        w.cv.notify_all();
                        return;
                    }
                    w.cv.wait_for(&mut q, Duration::from_millis(500));
                    continue;
                }
                let go = q.shutdown || q.bytes >= batch_bytes(&inner) || q.items.iter().any(|i| i.rt.canceled()) || MutexGuard::unlocked(&mut q, || quiet(&inner));
                if go && !q.items.is_empty() {
                    q.bytes = 0;
                    break std::mem::take(&mut q.items);
                }
                w.cv.wait_for(&mut q, Duration::from_millis(100));
            }
        };
        write_batch(&inner, batch);
    }
}

/// Write a batch, one item after another, holding each output disk while writing there.
fn write_batch(inner: &Arc<Inner>, batch: VecDeque<WriteItem>) {
    crate::ioprio::set_thread(inner.settings.read().perf.io_priority);
    let mut held: Option<(crate::diskid::DiskKey, crate::disk::DiskGuard)> = None;
    for it in batch {
        if held.as_ref().is_none_or(|(k, _)| **k != *it.rt.out_disk) {
            // One disk at a time: let go of the last before waiting for the next.
            drop(held.take());
            held = Some((it.rt.out_disk.clone(), inner.disks.for_write(&it.rt.out_disk)));
        }
        let (id, bytes, written) = (it.rt.id, it.bytes, it.written);
        (it.work)(inner);
        inner.mem.release_written(bytes);
        run::finish_task(inner, id, Some(written));
    }
}
