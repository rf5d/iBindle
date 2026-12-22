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
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use rustic_backend::BackendOptions;
use rustic_core::{
    ConfigOptions, Credentials, IndexedIdsStatus, KeyOptions, LocalDestination, LsOptions,
    OpenStatus, Repository, RepositoryOptions, RestoreOptions,
};
use serde::{Deserialize, Serialize};

use crate::report::{Phase, Reporter, RusticBars};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoSpec {
    pub location: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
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

    /// Location with any password in a URL hidden, for display.
    pub fn display(&self) -> String {
        match self.location.split_once('@') {
            Some((head, tail)) if head.contains("://") => {
                let scheme_end = head.find("://").map_or(0, |i| i + 3);
                format!("{}***@{tail}", &head[..scheme_end])
            }
            _ => self.location.clone(),
        }
    }

    fn backends(&self) -> Result<rustic_core::RepositoryBackends> {
        let mut be = BackendOptions::default().repository(&self.location);
        be.options = self.options.clone();
        Ok(be.to_backends()?)
    }

    fn repository(&self) -> Result<Repository<()>> {
        Ok(Repository::new(
            &RepositoryOptions::default(),
            &self.backends()?,
        )?)
    }

    /// A repository whose long operations report progress to `reporter`.
    fn repository_reporting(&self, reporter: Option<Arc<dyn Reporter>>) -> Result<Repository<()>> {
        Ok(match reporter {
            None => self.repository()?,
            Some(reporter) => Repository::new_with_progress(
                &RepositoryOptions::default(),
                &self.backends()?,
                RusticBars {
                    reporter,
                    phase: Phase::Restoring,
                },
            )?,
        })
    }

    fn open_reporting(
        &self,
        password: &str,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<Repository<OpenStatus>> {
        self.repository_reporting(reporter)?
            .open(&Credentials::password(password))
            .with_context(|| format!("open repository {}", self.display()))
    }

    pub fn init(&self, password: &str) -> Result<String> {
        let repo = self.repository()?.init(
            &Credentials::password(password),
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
        Ok(repo.config().id.to_string())
    }

    pub fn open(&self, password: &str) -> Result<Repository<OpenStatus>> {
        self.repository()?
            .open(&Credentials::password(password))
            .with_context(|| format!("open repository {}", self.display()))
    }

    pub fn open_for_backup(&self, password: &str) -> Result<Repository<IndexedIdsStatus>> {
        Ok(self.open(password)?.to_indexed_ids()?)
    }

    pub fn snapshots(&self, password: &str) -> Result<Vec<SnapshotFile>> {
        let mut s = self.open(password)?.get_all_snapshots()?;
        s.sort_by(|a, b| a.time.cmp(&b.time));
        Ok(s)
    }

    /// True if a repository already exists at this location.
    pub fn exists(&self) -> Result<bool> {
        Ok(self.repository()?.config_id()?.is_some())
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
        let repo = self.open_reporting(password, reporter)?.to_indexed()?;
        let node = repo.node_from_snapshot_path(snapshot, |s| crate::engine::is_ours(&s.tags))?;
        let ls = repo.ls(&node, &LsOptions::default())?;
        let dest_s = dest
            .to_str()
            .ok_or_else(|| anyhow!("destination path is not UTF-8"))?;
        let dest = LocalDestination::new(dest_s, true, !node.is_dir())?;
        let opts = RestoreOptions::default();
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        repo.restore(plan, &opts, ls, &dest)?;
        Ok(())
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
    ) -> Result<std::path::PathBuf> {
        let repo = self.open_reporting(password, reporter)?.to_indexed()?;
        let snap = repo.get_snapshot_from_str(snapshot, |s| crate::engine::is_ours(&s.tags))?;
        let root = snap
            .paths
            .iter()
            .next()
            .ok_or_else(|| anyhow!("snapshot has no paths"))?
            .clone();
        let sub = sub.trim().trim_matches('/');
        let full = if sub.is_empty() {
            root
        } else {
            format!("{root}/{sub}")
        };
        let in_tree = full.trim_start_matches('/');
        let node = repo
            .node_from_snapshot_and_path(&snap, in_tree)
            .map_err(|_| anyhow!("\"{sub}\" is not in this snapshot"))?;
        let target = if node.is_dir() {
            dest_dir.to_path_buf()
        } else {
            dest_dir.join(&node.name)
        };
        std::fs::create_dir_all(dest_dir)?;
        if !node.is_dir() && !target.exists() {
            // The restorer expects an existing destination file.
            std::fs::File::create(&target)?;
        }
        let ls = repo.ls(&node, &LsOptions::default())?;
        let target_s = target
            .to_str()
            .ok_or_else(|| anyhow!("destination path is not UTF-8"))?;
        let dest = LocalDestination::new(target_s, true, !node.is_dir())?;
        let opts = RestoreOptions::default();
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        repo.restore(plan, &opts, ls, &dest)?;
        Ok(target)
    }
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
    /// Everything stored in a snapshot ("latest" or an id), for browsing.
    pub fn list_snapshot(&self, password: &str, snapshot: &str) -> Result<Vec<SnapEntry>> {
        let repo = self.open(password)?.to_indexed_ids()?;
        let snap = repo.get_snapshot_from_str(snapshot, |s| crate::engine::is_ours(&s.tags))?;
        let root = snap
            .paths
            .iter()
            .next()
            .ok_or_else(|| anyhow!("snapshot has no paths"))?
            .clone();
        let node = repo.node_from_snapshot_and_path(&snap, root.trim_start_matches('/'))?;
        let mut out = vec![];
        for item in repo.ls(&node, &LsOptions::default())? {
            let (path, n) = item?;
            let path = path.to_string_lossy().replace('\\', "/");
            if path.is_empty() {
                continue;
            }
            out.push(SnapEntry {
                path,
                is_dir: n.is_dir(),
                size: n.meta.size,
                mtime: n.meta.mtime,
            });
        }
        Ok(out)
    }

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
        if items.is_empty() {
            self.restore_part(password, snapshot, "", dest_dir, reporter)?;
            return Ok(());
        }
        // Skip entries already covered by a selected parent folder.
        let dirs: Vec<&str> = items
            .iter()
            .filter(|(_, d)| *d)
            .map(|(p, _)| p.as_str())
            .collect();
        for (path, is_dir) in items {
            let covered = dirs
                .iter()
                .any(|d| *d != path && path.starts_with(&format!("{d}/")));
            if covered {
                continue;
            }
            let target = if *is_dir {
                let name = path.rsplit('/').next().unwrap_or(path);
                dest_dir.join(name)
            } else {
                dest_dir.to_path_buf()
            };
            self.restore_part(password, snapshot, path, &target, reporter.clone())?;
        }
        Ok(())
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
