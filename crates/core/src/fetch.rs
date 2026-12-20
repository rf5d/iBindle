// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared machinery for "download cloud-only files, use them, evict them":
//! a download queue with a fixed number of downloads in flight, and a
//! background evictor.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::cloud::{Cloud, Poll};
use crate::report::{Cancel, Reporter};

/// Files at least this big are downloaded at most `MAX_BIG_IN_FLIGHT` at a time.
pub const BIG_FILE: u64 = 32 * 1024 * 1024;
pub const MAX_BIG_IN_FLIGHT: usize = 2;

/// What `download_each` reports back.
pub enum DlEvent<'a> {
    /// A download finished (Ok: how long it took) or failed.
    Done(&'a Path, u64, Result<Duration, String>),
    /// About every 250 ms while downloads are running.
    Waiting { in_flight: usize, elapsed: Duration },
}

/// Downloads `files`, keeping up to `parallel` downloads in flight, and
/// reports (on this thread) each finished or failed file, plus a periodic
/// "still waiting". Stops starting new downloads when cancellation is
/// requested; in-flight ones finish.
pub fn download_each(
    cloud: &dyn Cloud,
    files: &[(PathBuf, u64)],
    parallel: usize,
    timeout: Duration,
    cancel: &Cancel,
    mut on_event: impl FnMut(DlEvent<'_>),
) {
    let started = Instant::now();
    let mut queue = files.iter().peekable();
    let mut flying: Vec<(PathBuf, u64, Instant)> = vec![];
    loop {
        while flying.len() < parallel.max(1) && !cancel.requested() {
            // Big files share the bandwidth: downloading many at once only makes
            // all of them finish late (and loses more work on interruption).
            let big_in_flight = flying.iter().filter(|(_, s, _)| *s >= BIG_FILE).count();
            if let Some((_, size)) = queue.peek()
                && *size >= BIG_FILE
                && big_in_flight >= MAX_BIG_IN_FLIGHT
            {
                break;
            }
            let Some((path, size)) = queue.next() else {
                break;
            };
            match cloud.start_download(path) {
                Ok(()) => flying.push((path.clone(), *size, Instant::now())),
                Err(e) => on_event(DlEvent::Done(path, *size, Err(format!("{e:#}")))),
            }
        }
        if flying.is_empty() || cancel.abort() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
        on_event(DlEvent::Waiting {
            in_flight: flying.len(),
            elapsed: started.elapsed(),
        });
        let mut i = 0;
        while i < flying.len() {
            let (path, size, started) = &flying[i];
            let result = match cloud.poll(path) {
                Poll::Done => Some(Ok(started.elapsed())),
                Poll::Failed(e) => Some(Err(e)),
                Poll::Pending if started.elapsed() > timeout => {
                    Some(Err(format!("timed out after {}s", timeout.as_secs())))
                }
                Poll::Pending => None,
            };
            match result {
                Some(r) => {
                    on_event(DlEvent::Done(path, *size, r));
                    flying.swap_remove(i);
                }
                None => i += 1,
            }
        }
    }
}

/// Evicts files on background threads, so that slow evictions (~0.5 s per
/// file on iCloud) overlap with other work. Submit only files whose content
/// is already safely stored elsewhere.
pub struct Evictor {
    tx: Option<mpsc::Sender<PathBuf>>,
    workers: Vec<thread::JoinHandle<()>>,
    queued: Arc<Mutex<HashSet<PathBuf>>>,
    failures: Arc<AtomicU64>,
}

impl Evictor {
    pub fn new(cloud: Arc<dyn Cloud>, workers: usize, reporter: Arc<dyn Reporter>) -> Self {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let rx = Arc::new(Mutex::new(rx));
        let queued = Arc::new(Mutex::new(HashSet::new()));
        let failures = Arc::new(AtomicU64::new(0));
        let workers = (0..workers.max(1))
            .map(|_| {
                let (rx, cloud, queued, failures, reporter) = (
                    rx.clone(),
                    cloud.clone(),
                    queued.clone(),
                    failures.clone(),
                    reporter.clone(),
                );
                thread::spawn(move || {
                    loop {
                        let next = rx.lock().unwrap().recv();
                        let Ok(p) = next else { break };
                        let needs = matches!(cloud.is_dataless_path(&p), Ok(false));
                        if needs && let Err(e) = cloud.evict_with_retry(&p) {
                            failures.fetch_add(1, Ordering::Relaxed);
                            reporter.line(&format!("  could not evict {}: {e:#}", p.display()));
                        }
                        queued.lock().unwrap().remove(&p);
                    }
                })
            })
            .collect();
        Self {
            tx: Some(tx),
            workers,
            queued,
            failures,
        }
    }

    pub fn submit(&self, files: impl IntoIterator<Item = PathBuf>) {
        let tx = self.tx.as_ref().expect("evictor running");
        for f in files {
            self.queued.lock().unwrap().insert(f.clone());
            let _ = tx.send(f);
        }
    }

    pub fn queued(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = self.queued.lock().unwrap().iter().cloned().collect();
        v.sort();
        v
    }

    /// Waits for all queued evictions; returns the number of failures.
    pub fn finish(mut self) -> u64 {
        drop(self.tx.take());
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        self.failures.load(Ordering::Relaxed)
    }
}

/// Download time is roughly `files * per_file + bytes / bandwidth`: tiny files
/// are dominated by iCloud's per-file latency, big ones by bandwidth. Both are
/// estimated from what has been observed so far.
#[derive(Clone, Default)]
pub struct Eta {
    batches: Vec<(usize, u64, f64)>,
}

impl Eta {
    pub fn observe(&mut self, files: usize, bytes: u64, took: Duration) {
        if files > 0 {
            self.batches.push((files, bytes, took.as_secs_f64()));
        }
    }

    pub fn per_file(&self) -> Option<f64> {
        self.batches
            .iter()
            .map(|(n, _, t)| t / *n as f64)
            .min_by(f64::total_cmp)
    }

    pub fn bandwidth(&self) -> Option<f64> {
        let pf = self.per_file()?;
        let (mut bytes, mut secs) = (0u64, 0f64);
        for (n, b, t) in &self.batches {
            let data_time = t - *n as f64 * pf;
            if data_time > 0.3 * t {
                bytes += b;
                secs += data_time;
            }
        }
        (secs > 5.0).then(|| bytes as f64 / secs)
    }

    /// A copy that also counts the part of a batch finished so far, for a
    /// live estimate while the batch is still running.
    pub fn with_partial(&self, files: usize, bytes: u64, took: Duration) -> Eta {
        let mut e = self.clone();
        e.observe(files, bytes, took);
        e
    }

    /// (estimate, is_lower_bound)
    pub fn estimate(&self, files: u64, bytes: u64) -> Option<(Duration, bool)> {
        let pf = self.per_file()?;
        let latency = files as f64 * pf;
        Some(match self.bandwidth() {
            Some(bw) => (Duration::from_secs_f64(latency + bytes as f64 / bw), false),
            None => (Duration::from_secs_f64(latency), true),
        })
    }

    pub fn describe(&self, files: u64, bytes: u64) -> String {
        use crate::util::{human, human_duration};
        if files == 0 {
            return "done".into();
        }
        match (
            self.estimate(files, bytes),
            self.per_file(),
            self.bandwidth(),
        ) {
            (Some((d, false)), Some(pf), Some(bw)) => format!(
                "ETA {} ({pf:.2}s per file + {}/s)",
                human_duration(d),
                human(bw as u64)
            ),
            (Some((d, true)), Some(pf), _) => format!(
                "ETA at least {} ({pf:.2}s per file; download speed not measured yet)",
                human_duration(d)
            ),
            _ => "ETA unknown yet".into(),
        }
    }
}
