// SPDX-License-Identifier: GPL-3.0-or-later
//! Resumable, batch-wise backup of a folder that contains cloud-only files.
//!
//! Every batch:
//!   1. know what is already safe: read the latest snapshot of this folder and
//!      compare it with the folder (at the start, before the last batch and
//!      every `REFRESH`; in between, the list from last time is used up);
//!   2. pick the next cloud-only files that are not (smallest first);
//!   3. download them (a queue of parallel downloads);
//!   4. write a new snapshot = previous snapshot + this batch + all local files.
//!      Already-saved cloud-only files are matched against the parent snapshot
//!      by size + mtime, so they are never downloaded again;
//!   5. hand the batch to the background evictor, delete the superseded
//!      partial snapshot.
//!
//! The repository itself is the progress record: after any interruption the
//! next run starts again at step 1 and loses at most one batch of work. A
//! small journal remembers which files we downloaded, so that leftovers from
//! a crash are evicted on the next run.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustic_core::{
    BackupOptions, Excludes, IndexedIds, LocalSource, LocalSourceFilterOptions,
    LocalSourceSaveOptions, LsOptions, ParentOptions, Repository, SnapshotOptions,
    repofile::SnapshotFile,
};

use crate::cloud::Cloud;
use crate::fetch::{DlEvent, Eta, Evictor, download_each};
use crate::repo::RepoSpec;
use crate::repo::Retention;
use crate::report::{Cancel, Phase, Progress, Reporter};
use crate::source::{CloudAwareSource, DoneMap};
use crate::util::{human, human_duration, is_junk, same_host};
use crate::{journal, util};

pub const TAG: &str = "ibindle";
/// Tag of snapshots made before the project was renamed (was "iCloud Backpack").
pub const LEGACY_TAG: &str = "backpack";

/// Whether a snapshot was made by us (under the current or the old name).
pub fn is_ours(tags: &rustic_core::StringList) -> bool {
    tags.contains(TAG) || tags.contains(LEGACY_TAG)
}
pub const TAG_PARTIAL: &str = "partial";
pub const TAG_COMPLETE: &str = "complete";

#[derive(Clone, Debug)]
pub struct BackupConfig {
    pub root: PathBuf,
    pub batch_bytes: u64,
    pub batch_files: usize,
    pub parallel: usize,
    pub min_free: u64,
    pub timeout: Duration,
    pub journal: PathBuf,
    /// Stop after this many batches (for testing interruptions).
    pub max_batches: Option<usize>,
    /// Which old snapshots to keep after a finished backup. None: all.
    pub retention: Option<Retention>,
}

/// How long the list of pending files is used before the folder and the last
/// snapshot are read again (both take seconds for big folders).
const REFRESH: Duration = Duration::from_secs(600);

impl BackupConfig {
    pub fn new(root: PathBuf, journal: PathBuf) -> Self {
        Self {
            root,
            batch_bytes: 200 * 1024 * 1024,
            batch_files: 300,
            parallel: 12,
            min_free: 5 * 1024 * 1024 * 1024,
            timeout: Duration::from_secs(900),
            journal,
            max_batches: None,
            retention: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct BackupOutcome {
    pub complete: bool,
    pub batches: usize,
    pub files_downloaded: u64,
    pub failed: usize,
    pub evict_failures: u64,
    pub remaining_files: u64,
    /// Files and folders the last snapshot could not read (no permission,
    /// changed while being read, …).
    pub unreadable: u64,
    /// Old snapshots removed by the retention rules.
    pub forgotten: usize,
}

/// The newest snapshot made by us for exactly this folder: on this Mac if
/// there is one, otherwise from any (the Mac may have been renamed; without a
/// parent snapshot everything would be downloaded from iCloud again).
pub fn latest_snapshot<S: rustic_core::Open>(
    repo: &Repository<S>,
    root: &Path,
) -> Result<Option<SnapshotFile>> {
    let host = util::hostname();
    let root_s = root.to_string_lossy().to_string();
    Ok(repo
        .get_all_snapshots()?
        .into_iter()
        .filter(|s| is_ours(&s.tags) && s.paths.contains(&root_s))
        .max_by(|a, b| {
            (same_host(&a.hostname, &host), &a.time).cmp(&(same_host(&b.hostname, &host), &b.time))
        }))
}

/// Every file in `snap`, keyed by its absolute path.
fn done_map<S: IndexedIds>(repo: &Repository<S>, snap: &SnapshotFile) -> Result<DoneMap> {
    let node = repo.node_from_snapshot_and_path(snap, "")?;
    let mut map = DoneMap::new();
    for item in repo.ls(&node, &LsOptions::default())? {
        let (rel, node) = item?;
        if node.is_file() {
            map.insert(Path::new("/").join(rel), (node.meta.size, node.meta.mtime));
        }
    }
    Ok(map)
}

struct Pending {
    files: Vec<(PathBuf, u64)>,
    bytes: u64,
    local_files: u64,
    done_cloud_files: u64,
    /// Folders that could not be listed.
    unreadable: Vec<String>,
}

fn mtime_of(meta: &fs::Metadata) -> Option<rustic_core::jiff::Timestamp> {
    rustic_core::jiff::Timestamp::try_from(meta.modified().ok()?).ok()
}

/// Cloud-only files not yet in the done-map, smallest first.
fn find_pending(
    cloud: &dyn Cloud,
    root: &Path,
    done: &DoneMap,
    failed: &HashSet<PathBuf>,
) -> Result<Pending> {
    let mut p = Pending {
        files: vec![],
        bytes: 0,
        local_files: 0,
        done_cloud_files: 0,
        unreadable: vec![],
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                p.unreadable.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if is_junk(root, &path) {
                continue;
            }
            // Does not follow symbolic links and never downloads anything.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if !cloud.is_dataless(&path, &meta) {
                    p.local_files += 1;
                    continue;
                }
                if done.get(&path) == Some(&(meta.len(), mtime_of(&meta))) {
                    p.done_cloud_files += 1;
                } else if !failed.contains(&path) {
                    p.bytes += meta.len();
                    p.files.push((path, meta.len()));
                }
            }
        }
    }
    p.files
        .sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    Ok(p)
}

/// The next batch: the first (smallest) pending files up to the limits, but
/// at least one. Returns how many files and their size.
fn choose_batch(files: &[(PathBuf, u64)], cfg: &BackupConfig) -> (usize, u64) {
    let (mut n, mut bytes) = (0, 0);
    for (_, size) in files {
        if n > 0 && (bytes + size > cfg.batch_bytes || n >= cfg.batch_files) {
            break;
        }
        n += 1;
        bytes += size;
    }
    (n, bytes)
}

/// Runs (or continues) a backup of `cfg.root` into the repository. Safe to
/// interrupt at any time; the next run continues where this one stopped.
pub fn run_backup(
    spec: &RepoSpec,
    password: &str,
    cloud: Arc<dyn Cloud>,
    cfg: &BackupConfig,
    reporter: Arc<dyn Reporter>,
    cancel: &Cancel,
) -> Result<BackupOutcome> {
    let rep = reporter.as_ref();
    let _ssh = crate::ssh::InUse::new();
    let _lock = util::ProcessLock::try_acquire(
        &cfg.journal.with_extension("lock"),
        "A backup of this folder to this destination",
    )?;
    let root = cfg
        .root
        .canonicalize()
        .with_context(|| format!("folder {}", cfg.root.display()))?;
    let started = Instant::now();
    let mut failed: HashSet<PathBuf> = HashSet::new();
    let mut out = BackupOutcome::default();
    let mut eta = Eta::default();
    let evictor = Evictor::new(cloud.clone(), cfg.parallel, reporter.clone(), cancel);
    // Downloads given up on; macOS may still finish them (see `download_each`).
    let mut abandoned: Vec<PathBuf> = vec![];
    let mut start_totals: Option<(u64, u64)> = None;
    let mut done_files = 0u64;
    let mut done_bytes = 0u64;

    // Files downloaded by an earlier run that crashed before evicting them.
    let mut leftovers = journal::read(&cfg.journal);
    if !leftovers.is_empty() {
        rep.line(&format!(
            "Journal: {} files from an interrupted run will be evicted after the next snapshot.",
            leftovers.len()
        ));
    }

    let result: Result<()> = (|| {
        // Opening derives the key from the password (slow on purpose, and it
        // takes a lot of memory), so the repository is opened only once; each
        // batch re-reads just the index, which the previous one extended.
        let mut opened = spec.open_reporting(password, Some(reporter.clone()), None)?;
        let mut parent = latest_snapshot(&opened, &root)?;
        let mut state: Option<(Arc<DoneMap>, Pending, Instant)> = None;
        loop {
            let prep_t = Instant::now();
            rep.progress(&Progress::new(
                Phase::Scanning,
                "Checking what is already backed up",
            ));
            let repo = opened.to_indexed_ids()?;
            // The last batch always starts from a fresh look: files added or
            // changed meanwhile must not be missing from a "complete" snapshot.
            let reuse = state.take().filter(|(_, p, at)| {
                at.elapsed() < REFRESH && choose_batch(&p.files, cfg).0 < p.files.len()
            });
            let (mut done, mut pending, scanned) = match reuse {
                Some(s) => s,
                None => {
                    let done = match &parent {
                        Some(s) => done_map(&repo, s)?,
                        None => DoneMap::new(),
                    };
                    let p = find_pending(cloud.as_ref(), &root, &done, &failed)?;
                    (Arc::new(done), p, Instant::now())
                }
            };
            let prep_took = prep_t.elapsed();
            let (total_files, total_bytes) =
                *start_totals.get_or_insert((pending.files.len() as u64, pending.bytes));

            if out.batches == 0 {
                rep.line(&format!(
                    "Folder: {}\n  local files: {}   cloud-only already backed up: {}   cloud-only to do: {} ({})",
                    root.display(),
                    pending.local_files,
                    pending.done_cloud_files,
                    pending.files.len(),
                    human(pending.bytes)
                ));
                for u in &pending.unreadable {
                    rep.line(&format!("  cannot open folder {u}"));
                }
                if let Some(p) = &parent {
                    let kind = if p.tags.contains(TAG_COMPLETE) {
                        TAG_COMPLETE
                    } else {
                        TAG_PARTIAL
                    };
                    rep.line(&format!(
                        "  continuing from snapshot {} ({kind})",
                        &p.id.to_string()[..8]
                    ));
                }
            }

            // Choose the batch: smallest files first.
            let (n, batch_bytes) = choose_batch(&pending.files, cfg);
            let last = n == pending.files.len();
            let rest = pending.files.split_off(n);
            let batch = std::mem::replace(&mut pending.files, rest);

            if !batch.is_empty() {
                let need = batch_bytes + cfg.min_free;
                let free = evictor.wait_for_space(&root, need)?;
                if free < need && !cancel.requested() {
                    bail!(
                        "not enough free space: batch needs {}, {} free, keeping at least {}",
                        human(batch_bytes),
                        human(free),
                        human(cfg.min_free)
                    );
                }
            }

            // 1. download
            let mut fetched = vec![];
            let mut fetched_bytes = 0u64;
            let mut bad_count = 0;
            if !batch.is_empty() {
                let mut journal_files = leftovers.clone();
                journal_files.extend(evictor.queued());
                journal_files.extend(batch.iter().map(|(p, _)| p.clone()));
                journal_files.extend(abandoned.iter().cloned());
                journal::write(&cfg.journal, &journal_files)?;
                let msg = format!(
                    "Batch {}: downloading {} files ({})",
                    out.batches + 1,
                    batch.len(),
                    human(batch_bytes)
                );
                let t = Instant::now();
                let mut bad = vec![];
                let given_up = download_each(
                    cloud.as_ref(),
                    &batch,
                    cfg.parallel,
                    cfg.timeout,
                    cancel,
                    |ev| {
                        let mut text = msg.clone();
                        match ev {
                            DlEvent::Done(p, size, Ok(_)) => {
                                fetched.push(p.to_path_buf());
                                fetched_bytes += size;
                            }
                            DlEvent::Done(p, _, Err(e)) => bad.push((p.to_path_buf(), e)),
                            DlEvent::Waiting { in_flight, elapsed } => {
                                text = format!(
                                    "{msg} · {in_flight} in flight · {}",
                                    human_duration(elapsed)
                                );
                            }
                        }
                        let mut pr = Progress::new(Phase::Downloading, &text);
                        pr.total_files = total_files;
                        pr.total_bytes = total_bytes;
                        // New files may have appeared since the run began.
                        pr.done_files = (done_files + fetched.len() as u64).min(total_files);
                        pr.done_bytes = (done_bytes + fetched_bytes).min(total_bytes);
                        pr.eta = eta
                            .with_partial(fetched.len(), fetched_bytes, t.elapsed())
                            .estimate(
                                total_files - pr.done_files,
                                total_bytes.saturating_sub(pr.done_bytes),
                            )
                            .map(|(d, _)| d);
                        rep.progress(&pr);
                    },
                );
                abandoned.extend(given_up);
                let took = t.elapsed();
                eta.observe(fetched.len(), fetched_bytes, took);
                rep.line(&format!(
                    "{msg}… {} ok in {}{}",
                    fetched.len(),
                    human_duration(took),
                    if bad.is_empty() {
                        String::new()
                    } else {
                        format!(", {} failed", bad.len())
                    }
                ));
                bad_count = bad.len();
                for (p, e) in &bad {
                    rep.line(&format!("  failed: {}: {e}", p.display()));
                    failed.insert(p.clone());
                }
            }

            if cancel.abort() {
                bail!("aborted; downloaded files will be evicted on the next run");
            }

            // 2. snapshot
            let complete = last && failed.is_empty() && !cancel.requested();
            rep.progress(&Progress::new(Phase::Snapshot, "Saving snapshot"));
            let snap_t = Instant::now();
            // What the snapshot will hold for this batch: size and mtime as
            // they are now, to recognize the files once they are evicted.
            let saved: Vec<_> = fetched
                .iter()
                .filter_map(|p| {
                    let m = fs::symlink_metadata(p).ok()?;
                    Some((p.clone(), (m.len(), mtime_of(&m))))
                })
                .collect();
            let (snap, safety) = make_snapshot(
                &repo,
                &root,
                parent.as_ref(),
                cloud.clone(),
                done.clone(),
                complete,
                cfg.timeout,
            )?;
            let snap_took = snap_t.elapsed();
            out.batches += 1;
            out.files_downloaded += fetched.len() as u64;
            out.unreadable = snap.summary.as_ref().map_or(0, |m| m.error_count)
                + pending.unreadable.len() as u64;
            done_files += fetched.len() as u64;
            done_bytes += fetched_bytes;

            // 3. drop the superseded partial snapshot (its data lives on in the new one)
            if let Some(p) = &parent
                && p.tags.contains(TAG_PARTIAL)
            {
                repo.delete_snapshots(&[p.id])?;
            }

            // 4. evict in the background (the files are safely in a snapshot now)
            if !safety.is_empty() {
                rep.line(&format!(
                    "  note: {} files had to be downloaded during the snapshot itself",
                    safety.len()
                ));
            }
            let fetched_count = fetched.len();
            evictor.submit(std::mem::take(&mut leftovers));
            evictor.submit(fetched);
            evictor.submit(safety);
            let mut journal_files = evictor.queued();
            journal_files.extend(abandoned.iter().cloned());
            journal::write(&cfg.journal, &journal_files)?;

            pending.bytes = pending.files.iter().map(|(_, s)| s).sum();
            // Not downloaded: after "Stop", part of the batch was never started.
            let skipped = batch.len() - fetched_count - bad_count;
            let remaining_files = (pending.files.len() + skipped) as u64;
            let remaining_bytes = pending.bytes + batch_bytes.saturating_sub(fetched_bytes);
            out.remaining_files = remaining_files;
            let sm = snap.summary.as_ref();
            rep.line(&format!(
                "  snapshot {} ({}) in {}: {} new, {} changed, {} unchanged files; total {}, added {}",
                &snap.id.to_string()[..8],
                if complete { TAG_COMPLETE } else { TAG_PARTIAL },
                human_duration(snap_took),
                sm.map_or(0, |m| m.files_new),
                sm.map_or(0, |m| m.files_changed),
                sm.map_or(0, |m| m.files_unmodified),
                human(sm.map_or(0, |m| m.total_bytes_processed)),
                human(sm.map_or(0, |m| m.data_added_packed)),
            ));
            rep.line(&format!(
                "  prepare {}, evicting in background: {}; left: {} files, {}; {}",
                human_duration(prep_took),
                evictor.queued().len(),
                remaining_files,
                human(remaining_bytes),
                eta.describe(remaining_files, remaining_bytes)
            ));

            // (`last` implies a fresh look at the folder: nothing else is left.)
            if complete || (last && !cancel.requested()) {
                out.complete = complete;
                if complete && let Some(keep) = &cfg.retention {
                    rep.progress(&Progress::new(Phase::Finishing, "Removing old snapshots"));
                    out.forgotten = keep.apply(&repo, &root, rep)?;
                }
                break;
            }
            if cancel.requested() {
                rep.line("Stopped. Run the backup again to continue where it left off.");
                break;
            }
            if cfg.max_batches.is_some_and(|m| out.batches >= m) {
                rep.line("Reached the batch limit. Run the backup again to continue.");
                break;
            }
            Arc::make_mut(&mut done).extend(saved);
            state = Some((done, pending, scanned));
            parent = Some(snap);
            opened = repo.drop_index();
        }
        Ok(())
    })();

    let waiting = evictor.queued().len();
    if waiting > 0 {
        rep.progress(&Progress::new(
            Phase::Finishing,
            format!("Returning {waiting} files to iCloud"),
        ));
        rep.line(&format!(
            "Waiting for {waiting} files to be evicted back to iCloud…"
        ));
    }
    let mut not_evicted = evictor.finish();
    out.evict_failures = not_evicted.len() as u64;
    if result.is_ok() {
        // Files still downloaded stay in the journal: the next run evicts them.
        // (After an error the journal is left as it is: it lists the batch
        // that did not make it into a snapshot.)
        not_evicted.extend(abandoned);
        journal::write(&cfg.journal, &not_evicted)?;
    }
    out.failed = failed.len();
    if out.failed > 0 {
        rep.line(&format!(
            "{} files failed to download in this run; they will be retried next time.",
            out.failed
        ));
    }
    rep.line(&format!(
        "Finished in {}.",
        human_duration(started.elapsed())
    ));
    result.map(|()| out).map_err(crate::repo::tidy)
}

/// Writes the snapshot; also returns files that had to be downloaded while it
/// was being written (they need evicting).
fn make_snapshot<S: IndexedIds>(
    repo: &Repository<S>,
    root: &Path,
    parent: Option<&SnapshotFile>,
    cloud: Arc<dyn Cloud>,
    done: Arc<DoneMap>,
    complete: bool,
    timeout: Duration,
) -> Result<(SnapshotFile, Vec<PathBuf>)> {
    let tags = format!(
        "{TAG},{}",
        if complete { TAG_COMPLETE } else { TAG_PARTIAL }
    );
    let snap = SnapshotOptions::default().add_tags(&tags)?.to_snapshot()?;

    let mut parent_opts = ParentOptions::default();
    // Evicting and re-downloading changes ctime and (via iCloud's atomic
    // replace) the inode; size + mtime are what identify unchanged content.
    parent_opts.ignore_ctime = true;
    parent_opts.ignore_inode = true;
    match parent {
        Some(p) => parent_opts.parents = vec![p.id.to_string()],
        None => parent_opts.force = true,
    }
    let mut opts = BackupOptions::default();
    opts.parent_opts = parent_opts;

    let left_out = Arc::new(AtomicU64::new(0));
    let safety = Arc::new(Mutex::new(vec![]));
    let src = CloudAwareSource {
        inner: LocalSource::new(
            LocalSourceSaveOptions::default(),
            &Excludes::default(),
            &LocalSourceFilterOptions::default(),
            &[root],
        )?,
        root: root.to_path_buf(),
        cloud,
        done,
        left_out: left_out.clone(),
        safety_downloads: safety.clone(),
        timeout,
    };
    let snap = repo.archive(&opts, &src, snap, &[root.to_path_buf()])?;
    log::info!(
        "{} cloud-only files left for later batches",
        left_out.load(Ordering::Relaxed)
    );
    let safety = std::mem::take(&mut *safety.lock().unwrap());
    Ok((snap, safety))
}
