// SPDX-License-Identifier: GPL-3.0-or-later
//! Where backups go: a restic repository on a local disk, SFTP, S3-compatible
//! storage, WebDAV or a restic REST server.
//!
//! Location strings follow rustic/restic conventions:
//!   /Volumes/Backup/icloud              local folder or mounted disk / SMB share
//!   opendal:sftp                        options: endpoint, user, key, root
//!   opendal:s3                          options: bucket, region, endpoint, access_key_id, secret_access_key, root
//!   opendal:webdav                      options: endpoint, username, password, root
//!   rest:https://user:pass@host:8000/   restic rest-server

pub use rustic_core::repofile::SnapshotFile;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use rustic_backend::BackendOptions;
use rustic_core::{
    ConfigOptions, Credentials, IndexedFullStatus, IndexedIds, KeepOptions, KeyOptions,
    LocalDestination, LsOptions, Open, OpenStatus, PruneOptions, Repository, RepositoryOptions,
    RestoreOptions, RusticError, repofile::Node,
};
use serde::{Deserialize, Serialize};

use crate::report::{Phase, Reporter, RusticBars};
use crate::ssh::InUse;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoSpec {
    pub location: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

/// The password does not open the repository (inside anyhow errors).
#[derive(Debug)]
pub struct WrongPassword;

impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("wrong password")
    }
}

impl std::error::Error for WrongPassword {}

/// rustic's errors print as a page of text with a request to file a bug. Turns
/// them into one line; other errors stay as they are.
pub(crate) fn tidy(e: anyhow::Error) -> anyhow::Error {
    let Some(r) = e.downcast_ref::<Box<RusticError>>() else {
        return e;
    };
    if r.is_incorrect_password() {
        return anyhow!(WrongPassword);
    }
    // "Error: <what failed> (kind: …): caused by: …"
    let text = r.display_log();
    let text = text.strip_prefix("Error: ").unwrap_or(&text);
    let what = text.split_once(" (kind: ").map_or(text, |(head, _)| head);
    // The last link of the chain is the actual reason ("Connection refused").
    let mut cause = std::error::Error::source(r.as_ref());
    while let Some(next) = cause.and_then(|c| c.source()) {
        cause = Some(next);
    }
    let line = match cause {
        Some(c) => format!("{}: {c}", what.trim_end_matches('.')),
        None => what.to_string(),
    };
    anyhow!(line.split_whitespace().collect::<Vec<_>>().join(" "))
}

impl RepoSpec {
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            location: location.into(),
            options: BTreeMap::new(),
        }
    }

    /// Parses "key=value" pairs (as given on the command line).
    pub fn with_options<'a>(mut self, kv: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        for item in kv {
            let (k, v) = item
                .split_once('=')
                .ok_or_else(|| anyhow!("option `{item}` must look like key=value"))?;
            self.options.insert(k.trim().to_string(), v.to_string());
        }
        Ok(self)
    }

    /// The repository's folder, if it is on a mounted disk.
    pub fn local_path(&self) -> Option<&Path> {
        self.location
            .starts_with('/')
            .then(|| Path::new(&self.location))
    }

    /// Splits the password out of "rest:https://user:password@host/":
    /// (location without it, password).
    pub fn split_url_password(&self) -> Option<(String, String)> {
        let (scheme, rest) = self.location.split_once("://")?;
        let host_end = rest.find('/').unwrap_or(rest.len());
        // The last '@': a password may contain one itself.
        let at = rest[..host_end].rfind('@')?;
        let (user, pass) = rest[..at].split_once(':')?;
        Some((
            format!("{scheme}://{user}{}", &rest[at..]),
            pass.to_string(),
        ))
    }

    /// Puts a password back into a location made by `split_url_password`.
    pub fn with_url_password(mut self, pass: &str) -> Self {
        if let Some((scheme, rest)) = self.location.split_once("://") {
            let host_end = rest.find('/').unwrap_or(rest.len());
            if let Some(at) = rest[..host_end].rfind('@') {
                self.location = format!("{scheme}://{}:{pass}{}", &rest[..at], &rest[at..]);
            }
        }
        self
    }

    /// Location without any password, for display.
    pub fn display(&self) -> String {
        self.split_url_password()
            .map_or_else(|| self.location.clone(), |(bare, _)| bare)
    }

    fn backends(&self) -> Result<rustic_core::RepositoryBackends> {
        // An absolute path is always a folder, even with a ':' in its name.
        let location = match self.local_path() {
            Some(p) => format!("local:{}", p.display()),
            None => self.location.clone(),
        };
        let mut be = BackendOptions::default().repository(location);
        be.options = self.options.clone();
        if self.location == "opendal:sftp" {
            // "host:22" is what people type; ssh takes a port only in a URL.
            if let Some(e) = be.options.get_mut("endpoint")
                && !e.contains("://")
                && e.rsplit_once(':')
                    .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
            {
                *e = format!("ssh://{e}");
            }
            // There is no shell here to expand "~".
            if let Some(key) = be.options.get_mut("key")
                && let Some(rest) = key.strip_prefix("~/")
            {
                *key = crate::util::home()?
                    .join(rest)
                    .to_string_lossy()
                    .into_owned();
            }
            // Remember a server's key on the first connection and refuse a
            // changed one later. (The default refuses every server that was
            // never connected to in Terminal, without saying why.)
            be.options
                .entry("known_hosts_strategy".into())
                .or_insert_with(|| "add".into());
        }
        be.to_backends().map_err(|e| tidy(e.into()))
    }

    fn repository_options(&self) -> RepositoryOptions {
        // rustic keeps a copy of the index and folder data in ~/Library/Caches.
        // That pays off for remote storage and network disks, but only wastes
        // space next to a repository on a directly attached disk.
        let direct = self
            .local_path()
            .is_some_and(|p| crate::util::fs_kind(p).is_ok_and(|k| k != crate::util::FsKind::Smb));
        let mut o = RepositoryOptions::default();
        o.no_cache = direct;
        o
    }

    fn repository(&self) -> Result<Repository<()>> {
        Repository::new(&self.repository_options(), &self.backends()?).map_err(|e| tidy(e.into()))
    }

    /// Opens the repository; its messages go to `reporter`, and with `phase`
    /// also the progress of long operations.
    pub(crate) fn open_reporting(
        &self,
        password: &str,
        reporter: Option<Arc<dyn Reporter>>,
        phase: Option<Phase>,
    ) -> Result<Repository<OpenStatus>> {
        match reporter {
            None => self.repository()?,
            Some(reporter) => Repository::new_with_progress(
                &self.repository_options(),
                &self.backends()?,
                RusticBars { reporter, phase },
            )?,
        }
        .open(&Credentials::password(password))
        .map_err(|e| tidy(e.into()).context(format!("open repository {}", self.display())))
    }

    pub fn init(&self, password: &str) -> Result<String> {
        let _ssh = InUse::new();
        let init = || -> Result<String> {
            let repo = self.repository()?.init(
                &Credentials::password(password),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )?;
            Ok(repo.config().id.to_string())
        };
        init().map_err(tidy)
    }

    fn open(&self, password: &str) -> Result<Repository<OpenStatus>> {
        self.open_reporting(password, None, None)
    }

    /// Ok if the password opens the repository; otherwise an error that is
    /// `WrongPassword` or says why the storage cannot be used.
    pub fn check_password(&self, password: &str) -> Result<()> {
        let _ssh = InUse::new();
        self.open(password).map(drop)
    }

    pub fn snapshots(&self, password: &str) -> Result<Vec<SnapshotFile>> {
        let _ssh = InUse::new();
        let repo = self.open(password)?;
        let mut s = repo.get_all_snapshots().map_err(|e| tidy(e.into()))?;
        s.sort_by(|a, b| a.time.cmp(&b.time));
        Ok(s)
    }

    /// True if a repository already exists at this location.
    pub fn exists(&self) -> Result<bool> {
        let _ssh = InUse::new();
        // Asked while the user waits: report a wrong address right away
        // instead of retrying for half a minute.
        let mut quick = self.clone();
        if self.local_path().is_none() {
            quick
                .options
                .entry("retry".into())
                .or_insert_with(|| "false".into());
        }
        let id = quick.repository()?.config_id();
        Ok(id.map_err(|e| tidy(e.into()))?.is_some())
    }

    /// Restores a snapshot ("latest" or an id) into `dest`, keeping the full
    /// original path below it (like `restic restore`).
    pub fn restore(
        &self,
        password: &str,
        snapshot: &str,
        dest: &Path,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<()> {
        let _ssh = InUse::new();
        let repo = self
            .open_reporting(password, reporter, Some(Phase::Restoring))?
            .to_indexed()?;
        let node = repo.node_from_snapshot_path(snapshot, |s| crate::engine::is_ours(&s.tags))?;
        restore_node(&repo, &node, dest).map_err(tidy)
    }

    /// Restores `sub` (a path relative to the backed-up folder, empty = all of
    /// it) from a snapshot into the folder `dest_dir`. A folder's contents land
    /// directly in `dest_dir`; a single file lands as `dest_dir/<name>`.
    /// Returns the restored path.
    pub fn restore_part(
        &self,
        password: &str,
        snapshot: &str,
        sub: &str,
        dest_dir: &Path,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<PathBuf> {
        let _ssh = InUse::new();
        let source = SnapshotReader::open(self, password, snapshot, reporter)?;
        let node = source.node(sub)?;
        let target = if node.is_dir() {
            dest_dir.to_path_buf()
        } else {
            dest_dir.join(node.name())
        };
        restore_node(&source.repo, &node, &target).map_err(tidy)?;
        Ok(target)
    }
}

/// An opened snapshot to restore from.
struct SnapshotReader {
    repo: Repository<IndexedFullStatus>,
    snap: SnapshotFile,
    /// The backed-up folder.
    root: String,
}

impl SnapshotReader {
    fn open(
        spec: &RepoSpec,
        password: &str,
        snapshot: &str,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<Self> {
        let repo = spec
            .open_reporting(password, reporter, Some(Phase::Restoring))?
            .to_indexed()?;
        let snap = repo.get_snapshot_from_str(snapshot, |s| crate::engine::is_ours(&s.tags))?;
        let root = root_of(&snap)?;
        Ok(Self { repo, snap, root })
    }

    /// The file or folder at `sub`, relative to the backed-up folder.
    fn node(&self, sub: &str) -> Result<Node> {
        let sub = sub.trim_matches('/');
        let full = if sub.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{sub}", self.root)
        };
        self.repo
            .node_from_snapshot_and_path(&self.snap, full.trim_start_matches('/'))
            .map_err(|_| anyhow!("\"{sub}\" is not in this snapshot"))
    }
}

fn root_of(snap: &SnapshotFile) -> Result<String> {
    let root = snap.paths.iter().next();
    Ok(root
        .ok_or_else(|| anyhow!("snapshot has no paths"))?
        .clone())
}

/// Restores a file to the path `target`, or a folder's contents into it.
fn restore_node(repo: &Repository<IndexedFullStatus>, node: &Node, target: &Path) -> Result<()> {
    if node.is_dir() {
        std::fs::create_dir_all(target)?;
    } else {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // The restorer expects an existing destination file.
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(target)?;
    }
    let ls = repo.ls(node, &LsOptions::default())?;
    let target = target
        .to_str()
        .ok_or_else(|| anyhow!("destination path is not UTF-8"))?;
    let dest = LocalDestination::new(target, true, !node.is_dir())?;
    let opts = RestoreOptions::default();
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    repo.restore(plan, &opts, ls, &dest)?;
    Ok(())
}

/// A name not used yet in the restore folder: "photo.jpg", "photo (2).jpg", …
/// Files with the same name may come from different folders.
fn unique_name(name: &str, used: &mut HashSet<String>) -> String {
    let key = |s: &str| crate::util::nfc(s).to_lowercase();
    if used.insert(key(name)) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|c| used.insert(key(c)))
        .expect("endless range")
}

/// One file or folder inside a snapshot, relative to the backed-up folder.
#[derive(Clone, Debug)]
pub struct SnapEntry {
    /// "Folder/Sub/file.txt" ("/" as separator, no leading slash).
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: Option<rustic_core::jiff::Timestamp>,
}

impl RepoSpec {
    /// Our snapshots, newest first, and everything stored in the newest one.
    pub fn browse(&self, password: &str) -> Result<(Vec<SnapshotFile>, Vec<SnapEntry>)> {
        let _ssh = InUse::new();
        let repo = self.open(password)?;
        let mut snaps = repo.get_all_snapshots().map_err(|e| tidy(e.into()))?;
        snaps.retain(|s| crate::engine::is_ours(&s.tags));
        snaps.sort_by(|a, b| b.time.cmp(&a.time));
        let entries = match snaps.first() {
            Some(s) => list(repo, s).map_err(tidy)?,
            None => vec![],
        };
        Ok((snaps, entries))
    }

    /// Everything stored in a snapshot ("latest" or an id), for browsing.
    pub fn list_snapshot(&self, password: &str, snapshot: &str) -> Result<Vec<SnapEntry>> {
        let _ssh = InUse::new();
        let repo = self.open(password)?;
        let snap = repo
            .get_snapshot_from_str(snapshot, |s| crate::engine::is_ours(&s.tags))
            .map_err(|e| tidy(e.into()))?;
        list(repo, &snap).map_err(tidy)
    }
}

fn list(repo: Repository<OpenStatus>, snap: &SnapshotFile) -> Result<Vec<SnapEntry>> {
    let repo = repo.to_indexed_ids()?;
    let root = root_of(snap)?;
    let node = repo.node_from_snapshot_and_path(snap, root.trim_start_matches('/'))?;
    let mut out = vec![];
    for item in repo.ls(&node, &LsOptions::default())? {
        let (path, n) = item?;
        let path = path.to_string_lossy().into_owned();
        if !path.is_empty() {
            out.push(SnapEntry {
                path,
                is_dir: n.is_dir(),
                size: n.meta.size,
                mtime: n.meta.mtime,
            });
        }
    }
    Ok(out)
}

impl RepoSpec {
    /// Restores several files/folders (paths from `list_snapshot`) into
    /// `dest_dir`: a folder arrives as `dest_dir/<folder name>/…`, a file as
    /// `dest_dir/<file name>`. An empty list restores the whole snapshot.
    pub fn restore_items(
        &self,
        password: &str,
        snapshot: &str,
        items: &[(String, bool)],
        dest_dir: &Path,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<()> {
        let _ssh = InUse::new();
        let source = SnapshotReader::open(self, password, snapshot, reporter)?;
        if items.is_empty() {
            return restore_node(&source.repo, &source.node("")?, dest_dir).map_err(tidy);
        }
        let dirs: HashSet<&Path> = items
            .iter()
            .filter(|(_, d)| *d)
            .map(|(p, _)| Path::new(p))
            .collect();
        let mut used = HashSet::new();
        for (path, _) in items {
            // Already covered by a selected parent folder?
            if Path::new(path)
                .ancestors()
                .skip(1)
                .any(|a| dirs.contains(a))
            {
                continue;
            }
            let name = path.rsplit('/').next().unwrap_or(path);
            let target = dest_dir.join(unique_name(name, &mut used));
            restore_node(&source.repo, &source.node(path)?, &target).map_err(tidy)?;
        }
        Ok(())
    }
}

/// How many snapshots to keep: the newest one of each of the last N days,
/// weeks, months and years that have any. The newest snapshot always stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    pub daily: u16,
    pub weekly: u16,
    pub monthly: u16,
    pub yearly: u16,
}

impl Retention {
    /// Removes the finished snapshots of `root` made on this Mac that the
    /// rules do not keep, then the data nothing refers to any more. Returns
    /// how many snapshots were removed.
    ///
    /// Data is deleted in two steps (marked now, deleted by a run at least
    /// 23 hours later), so a backup running at the same time from another
    /// computer does not lose anything it relies on.
    pub fn apply<S: IndexedIds + Open>(
        &self,
        repo: &Repository<S>,
        root: &Path,
        rep: &dyn Reporter,
    ) -> Result<usize> {
        let host = crate::util::hostname();
        let root = root.to_string_lossy().to_string();
        let mut snaps = repo.get_all_snapshots()?;
        snaps.retain(|s| {
            crate::engine::is_ours(&s.tags)
                && is_complete(s)
                && s.paths.contains(&root)
                && crate::util::same_host(&s.hostname, &host)
        });
        let keep = KeepOptions::default()
            .keep_last(1)
            .keep_daily(i32::from(self.daily))
            .keep_weekly(i32::from(self.weekly))
            .keep_monthly(i32::from(self.monthly))
            .keep_yearly(i32::from(self.yearly));
        let now = rustic_core::jiff::Zoned::now();
        let old: Vec<_> = keep
            .apply(snaps, &now)?
            .into_iter()
            .filter(|f| !f.keep)
            .map(|f| f.snapshot.id)
            .collect();
        if old.is_empty() {
            return Ok(0);
        }
        rep.line(&format!("Removing {} old snapshots…", old.len()));
        repo.delete_snapshots(&old)?;
        let opts = PruneOptions::default();
        let plan = repo.prune_plan(&opts)?;
        repo.prune(&opts, plan)?;
        Ok(old.len())
    }
}

/// One line describing a snapshot, for lists (English; the app makes its own).
pub fn snapshot_label(s: &SnapshotFile) -> String {
    let kind = if is_complete(s) {
        "complete"
    } else {
        "partial"
    };
    format!(
        "{} · {kind} · {} files · {}",
        s.time.strftime("%Y-%m-%d %H:%M"),
        snapshot_files(s),
        &s.id.to_string()[..8]
    )
}

/// True if the snapshot is a finished backup, not a batch of an unfinished one.
pub fn is_complete(s: &SnapshotFile) -> bool {
    s.tags.contains(crate::engine::TAG_COMPLETE)
}

/// How many files the snapshot covers.
pub fn snapshot_files(s: &SnapshotFile) -> u64 {
    s.summary.as_ref().map_or(0, |m| m.total_files_processed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_passwords_are_split_and_never_shown() {
        let s = RepoSpec::new("rest:https://me:p@ss:w@host:8000/x@y/");
        let (bare, pass) = s.split_url_password().unwrap();
        assert_eq!(bare, "rest:https://me@host:8000/x@y/");
        assert_eq!(pass, "p@ss:w");
        assert_eq!(s.display(), bare);
        assert_eq!(RepoSpec::new(&bare).with_url_password(&pass), s);
        for other in ["rest:https://host/", "/Volumes/a:b@c", "opendal:s3"] {
            assert!(RepoSpec::new(other).split_url_password().is_none());
            assert_eq!(RepoSpec::new(other).display(), other);
        }
    }

    #[test]
    fn restored_names_do_not_collide() {
        let mut used = HashSet::new();
        assert_eq!(unique_name("a.jpg", &mut used), "a.jpg");
        assert_eq!(unique_name("A.jpg", &mut used), "A (2).jpg");
        assert_eq!(unique_name("a.jpg", &mut used), "a (3).jpg");
        assert_eq!(unique_name(".env", &mut used), ".env");
        assert_eq!(unique_name(".env", &mut used), ".env (2)");
    }
}
