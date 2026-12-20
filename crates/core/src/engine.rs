// SPDX-License-Identifier: GPL-3.0-or-later
//! Resumable, batch-wise backup of a folder that contains cloud-only files.
//!
//! Every batch:
//!   1. read the latest snapshot of this folder -> what is already safe;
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
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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
use crate::report::{Cancel, Phase, Progress, Reporter};
use crate::source::{CloudAwareSource, DoneMap};
use crate::util::{free_space, human, human_duration};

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
}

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
}

/// The newest snapshot made by us for exactly this folder on this host.
pub fn latest_snapshot<S: rustic_core::Open>(
    repo: &Repository<S>,
    root: &Path,
) -> Result<Option<SnapshotFile>> {
    let host = crate::util::hostname();
    let root_s = root.to_string_lossy().to_string();
    let mut snaps: Vec<SnapshotFile> = repo
        .get_all_snapshots()?
        .into_iter()
        .filter(|s| is_ours(&s.tags) && s.hostname == host && s.paths.contains(&root_s))
        .collect();
    snaps.sort_by(|a, b| a.time.cmp(&b.time));
    Ok(snaps.pop())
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
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                log::warn!("cannot list {}: {e}", dir.display());
                continue;
            }
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if !cloud.is_dataless(&path, &meta) {
                    p.local_files += 1;
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| rustic_core::jiff::Timestamp::try_from(t).ok());
                if done.get(&path) == Some(&(meta.len(), mtime)) {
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

pub(crate) fn read_journal(path: &Path) -> Vec<PathBuf> {
    fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn write_journal(path: &Path, files: &[PathBuf]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create(&tmp)?;
    for p in files {
        writeln!(f, "{}", p.display())?;
    }
    f.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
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
    let _lock = crate::util::ProcessLock::try_acquire(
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
    let evictor = Evictor::new(cloud.clone(), cfg.parallel, reporter.clone());
    let mut start_totals: Option<(u64, u64)> = None;
    let mut done_files = 0u64;
    let mut done_bytes = 0u64;

    // Files downloaded by an earlier run that crashed before evicting them.
    let mut leftovers = read_journal(&cfg.journal);
    if !leftovers.is_empty() {
        rep.line(&format!(
            "Journal: {} files from an interrupted run will be evicted after the next snapshot.",
            leftovers.len()
        ));
    }

    let result: Result<()> = (|| {
        loop {
            let prep_t = Instant::now();
            rep.progress(&Progress::new(
                Phase::Scanning,
                "Checking what is already backed up",
            ));
            let repo = spec.open_for_backup(password)?;
            let parent = latest_snapshot(&repo, &root)?;
            let done = match &parent {
                Some(s) => done_map(&repo, s)?,
                None => DoneMap::new(),
            };
            let pending = find_pending(cloud.as_ref(), &root, &done, &failed)?;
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
            let mut batch = vec![];
            let mut batch_bytes = 0;
            for (p, s) in &pending.files {
                if !batch.is_empty()
                    && (batch_bytes + s > cfg.batch_bytes || batch.len() >= cfg.batch_files)
                {
                    break;
                }
                batch.push((p.clone(), *s));
                batch_bytes += s;
            }
            let last = batch.len() == pending.files.len();

            if !batch.is_empty() {
                let free = free_space(&root)?;
                if free < batch_bytes + cfg.min_free {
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
            if !batch.is_empty() {
                let mut journal_files = leftovers.clone();
                journal_files.extend(evictor.queued());
                journal_files.extend(batch.iter().map(|(p, _)| p.clone()));
                write_journal(&cfg.journal, &journal_files)?;
                let msg = format!(
                    "Batch {}: downloading {} files ({})",
                    out.batches + 1,
                    batch.len(),
                    human(batch_bytes)
                );
                let t = Instant::now();
                let mut bad = vec![];
                download_each(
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
                        pr.done_files = done_files + fetched.len() as u64;
                        pr.done_bytes = done_bytes + fetched_bytes;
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
            let snap = make_snapshot(
                &repo,
                &root,
                parent.as_ref(),
                cloud.clone(),
                done,
                rep,
                complete,
                cfg.timeout,
            )?;
            let snap_took = snap_t.elapsed();
            out.batches += 1;
            out.files_downloaded += fetched.len() as u64;
            done_files += fetched.len() as u64;
            done_bytes += fetched_bytes;

            // 3. drop the superseded partial snapshot (its data lives on in the new one)
            if let Some(p) = &parent
                && p.tags.contains(TAG_PARTIAL)
            {
                repo.delete_snapshots(&[p.id])?;
            }

            // 4. evict in the background (the files are safely in a snapshot now)
            let fetched_count = fetched.len() as u64;
            evictor.submit(std::mem::take(&mut leftovers));
            evictor.submit(fetched);
            write_journal(&cfg.journal, &evictor.queued())?;

            let remaining_files = (pending.files.len() as u64).saturating_sub(fetched_count);
            let remaining_bytes = pending.bytes.saturating_sub(fetched_bytes);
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

            if complete || batch.is_empty() {
                out.complete = complete;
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
    out.evict_failures = evictor.finish();
    if result.is_ok() || !cancel.abort() {
        write_journal(&cfg.journal, &[])?;
    }
    if out.evict_failures > 0 {
        rep.line(&format!(
            "{} files could not be evicted; they stay downloaded (nothing is lost).",
            out.evict_failures
        ));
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
    result.map(|()| out)
}

#[allow(clippy::too_many_arguments)]
fn make_snapshot<S: IndexedIds>(
    repo: &Repository<S>,
    root: &Path,
    parent: Option<&SnapshotFile>,
    cloud: Arc<dyn Cloud>,
    done: DoneMap,
    reporter: &dyn Reporter,
    complete: bool,
    timeout: Duration,
) -> Result<SnapshotFile> {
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
    let safety = Arc::new(AtomicU64::new(0));
    let src = CloudAwareSource {
        inner: LocalSource::new(
            LocalSourceSaveOptions::default(),
            &Excludes::default(),
            &LocalSourceFilterOptions::default(),
            &[root],
        )?,
        cloud,
        done: Arc::new(done),
        left_out: left_out.clone(),
        safety_downloads: safety.clone(),
        timeout,
    };
    let snap = repo.archive(&opts, &src, snap, &[root.to_path_buf()])?;
    let s = safety.load(Ordering::Relaxed);
    if s > 0 {
        reporter.line(&format!(
            "  note: {s} files had to be downloaded during the snapshot itself"
        ));
    }
    log::info!(
        "{} cloud-only files left for later batches",
        left_out.load(Ordering::Relaxed)
    );
    Ok(snap)
}
