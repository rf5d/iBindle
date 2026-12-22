// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared machinery for "download cloud-only files, use them, evict them":
//! a download queue with a fixed number of downloads in flight, and a
//! background evictor.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::cloud::{Cloud, Poll};
use crate::report::{Cancel, Reporter};

/// Files at least this big are downloaded at most `MAX_BIG_IN_FLIGHT` at a time.
pub const BIG_FILE: u64 = 32 * 1024 * 1024;
pub const MAX_BIG_IN_FLIGHT: usize = 2;
/// The download timeout grows with the file size, assuming at worst this
/// speed (bytes/s): iCloud gives no progress for a single file, so a fixed
/// limit would make big videos time out every time.
pub const MIN_RATE: f64 = 512.0 * 1024.0;

/// How long to wait for one file: the base timeout plus its size at MIN_RATE.
pub fn download_limit(base: Duration, size: u64) -> Duration {
    base + Duration::from_secs_f64(size as f64 / MIN_RATE)
}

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
///
/// Returns the files whose download was started and then given up (timeout or
/// abort). macOS may still finish them later, so the caller keeps them in its
/// journal and the next run returns them to iCloud.
pub fn download_each(
    cloud: &dyn Cloud,
    files: &[(PathBuf, u64)],
    parallel: usize,
    timeout: Duration,
    cancel: &Cancel,
    mut on_event: impl FnMut(DlEvent<'_>),
) -> Vec<PathBuf> {
    let started = Instant::now();
    let mut abandoned = vec![];
    let mut last_tick = Instant::now();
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
        // Small files arrive in a fraction of a second: look more often, so
        // the next download starts sooner. Checking costs one lstat per file.
        let small = flying.iter().any(|(_, s, _)| *s < BIG_FILE);
        thread::sleep(Duration::from_millis(if small { 50 } else { 250 }));
        if last_tick.elapsed() >= Duration::from_millis(250) {
            last_tick = Instant::now();
            on_event(DlEvent::Waiting {
                in_flight: flying.len(),
                elapsed: started.elapsed(),
            });
        }
        let mut i = 0;
        while i < flying.len() {
            let (path, size, started) = &flying[i];
            let result = match cloud.poll(path) {
                Poll::Done => Some(Ok(started.elapsed())),
                Poll::Failed(e) => Some(Err(e)),
                Poll::Pending if started.elapsed() > download_limit(timeout, *size) => {
                    abandoned.push(path.clone());
                    Some(Err(format!(
                        "timed out after {}s",
                        download_limit(timeout, *size).as_secs()
                    )))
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
    abandoned.extend(flying.into_iter().map(|(p, _, _)| p));
    abandoned
}

/// Evicts files on background threads, so that slow evictions (~0.5 s per
/// file on iCloud) overlap with other work. Submit only files whose content
/// is already safely stored elsewhere.
pub struct Evictor {
    tx: Option<mpsc::Sender<PathBuf>>,
    workers: Vec<thread::JoinHandle<()>>,
    queued: Arc<Mutex<HashSet<PathBuf>>>,
    failed: Arc<Mutex<Vec<PathBuf>>>,
    cloud: Arc<dyn Cloud>,
    reporter: Arc<dyn Reporter>,
    cancel: Cancel,
}

/// After the run, files that could not be evicted get one more try after
/// this pause (usually something like Spotlight or Quick Look had them open).
const EVICT_RETRY_PAUSE: Duration = Duration::from_secs(20);

impl Evictor {
    pub fn new(
        cloud: Arc<dyn Cloud>,
        workers: usize,
        reporter: Arc<dyn Reporter>,
        cancel: &Cancel,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let rx = Arc::new(Mutex::new(rx));
        let queued = Arc::new(Mutex::new(HashSet::new()));
        let failed = Arc::new(Mutex::new(Vec::new()));
        let workers = (0..workers.max(1))
            .map(|_| {
                let (rx, cloud, queued, failed) =
                    (rx.clone(), cloud.clone(), queued.clone(), failed.clone());
                let cancel = cancel.clone();
                thread::spawn(move || {
                    loop {
                        let next = rx.lock().unwrap().recv();
                        let Ok(p) = next else { break };
                        let needs = matches!(cloud.is_dataless_path(&p), Ok(false));
                        // "Stop": one attempt, no waiting. "Abort": leave the
                        // rest to the next run (the caller journals it).
                        if needs
                            && (cancel.abort()
                                || cloud.evict_with_retry(&p, &|| cancel.requested()).is_err())
                        {
                            failed.lock().unwrap().push(p.clone());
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
            failed,
            cloud,
            reporter,
            cancel: cancel.clone(),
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

    /// Waits until `path`'s volume has `need` bytes free, as long as queued
    /// evictions may still free some. Returns the free space seen last.
    pub fn wait_for_space(&self, path: &Path, need: u64) -> anyhow::Result<u64> {
        loop {
            let free = crate::util::free_space(path)?;
            if free >= need || self.cancel.requested() || self.queued.lock().unwrap().is_empty() {
                return Ok(free);
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Waits for the queued evictions. Files that could not be evicted get one
    /// more try after a pause (not when the user stopped the run). Returns the
    /// files that stay downloaded: the caller keeps them in its journal, so
    /// the next run tries again.
    pub fn finish(mut self) -> Vec<PathBuf> {
        drop(self.tx.take());
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        let failed = std::mem::take(&mut *self.failed.lock().unwrap());
        if failed.is_empty() || self.cancel.requested() {
            return failed;
        }
        self.reporter.line(&format!(
            "{} files could not be returned to iCloud yet (\"couldn't be locked\": another app has them open); retrying in {}s…",
            failed.len(),
            EVICT_RETRY_PAUSE.as_secs()
        ));
        let until = Instant::now() + EVICT_RETRY_PAUSE;
        while Instant::now() < until && !self.cancel.requested() {
            thread::sleep(Duration::from_millis(200));
        }
        let still: Vec<PathBuf> = failed
            .into_iter()
            .filter(|p| {
                matches!(self.cloud.is_dataless_path(p), Ok(false))
                    && self
                        .cloud
                        .evict_with_retry(p, &|| self.cancel.requested())
                        .is_err()
            })
            .collect();
        for p in still.iter().take(20) {
            self.reporter
                .line(&format!("  still downloaded: {}", p.display()));
        }
        if !still.is_empty() {
            self.reporter.line(&format!(
                "{} files stay downloaded for now; the next run returns them to iCloud.",
                still.len()
            ));
        }
        still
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
