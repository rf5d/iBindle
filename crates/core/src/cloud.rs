// SPDX-License-Identifier: GPL-3.0-or-later
//! Abstraction over "files whose data may live only in the cloud".
//!
//! * `ICloud` (macOS): the real thing, via Foundation.
//! * `FakeCloud` (any OS): a test double. Cloud-only files are sparse
//!   placeholders with the right size and mtime but no data blocks; their
//!   content lives in a separate "store" folder. Lets us test the whole engine
//!   (interruptions, resume, restore) on Linux.

use std::fs::{self, File, Metadata};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

pub enum Poll {
    Pending,
    Done,
    Failed(String),
}

pub trait Cloud: Send + Sync {
    fn name(&self) -> &'static str;
    /// True if the item has no local data (must be downloaded before reading).
    fn is_dataless(&self, path: &Path, meta: &Metadata) -> bool;
    /// Ask for a download. Returns immediately.
    fn start_download(&self, path: &Path) -> Result<()>;
    /// Check on a download started with `start_download`.
    fn poll(&self, path: &Path) -> Poll;
    /// Drop the local copy, keeping the item in the cloud.
    fn evict(&self, path: &Path) -> Result<()>;

    fn is_dataless_path(&self, path: &Path) -> Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        Ok(meta.is_file() && self.is_dataless(path, &meta))
    }

    /// Download and wait (used as a safety net when a file unexpectedly is
    /// still cloud-only at the moment the archiver opens it).
    fn materialize_blocking(&self, path: &Path, timeout: Duration) -> Result<()> {
        self.start_download(path)?;
        let started = Instant::now();
        loop {
            match self.poll(path) {
                Poll::Done => return Ok(()),
                Poll::Failed(e) => bail!(e),
                Poll::Pending if started.elapsed() > timeout => {
                    bail!("download timed out after {}s", timeout.as_secs())
                }
                Poll::Pending => thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    /// Evict with retries: right after a download macOS sometimes reports
    /// "The file couldn't be locked" for a few seconds. When `hurry` says so
    /// (the user pressed Stop), it does not wait for another attempt.
    fn evict_with_retry(&self, path: &Path, hurry: &dyn Fn() -> bool) -> Result<()> {
        let mut attempt = 0u32;
        loop {
            match self.evict(path) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < 5 && !hurry() => {
                    attempt += 1;
                    let until = Instant::now() + Duration::from_secs(1 << attempt);
                    while Instant::now() < until && !hurry() {
                        thread::sleep(Duration::from_millis(100));
                    }
                }
                Err(e) => {
                    return Err(e.context(format!("evict failed after {} attempts", attempt + 1)));
                }
            }
        }
    }
}

// ------------------------------------------------------------------ fake

pub struct FakeCloud {
    /// Folder being backed up (contains placeholders).
    root: PathBuf,
    /// Full content of every file, mirroring `root`.
    store: PathBuf,
    /// Simulated network speed in bytes per second (0 = instant).
    bytes_per_sec: u64,
}

impl FakeCloud {
    pub fn new(root: &Path, store: &Path, bytes_per_sec: u64) -> Result<Self> {
        Ok(Self {
            root: root
                .canonicalize()
                .with_context(|| format!("fake root {}", root.display()))?,
            store: store
                .canonicalize()
                .with_context(|| format!("fake store {}", store.display()))?,
            bytes_per_sec,
        })
    }

    fn store_path(&self, path: &Path) -> Result<PathBuf> {
        let rel = path
            .strip_prefix(&self.root)
            .map_err(|_| anyhow!("{} is outside the fake cloud root", path.display()))?;
        Ok(self.store.join(rel))
    }

    /// Builds a fake iCloud: copies `source` into `store`, and creates `root`
    /// where every file of at least `min_cloud_size` bytes is a cloud-only
    /// placeholder and smaller files are real local files.
    pub fn setup(
        source: &Path,
        root: &Path,
        store: &Path,
        min_cloud_size: u64,
    ) -> Result<(u64, u64)> {
        let (mut cloud, mut local) = (0, 0);
        let mut stack = vec![source.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let p = entry.path();
                let rel = p.strip_prefix(source)?;
                let meta = fs::symlink_metadata(&p)?;
                if meta.is_dir() {
                    fs::create_dir_all(root.join(rel))?;
                    fs::create_dir_all(store.join(rel))?;
                    stack.push(p);
                } else if meta.is_file() {
                    let mtime = meta.modified()?;
                    fs::create_dir_all(store.join(rel).parent().unwrap())?;
                    fs::create_dir_all(root.join(rel).parent().unwrap())?;
                    fs::copy(&p, store.join(rel))?;
                    File::options()
                        .write(true)
                        .open(store.join(rel))?
                        .set_modified(mtime)?;
                    let dst = root.join(rel);
                    if meta.len() >= min_cloud_size {
                        let f = File::create(&dst)?;
                        f.set_len(meta.len())?;
                        f.set_modified(mtime)?;
                        cloud += 1;
                    } else {
                        fs::copy(&p, &dst)?;
                        File::options()
                            .write(true)
                            .open(&dst)?
                            .set_modified(mtime)?;
                        local += 1;
                    }
                }
            }
        }
        Ok((cloud, local))
    }
}

impl Cloud for FakeCloud {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn is_dataless(&self, _path: &Path, meta: &Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        meta.len() > 0 && meta.blocks() == 0
    }

    fn start_download(&self, path: &Path) -> Result<()> {
        let src = self.store_path(path)?;
        let meta = fs::metadata(path)?;
        if self.bytes_per_sec > 0 {
            thread::sleep(Duration::from_secs_f64(
                meta.len() as f64 / self.bytes_per_sec as f64,
            ));
        }
        // Write to a temp file and rename, like iCloud does, so readers never
        // see a half-written file.
        let tmp = path.with_extension("fakecloud-download");
        fs::copy(&src, &tmp)?;
        File::options()
            .write(true)
            .open(&tmp)?
            .set_modified(meta.modified()?)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn poll(&self, path: &Path) -> Poll {
        match self.is_dataless_path(path) {
            Ok(false) => Poll::Done,
            Ok(true) => Poll::Pending,
            Err(e) => Poll::Failed(format!("{e:#}")),
        }
    }

    fn evict(&self, path: &Path) -> Result<()> {
        // TESTING: simulate iCloud's slow evict calls.
        if let Some(ms) = std::env::var("FAKE_EVICT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            thread::sleep(Duration::from_millis(ms));
        }
        // In one step, like the real thing: a crash must not leave an empty file.
        let meta = fs::metadata(path)?;
        let tmp = path.with_extension("fakecloud-evict");
        let f = File::create(&tmp)?;
        f.set_len(meta.len())?;
        f.set_modified(meta.modified()?)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

// ------------------------------------------------------------------ macOS

#[cfg(target_os = "macos")]
pub use mac::ICloud;

#[cfg(target_os = "macos")]
mod mac {
    use super::{Cloud, Poll};
    use anyhow::{Result, anyhow, bail};
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSError, NSFileManager, NSNumber, NSString, NSURL, NSURLResourceKey};
    use std::fs::Metadata;
    use std::path::Path;

    const SF_DATALESS: u32 = 0x4000_0000;

    pub struct ICloud;

    fn ns_err(e: &NSError) -> anyhow::Error {
        anyhow!("{}({}): {}", e.domain(), e.code(), e.localizedDescription())
    }

    fn url_for(path: &Path) -> Result<Retained<NSURL>> {
        let s = path
            .to_str()
            .ok_or_else(|| anyhow!("path is not UTF-8: {}", path.display()))?;
        Ok(NSURL::fileURLWithPath(&NSString::from_str(s)))
    }

    fn resource(url: &NSURL, key: &NSURLResourceKey) -> Result<Option<Retained<AnyObject>>> {
        url.removeAllCachedResourceValues();
        let mut value: Option<Retained<AnyObject>> = None;
        // SAFETY: untyped out-slot; we downcast before use.
        unsafe { url.getResourceValue_forKey_error(&mut value, key) }.map_err(|e| ns_err(&e))?;
        Ok(value)
    }

    impl Cloud for ICloud {
        fn name(&self) -> &'static str {
            "icloud"
        }

        fn is_dataless(&self, _path: &Path, meta: &Metadata) -> bool {
            use std::os::macos::fs::MetadataExt;
            meta.st_flags() & SF_DATALESS != 0
        }

        fn start_download(&self, path: &Path) -> Result<()> {
            autoreleasepool(|_| {
                let url = url_for(path)?;
                NSFileManager::defaultManager()
                    .startDownloadingUbiquitousItemAtURL_error(&url)
                    .map_err(|e| ns_err(&e))
            })
        }

        fn poll(&self, path: &Path) -> Poll {
            let r = autoreleasepool(|_| -> Result<bool> {
                // One lstat tells whether the data has arrived; Foundation is
                // only asked (for an error) while it has not.
                if !self.is_dataless_path(path)? {
                    return Ok(true);
                }
                let url = url_for(path)?;
                // SAFETY: reading immutable Foundation constants.
                let err_key = unsafe { objc2_foundation::NSURLUbiquitousItemDownloadingErrorKey };
                if let Some(obj) = resource(&url, err_key)? {
                    match obj.downcast::<NSError>() {
                        Ok(e) => return Err(ns_err(&e)),
                        Err(_) => bail!("unknown iCloud download error"),
                    }
                }
                Ok(false)
            });
            match r {
                Ok(true) => Poll::Done,
                Ok(false) => Poll::Pending,
                Err(e) => Poll::Failed(format!("{e:#}")),
            }
        }

        fn evict(&self, path: &Path) -> Result<()> {
            autoreleasepool(|_| {
                let url = url_for(path)?;
                // Never evict a file whose latest version is not in iCloud yet.
                // SAFETY: reading an immutable Foundation constant.
                let key = unsafe { objc2_foundation::NSURLUbiquitousItemIsUploadedKey };
                let uploaded = resource(&url, key)?
                    .and_then(|o| o.downcast::<NSNumber>().ok())
                    .map(|n| n.as_bool());
                if uploaded != Some(true) {
                    bail!("iCloud does not report this file as uploaded; not evicting");
                }
                NSFileManager::defaultManager()
                    .evictUbiquitousItemAtURL_error(&url)
                    .map_err(|e| ns_err(&e))
            })
        }
    }
}
