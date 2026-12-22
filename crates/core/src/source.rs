// SPDX-License-Identifier: GPL-3.0-or-later
//! A `ReadSource` for rustic that wraps the normal local-folder walker and
//! decides what to do with cloud-only files:
//!
//! * cloud-only and already in the previous snapshot with the same size and
//!   mtime -> keep the entry; rustic matches it with the parent snapshot and
//!   never opens the file, so nothing is downloaded;
//! * cloud-only and not backed up yet -> leave it out of this snapshot (it
//!   will be picked up by a later batch);
//! * Finder's `.DS_Store` files and iCloud Drive's own trash -> left out;
//! * everything else -> pass through unchanged.
//!
//! As a safety net, opening a file that is (still or again) cloud-only
//! downloads it first instead of reading a placeholder.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustic_core::jiff::Timestamp;
use rustic_core::{
    ErrorKind, LocalSource, ReadSource, ReadSourceEntry, ReadSourceOpen, RusticError, RusticResult,
};

use crate::cloud::Cloud;

/// path -> (size, mtime) of files contained in the previous snapshot.
pub type DoneMap = HashMap<PathBuf, (u64, Option<Timestamp>)>;

type InnerOpen = <LocalSource as ReadSource>::Open;
type InnerIter = <LocalSource as ReadSource>::Iter;

pub struct CloudAwareSource {
    pub inner: LocalSource,
    pub root: PathBuf,
    pub cloud: Arc<dyn Cloud>,
    pub done: Arc<DoneMap>,
    pub left_out: Arc<AtomicU64>,
    /// Files downloaded by the safety net (to be evicted afterwards).
    pub safety_downloads: Arc<Mutex<Vec<PathBuf>>>,
    pub timeout: Duration,
}

pub struct CloudAwareIter {
    inner: InnerIter,
    root: PathBuf,
    cloud: Arc<dyn Cloud>,
    done: Arc<DoneMap>,
    left_out: Arc<AtomicU64>,
    safety_downloads: Arc<Mutex<Vec<PathBuf>>>,
    timeout: Duration,
}

pub struct GuardedOpen {
    inner: InnerOpen,
    path: PathBuf,
    size: u64,
    cloud: Arc<dyn Cloud>,
    safety_downloads: Arc<Mutex<Vec<PathBuf>>>,
    timeout: Duration,
}

impl ReadSourceOpen for GuardedOpen {
    type Reader = <InnerOpen as ReadSourceOpen>::Reader;

    fn open(self) -> RusticResult<Self::Reader> {
        let dataless = self.cloud.is_dataless_path(&self.path).unwrap_or(false);
        if dataless {
            log::warn!(
                "{} is cloud-only at read time; downloading it first",
                self.path.display()
            );
            self.safety_downloads
                .lock()
                .unwrap()
                .push(self.path.clone());
            self.cloud
                .materialize_blocking(
                    &self.path,
                    crate::fetch::download_limit(self.timeout, self.size),
                )
                .map_err(|e| {
                    RusticError::new(
                        ErrorKind::Backend,
                        "Could not download a cloud-only file before reading it",
                    )
                    .attach_context("path", self.path.display().to_string())
                    .attach_context("error", format!("{e:#}"))
                })?;
        }
        self.inner.open()
    }
}

impl Iterator for CloudAwareIter {
    type Item = RusticResult<ReadSourceEntry<GuardedOpen>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let entry = match self.inner.next()? {
                Ok(e) => e,
                Err(e) => return Some(Err(e)),
            };
            if crate::util::is_junk(&self.root, &entry.path) {
                continue;
            }
            if entry.node.is_file() && self.cloud.is_dataless_path(&entry.path).unwrap_or(false) {
                let key = (entry.node.meta.size, entry.node.meta.mtime);
                if self.done.get(&entry.path) != Some(&key) {
                    // Not backed up yet (or changed in the cloud): later batch.
                    self.left_out.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            let ReadSourceEntry { path, node, open } = entry;
            let open = open.map(|inner| GuardedOpen {
                inner,
                path: path.clone(),
                size: node.meta.size,
                cloud: self.cloud.clone(),
                safety_downloads: self.safety_downloads.clone(),
                timeout: self.timeout,
            });
            return Some(Ok(ReadSourceEntry { path, node, open }));
        }
    }
}

impl ReadSource for CloudAwareSource {
    type Open = GuardedOpen;
    type Iter = CloudAwareIter;

    fn size(&self) -> RusticResult<Option<u64>> {
        // Only used for progress bars; the inner size would count cloud-only bytes.
        Ok(None)
    }

    fn entries(&self) -> Self::Iter {
        CloudAwareIter {
            inner: self.inner.entries(),
            root: self.root.clone(),
            cloud: self.cloud.clone(),
            done: self.done.clone(),
            left_out: self.left_out.clone(),
            safety_downloads: self.safety_downloads.clone(),
            timeout: self.timeout,
        }
    }
}
