//! One reader per disk at a time.
//!
//! Folder walks, archive listings and extraction, loose files and probe samples read the source
//! disk. Several read streams on one disk mostly add seeks on a hard disk (and on an SSD a single
//! stream is fast anyway), so readers of the same disk take turns, while readers of different
//! disks or network servers ([`crate::diskid`]) run side by side. Scans (a job's totals) go
//! first: a reader waits while a scan of its disk is queued or running, and while a batch of
//! items is being added, so everything is listed before compression starts reading.

use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
struct Gate {
    st: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    /// Someone is reading.
    busy: bool,
    /// Scans queued or running (for `Disks::adding`: batches being added).
    holds: usize,
}

impl Gate {
    /// Wait until free (with `respect_holds`, also until no hold is left), then take it.
    /// False when `stop()` turns true while waiting.
    fn take(&self, respect_holds: bool, stop: &dyn Fn() -> bool) -> bool {
        let mut s = self.st.lock();
        while s.busy || (respect_holds && s.holds > 0) {
            if stop() {
                return false;
            }
            self.cv.wait_for(&mut s, Duration::from_millis(200));
        }
        s.busy = true;
        true
    }

    fn give(&self) {
        self.st.lock().busy = false;
        self.cv.notify_all();
    }

    fn wait_no_holds(&self, stop: &dyn Fn() -> bool) -> bool {
        let mut s = self.st.lock();
        while s.holds > 0 {
            if stop() {
                return false;
            }
            self.cv.wait_for(&mut s, Duration::from_millis(200));
        }
        true
    }
}

/// The reader turns of every disk seen so far.
#[derive(Default)]
pub struct Disks {
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    /// Held while items are being added (their disks aren't known yet): every reader waits.
    adding: Arc<Gate>,
}

/// The disks of a key are yours until this is dropped.
pub struct DiskGuard {
    gates: Vec<Arc<Gate>>,
}

impl DiskGuard {
    /// Let others use the disks while `f` runs (e.g. waiting for memory), then take them back.
    pub fn yield_while<T>(&self, f: impl FnOnce() -> T) -> T {
        for g in &self.gates {
            g.give();
        }
        let r = f();
        for g in &self.gates {
            g.take(false, &|| false);
        }
        r
    }
}

impl Drop for DiskGuard {
    fn drop(&mut self) {
        for g in &self.gates {
            g.give();
        }
    }
}

/// Readers of these disks wait while this exists: a queued scan, or a batch being added.
pub struct Hold {
    gates: Vec<Arc<Gate>>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        for g in &self.gates {
            let mut s = g.st.lock();
            s.holds = s.holds.saturating_sub(1);
            drop(s);
            g.cv.notify_all();
        }
    }
}

impl Disks {
    pub fn new() -> Disks {
        Disks::default()
    }

    /// Gates of a key's disks, in key order (keys are sorted, so turns are always taken in the
    /// same order and two multi-disk readers can't block each other).
    fn gates(&self, key: &[String]) -> Vec<Arc<Gate>> {
        let mut m = self.gates.lock();
        key.iter().map(|d| m.entry(d.clone()).or_default().clone()).collect()
    }

    /// Keep readers of these disks waiting until the returned [`Hold`] is dropped.
    pub fn hold(&self, key: &[String]) -> Hold {
        let gates = self.gates(key);
        for g in &gates {
            g.st.lock().holds += 1;
        }
        Hold { gates }
    }

    /// Keep every reader waiting until the returned [`Hold`] is dropped.
    pub fn hold_all(&self) -> Hold {
        self.adding.st.lock().holds += 1;
        Hold { gates: vec![self.adding.clone()] }
    }

    /// The disks for a scan: waits only for their readers, not for holds.
    pub fn for_scan(&self, key: &[String]) -> DiskGuard {
        let gates = self.gates(key);
        for g in &gates {
            g.take(false, &|| false);
        }
        DiskGuard { gates }
    }

    /// The disks for writing a batch: waits for their current reader (not for queued scans).
    pub fn for_write(&self, key: &[String]) -> DiskGuard {
        self.for_scan(key)
    }

    /// Wait until no scan of these disks is queued or running and no batch is being added.
    /// False when `stop()` turns true while waiting.
    pub fn wait_scans(&self, key: &[String], stop: &dyn Fn() -> bool) -> bool {
        self.adding.wait_no_holds(stop) && self.gates(key).iter().all(|g| g.wait_no_holds(stop))
    }

    /// Scans of these disks queued or running, or a batch being added.
    pub fn scans_pending(&self, key: &[String]) -> bool {
        self.adding.st.lock().holds > 0 || self.gates(key).iter().any(|g| g.st.lock().holds > 0)
    }

    /// The disks for reading: waits for their current readers and holds (queued scans) and for
    /// batches being added. None when `stop()` turns true while waiting.
    pub fn for_read(&self, key: &[String], stop: &dyn Fn() -> bool) -> Option<DiskGuard> {
        if !self.adding.wait_no_holds(stop) {
            return None;
        }
        let gates = self.gates(key);
        for (i, g) in gates.iter().enumerate() {
            if !g.take(true, stop) {
                for t in &gates[..i] {
                    t.give();
                }
                return None;
            }
        }
        Some(DiskGuard { gates })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn k(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn one_reader_per_disk_and_scans_first() {
        let disks = Arc::new(Disks::new());
        let (a, b) = (k(&["disk:0"]), k(&["disk:1"]));
        // A queued scan keeps readers of that disk out, not readers of another disk.
        let hold = disks.hold(&a);
        assert!(disks.for_read(&a, &|| true).is_none());
        assert!(disks.for_read(&b, &|| true).is_some());
        {
            let _scan = disks.for_scan(&a);
        }
        assert!(disks.scans_pending(&a) && !disks.scans_pending(&b));
        assert!(!disks.wait_scans(&a, &|| true) && disks.wait_scans(&b, &|| true));
        drop(hold);
        assert!(!disks.scans_pending(&a) && disks.wait_scans(&a, &|| true));
        // Adding a batch keeps everyone out.
        let adding = disks.hold_all();
        assert!(disks.for_read(&b, &|| true).is_none());
        drop(adding);
        // Two disks read at once; a second reader of a busy disk waits.
        let ga = disks.for_read(&a, &|| false).unwrap();
        let gb = disks.for_read(&b, &|| false).unwrap();
        assert!(disks.for_read(&a, &|| true).is_none());
        assert!(disks.for_read(&k(&["disk:0", "disk:2"]), &|| true).is_none());
        drop(gb);
        // A reader waiting for something else lets another reader of its disk in meanwhile.
        assert!(ga.yield_while(|| disks.for_read(&a, &|| false).is_some()));
        drop(ga);
        // Readers of one disk take turns: never two inside at once.
        let inside = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (disks, inside, max) = (disks.clone(), inside.clone(), max.clone());
                // Some readers also want disk:1 (a volume over two disks).
                let key = if i % 2 == 0 { k(&["disk:0"]) } else { k(&["disk:0", "disk:1"]) };
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let _g = disks.for_read(&key, &|| false).unwrap();
                        let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        max.fetch_max(n, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_micros(200));
                        inside.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(max.load(Ordering::SeqCst), 1);
    }
}
