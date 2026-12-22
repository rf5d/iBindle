// SPDX-License-Identifier: GPL-3.0-or-later
//! How long-running jobs talk to their caller (terminal or GUI), and how the
//! caller asks them to stop.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Scanning,
    Downloading,
    Snapshot,
    Copying,
    Restoring,
    Finishing,
    Done,
    Stopped,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Progress {
    pub phase: Phase,
    /// Files / bytes finished out of the work known at the start of this run.
    pub done_files: u64,
    pub total_files: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub eta: Option<Duration>,
    /// One short human-readable line, e.g. "Batch 3: downloading 100 files".
    pub message: String,
}

impl Progress {
    pub fn new(phase: Phase, message: impl Into<String>) -> Self {
        Self {
            phase,
            done_files: 0,
            total_files: 0,
            done_bytes: 0,
            total_bytes: 0,
            eta: None,
            message: message.into(),
        }
    }
}

pub trait Reporter: Send + Sync {
    /// A log line for the user.
    fn line(&self, msg: &str);
    /// Structured status for progress displays.
    fn progress(&self, _p: &Progress) {}
}

/// Prints log lines to stdout and, on a terminal, keeps one live progress
/// line on stderr (refreshed at most once a second).
#[derive(Default)]
pub struct StdoutReporter {
    last: std::sync::Mutex<Option<std::time::Instant>>,
}

impl StdoutReporter {
    fn tty() -> bool {
        use std::io::IsTerminal;
        std::io::stderr().is_terminal()
    }
}

impl Reporter for StdoutReporter {
    fn line(&self, msg: &str) {
        if Self::tty() {
            eprint!("\r\x1b[2K");
        }
        println!("{msg}");
        *self.last.lock().unwrap() = None;
    }

    fn progress(&self, p: &Progress) {
        if !Self::tty() {
            return;
        }
        {
            let mut last = self.last.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        let mut s = p.message.clone();
        if p.total_files > 0 {
            s.push_str(&format!(
                " · {}/{} files, {} of {}",
                p.done_files,
                p.total_files,
                crate::util::human(p.done_bytes),
                crate::util::human(p.total_bytes)
            ));
        }
        if p.total_files == 0 && p.total_bytes > 0 {
            s.push_str(&format!(
                " · {} of {} ({}%)",
                crate::util::human(p.done_bytes),
                crate::util::human(p.total_bytes),
                p.done_bytes * 100 / p.total_bytes
            ));
        }
        if let Some(eta) = p.eta {
            s.push_str(&format!(" · ~{} left", crate::util::human_duration(eta)));
        }
        eprint!("\r\x1b[2K{}", s.chars().take(160).collect::<String>());
    }
}

/// Cooperative cancellation: first request = finish the current step cleanly,
/// second = abort as soon as possible.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicU8>);

impl Cancel {
    pub fn request(&self) -> u8 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0
    }
    pub fn abort(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 1
    }
    pub fn reset(&self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

/// Feeds rustic's own progress reports (e.g. "restoring file contents") into
/// a `Reporter`, so restores show bytes done / total and an ETA.
#[derive(Clone)]
pub struct RusticBars {
    pub reporter: Arc<dyn Reporter>,
    /// None: report only errors, no progress (the backup counts its own).
    pub phase: Option<Phase>,
}

impl std::fmt::Debug for RusticBars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RusticBars")
    }
}

impl rustic_core::ProgressBars for RusticBars {
    fn progress(&self, kind: rustic_core::ProgressType, prefix: &str) -> rustic_core::Progress {
        rustic_core::Progress::new(RusticBar {
            bars: self.clone(),
            bytes: matches!(kind, rustic_core::ProgressType::Bytes),
            title: std::sync::Mutex::new(prefix.trim_end_matches('.').to_string()),
            len: std::sync::atomic::AtomicU64::new(0),
            pos: std::sync::atomic::AtomicU64::new(0),
            started: std::time::Instant::now(),
            shown_ms: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

struct RusticBar {
    bars: RusticBars,
    bytes: bool,
    title: std::sync::Mutex<String>,
    len: std::sync::atomic::AtomicU64,
    pos: std::sync::atomic::AtomicU64,
    started: std::time::Instant,
    /// When progress was last passed on (ms since `started`).
    shown_ms: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for RusticBar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RusticBar")
    }
}

impl RusticBar {
    fn emit(&self) {
        let Some(phase) = self.bars.phase else { return };
        let mut p = Progress::new(phase, self.title.lock().unwrap().clone());
        if self.bytes {
            let (pos, len) = (
                self.pos.load(Ordering::Relaxed),
                self.len.load(Ordering::Relaxed),
            );
            p.done_bytes = pos;
            p.total_bytes = len;
            let secs = self.started.elapsed().as_secs_f64();
            if pos > 0 && len > pos && secs > 1.0 {
                p.eta = Some(Duration::from_secs_f64(
                    (len - pos) as f64 * secs / pos as f64,
                ));
            }
        }
        self.bars.reporter.progress(&p);
    }
}

impl rustic_core::RusticProgress for RusticBar {
    fn is_hidden(&self) -> bool {
        false
    }
    fn set_length(&self, len: u64) {
        self.len.store(len, Ordering::Relaxed);
        self.emit();
    }
    fn set_title(&self, title: &str) {
        *self.title.lock().unwrap() = title.to_string();
        self.emit();
    }
    fn inc(&self, inc: u64) {
        let pos = self.pos.fetch_add(inc, Ordering::Relaxed) + inc;
        // Called for every chunk from several threads: ten updates a second
        // (and the last one) are enough.
        let now = self.started.elapsed().as_millis() as u64;
        let shown = self.shown_ms.load(Ordering::Relaxed);
        if pos >= self.len.load(Ordering::Relaxed) || now >= shown + 100 {
            self.shown_ms.store(now, Ordering::Relaxed);
            self.emit();
        }
    }
    fn finish(&self) {}
    fn error(&self, item: Option<&str>, _during: &str, message: &str) {
        let first = message.lines().next().unwrap_or(message);
        self.bars.reporter.line(&match item {
            Some(item) => format!("  could not read {item}: {first}"),
            None => format!("  could not read: {first}"),
        });
    }
}
